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

pub fn pool_connection_timeout() -> u64 {
    env::var(ENV_NAME_POOL_CONNECTION_TIMEOUT)
        .map_err(|_| ())
        .and_then(|val| u64::from_str(&val).map_err(|_| ()))
        .unwrap_or(DEFAULT_POOL_CONNECTION_TIMEOUT)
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
    // failed_connection: Arc<AtomicUsize>,
}

enum NewConnMsg {
    Connection(Vec<HttpConnection>),
    Failed((usize, Instant)),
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
        }
    }

    pub async fn set_connection_count(&mut self, connection_count: usize, metrics: &Arc<Metrics>) {
        if self.elastic && connection_count != self.max_connection as usize {
            self.elastic = false; // make it non-elastic as max_connection has changed
        }

        let (new_connections, _failed) = get_new_connection(&mut self.new_connections_rx);

        self.connections.extend(new_connections);

        let active_con = self.connections.len() + self.busy_connections;
        if active_con > connection_count {
            // Pool is scaling down: drop excess idle connections
            let to_drop = std::cmp::min(active_con - connection_count, self.connections.len());
            self.connections
                .drain((self.connections.len() - to_drop)..self.connections.len());
            metrics.pool_connection_dropped(to_drop as u64);
            metrics.pool_connection_idle(-(to_drop as f64));
        } else if active_con < connection_count {
            // Pool is scaling up: request more connections
            let diff = (connection_count - active_con) as i64;
            tokio::spawn(Self::add_new_connection(
                self.new_connections_tx.clone(),
                self.host_port.clone(),
                diff,
                self.keep_alive,
                metrics.clone(),
            ));
        }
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
        let (new_conn, failed_conn) = get_new_connection(&mut self.new_connections_rx);
        self.connections.extend(new_conn);

        self.busy_connections -= returned_to_pool;
        if self.elastic {
            let diff = self.connections.len() as i64 - connection_request as i64;
            if diff < 0 {
                let diff = diff.abs();
                debug!("elastic pool, requesting {} more connections", diff);
                // need more connections
                self.add_new_connection_mut(diff, metrics);
            }
        } else {
            //re-enforce the pool size
            let available = self.connections.len();
            let current_active = available + self.busy_connections;
            let diff = current_active as i64 - self.max_connection;
            if diff > 0 {
                debug!(
                    "re-enforce the pool size - busy: {}, available: {}, pool size: {}",
                    self.busy_connections, available, self.max_connection
                );
                //has extra connections, drop them
                self.connections
                    .truncate((std::cmp::max(0, available as i64 - diff)) as usize);
                let change = available - self.connections.len();
                if change > 0 {
                    metrics.pool_connection_dropped(change as u64);
                    metrics.pool_connection_idle(-(change as f64));
                }
            }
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
        // refill broken & dropped connections
        self.add_new_connection_mut((broken + dropped + failed_conn as u64) as i64, metrics);
        metrics.pool_connection_broken(broken);
        metrics.pool_connection_dropped(broken + dropped);
        let len = vec.len();
        self.busy_connections += len;
        let len = len as f64;
        metrics.pool_connection_busy(len);
        metrics.pool_connection_idle(-(len));
        vec
    }

    fn add_new_connection_mut(&mut self, count: i64, metrics: &Arc<Metrics>) {
        debug!("[add_new_connection_mut] - adding {count} new connections");
        if count == 0 {
            return;
        }
        let new_connections = self.new_connections_tx.clone();
        let host_port = self.host_port.clone();
        let conn_gen = Self::add_new_connection(
            new_connections,
            host_port,
            count,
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
        metrics.pool_connection_attempt(count as u64);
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

        let failed = count as usize - len;
        if let Err(e) = new_connections_tx.send(NewConnMsg::Connection(conn)) {
            error!(
                "[add_new_connection] Failed to send connection NewConnMsg::Connection: {}",
                e
            );
        };

        if let Err(e) = new_connections_tx.send(NewConnMsg::Failed((failed, Instant::now()))) {
            error!(
                "[add_new_connection] Failed to send connection NewConnMsg::Failed: {}",
                e
            );
        };

        debug!("Added {} new connections", len);
        debug!("failed to add {} connections", failed);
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
) -> (Vec<HttpConnection>, usize) {
    let mut failed_conn = 0;
    let mut new_connections = vec![];
    while let Ok(msg) = new_connections_rx.try_recv() {
        match msg {
            NewConnMsg::Connection(mut conn) => {
                new_connections.append(&mut conn);
            }
            NewConnMsg::Failed((failed, _)) => {
                failed_conn += failed;
            }
        }
    }
    (new_connections, failed_conn)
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
