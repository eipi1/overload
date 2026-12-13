use futures_util::{StreamExt, stream::FuturesUnordered};
use hyper::client::conn;
use hyper::client::conn::{Connection, SendRequest};
use hyper::{Body, Error};
use log::{debug, error, trace, warn};
use overload_metrics::Metrics;
use std::collections::VecDeque;
use std::env;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;
use tower::ServiceExt;

pub use overload_http::ConnectionKeepAlive;

const ENV_NAME_POOL_CONNECTION_TIMEOUT: &str = "POOL_CONNECTION_TIMEOUT";
const DEFAULT_POOL_CONNECTION_TIMEOUT: u64 = 1000;

/// Delay before the first retry after a failed connection attempt.
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(25);
/// Retries only back off when more than this percentage of a batch fails.
const ERROR_RATE_THRESHOLD: u8 = 25;

const ENV_NAME_POOL_RETRY_MAX_DELAY: &str = "POOL_CONNECTION_RETRY_MAX_DELAY";
const DEFAULT_POOL_RETRY_MAX_DELAY: u64 = 500;

pub fn pool_connection_timeout() -> u64 {
    env::var(ENV_NAME_POOL_CONNECTION_TIMEOUT)
        .map_err(|_| ())
        .and_then(|val| u64::from_str(&val).map_err(|_| ()))
        .unwrap_or(DEFAULT_POOL_CONNECTION_TIMEOUT)
}

fn pool_retry_max_delay() -> Duration {
    Duration::from_millis(
        env::var(ENV_NAME_POOL_RETRY_MAX_DELAY)
            .map_err(|_| ())
            .and_then(|val| u64::from_str(&val).map_err(|_| ()))
            .unwrap_or(DEFAULT_POOL_RETRY_MAX_DELAY),
    )
}

/// Rounded percentage of connection attempts that failed in one batch.
fn error_rate_percent(failed: u64, attempted: u64) -> u8 {
    if attempted == 0 {
        return 0;
    }
    let rounded = failed.saturating_mul(100).saturating_add(attempted / 2) / attempted;
    rounded.min(100) as u8
}

pub(crate) struct QueuePool {
    pub(crate) max_connection: i64,
    pub(crate) connections: VecDeque<HttpConnection>,
    pub(crate) return_rx: mpsc::UnboundedReceiver<HttpConnection>,
    pub(crate) return_tx: mpsc::UnboundedSender<HttpConnection>,
    new_connections_rx: mpsc::UnboundedReceiver<NewConnMsg>,
    new_connections_tx: mpsc::UnboundedSender<NewConnMsg>,
    busy_connections: usize,
    _total_connection: AtomicU32,
    // _new_connection: AtomicU32,
    _recyclable_connection: AtomicU32,
    host_port: String,
    // An elastic pools adds connections when required.
    // the pool starts with max_connection=0 and never changes.
    // once it changes max_connection, it'll become non-elastic
    elastic: bool,
    keep_alive: ConnectionKeepAlive,
    pub(crate) last_use: Instant,
    retry: RetryThrottle,
    // failed_connection: Arc<AtomicUsize>,
}

enum NewConnMsg {
    /// Result of one batch of connection attempts.
    Attempt {
        connections: Vec<HttpConnection>,
        failed: usize,
        at: Instant,
    },
}

/// Throttles connection attempts after failures.
///
/// While backing off, only one connection is probed at a time. Once the probe
/// succeeds, the remaining pending connections are requested immediately.
struct RetryThrottle {
    /// Connections the pool still needs that have not started connecting yet.
    pending: u64,
    /// Connections in the attempt currently running.
    in_flight: u64,
    /// Whether the last attempt failed above the error-rate threshold.
    backing_off: bool,
    /// Delay before the next attempt while backing off.
    delay: Duration,
    max_delay: Duration,
    next_attempt_at: Instant,
}

impl RetryThrottle {
    fn new() -> Self {
        let max_delay = pool_retry_max_delay();
        Self {
            pending: 0,
            in_flight: 0,
            backing_off: false,
            delay: INITIAL_RETRY_DELAY.min(max_delay),
            max_delay,
            next_attempt_at: Instant::now(),
        }
    }

    fn request(&mut self, count: u64) {
        self.pending = self.pending.saturating_add(count);
    }

    fn cancel(&mut self, count: u64) {
        // Only queued work can be cancelled; an in-flight attempt has already
        // started creating connections and will report back on its own.
        self.pending = self.pending.saturating_sub(count);
    }

    /// Start an attempt and return how many connections to create.
    ///
    /// Returns `None` while an attempt is already running or the backoff has
    /// not elapsed yet.
    fn begin_attempt(&mut self, now: Instant) -> Option<u64> {
        if self.pending == 0 || self.in_flight > 0 || now < self.next_attempt_at {
            return None;
        }
        let count = if self.backing_off { 1 } else { self.pending };
        self.pending -= count;
        self.in_flight = count;
        Some(count)
    }

    /// Update the throttle with the outcome of the last attempt.
    fn record_result(&mut self, created: u64, failed: u64, finished_at: Instant, now: Instant) {
        self.in_flight = 0;
        // Failed connections go back to the queue; created ones are done.
        self.pending = self.pending.saturating_add(failed);

        let error_rate = error_rate_percent(failed, created + failed);
        if error_rate > ERROR_RATE_THRESHOLD {
            self.back_off(finished_at);
        } else {
            self.reset(now);
        }
    }

    fn back_off(&mut self, finished_at: Instant) {
        // The first failure starts the backoff at the initial delay; later
        // failures double it up to the configured maximum.
        self.delay = if self.backing_off {
            self.delay.saturating_mul(2)
        } else {
            INITIAL_RETRY_DELAY
        }
        .min(self.max_delay);
        self.backing_off = true;
        self.next_attempt_at = finished_at + self.delay;
    }

    fn reset(&mut self, now: Instant) {
        self.backing_off = false;
        self.delay = INITIAL_RETRY_DELAY.min(self.max_delay);
        self.next_attempt_at = now;
    }
}

impl QueuePool {
    pub fn new(host_port: String, keep_alive: ConnectionKeepAlive, elastic_pool: bool) -> Self {
        let (return_tx, return_rx) = mpsc::unbounded_channel();
        let (new_connections_tx, new_connections_rx) = mpsc::unbounded_channel();
        QueuePool {
            max_connection: 0,
            connections: VecDeque::new(),
            return_tx,
            return_rx,
            new_connections_rx,
            new_connections_tx,
            busy_connections: 0,
            _total_connection: AtomicU32::new(0),
            _recyclable_connection: AtomicU32::new(0),
            host_port,
            elastic: elastic_pool,
            keep_alive,
            last_use: Instant::now(),
            retry: RetryThrottle::new(),
        }
    }

    pub async fn set_connection_count(&mut self, connection_count: usize, metrics: &Arc<Metrics>) {
        if self.elastic && connection_count != self.max_connection as usize {
            self.elastic = false; // make it non-elastic as max_connection has changed
        }

        // add new (already created) connections from mpsc
        let new_connections = get_new_connection(&mut self.new_connections_rx, &mut self.retry);
        self.connections.extend(new_connections);

        let idle = self.connections.len();
        let pending = self.retry.pending;
        let in_flight = self.retry.in_flight;
        let active_con = idle + self.busy_connections + (pending + in_flight) as usize;

        if active_con > connection_count {
            // Pool is scaling down: cancel pending work first, then drop
            // excess idle connections.
            let mut excess = (active_con - connection_count) as u64;
            let cancel = excess.min(pending);
            if cancel > 0 {
                self.retry.cancel(cancel);
                excess -= cancel;
            }
            let to_drop = std::cmp::min(excess as usize, idle);
            if to_drop > 0 {
                self.connections.drain((idle - to_drop)..idle);
                metrics.pool_connection_dropped(to_drop as u64);
                metrics.pool_connection_idle(-(to_drop as f64));
            }
        } else if active_con < connection_count {
            // Pool is scaling up: request more connections
            let diff = (connection_count - active_con) as u64;
            self.retry.request(diff);
        }

        self.add_new_connection_mut(0, metrics);

        debug!(
            "[set_connection_count] pool size resizing max_connection: {}, active: {}, target: {}",
            self.max_connection, active_con, connection_count
        );
        self.max_connection = connection_count as i64;
    }

    pub async fn get_connections(
        &mut self,
        connection_request: u32,
        metrics: &Arc<Metrics>,
    ) -> Vec<HttpConnection> {
        debug!(
            "request received for {} connections, max_connection: {}, busy_connection: {}",
            connection_request, self.max_connection, self.busy_connections
        );
        // claim returned connections
        let returned_to_pool = self.claim_connections_mpsc();

        // add new connections
        let new_conn = get_new_connection(&mut self.new_connections_rx, &mut self.retry);
        self.connections.extend(new_conn);

        self.busy_connections -= returned_to_pool;
        if self.elastic {
            let outstanding =
                self.connections.len() as u64 + self.retry.pending + self.retry.in_flight;
            let deficit = (connection_request as u64).saturating_sub(outstanding);
            if deficit > 0 {
                debug!("elastic pool, requesting {} more connections", deficit);
                // need more connections
                self.retry.request(deficit);
            }
        } else {
            //re-enforce the pool size
            let available = self.connections.len();
            let current_active = available
                + self.busy_connections
                + (self.retry.pending + self.retry.in_flight) as usize;
            let diff = current_active as i64 - self.max_connection;
            if diff > 0 {
                debug!(
                    "re-enforce the pool size - busy: {}, available: {}, pool size: {}",
                    self.busy_connections, available, self.max_connection
                );
                //has extra connections, drop them. Cancel not-yet-attempted
                //work first so a scaled-down pool stops probing the target.
                let mut excess = diff as u64;
                let cancel = excess.min(self.retry.pending);
                if cancel > 0 {
                    self.retry.cancel(cancel);
                    excess -= cancel;
                }
                let to_drop = std::cmp::min(excess as usize, available);
                if to_drop > 0 {
                    self.connections.truncate(available - to_drop);
                    metrics.pool_connection_dropped(to_drop as u64);
                    metrics.pool_connection_idle(-(to_drop as f64));
                }
            }
        }

        // Only create connections when someone actually needs them; a call
        // that drains results with a zero request must not trigger new work.
        if connection_request > 0 {
            self.add_new_connection_mut(0, metrics);
        }

        let available = self.connections.len();
        let conn_to_get = std::cmp::min(connection_request as usize, available);
        let mut vec = Vec::with_capacity(conn_to_get);
        let mut futures = FuturesUnordered::new();

        let mut dropped: u64 = 0;
        for _ in 0..connection_request {
            if let Some(con) = self.connections.pop_front() {
                if con.should_drop {
                    dropped += 1;
                    drop(con); //for readability
                } else {
                    futures.push(QueuePool::check_ready(con))
                }
            } else {
                break;
            }
        }
        let mut broken = 0;
        while let Some((con, result)) = futures.next().await {
            if result.is_ok() {
                vec.push(con);
            } else {
                broken += 1;
            }
        }
        // refill broken & dropped connections (failed attempts are re-queued
        // by the refill gate when their result is ingested).
        let removed = broken + dropped;
        metrics.pool_connection_broken(broken);
        metrics.pool_connection_dropped(removed);
        if connection_request > 0 {
            self.add_new_connection_mut(removed as i64, metrics);
        }
        let checked_out = vec.len();
        self.busy_connections += checked_out;
        // Discarded connections leave the idle set just like checked-out ones.
        metrics.pool_connection_busy(checked_out as f64);
        metrics.pool_connection_idle(-((checked_out as u64 + removed) as f64));
        vec
    }

    fn add_new_connection_mut(&mut self, count: i64, metrics: &Arc<Metrics>) {
        if count > 0 {
            self.retry.request(count as u64);
        }
        let Some(count) = self.retry.begin_attempt(Instant::now()) else {
            debug!(
                "[add_new_connection_mut] - delaying {} pending connections",
                self.retry.pending
            );
            return;
        };
        debug!("[add_new_connection_mut] - adding {count} new connections");
        let new_connections = self.new_connections_tx.clone();
        let host_port = self.host_port.clone();
        let conn_gen = Self::add_new_connection(
            new_connections,
            host_port,
            count as i64,
            self.keep_alive,
            metrics.clone(),
        );
        tokio::spawn(conn_gen);
    }

    pub fn get_return_pool(&self) -> UnboundedSender<HttpConnection> {
        self.return_tx.clone()
    }

    async fn add_new_connection(
        new_connections_tx: UnboundedSender<NewConnMsg>,
        host_port: String,
        count: i64,
        keep_alive: ConnectionKeepAlive,
        metrics: Arc<Metrics>,
    ) {
        debug!("Adding {} new connections", count);
        let attempted = count.max(0) as u64;
        metrics.pool_connection_attempt(attempted);
        let mut futures = FuturesUnordered::new();
        for _ in 0..count {
            let host = host_port.clone();
            futures.push(async move {
                tokio::time::timeout(
                    Duration::from_millis(pool_connection_timeout()),
                    open_connection(&host, keep_alive),
                )
                .await
                .ok()
                .flatten()
            });
        }
        let mut conn = Vec::with_capacity(count as usize);
        let mut len = 0;
        while let Some(maybe_conn) = futures.next().await {
            if let Some(connection) = maybe_conn {
                conn.push(connection);
                len += 1;
            }
        }
        drop(futures);

        let failed = attempted - len as u64;
        let error_rate = error_rate_percent(failed, attempted);
        if let Err(e) = new_connections_tx.send(NewConnMsg::Attempt {
            connections: conn,
            failed: failed as usize,
            at: Instant::now(),
        }) {
            error!(
                "[add_new_connection] Failed to send connection NewConnMsg::Attempt: {}",
                e
            );
        };

        debug!(
            "Added {} new connections, failed {}, error rate {}%",
            len, failed, error_rate
        );
        metrics.pool_connection_success(len as u64);
        metrics.pool_connection_idle(len as f64);
    }

    fn claim_connections_mpsc(&mut self) -> usize {
        let mut len = self.return_rx.len();
        let _ = self.connections.try_reserve(len);
        len = 0;
        while let Ok(conn) = self.return_rx.try_recv() {
            self.connections.push_back(conn);
            len += 1;
        }
        len
    }

    #[inline]
    pub(crate) async fn return_connection(
        return_pool: &UnboundedSender<HttpConnection>,
        mut connection: HttpConnection,
        metrics: &Arc<Metrics>,
    ) {
        trace!("[return_connection] - returning connection");
        //no need to check connection ready status here, checking when giving out connections
        if connection.expire_at < since_epoch() || connection.remaining_reuse <= 1 {
            debug!(
                "[return_connection] - connection should drop - expire_at:{}, remaining_reuse: {}",
                connection.expire_at, connection.remaining_reuse
            );
            connection.should_drop = true;
        }
        connection.remaining_reuse -= 1;
        metrics.pool_connection_busy(-1_f64);
        metrics.pool_connection_idle(1_f64);
        let result = return_pool.send(connection);
        if result.is_err() {
            error!("[return_connection] - return connection failed");
        }
    }

    #[inline]
    async fn check_ready(mut connection: HttpConnection) -> (HttpConnection, Result<(), Error>) {
        let result = connection.request_handle.ready().await.map(|_| {});
        (connection, result)
    }
}

fn get_new_connection(
    new_connections_rx: &mut mpsc::UnboundedReceiver<NewConnMsg>,
    retry: &mut RetryThrottle,
) -> Vec<HttpConnection> {
    let now = Instant::now();
    let mut new_connections = vec![];
    while let Ok(msg) = new_connections_rx.try_recv() {
        match msg {
            NewConnMsg::Attempt {
                connections: mut conn,
                failed,
                at,
            } => {
                let created = conn.len() as u64;
                retry.record_result(created, failed as u64, at, now);
                new_connections.append(&mut conn);
            }
        }
    }
    new_connections
}

#[allow(dead_code)]
pub(crate) struct HttpConnection {
    pub(crate) connection: Option<Connection<TcpStream, Body>>,
    pub(crate) request_handle: SendRequest<Body>,
    should_drop: bool,
    expire_at: u64,
    remaining_reuse: i32,
    join_handle: JoinHandle<()>,
}

async fn open_connection(
    host_port: &str,
    keep_alive: ConnectionKeepAlive,
) -> Option<HttpConnection> {
    debug!("Opening connection to: {}", host_port);
    let tcp_stream = TcpStream::connect(host_port).await;
    match tcp_stream {
        Ok(stream) => {
            trace!("handshaking with: {}", host_port);
            match conn::handshake(stream).await {
                Ok(result) => {
                    let con = result.1;
                    let join_handle = tokio::spawn(async move {
                        if let Err(e) = con.await {
                            warn!("[open_connection] Error in connection: {}", e);
                        }
                    });
                    let connection = HttpConnection {
                        request_handle: result.0,
                        connection: None,
                        should_drop: false,
                        expire_at: get_expiry(keep_alive.ttl),
                        remaining_reuse: keep_alive
                            .max_request_per_connection
                            .get()
                            .try_into()
                            .unwrap_or(i32::MAX),
                        join_handle,
                    };
                    Some(connection)
                }
                Err(err) => {
                    warn!(
                        "[open_connection] failed handshaking with: {}, error: {}",
                        host_port, err
                    );
                    None
                }
            }
        }
        Err(err) => {
            warn!(
                "[open_connection] failed to open connection to: {}, error:{:?}",
                host_port, err
            );
            None
        }
    }
}

fn since_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn get_expiry(ttl: u32) -> u64 {
    since_epoch().saturating_add(ttl as u64)
}

#[cfg(test)]
mod test {
    use super::*;
    use httpmock::MockServer;
    use overload_metrics::MetricsFactory;
    use std::num::NonZeroU32;
    use std::sync::Once;

    static ONCE: Once = Once::new();

    fn setup() {
        ONCE.call_once(|| {
            let _ = env_logger::Builder::from_env(
                env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "trace"),
            )
            .format_timestamp(Some(env_logger::TimestampPrecision::Millis))
            .try_init();
        });
    }

    fn get_metric_value(factory: &MetricsFactory, name: &str) -> Option<f64> {
        for mf in factory.registry().gather() {
            if mf.get_name() == name {
                if let Some(m) = mf.get_metric().first() {
                    if m.has_counter() {
                        return Some(m.get_counter().get_value());
                    } else if m.has_gauge() {
                        return Some(m.get_gauge().get_value());
                    }
                }
            }
        }
        None
    }

    fn test_pool(host_port: String, elastic: bool) -> QueuePool {
        QueuePool::new(host_port, ConnectionKeepAlive::default(), elastic)
    }

    fn test_throttle(max_delay: Duration) -> RetryThrottle {
        RetryThrottle {
            pending: 0,
            in_flight: 0,
            backing_off: false,
            delay: INITIAL_RETRY_DELAY.min(max_delay),
            max_delay,
            next_attempt_at: Instant::now(),
        }
    }

    #[test]
    fn test_error_rate_percent() {
        assert_eq!(error_rate_percent(0, 0), 0);
        assert_eq!(error_rate_percent(0, 4), 0);
        assert_eq!(error_rate_percent(1, 4), 25);
        assert_eq!(error_rate_percent(1, 3), 33);
        assert_eq!(error_rate_percent(2, 4), 50);
        assert_eq!(error_rate_percent(4, 4), 100);
        // More failures than attempts cannot exceed 100%.
        assert_eq!(error_rate_percent(5, 4), 100);
    }

    #[test]
    fn test_retry_probes_then_fills() {
        let now = Instant::now();
        let mut retry = test_throttle(Duration::from_millis(500));
        retry.backing_off = true;
        retry.delay = Duration::from_millis(100);
        retry.next_attempt_at = now + retry.delay;
        retry.request(3);

        // Nothing may happen before the delay elapses or while a probe runs.
        assert_eq!(retry.begin_attempt(now), None);
        let probe_at = now + Duration::from_millis(100);
        assert_eq!(retry.begin_attempt(probe_at), Some(1));
        assert_eq!(retry.begin_attempt(probe_at), None, "probe is in flight");

        // A successful probe resets the backoff and immediately releases the
        // rest of the pending batch.
        retry.record_result(1, 0, probe_at, probe_at);
        assert!(!retry.backing_off);
        assert_eq!(retry.pending, 2);
        assert_eq!(retry.begin_attempt(probe_at), Some(2));
    }

    #[test]
    fn test_cancel_only_removes_queued_connections() {
        let mut retry = test_throttle(Duration::from_millis(500));
        retry.request(4);
        let now = Instant::now();
        assert_eq!(retry.begin_attempt(now), Some(4));
        assert_eq!(retry.in_flight, 4);

        // Additional demand while the batch is running is queued and may be
        // cancelled, but the in-flight batch keeps going.
        retry.request(2);
        retry.cancel(5);
        assert_eq!(retry.pending, 0);
        assert_eq!(retry.in_flight, 4);

        retry.record_result(4, 0, now, now);
        assert_eq!(retry.pending, 0);
        assert_eq!(retry.in_flight, 0);
    }

    #[test]
    fn test_cancel_during_in_flight_keeps_failed_retries() {
        let mut retry = test_throttle(Duration::from_millis(500));
        retry.request(4);
        let now = Instant::now();
        assert_eq!(retry.begin_attempt(now), Some(4));
        retry.request(2);

        // Scaling down asks to cancel more than the queued count. The running
        // attempt must survive, and all of its failures must be retried.
        retry.cancel(10);
        assert_eq!(retry.pending, 0);
        assert_eq!(retry.in_flight, 4);

        retry.record_result(0, 4, now, now);
        assert_eq!(retry.pending, 4);
        assert_eq!(retry.in_flight, 0);
    }

    #[test]
    fn test_retry_threshold() {
        // Exactly 25% is not a backoff: the failed connection is retried.
        let mut retry = test_throttle(Duration::from_millis(500));
        retry.request(4);
        let now = Instant::now();
        assert_eq!(retry.begin_attempt(now), Some(4));
        retry.record_result(3, 1, now, now);
        assert!(!retry.backing_off);
        assert_eq!(retry.pending, 1);
        assert_eq!(retry.begin_attempt(now), Some(1));

        // Above 25% the throttle backs off and probes a single connection.
        let mut retry = test_throttle(Duration::from_millis(500));
        retry.request(4);
        let now = Instant::now();
        assert_eq!(retry.begin_attempt(now), Some(4));
        retry.record_result(2, 2, now, now);
        assert!(retry.backing_off);
        assert_eq!(retry.pending, 2);
        assert_eq!(retry.delay, INITIAL_RETRY_DELAY);
        assert_eq!(retry.begin_attempt(now), None);
        assert_eq!(retry.begin_attempt(now + INITIAL_RETRY_DELAY), Some(1));
    }

    #[test]
    fn test_retry_backoff_caps() {
        let max_delay = Duration::from_millis(500);
        let mut retry = test_throttle(max_delay);
        let mut expected = INITIAL_RETRY_DELAY.min(max_delay);
        retry.request(1);

        for iteration in 0..10 {
            let attempt_at = retry.next_attempt_at;
            assert_eq!(
                retry.begin_attempt(attempt_at),
                Some(1),
                "iteration {iteration}"
            );

            retry.record_result(0, 1, attempt_at, attempt_at);
            expected = if iteration == 0 {
                INITIAL_RETRY_DELAY.min(max_delay)
            } else {
                (expected * 2).min(max_delay)
            };
            assert_eq!(retry.delay, expected, "iteration {iteration}");
        }
        assert_eq!(retry.delay, max_delay);
    }

    #[tokio::test]
    async fn test_failed_target_retries_are_throttled() {
        let factory = MetricsFactory::default();
        let metrics = factory.metrics("test-throttle").await;

        let unused_port = portpicker::pick_unused_port().expect("No port available");
        let mut pool = test_pool(format!("127.0.0.1:{}", unused_port), false);

        pool.set_connection_count(2, &metrics).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let attempts_before =
            get_metric_value(&factory, "connection_pool_new_connection_attempt").unwrap_or(0.0);

        // Keep asking for connections like a real workload would. The target is
        // down, so every attempt fails and the gate must slow the retries down.
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            let conns = pool.get_connections(2, &metrics).await;
            assert!(conns.is_empty());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        let attempts_after =
            get_metric_value(&factory, "connection_pool_new_connection_attempt").unwrap_or(0.0);
        let extra = attempts_after - attempts_before;
        assert!(extra > 0.0, "the down target should still be probed");
        assert!(
            extra < 50.0,
            "retries should be throttled, but {extra} attempts happened in 300ms"
        );
    }

    #[tokio::test]
    async fn test_pool_scale_up_and_metrics() {
        setup();
        let mock_server = MockServer::start_async().await;
        let factory = MetricsFactory::default();
        let metrics = factory.metrics("test-scale-up").await;
        let mut pool = test_pool(mock_server.address().to_string(), false);

        pool.set_connection_count(4, &metrics).await;
        assert_eq!(pool.max_connection, 4);

        tokio::time::sleep(Duration::from_millis(150)).await;

        // Verify metrics after scale-up: 4 attempted, 4 succeeded, 4 idle
        assert_eq!(
            get_metric_value(&factory, "connection_pool_new_connection_attempt"),
            Some(4.0)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_new_connection_success"),
            Some(4.0)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_idle"),
            Some(4.0)
        );

        let conns = pool.get_connections(4, &metrics).await;
        assert_eq!(conns.len(), 4);
        assert_eq!(pool.busy_connections, 4);
        assert_eq!(pool.connections.len(), 0);

        // After checkout: 4 busy, 0 idle
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_busy"),
            Some(4.0)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_idle"),
            Some(0.0)
        );
    }

    #[tokio::test]
    async fn test_pool_scale_down_and_metrics() {
        setup();
        let mock_server = MockServer::start_async().await;
        let factory = MetricsFactory::default();
        let metrics = factory.metrics("test-scale-down").await;
        let mut pool = test_pool(mock_server.address().to_string(), false);

        pool.set_connection_count(4, &metrics).await;
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Ingest into idle connections queue
        let conns = pool.get_connections(0, &metrics).await;
        assert!(conns.is_empty());
        assert_eq!(pool.connections.len(), 4);

        // Scale down to 2
        pool.set_connection_count(2, &metrics).await;
        assert_eq!(pool.max_connection, 2);
        assert_eq!(pool.connections.len(), 2);

        // Verify dropped metrics: 2 dropped, idle adjusted to 2.0
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_dropped"),
            Some(2.0)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_idle"),
            Some(2.0)
        );

        let conns = pool.get_connections(2, &metrics).await;
        assert_eq!(conns.len(), 2);
        assert_eq!(pool.busy_connections, 2);
        assert_eq!(pool.connections.len(), 0);
    }

    #[tokio::test]
    async fn test_scale_down_during_in_flight_attempt_keeps_metrics_in_sync() {
        setup();
        let mock_server = MockServer::start_async().await;
        let factory = MetricsFactory::default();
        let metrics = factory.metrics("test-in-flight-scale-down").await;
        let mut pool = test_pool(mock_server.address().to_string(), false);

        // Simulate a batch that add_new_connection has already opened but that
        // the pool has not ingested yet. These are the metrics it records at
        // creation time.
        let host = mock_server.address().to_string();
        let keep_alive = ConnectionKeepAlive::default();
        let mut conns = Vec::new();
        for _ in 0..4 {
            conns.push(open_connection(&host, keep_alive).await.unwrap());
        }
        metrics.pool_connection_attempt(4);
        metrics.pool_connection_success(4);
        metrics.pool_connection_idle(4.0);

        // The batch is in flight while two more connections are requested.
        pool.retry.in_flight = 4;
        pool.retry.request(2);

        // Scaling down must not cancel the in-flight batch, only queued work.
        pool.set_connection_count(2, &metrics).await;
        assert_eq!(pool.retry.in_flight, 4);
        assert_eq!(pool.retry.pending, 0);

        // Deliver the batch that was already being created and let the pool
        // enforce the new target.
        pool.new_connections_tx
            .send(NewConnMsg::Attempt {
                connections: conns,
                failed: 0,
                at: Instant::now(),
            })
            .unwrap();
        let conns = pool.get_connections(0, &metrics).await;
        assert!(conns.is_empty());

        // Actual idle connections and the idle gauge must agree.
        assert_eq!(pool.connections.len(), 2);
        assert_eq!(pool.max_connection, 2);
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_idle"),
            Some(pool.connections.len() as f64)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_dropped"),
            Some(2.0)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_new_connection_success"),
            Some(4.0)
        );
    }

    #[tokio::test]
    async fn test_checkout_and_return_lifecycle_and_metrics() {
        setup();
        let mock_server = MockServer::start_async().await;
        let factory = MetricsFactory::default();
        let metrics = factory.metrics("test-checkout-return").await;
        let mut pool = test_pool(mock_server.address().to_string(), false);

        pool.set_connection_count(3, &metrics).await;
        tokio::time::sleep(Duration::from_millis(150)).await;

        let conns = pool.get_connections(3, &metrics).await;
        assert_eq!(conns.len(), 3);
        assert_eq!(pool.busy_connections, 3);
        assert_eq!(pool.connections.len(), 0);

        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_busy"),
            Some(3.0)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_idle"),
            Some(0.0)
        );

        // Return 2 connections to the pool
        let return_pool = pool.get_return_pool();
        let mut iter = conns.into_iter();
        let c1 = iter.next().unwrap();
        let c2 = iter.next().unwrap();
        QueuePool::return_connection(&return_pool, c1, &metrics).await;
        QueuePool::return_connection(&return_pool, c2, &metrics).await;

        // Immediately after return: busy is 1.0, idle is 2.0
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_busy"),
            Some(1.0)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_idle"),
            Some(2.0)
        );

        // Checkout 1 connection: should reclaim the 2 returned connections
        // busy = 3 (initial) - 2 (returned) + 1 (checked out) = 2
        let conns = pool.get_connections(1, &metrics).await;
        assert_eq!(conns.len(), 1);
        assert_eq!(pool.busy_connections, 2);
        assert_eq!(pool.connections.len(), 1);

        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_busy"),
            Some(2.0)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_idle"),
            Some(1.0)
        );
    }

    #[tokio::test]
    async fn test_elastic_pool_and_metrics() {
        setup();
        let mock_server = MockServer::start_async().await;
        let factory = MetricsFactory::default();
        let metrics = factory.metrics("test-elastic").await;
        let mut pool = test_pool(mock_server.address().to_string(), true);

        assert!(pool.elastic);
        assert_eq!(pool.max_connection, 0);

        // Requesting connections from empty elastic pool triggers background addition
        let conns = pool.get_connections(2, &metrics).await;
        assert!(conns.is_empty());

        tokio::time::sleep(Duration::from_millis(150)).await;

        assert_eq!(
            get_metric_value(&factory, "connection_pool_new_connection_attempt"),
            Some(2.0)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_new_connection_success"),
            Some(2.0)
        );

        let conns = pool.get_connections(2, &metrics).await;
        assert_eq!(conns.len(), 2);
        assert_eq!(pool.busy_connections, 2);
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_busy"),
            Some(2.0)
        );
    }

    #[tokio::test]
    async fn test_expired_and_reuse_limit_drop() {
        setup();
        let mock_server = MockServer::start_async().await;
        let factory = MetricsFactory::default();
        let metrics = factory.metrics("test-expiry").await;

        let keep_alive = ConnectionKeepAlive {
            ttl: 0, // Expire immediately
            max_request_per_connection: NonZeroU32::new(1).unwrap(),
        };
        let mut pool = QueuePool::new(mock_server.address().to_string(), keep_alive, false);

        pool.set_connection_count(1, &metrics).await;
        tokio::time::sleep(Duration::from_millis(150)).await;

        let mut conns = pool.get_connections(1, &metrics).await;
        assert_eq!(conns.len(), 1);

        // Returning an expired connection marks it should_drop = true
        let return_pool = pool.get_return_pool();
        QueuePool::return_connection(&return_pool, conns.pop().unwrap(), &metrics).await;

        // Next checkout detects should_drop, drops it, and refills
        let conns = pool.get_connections(1, &metrics).await;
        assert!(conns.is_empty(), "Expired connection was dropped");

        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_dropped"),
            Some(1.0)
        );

        // Yield to let the spawned refill task record its attempt
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            get_metric_value(&factory, "connection_pool_new_connection_attempt"),
            Some(2.0)
        );

        // The dropped connection must disappear from the idle gauge, and the
        // replacement must show up there instead.
        let conns = pool.get_connections(0, &metrics).await;
        assert!(conns.is_empty());
        assert_eq!(pool.connections.len(), 1);
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_idle"),
            Some(1.0)
        );
    }

    #[tokio::test]
    async fn test_broken_connection_during_checkout_decrements_idle() {
        setup();
        let mock_server = MockServer::start_async().await;
        let factory = MetricsFactory::default();
        let metrics = factory.metrics("test-broken-idle").await;
        let mut pool = test_pool(mock_server.address().to_string(), false);

        pool.set_connection_count(1, &metrics).await;
        tokio::time::sleep(Duration::from_millis(150)).await;

        let mut conns = pool.get_connections(1, &metrics).await;
        assert_eq!(conns.len(), 1);
        let conn = conns.pop().unwrap();

        // Stop the hyper connection task so the next readiness check fails.
        conn.join_handle.abort();
        tokio::time::sleep(Duration::from_millis(10)).await;

        let return_pool = pool.get_return_pool();
        QueuePool::return_connection(&return_pool, conn, &metrics).await;

        // The next checkout finds it broken, discards it, and refills.
        let conns = pool.get_connections(1, &metrics).await;
        assert!(conns.is_empty(), "broken connection was handed out");
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_broken"),
            Some(1.0)
        );

        tokio::time::sleep(Duration::from_millis(100)).await;
        let conns = pool.get_connections(0, &metrics).await;
        assert!(conns.is_empty());
        assert_eq!(pool.connections.len(), 1);
        assert_eq!(
            get_metric_value(&factory, "connection_pool_connection_idle"),
            Some(1.0)
        );
    }

    #[tokio::test]
    async fn test_connection_failure_resilience_and_metrics() {
        let factory = MetricsFactory::default();
        let metrics = factory.metrics("test-failure").await;

        let unused_port = portpicker::pick_unused_port().expect("No port available");
        let mut pool = test_pool(format!("127.0.0.1:{}", unused_port), false);

        pool.set_connection_count(2, &metrics).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let conns = pool.get_connections(0, &metrics).await;
        assert!(conns.is_empty());
        assert_eq!(pool.connections.len(), 0);

        assert_eq!(
            get_metric_value(&factory, "connection_pool_new_connection_attempt"),
            Some(2.0)
        );
        assert_eq!(
            get_metric_value(&factory, "connection_pool_new_connection_success"),
            Some(0.0)
        );
    }
}
