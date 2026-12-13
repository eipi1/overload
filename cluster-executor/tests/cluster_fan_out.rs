#![cfg(feature = "cluster")]

use cluster_executor::primary::handle_request;
use cluster_executor::secondary::primary_listener;
use cluster_executor::stop_request_by_job_id;
use cluster_mode::InstanceMode::Primary;
use cluster_mode::{Cluster, RestClusterNode, RestClusterNodeId};
use httpmock::Mock;
use rust_cloud_discovery::{Port, ServiceInstance};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct SecondaryStats {
    request_count: u64,
    connections_created: u64,
    connections_attempt: u64,
    pool_size: f64,
    connections_idle: f64,
    connections_busy: f64,
    connections_dropped: u64,
    connections_broken: u64,
}

impl SecondaryStats {
    /// Merge a newer sample into the accumulated stats.
    /// Counters keep their maximum (they only grow), gauges take the new value.
    fn merge(&mut self, other: &Self) {
        self.request_count = self.request_count.max(other.request_count);
        self.connections_created = self.connections_created.max(other.connections_created);
        self.connections_attempt = self.connections_attempt.max(other.connections_attempt);
        self.pool_size = self.pool_size.max(other.pool_size);
        self.connections_idle = other.connections_idle;
        self.connections_busy = other.connections_busy;
        self.connections_dropped = self.connections_dropped.max(other.connections_dropped);
        self.connections_broken = self.connections_broken.max(other.connections_broken);
    }
}

const SECONDARY_STARTUP_DELAY: Duration = Duration::from_millis(200);
const METRICS_SETTLE_DELAY: Duration = Duration::from_millis(1000);

/// Upper bound on connection attempts per second across all secondaries while
/// the target is down. The secondaries run with a 50 ms retry cap, so each pool
/// probes at most ~20 times per second. The old immediate-refill behaviour
/// retried every 2 ms and produced hundreds of attempts per second.
const MAX_DOWN_ATTEMPTS_PER_SECOND: u64 = 80;

// ---------------------------------------------------------------------------
// TCP proxy – sits between secondaries and the target mock server.
// A gate (AtomicBool) controls whether new connections are forwarded or refused.
// The proxy also keeps counters so tests can verify connection handling against
// the connection-pool metrics reported by the secondaries.
// ---------------------------------------------------------------------------
#[derive(Debug, Default)]
struct ProxyCounters {
    /// TCP connections accepted from clients.
    accepted: AtomicU64,
    /// Accepted connections that were successfully connected to the target.
    forwarded: AtomicU64,
    /// Accepted connections that could not connect to the target.
    failed: AtomicU64,
    /// Accepted connections dropped because the gate was closed.
    rejected: AtomicU64,
    /// Network errors returned by `accept`.
    accept_errors: AtomicU64,
    /// Forwarded connections that are currently open.
    active: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ProxyStats {
    accepted: u64,
    forwarded: u64,
    failed: u64,
    rejected: u64,
    accept_errors: u64,
    active: u64,
}

impl ProxyCounters {
    fn snapshot(&self) -> ProxyStats {
        ProxyStats {
            accepted: self.accepted.load(Ordering::SeqCst),
            forwarded: self.forwarded.load(Ordering::SeqCst),
            failed: self.failed.load(Ordering::SeqCst),
            rejected: self.rejected.load(Ordering::SeqCst),
            accept_errors: self.accept_errors.load(Ordering::SeqCst),
            active: self.active.load(Ordering::SeqCst),
        }
    }
}

struct TcpProxy {
    port: u16,
    gate: Arc<AtomicBool>,
    counters: Arc<ProxyCounters>,
}

impl TcpProxy {
    async fn start(target_port: u16) -> Self {
        let gate = Arc::new(AtomicBool::new(true));
        let counters = Arc::new(ProxyCounters::default());
        // Bind before returning so the port is reserved for this proxy instead
        // of being handed out to a secondary that starts afterwards. Port 0
        // lets the OS pick a free port atomically, avoiding a pick/bind race.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("proxy bind failed");
        let port = listener.local_addr().expect("proxy local address").port();

        let gate_clone = gate.clone();
        let counters_clone = counters.clone();
        tokio::spawn(async move {
            let mut listener: Option<tokio::net::TcpListener> = Some(listener);
            loop {
                if !gate_clone.load(Ordering::SeqCst) {
                    // Dropping the listener makes new TCP connections fail with
                    // ECONNREFUSED, like a target that is actually down.
                    listener = None;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                if listener.is_none() {
                    // Rebind after the outage. Retry instead of panicking in
                    // case the port is briefly still in use.
                    listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                        .await
                        .ok();
                    if listener.is_none() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                }
                let Some(listener) = listener.as_ref() else {
                    continue;
                };
                tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok((mut client, _)) => {
                            counters_clone.accepted.fetch_add(1, Ordering::SeqCst);
                            if gate_clone.load(Ordering::SeqCst) {
                                tokio::spawn(forward_proxy_connection(
                                    client,
                                    target_port,
                                    gate_clone.clone(),
                                    counters_clone.clone(),
                                ));
                            } else {
                                counters_clone.rejected.fetch_add(1, Ordering::SeqCst);
                                let _ = client.shutdown().await;
                            }
                        }
                        Err(_) => {
                            counters_clone.accept_errors.fetch_add(1, Ordering::SeqCst);
                        }
                    },
                    // Re-check the gate periodically so a closed proxy stops
                    // listening and an open proxy starts listening again.
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        });

        Self {
            port,
            gate,
            counters,
        }
    }

    fn close(&self) {
        self.gate.store(false, Ordering::SeqCst);
    }

    fn open(&self) {
        self.gate.store(true, Ordering::SeqCst);
    }

    fn stats(&self) -> ProxyStats {
        self.counters.snapshot()
    }
}

async fn forward_proxy_connection(
    mut client: tokio::net::TcpStream,
    target_port: u16,
    gate: Arc<AtomicBool>,
    counters: Arc<ProxyCounters>,
) {
    let target = tokio::net::TcpStream::connect(("127.0.0.1", target_port)).await;
    let Ok(mut target) = target else {
        counters.failed.fetch_add(1, Ordering::SeqCst);
        let _ = client.shutdown().await;
        return;
    };
    counters.forwarded.fetch_add(1, Ordering::SeqCst);
    counters.active.fetch_add(1, Ordering::SeqCst);

    // Copy in both directions until either side closes or the gate is closed.
    tokio::select! {
        _ = tokio::io::copy_bidirectional(&mut client, &mut target) => {}
        _ = wait_for_gate_close(&gate) => {}
    }
    counters.active.fetch_sub(1, Ordering::SeqCst);
}

async fn wait_for_gate_close(gate: &AtomicBool) {
    while gate.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct SecondaryHandle {
    child: Child,
    count_file: String,
}

impl SecondaryHandle {
    fn read_stats(&self) -> SecondaryStats {
        std::fs::read_to_string(&self.count_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for SecondaryHandle {
    fn drop(&mut self) {
        self.kill();
        let _ = std::fs::remove_file(&self.count_file);
    }
}

fn spawn_secondary() -> (SecondaryHandle, u16) {
    let port = portpicker::pick_unused_port().expect("no free port for secondary");
    let count_file = format!("/tmp/sec_count_{}_{}.txt", port, Uuid::new_v4());
    let _ = std::fs::write(
        &count_file,
        serde_json::to_string(&SecondaryStats::default()).unwrap(),
    );

    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "secondary_worker", "--ignored", "--nocapture"])
        .env("SECONDARY_PORT", port.to_string())
        .env("COUNT_FILE", &count_file)
        // Keep retries frequent enough that a recovered target is picked up
        // well within the recovery second that the outage tests assert on.
        .env("POOL_CONNECTION_RETRY_MAX_DELAY", "50")
        .spawn()
        .expect("failed to spawn secondary child process");

    (SecondaryHandle { child, count_file }, port)
}

/// Mock server that answers every `GET /test` with `200 OK`.
fn ok_mock(server: &httpmock::MockServer) -> Mock<'_> {
    server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/test");
        then.status(200).body("ok");
    })
}

/// Give the secondary processes time to start listening, then build a cluster.
async fn ready_cluster(ports: &[u16]) -> Arc<Cluster<RestClusterNode>> {
    tokio::time::sleep(SECONDARY_STARTUP_DELAY).await;
    let nodes: Vec<RestClusterNode> = ports.iter().map(|&p| make_cluster_node(p)).collect();
    Arc::new(Cluster::_new(
        Primary,
        nodes.into_iter().collect::<HashSet<_>>(),
    ))
}

/// Read and sum the stats of several secondaries.
fn combined_stats(secondaries: &[&SecondaryHandle]) -> SecondaryStats {
    let mut total = SecondaryStats::default();
    for secondary in secondaries {
        let stats = secondary.read_stats();
        total.request_count += stats.request_count;
        total.connections_created += stats.connections_created;
        total.connections_attempt += stats.connections_attempt;
        total.pool_size += stats.pool_size;
        total.connections_idle += stats.connections_idle;
        total.connections_busy += stats.connections_busy;
        total.connections_dropped += stats.connections_dropped;
        total.connections_broken += stats.connections_broken;
    }
    total
}

fn assert_all_connections_idle(stats: &SecondaryStats, name: &str) {
    assert_eq!(
        stats.connections_idle, stats.connections_created as f64,
        "{name} idle connections should match created connections"
    );
    assert_eq!(stats.connections_busy, 0.0, "{name} busy connections");
}

fn assert_pool(stats: &SecondaryStats, name: &str, pool_size: f64, created: u64) {
    assert_eq!(stats.pool_size, pool_size, "{name} pool size");
    assert_eq!(
        stats.connections_created, created,
        "{name} connections created"
    );
    assert_all_connections_idle(stats, name);
}

fn write_stats_file(path: &str, stats: &SecondaryStats) {
    let Ok(json) = serde_json::to_string(stats) else {
        return;
    };
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Verify the proxy-level connection counters against the connection-pool
/// metrics reported by the secondaries.
///
/// * every accepted connection was either forwarded or failed
/// * every connection the pool reports as created must have been forwarded
/// * the expected number of connections must have reached the target
/// * the pool can never create more connections than the proxy accepted
///
/// Reconnects while the gate is closed are refused by the OS before `accept`,
/// so they show up only in `connections_attempt`, never in `accepted`.
fn assert_proxy_connection_counts(
    proxy: &TcpProxy,
    stats: &SecondaryStats,
    expected_forwarded: u64,
) {
    let proxy_stats = proxy.stats();
    let attempt = stats.connections_attempt;
    let created = stats.connections_created;

    println!(
        "connection counts - proxy: {:?}, metrics: attempt={}, created={}",
        proxy_stats, attempt, created
    );

    assert_eq!(
        proxy_stats.accepted,
        proxy_stats.forwarded + proxy_stats.failed,
        "every accepted connection must be forwarded or fail: {:?}",
        proxy_stats
    );
    assert_eq!(
        proxy_stats.forwarded, created,
        "proxy forwarded {} connections but the pool reports {} created",
        proxy_stats.forwarded, created
    );
    assert_eq!(
        proxy_stats.forwarded, expected_forwarded,
        "expected {} forwarded connections, proxy stats: {:?}",
        expected_forwarded, proxy_stats
    );
    assert!(
        proxy_stats.accepted <= attempt,
        "proxy accepted {} connections but the pool only attempted {}",
        proxy_stats.accepted,
        attempt
    );
    assert_eq!(
        proxy_stats.failed, 0,
        "the mock target is always up, so forwarding must not fail: {:?}",
        proxy_stats
    );
    assert_eq!(
        proxy_stats.accept_errors, 0,
        "accepting connections must not fail: {:?}",
        proxy_stats
    );
}

fn metric_totals() -> HashMap<String, f64> {
    let mut totals = HashMap::new();
    for family in overload_metrics::METRICS_FACTORY.registry().gather() {
        let total = totals.entry(family.get_name().to_string()).or_insert(0.0);
        for metric in family.get_metric() {
            if metric.has_counter() {
                *total += metric.get_counter().get_value();
            } else if metric.has_gauge() {
                *total += metric.get_gauge().get_value();
            }
        }
    }
    totals
}

#[tokio::test]
#[ignore]
async fn secondary_worker() {
    let Ok(port_str) = std::env::var("SECONDARY_PORT") else {
        return;
    };
    let port: u16 = port_str.parse().unwrap();
    let count_file = std::env::var("COUNT_FILE").unwrap();

    tokio::spawn(async move {
        let mut last_stats = SecondaryStats::default();
        write_stats_file(&count_file, &last_stats);

        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;

            let metrics = metric_totals();
            let value = |name: &str| metrics.get(name).copied().unwrap_or(0.0);
            let stats = SecondaryStats {
                request_count: value("upstream_request_count") as u64,
                connections_created: value("connection_pool_new_connection_success") as u64,
                connections_attempt: value("connection_pool_new_connection_attempt") as u64,
                pool_size: value("connection_pool_size"),
                connections_idle: value("connection_pool_connection_idle"),
                connections_busy: value("connection_pool_connection_busy"),
                connections_dropped: value("connection_pool_connection_dropped") as u64,
                connections_broken: value("connection_pool_connection_broken") as u64,
            };

            let has_data = stats.request_count > 0
                || stats.connections_created > 0
                || stats.connections_attempt > 0
                || stats.pool_size > 0.0
                || stats.connections_idle > 0.0
                || stats.connections_dropped > 0
                || stats.connections_broken > 0;

            if has_data {
                last_stats.merge(&stats);
                write_stats_file(&count_file, &last_stats);
            }
        }
    });

    primary_listener(port, &overload_metrics::METRICS_FACTORY).await;
}

fn make_cluster_node(remoc_port: u16) -> RestClusterNode {
    let id = Uuid::new_v4().to_string();
    let http_port = Port::new(
        Some("http-endpoint".into()),
        8080,
        "tcp".into(),
        Some("http".into()),
    );
    let remoc_port = Port::new(
        Some("tcp-remoc".into()),
        remoc_port as u32,
        "tcp".into(),
        Some("tcp".into()),
    );
    RestClusterNode::new(
        RestClusterNodeId::from(id.clone()),
        ServiceInstance::new(
            Some(id.clone()),
            Some("test".into()),
            Some("127.0.0.1".into()),
            Some(vec![http_port, remoc_port]),
            false,
            Some("http://127.0.0.1:8080".into()),
            HashMap::new(),
            Some("HTTP".into()),
        ),
    )
}

fn constant_rate(count: u32) -> serde_json::Value {
    serde_json::json!({ "ConstantRate": { "countPerSec": count } })
}

fn make_request_with_connections(
    target_port: u16,
    duration: u32,
    qps: u32,
    concurrent_connections: Option<u32>,
) -> (overload_http::Request, String) {
    let job_id = Uuid::new_v4().to_string();
    let mut val = serde_json::json!({
        "duration": duration,
        "name": job_id,
        "qps": constant_rate(qps),
        "req": {
            "RequestList": {
                "data": [{ "method": "GET", "url": "/test" }]
            }
        },
        "target": {
            "host": "127.0.0.1",
            "port": target_port,
            "protocol": "HTTP"
        }
    });
    if let Some(conns) = concurrent_connections {
        val["concurrentConnection"] = constant_rate(conns);
    }
    (
        serde_json::from_value::<overload_http::Request>(val).unwrap(),
        job_id,
    )
}

static INIT: Once = Once::new();
fn init_logger() {
    INIT.call_once(|| {
        env_logger::init_from_env(
            env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "trace"),
        );
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn fair_split() {
    init_logger();
    let mock_server = httpmock::MockServer::start_async().await;
    let mock = ok_mock(&mock_server);
    // Route the secondaries through the proxy so its connection counters can be
    // validated per second alongside the pool metrics.
    let proxy = TcpProxy::start(mock_server.port()).await;

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();
    let (sec3, p3) = spawn_secondary();

    let cluster = ready_cluster(&[p1, p2, p3]).await;
    let (duration, qps, connections) = (4, 10, 6);
    let (request, _job_id) =
        make_request_with_connections(proxy.port, duration, qps, Some(connections));

    let handle = tokio::spawn(handle_request(request, cluster));

    // Sample the target, the proxy and every secondary once per second.
    let secondaries = [&sec1, &sec2, &sec3];
    let samples = collect_second_samples(&mock, &secondaries, Some(&proxy), duration).await;

    // The primary splits `qps` and the concurrent connections evenly across
    // secondaries and gives the remainder to the first ones:
    // 10 qps over 3 secondaries => [4, 3, 3]; 6 connections => [2, 2, 2].
    let expected_split = split_evenly(qps as usize, secondaries.len());
    let expected_connections = split_evenly(connections as usize, secondaries.len());

    // Validate every second individually. A correct total is not enough: if one
    // second is short and another is long, the rate is wrong even when the
    // final count matches. The same applies to the connection pool, which must
    // be established once and stay stable for the whole run.
    let mut previous_hits = 0;
    let mut previous_requests = vec![0u64; secondaries.len()];
    let mut previous_created = vec![0u64; secondaries.len()];
    let mut previous_attempt = vec![0u64; secondaries.len()];
    let mut previous_dropped = vec![0u64; secondaries.len()];
    let mut previous_broken = vec![0u64; secondaries.len()];
    let mut previous_proxy = ProxyStats::default();

    for (second, sample) in samples.iter().enumerate() {
        let requests = sample.secondary_requests();
        let created: Vec<u64> = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.connections_created)
            .collect();
        let attempt: Vec<u64> = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.connections_attempt)
            .collect();
        let dropped: Vec<u64> = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.connections_dropped)
            .collect();
        let broken: Vec<u64> = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.connections_broken)
            .collect();

        let per_second_requests = deltas(&requests, &previous_requests);
        let per_second_created = deltas(&created, &previous_created);
        let per_second_attempt = deltas(&attempt, &previous_attempt);
        let per_second_dropped = deltas(&dropped, &previous_dropped);
        let per_second_broken = deltas(&broken, &previous_broken);
        let hits = sample.total_hits - previous_hits;

        let proxy_stats = sample
            .proxy_stats
            .expect("fair_split should sample proxy stats");
        let proxy_accepted = proxy_stats.accepted - previous_proxy.accepted;
        let proxy_forwarded = proxy_stats.forwarded - previous_proxy.forwarded;
        let proxy_failed = proxy_stats.failed - previous_proxy.failed;
        let proxy_rejected = proxy_stats.rejected - previous_proxy.rejected;
        let proxy_accept_errors = proxy_stats.accept_errors - previous_proxy.accept_errors;

        let mut sorted_requests = per_second_requests.clone();
        sorted_requests.sort_unstable();
        let mut sorted_created = per_second_created.clone();
        sorted_created.sort_unstable();
        let mut sorted_attempt = per_second_attempt.clone();
        sorted_attempt.sort_unstable();
        let mut pool_sizes: Vec<u64> = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.pool_size as u64)
            .collect();
        pool_sizes.sort_unstable();

        println!(
            "fair_split - second {}: hits = {}, requests = {:?}, created = {:?}, pool = {:?}, proxy accepted/forwarded/active = {}/{}/{}",
            second + 1,
            hits,
            per_second_requests,
            per_second_created,
            pool_sizes,
            proxy_accepted,
            proxy_forwarded,
            proxy_stats.active,
        );

        // Throughput is correct only if every second carries the expected qps.
        assert_eq!(
            hits,
            qps as usize,
            "second {} should receive exactly {} hits",
            second + 1,
            qps
        );
        assert_eq!(
            sorted_requests,
            expected_split,
            "second {} should split the load as {:?}, got {:?}",
            second + 1,
            expected_split,
            per_second_requests
        );

        // The pool is configured once and must keep its size every second.
        assert_eq!(
            pool_sizes,
            expected_connections,
            "second {} should keep the pool at {:?}, got {:?}",
            second + 1,
            expected_connections,
            pool_sizes
        );

        // Connections are opened exactly once, during the first second, and
        // never re-opened while the target stays healthy.
        let expected_created = if second == 0 {
            expected_connections.clone()
        } else {
            vec![0u64; secondaries.len()]
        };
        assert_eq!(
            sorted_created,
            expected_created,
            "second {} should create {:?} connections, got {:?}",
            second + 1,
            expected_created,
            per_second_created
        );
        assert_eq!(
            sorted_attempt,
            expected_created,
            "second {} should attempt {:?} connections, got {:?}",
            second + 1,
            expected_created,
            per_second_attempt
        );

        // No connection may be dropped or detected as broken mid-run.
        assert_eq!(
            per_second_dropped,
            vec![0u64; secondaries.len()],
            "second {} dropped connections",
            second + 1
        );
        assert_eq!(
            per_second_broken,
            vec![0u64; secondaries.len()],
            "second {} broken connections",
            second + 1
        );

        // The proxy must see exactly the connections the pool created: every
        // forwarded connection corresponds to one created pool connection, and
        // all of them stay open while the target is healthy.
        let expected_forwarded = if second == 0 { connections as u64 } else { 0 };
        let created_total: u64 = per_second_created.iter().sum();
        assert_eq!(
            proxy_accepted,
            expected_forwarded,
            "second {} proxy should accept {} connections, got {}",
            second + 1,
            expected_forwarded,
            proxy_accepted
        );
        assert_eq!(
            proxy_forwarded,
            expected_forwarded,
            "second {} proxy should forward {} connections, got {}",
            second + 1,
            expected_forwarded,
            proxy_forwarded
        );
        assert_eq!(
            proxy_forwarded,
            created_total,
            "second {} proxy forwarded {} connections but the pool created {}",
            second + 1,
            proxy_forwarded,
            created_total
        );
        assert_eq!(
            proxy_stats.accepted,
            proxy_stats.forwarded + proxy_stats.failed,
            "second {} every accepted connection must be forwarded or fail: {:?}",
            second + 1,
            proxy_stats
        );
        assert_eq!(
            proxy_stats.active,
            connections as u64,
            "second {} proxy should keep {} connections open, got {}",
            second + 1,
            connections,
            proxy_stats.active
        );
        assert_eq!(
            proxy_failed,
            0,
            "second {} proxy forwarding must not fail",
            second + 1
        );
        assert_eq!(
            proxy_rejected,
            0,
            "second {} proxy must not reject connections",
            second + 1
        );
        assert_eq!(
            proxy_accept_errors,
            0,
            "second {} proxy accept must not fail",
            second + 1
        );

        // Every created connection is accounted for as either idle or busy.
        for (index, stats) in sample.secondary_stats.iter().enumerate() {
            assert_eq!(
                stats.connections_idle + stats.connections_busy,
                stats.connections_created as f64,
                "sec{} second {} idle + busy should match created",
                index + 1,
                second + 1
            );
        }

        previous_hits = sample.total_hits;
        previous_requests = requests;
        previous_created = created;
        previous_attempt = attempt;
        previous_dropped = dropped;
        previous_broken = broken;
        previous_proxy = proxy_stats;
    }

    handle.await.unwrap();
    tokio::time::sleep(METRICS_SETTLE_DELAY).await;

    let total_hits = mock.hits_async().await;
    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    let stats3 = sec3.read_stats();

    println!(
        "fair_split - total: {}, sec1: {:?}, sec2: {:?}, sec3: {:?}",
        total_hits, stats1, stats2, stats3
    );

    // The target receives exactly the expected total (4s * 10 qps = 40).
    assert_eq!(total_hits, (duration * qps) as usize, "total hits");

    // Every request is accounted for by exactly one secondary.
    let total_requests = stats1.request_count + stats2.request_count + stats3.request_count;
    assert_eq!(
        total_requests, total_hits as u64,
        "sum of secondary request counts should equal target hits"
    );

    for (name, stats) in [("sec1", &stats1), ("sec2", &stats2), ("sec3", &stats3)] {
        // 6 connections split across 3 secondaries = 2 each.
        assert_pool(stats, name, 2.0, 2);
    }

    let total_connections_created =
        stats1.connections_created + stats2.connections_created + stats3.connections_created;
    assert_eq!(
        total_connections_created, connections as u64,
        "total connections created should equal configured connections"
    );

    // Final cross-check of the proxy counters against the pool metrics.
    assert_proxy_connection_counts(
        &proxy,
        &combined_stats(&[&sec1, &sec2, &sec3]),
        connections as u64,
    );
}

/// Split `total` across `parts`, giving the remainder to the first parts.
///
/// The result is sorted because the caller cannot know which part received the
/// extra unit (e.g. a `HashMap` decides that order inside the primary).
fn split_evenly(total: usize, parts: usize) -> Vec<u64> {
    let base = total / parts;
    let remainder = total % parts;
    let mut split = vec![base as u64; parts];
    for slot in split.iter_mut().take(remainder) {
        *slot += 1;
    }
    split.sort_unstable();
    split
}

/// Per-part deltas between two cumulative sets of counters.
fn deltas(current: &[u64], previous: &[u64]) -> Vec<u64> {
    current
        .iter()
        .zip(previous)
        .map(|(current, previous)| current - previous)
        .collect()
}

/// A snapshot taken once per second while a job is running.
#[derive(Debug, Clone)]
struct SecondSample {
    /// Total hits observed at the target so far (cumulative).
    total_hits: usize,
    /// Cumulative stats reported by each secondary, in input order.
    secondary_stats: Vec<SecondaryStats>,
    /// Cumulative TCP-proxy counters, when the target is reached through a proxy.
    proxy_stats: Option<ProxyStats>,
}

impl SecondSample {
    /// Cumulative request counts, in secondary order.
    fn secondary_requests(&self) -> Vec<u64> {
        self.secondary_stats
            .iter()
            .map(|stats| stats.request_count)
            .collect()
    }
}

/// Take a single snapshot of the target, the proxy and every secondary.
async fn take_sample(
    mock: &Mock<'_>,
    secondaries: &[&SecondaryHandle],
    proxy: Option<&TcpProxy>,
) -> SecondSample {
    SecondSample {
        total_hits: mock.hits_async().await,
        secondary_stats: secondaries.iter().map(|s| s.read_stats()).collect(),
        proxy_stats: proxy.map(TcpProxy::stats),
    }
}

/// Sample the target and every secondary once per second for `duration` seconds.
///
/// Per-second deltas must be derived from consecutive samples so that the test
/// validates the rate of each second, not only the total at the end.
async fn collect_second_samples(
    mock: &Mock<'_>,
    secondaries: &[&SecondaryHandle],
    proxy: Option<&TcpProxy>,
    duration: u32,
) -> Vec<SecondSample> {
    let mut samples = Vec::with_capacity(duration as usize);
    for _ in 1..=duration {
        tokio::time::sleep(Duration::from_secs(1)).await;
        samples.push(take_sample(mock, secondaries, proxy).await);
    }
    samples
}

/// One second of progress, with counters already converted to deltas.
#[derive(Debug, Clone)]
struct ProxyDelta {
    accepted: u64,
    forwarded: u64,
    failed: u64,
    rejected: u64,
    accept_errors: u64,
    active: u64,
}

#[derive(Debug, Clone)]
struct SecondDelta {
    /// 1-based second number.
    second: usize,
    /// New hits observed at the target during this second.
    hits: usize,
    /// New requests reported by each secondary during this second.
    requests: Vec<u64>,
    created: Vec<u64>,
    /// Cumulative created connections per secondary at this sample.
    created_cumulative: Vec<u64>,
    attempt: Vec<u64>,
    dropped: Vec<u64>,
    broken: Vec<u64>,
    /// Pool sizes per secondary, sorted (the remainder assignment is unknown).
    pool_sizes: Vec<u64>,
    idle: Vec<f64>,
    busy: Vec<f64>,
    proxy: Option<ProxyDelta>,
}

impl SecondDelta {
    fn attempt_total(&self) -> u64 {
        self.attempt.iter().sum()
    }

    fn broken_total(&self) -> u64 {
        self.broken.iter().sum()
    }

    fn dropped_total(&self) -> u64 {
        self.dropped.iter().sum()
    }

    fn proxy(&self) -> &ProxyDelta {
        self.proxy
            .as_ref()
            .expect("sample should contain proxy stats")
    }
}

/// Convert cumulative per-second samples into per-second deltas.
fn second_deltas(samples: &[SecondSample]) -> Vec<SecondDelta> {
    let parts = samples
        .first()
        .map_or(0, |sample| sample.secondary_stats.len());
    let mut previous_hits = 0usize;
    let mut previous_requests = vec![0u64; parts];
    let mut previous_created = vec![0u64; parts];
    let mut previous_attempt = vec![0u64; parts];
    let mut previous_dropped = vec![0u64; parts];
    let mut previous_broken = vec![0u64; parts];
    let mut previous_proxy = ProxyStats::default();

    let mut deltas_out = Vec::with_capacity(samples.len());
    for (index, sample) in samples.iter().enumerate() {
        let requests = sample.secondary_requests();
        let created: Vec<u64> = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.connections_created)
            .collect();
        let attempt: Vec<u64> = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.connections_attempt)
            .collect();
        let dropped: Vec<u64> = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.connections_dropped)
            .collect();
        let broken: Vec<u64> = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.connections_broken)
            .collect();
        let mut pool_sizes: Vec<u64> = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.pool_size as u64)
            .collect();
        pool_sizes.sort_unstable();
        let idle = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.connections_idle)
            .collect();
        let busy = sample
            .secondary_stats
            .iter()
            .map(|stats| stats.connections_busy)
            .collect();
        let proxy = sample.proxy_stats.map(|current| ProxyDelta {
            accepted: current.accepted - previous_proxy.accepted,
            forwarded: current.forwarded - previous_proxy.forwarded,
            failed: current.failed - previous_proxy.failed,
            rejected: current.rejected - previous_proxy.rejected,
            accept_errors: current.accept_errors - previous_proxy.accept_errors,
            active: current.active,
        });

        deltas_out.push(SecondDelta {
            second: index + 1,
            hits: sample.total_hits - previous_hits,
            requests: deltas(&requests, &previous_requests),
            created: deltas(&created, &previous_created),
            created_cumulative: created.clone(),
            attempt: deltas(&attempt, &previous_attempt),
            dropped: deltas(&dropped, &previous_dropped),
            broken: deltas(&broken, &previous_broken),
            pool_sizes,
            idle,
            busy,
            proxy,
        });

        previous_hits = sample.total_hits;
        previous_requests = requests;
        previous_created = created;
        previous_attempt = attempt;
        previous_dropped = dropped;
        previous_broken = broken;
        if let Some(proxy) = sample.proxy_stats {
            previous_proxy = proxy;
        }
    }
    deltas_out
}

/// Assert one second of proxy counters.
///
/// `accepted` and `forwarded` are deltas for the second; `active` is the
/// absolute number of forwarded connections still open at the end of it.
fn assert_proxy_second(delta: &SecondDelta, accepted: u64, forwarded: u64, active: u64) {
    let proxy = delta.proxy();
    assert_eq!(
        proxy.accepted, accepted,
        "second {} proxy accepted",
        delta.second
    );
    assert_eq!(
        proxy.forwarded, forwarded,
        "second {} proxy forwarded",
        delta.second
    );
    assert_eq!(proxy.failed, 0, "second {} proxy failed", delta.second);
    assert_eq!(proxy.rejected, 0, "second {} proxy rejected", delta.second);
    assert_eq!(
        proxy.accept_errors, 0,
        "second {} proxy accept errors",
        delta.second
    );
    assert_eq!(proxy.active, active, "second {} proxy active", delta.second);
}

#[tokio::test(flavor = "multi_thread")]
async fn lost_secondary() {
    init_logger();
    let mock_server = httpmock::MockServer::start_async().await;
    let mock = ok_mock(&mock_server);

    let (mut sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();
    let (sec3, p3) = spawn_secondary();

    let cluster = ready_cluster(&[p1, p2, p3]).await;
    let (duration, qps, connections) = (6, 9usize, 6u32);
    let (request, _job_id) =
        make_request_with_connections(mock_server.port(), duration, qps as u32, Some(connections));

    let handle = tokio::spawn(handle_request(request, cluster));

    let mut samples = Vec::with_capacity(duration as usize);
    for second in 1..=duration {
        if second == 3 {
            // Kill the first secondary halfway through the third second.
            tokio::time::sleep(Duration::from_millis(500)).await;
            sec1.kill();
            tokio::time::sleep(Duration::from_millis(500)).await;
        } else {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        samples.push(take_sample(&mock, &[&sec1, &sec2, &sec3], None).await);
    }
    handle.await.unwrap();
    tokio::time::sleep(METRICS_SETTLE_DELAY).await;

    let secondaries = [&sec1, &sec2, &sec3];
    let deltas = second_deltas(&samples);
    let expected_split = split_evenly(qps, secondaries.len());
    let survivor_split = split_evenly(qps, 2);
    let per_secondary_share = (qps / secondaries.len()) as u64;

    for delta in &deltas {
        let mut requests = delta.requests.clone();
        requests.sort_unstable();
        let mut created = delta.created.clone();
        created.sort_unstable();
        let mut attempt = delta.attempt.clone();
        attempt.sort_unstable();

        println!(
            "lost_secondary - second {}: hits = {}, requests = {:?}, created = {:?}, pool = {:?}, broken = {:?}",
            delta.second, delta.hits, delta.requests, delta.created, delta.pool_sizes, delta.broken
        );

        match delta.second {
            1..=3 => {
                assert_eq!(
                    delta.hits, qps,
                    "second {} should receive exactly {} hits while all secondaries are alive",
                    delta.second, qps
                );
                assert_eq!(
                    requests, expected_split,
                    "second {} should split the load as {:?}",
                    delta.second, expected_split
                );
            }
            4 => {
                // The lost secondary's share is missing for this second: its
                // sender is gone, but the survivors have not scaled up yet.
                assert_eq!(
                    delta.hits,
                    qps - qps / secondaries.len(),
                    "second 4 should only receive the survivors' share"
                );
                assert_eq!(
                    delta.requests[0], 0,
                    "the lost secondary must not send anything in second 4"
                );
                let mut survivors = delta.requests[1..].to_vec();
                survivors.sort_unstable();
                assert_eq!(
                    survivors,
                    vec![per_secondary_share; 2],
                    "survivors should each send their original share in second 4"
                );
            }
            5 | 6 => {
                assert_eq!(
                    delta.hits, qps,
                    "second {} should recover to the full rate after scaling",
                    delta.second
                );
                assert_eq!(
                    delta.requests[0], 0,
                    "the lost secondary must stay silent in second {}",
                    delta.second
                );
                let mut survivors = delta.requests[1..].to_vec();
                survivors.sort_unstable();
                assert_eq!(
                    survivors, survivor_split,
                    "second {} should split the load across the two survivors as {:?}",
                    delta.second, survivor_split
                );
            }
            other => panic!("unexpected second {other}"),
        }

        let expected_pool = if delta.second <= 4 {
            vec![2u64; secondaries.len()]
        } else {
            vec![2, 3, 3]
        };
        assert_eq!(
            delta.pool_sizes, expected_pool,
            "second {} pool sizes should be {:?}",
            delta.second, expected_pool
        );

        let expected_created = match delta.second {
            1 => vec![2u64; secondaries.len()],
            5 => vec![0, 1, 1],
            _ => vec![0u64; secondaries.len()],
        };
        assert_eq!(
            created, expected_created,
            "second {} should create {:?} connections",
            delta.second, expected_created
        );
        assert_eq!(
            attempt, expected_created,
            "second {} should attempt {:?} connections",
            delta.second, expected_created
        );
        assert_eq!(
            delta.dropped_total(),
            0,
            "second {} dropped connections",
            delta.second
        );
        assert_eq!(
            delta.broken_total(),
            0,
            "second {} broken connections",
            delta.second
        );
        for (index, ((idle, busy), created)) in delta
            .idle
            .iter()
            .zip(&delta.busy)
            .zip(&delta.created_cumulative)
            .enumerate()
        {
            assert_eq!(
                idle + busy,
                *created as f64,
                "sec{} second {} idle + busy should match created",
                index + 1,
                delta.second
            );
        }
    }

    let total_hits = mock.hits_async().await;
    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    let stats3 = sec3.read_stats();

    println!(
        "lost_secondary - total: {}, sec1 (killed): {:?}, sec2: {:?}, sec3: {:?}",
        total_hits, stats1, stats2, stats3
    );

    // Exactly one second's share of the killed secondary is missing.
    let lost_share = qps / secondaries.len();
    assert_eq!(
        total_hits,
        qps * duration as usize - lost_share,
        "total hits"
    );

    // The dead secondary sent its three full seconds before being killed.
    assert_eq!(
        stats1.request_count,
        3 * per_secondary_share,
        "killed secondary request count"
    );
    assert_pool(&stats1, "killed secondary", 2.0, 2);

    // Survivors scaled up from 2 to 3 connections and split the full rate
    // between them; the remainder lands on one of them for both seconds.
    let mut survivor_requests = [stats2.request_count, stats3.request_count];
    survivor_requests.sort_unstable();
    assert_eq!(
        survivor_requests,
        [
            4 * per_secondary_share + 2 * survivor_split[0],
            4 * per_secondary_share + 2 * survivor_split[1],
        ],
        "survivor request counts"
    );
    for (name, stats) in [("survivor 2", &stats2), ("survivor 3", &stats3)] {
        assert_pool(stats, name, 3.0, 3);
    }

    for (name, stats) in [
        ("killed secondary", &stats1),
        ("survivor 2", &stats2),
        ("survivor 3", &stats3),
    ] {
        assert_eq!(stats.connections_dropped, 0, "{name} dropped connections");
        assert_eq!(stats.connections_broken, 0, "{name} broken connections");
    }

    let surviving_connections = stats2.connections_created + stats3.connections_created;
    assert_eq!(
        surviving_connections, connections as u64,
        "surviving secondaries should collectively maintain full connection quota"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stopped_job() {
    init_logger();
    let mock_server = httpmock::MockServer::start_async().await;
    let mock = ok_mock(&mock_server);

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();

    let (duration, qps, connections) = (30u32, 4usize, 4u32);
    let (request, job_id) =
        make_request_with_connections(mock_server.port(), duration, qps as u32, Some(connections));

    let cluster = ready_cluster(&[p1, p2]).await;

    let handle = tokio::spawn(handle_request(request, cluster));

    // Request the stop partway through the third second, while the job is
    // still supposed to be running.
    let stop_job_id = job_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        stop_request_by_job_id(&stop_job_id).await;
    });

    // The primary checks the stop flag every five cycles, so the job keeps
    // running for five full seconds and then goes silent.
    let secondaries = [&sec1, &sec2];
    let samples = collect_second_samples(&mock, &secondaries, None, 6).await;
    let deltas = second_deltas(&samples);
    let expected_split = split_evenly(qps, secondaries.len());
    let expected_pool = vec![2u64; secondaries.len()];

    for delta in &deltas {
        let mut requests = delta.requests.clone();
        requests.sort_unstable();
        let mut created = delta.created.clone();
        created.sort_unstable();
        let mut attempt = delta.attempt.clone();
        attempt.sort_unstable();

        println!(
            "stopped_job - second {}: hits = {}, requests = {:?}, created = {:?}, pool = {:?}",
            delta.second, delta.hits, delta.requests, delta.created, delta.pool_sizes
        );

        let running = delta.second <= 5;
        let expected_hits = if running { qps } else { 0 };
        let expected_requests = if running {
            expected_split.clone()
        } else {
            vec![0u64; secondaries.len()]
        };
        let expected_created = if delta.second == 1 {
            vec![2u64; secondaries.len()]
        } else {
            vec![0u64; secondaries.len()]
        };

        assert_eq!(
            delta.hits, expected_hits,
            "second {} should receive {} hits",
            delta.second, expected_hits
        );
        assert_eq!(
            requests, expected_requests,
            "second {} should split the load as {:?}",
            delta.second, expected_requests
        );
        assert_eq!(
            delta.pool_sizes, expected_pool,
            "second {} pool sizes should stay {:?}",
            delta.second, expected_pool
        );
        assert_eq!(
            created, expected_created,
            "second {} should create {:?} connections",
            delta.second, expected_created
        );
        assert_eq!(
            attempt, expected_created,
            "second {} should attempt {:?} connections",
            delta.second, expected_created
        );
        assert_eq!(
            delta.dropped_total(),
            0,
            "second {} dropped connections",
            delta.second
        );
        assert_eq!(
            delta.broken_total(),
            0,
            "second {} broken connections",
            delta.second
        );
        for (index, ((idle, busy), created)) in delta
            .idle
            .iter()
            .zip(&delta.busy)
            .zip(&delta.created_cumulative)
            .enumerate()
        {
            assert_eq!(
                idle + busy,
                *created as f64,
                "sec{} second {} idle + busy should match created",
                index + 1,
                delta.second
            );
        }
    }

    // The primary returns well before the planned duration (30s).
    let res = tokio::time::timeout(Duration::from_secs(5), handle).await;
    assert!(
        res.is_ok(),
        "handle_request did not finish within timeout after stop"
    );
    res.unwrap().unwrap();

    let hits_at_finish = mock.hits_async().await;
    assert_eq!(
        hits_at_finish,
        5 * qps,
        "the job should stop after five full cycles"
    );

    // Nothing more reaches the target after the primary finishes.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let hits_after = mock.hits_async().await;
    assert_eq!(
        hits_after, hits_at_finish,
        "extra requests arrived after primary finished"
    );

    // Connection count validations: 4 connections split across 2 secondaries = 2 each.
    // All connections should have been returned to idle when the job stopped.
    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    println!("stopped_job - sec1: {:?}, sec2: {:?}", stats1, stats2);

    for (name, stats) in [("sec1", &stats1), ("sec2", &stats2)] {
        assert_eq!(
            stats.request_count,
            5 * (qps / secondaries.len()) as u64,
            "{name} request count"
        );
        assert_pool(stats, name, 2.0, 2);
        assert_eq!(stats.connections_dropped, 0, "{name} dropped connections");
        assert_eq!(stats.connections_broken, 0, "{name} broken connections");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn fair_split_elastic() {
    init_logger();
    let mock_server = httpmock::MockServer::start_async().await;
    let mock = ok_mock(&mock_server);

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();
    let (sec3, p3) = spawn_secondary();

    let cluster = ready_cluster(&[p1, p2, p3]).await;
    let (duration, qps) = (4, 10);
    // None -> default elastic connection pool.
    let (request, _job_id) = make_request_with_connections(mock_server.port(), duration, qps, None);

    let handle = tokio::spawn(handle_request(request, cluster));

    let secondaries = [&sec1, &sec2, &sec3];
    let samples = collect_second_samples(&mock, &secondaries, None, duration).await;
    let deltas = second_deltas(&samples);
    let expected_split = split_evenly(qps as usize, secondaries.len());

    for delta in &deltas {
        let mut requests = delta.requests.clone();
        requests.sort_unstable();
        let mut created = delta.created.clone();
        created.sort_unstable();
        let mut attempt = delta.attempt.clone();
        attempt.sort_unstable();
        let expected_created = if delta.second == 1 {
            expected_split.clone()
        } else {
            vec![0u64; secondaries.len()]
        };

        println!(
            "fair_split_elastic - second {}: hits = {}, requests = {:?}, created = {:?}, pool = {:?}",
            delta.second, delta.hits, delta.requests, delta.created, delta.pool_sizes
        );

        assert_eq!(
            delta.hits, qps as usize,
            "second {} should receive exactly {} hits",
            delta.second, qps
        );
        assert_eq!(
            requests, expected_split,
            "second {} should split the load as {:?}",
            delta.second, expected_split
        );
        // Elastic pools have no fixed size.
        assert_eq!(
            delta.pool_sizes,
            vec![0u64; secondaries.len()],
            "second {} elastic pool size should stay 0",
            delta.second
        );
        // Elastic pools open one connection per first-cycle request, then reuse
        // them for the rest of the run.
        assert_eq!(
            created, expected_created,
            "second {} should create {:?} connections",
            delta.second, expected_created
        );
        assert_eq!(
            attempt, expected_created,
            "second {} should attempt {:?} connections",
            delta.second, expected_created
        );
        assert_eq!(
            delta.dropped_total(),
            0,
            "second {} dropped connections",
            delta.second
        );
        assert_eq!(
            delta.broken_total(),
            0,
            "second {} broken connections",
            delta.second
        );
        for (index, ((idle, busy), created)) in delta
            .idle
            .iter()
            .zip(&delta.busy)
            .zip(&delta.created_cumulative)
            .enumerate()
        {
            assert_eq!(
                idle + busy,
                *created as f64,
                "sec{} second {} idle + busy should match created",
                index + 1,
                delta.second
            );
        }
    }

    handle.await.unwrap();
    tokio::time::sleep(METRICS_SETTLE_DELAY).await;

    let total_hits = mock.hits_async().await;
    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    let stats3 = sec3.read_stats();

    println!(
        "fair_split_elastic - total: {}, sec1: {:?}, sec2: {:?}, sec3: {:?}",
        total_hits, stats1, stats2, stats3
    );

    assert_eq!(total_hits, (duration * qps) as usize, "total hits");

    for (name, stats) in [("sec1", &stats1), ("sec2", &stats2), ("sec3", &stats3)] {
        // In elastic mode, pool_size remains 0 (unbounded/elastic).
        assert_eq!(stats.pool_size, 0.0, "{name} elastic pool size");
        // Elastic pools create connections on demand as needed.
        assert!(
            stats.connections_created >= 1,
            "{name} should create at least 1 connection"
        );
        // All created connections are returned to idle.
        assert_all_connections_idle(stats, name);
    }
}

// ===========================================================================
// Failure test cases – target HTTP server goes down / comes back
// ===========================================================================

/// Target goes down at t≈2s, comes back at t≈4s.
/// Verifies:
///   - normal throughput before the outage
///   - requests stall while target is down
///   - connections are detected as broken
///   - pool refills and traffic resumes after recovery
#[tokio::test(flavor = "multi_thread")]
async fn target_down_and_recovery() {
    init_logger();
    let mock_server = httpmock::MockServer::start_async().await;
    let mock = ok_mock(&mock_server);
    let proxy = TcpProxy::start(mock_server.port()).await;

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();

    let cluster = ready_cluster(&[p1, p2]).await;
    let (duration, qps, connections) = (8, 10u32, 4u32);
    let (request, _job_id) =
        make_request_with_connections(proxy.port, duration, qps, Some(connections));

    let handle = tokio::spawn(handle_request(request, cluster));

    // Sample once per second while driving the outage schedule:
    // 0–2s up, 2–4s down, 4–8s up.
    let secondaries = [&sec1, &sec2];
    let mut samples = Vec::with_capacity(duration as usize);
    for second in 1..=duration {
        match second {
            3 => proxy.close(),
            5 => proxy.open(),
            _ => {}
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        samples.push(take_sample(&mock, &secondaries, Some(&proxy)).await);
    }
    let deltas = second_deltas(&samples);
    let expected_split = split_evenly(qps as usize, secondaries.len());
    let per_secondary_share = (qps / secondaries.len() as u32) as u64;
    let expected_pool = vec![2u64; secondaries.len()];
    let initial_connections =
        vec![(connections / secondaries.len() as u32) as u64; secondaries.len()];
    let refill_connections = vec![2u64; secondaries.len()];
    let no_connections = vec![0u64; secondaries.len()];

    for delta in &deltas {
        let mut requests = delta.requests.clone();
        requests.sort_unstable();
        let mut created = delta.created.clone();
        created.sort_unstable();
        let mut attempt = delta.attempt.clone();
        attempt.sort_unstable();
        let mut dropped = delta.dropped.clone();
        dropped.sort_unstable();
        let mut broken = delta.broken.clone();
        broken.sort_unstable();

        println!(
            "target_down_and_recovery - second {}: hits = {}, requests = {:?}, created = {:?}, attempt = {:?}, dropped = {:?}, broken = {:?}, pool = {:?}, proxy = {:?}",
            delta.second,
            delta.hits,
            delta.requests,
            delta.created,
            delta.attempt,
            delta.dropped,
            delta.broken,
            delta.pool_sizes,
            delta.proxy
        );

        match delta.second {
            1 => {
                assert_eq!(
                    delta.hits, qps as usize,
                    "second 1 should receive the full rate before the outage"
                );
                assert_eq!(requests, expected_split, "second 1 request split");
                assert_eq!(created, initial_connections, "second 1 created connections");
                assert_eq!(attempt, initial_connections, "second 1 connection attempts");
                assert_eq!(dropped, no_connections, "second 1 dropped connections");
                assert_eq!(broken, no_connections, "second 1 broken connections");
                assert_proxy_second(
                    delta,
                    connections as u64,
                    connections as u64,
                    connections as u64,
                );
            }
            2 => {
                assert_eq!(delta.hits, qps as usize, "second 2 hits");
                assert_eq!(requests, expected_split, "second 2 request split");
                assert_eq!(created, no_connections, "second 2 created connections");
                assert_eq!(attempt, no_connections, "second 2 connection attempts");
                assert_eq!(dropped, no_connections, "second 2 dropped connections");
                assert_eq!(broken, no_connections, "second 2 broken connections");
                assert_proxy_second(delta, 0, 0, connections as u64);
            }
            3 => {
                // The proxy closes its listener; every pooled connection breaks.
                assert_eq!(delta.hits, 0, "second 3 should have no hits");
                assert_eq!(requests, no_connections, "second 3 request split");
                assert_eq!(created, no_connections, "second 3 created connections");
                assert!(
                    delta.attempt_total() > 0,
                    "second 3 should keep retrying while the target is down"
                );
                assert!(
                    delta.attempt_total() < MAX_DOWN_ATTEMPTS_PER_SECOND,
                    "second 3 retried {} times, retry storm is not throttled",
                    delta.attempt_total()
                );
                assert_eq!(dropped, refill_connections, "second 3 dropped connections");
                assert_eq!(broken, refill_connections, "second 3 broken connections");
                assert_proxy_second(delta, 0, 0, 0);
            }
            4 => {
                // Still down: no traffic, but the pool keeps retrying.
                assert_eq!(delta.hits, 0, "second 4 should have no hits");
                assert_eq!(requests, no_connections, "second 4 request split");
                assert_eq!(created, no_connections, "second 4 created connections");
                assert!(
                    delta.attempt_total() > 0,
                    "second 4 should keep retrying while the target is down"
                );
                assert!(
                    delta.attempt_total() < MAX_DOWN_ATTEMPTS_PER_SECOND,
                    "second 4 retried {} times, retry storm is not throttled",
                    delta.attempt_total()
                );
                assert_eq!(dropped, no_connections, "second 4 dropped connections");
                assert_eq!(broken, no_connections, "second 4 broken connections");
                assert_proxy_second(delta, 0, 0, 0);
            }
            5 => {
                // Recovery: the pool refills and one missed cycle is caught up.
                assert_eq!(
                    delta.hits,
                    2 * qps as usize,
                    "second 5 should recover and deliver the catch-up cycle"
                );
                assert_eq!(
                    requests,
                    vec![2 * per_secondary_share; secondaries.len()],
                    "second 5 should send two cycles worth of requests"
                );
                assert_eq!(created, refill_connections, "second 5 created connections");
                assert!(
                    delta.attempt_total() > 0,
                    "second 5 should retry before the refill succeeds"
                );
                assert_eq!(dropped, no_connections, "second 5 dropped connections");
                assert_eq!(broken, no_connections, "second 5 broken connections");
                assert_proxy_second(
                    delta,
                    connections as u64,
                    connections as u64,
                    connections as u64,
                );
            }
            6..=8 => {
                assert_eq!(
                    delta.hits, qps as usize,
                    "second {} should be back to the full rate",
                    delta.second
                );
                assert_eq!(
                    requests, expected_split,
                    "second {} request split",
                    delta.second
                );
                assert_eq!(
                    created, no_connections,
                    "second {} created connections",
                    delta.second
                );
                assert_eq!(
                    attempt, no_connections,
                    "second {} connection attempts",
                    delta.second
                );
                assert_eq!(
                    dropped, no_connections,
                    "second {} dropped connections",
                    delta.second
                );
                assert_eq!(
                    broken, no_connections,
                    "second {} broken connections",
                    delta.second
                );
                assert_proxy_second(delta, 0, 0, connections as u64);
            }
            other => panic!("unexpected second {other}"),
        }

        assert_eq!(
            delta.pool_sizes, expected_pool,
            "second {} pool sizes should stay {:?}",
            delta.second, expected_pool
        );
    }

    // Wait for handle_request to finish
    let result = tokio::time::timeout(Duration::from_secs(5), handle).await;
    assert!(
        result.is_ok(),
        "handle_request should complete after duration"
    );
    result.unwrap().unwrap();
    tokio::time::sleep(METRICS_SETTLE_DELAY).await;

    let total_hits = mock.hits_async().await;
    let stats = combined_stats(&[&sec1, &sec2]);
    println!(
        "target_down_and_recovery - total: {}, stats: {:?}",
        total_hits, stats
    );

    // Two outage cycles were missed and one is recovered by catch-up.
    assert_eq!(total_hits, 7 * qps as usize, "total hits");

    // Initial connections + one refill after the target recovers.
    assert_proxy_connection_counts(&proxy, &stats, connections as u64 * 2);

    assert_eq!(
        stats.request_count, total_hits as u64,
        "sum of secondary request counts should equal target hits"
    );
    assert_eq!(
        stats.connections_created,
        connections as u64 * 2,
        "pool should have created the initial connections and one refill"
    );
    assert_eq!(
        stats.connections_broken, connections as u64,
        "every initial connection should have broken during the outage"
    );
    assert_eq!(
        stats.connections_dropped, connections as u64,
        "every broken connection should have been dropped"
    );
    assert!(
        stats.connections_attempt > stats.connections_created,
        "pool should have attempted reconnection: attempt={}, created={}",
        stats.connections_attempt,
        stats.connections_created
    );
    assert_eq!(stats.pool_size, connections as f64, "pool size");
    assert_eq!(
        stats.connections_idle, connections as f64,
        "all current connections should be idle after the job"
    );
    assert_eq!(stats.connections_busy, 0.0, "busy connections");
}

/// Target goes down permanently at t≈2s.
/// Verifies:
///   - normal throughput before the outage
///   - requests stop arriving at the target
///   - job completes gracefully (no hang)
///   - broken connections detected
#[tokio::test(flavor = "multi_thread")]
async fn target_down_permanently() {
    init_logger();
    let mock_server = httpmock::MockServer::start_async().await;
    let mock = ok_mock(&mock_server);
    let proxy = TcpProxy::start(mock_server.port()).await;

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();

    let cluster = ready_cluster(&[p1, p2]).await;
    let (duration, qps, connections) = (10, 10u32, 4u32);
    let (request, _job_id) =
        make_request_with_connections(proxy.port, duration, qps, Some(connections));

    let handle = tokio::spawn(handle_request(request, cluster));

    // Sample once per second; the target goes down permanently at t=2s.
    let secondaries = [&sec1, &sec2];
    let mut samples = Vec::with_capacity(duration as usize);
    for second in 1..=duration {
        if second == 3 {
            proxy.close();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        samples.push(take_sample(&mock, &secondaries, Some(&proxy)).await);
    }
    let deltas = second_deltas(&samples);
    let expected_split = split_evenly(qps as usize, secondaries.len());
    let expected_pool = vec![2u64; secondaries.len()];
    let initial_connections =
        vec![(connections / secondaries.len() as u32) as u64; secondaries.len()];
    let no_connections = vec![0u64; secondaries.len()];

    for delta in &deltas {
        let mut requests = delta.requests.clone();
        requests.sort_unstable();
        let mut created = delta.created.clone();
        created.sort_unstable();
        let mut attempt = delta.attempt.clone();
        attempt.sort_unstable();
        let mut dropped = delta.dropped.clone();
        dropped.sort_unstable();
        let mut broken = delta.broken.clone();
        broken.sort_unstable();

        println!(
            "target_down_permanently - second {}: hits = {}, requests = {:?}, created = {:?}, attempt = {:?}, dropped = {:?}, broken = {:?}, pool = {:?}, proxy = {:?}",
            delta.second,
            delta.hits,
            delta.requests,
            delta.created,
            delta.attempt,
            delta.dropped,
            delta.broken,
            delta.pool_sizes,
            delta.proxy
        );

        match delta.second {
            1 => {
                assert_eq!(
                    delta.hits, qps as usize,
                    "second 1 should receive the full rate before the outage"
                );
                assert_eq!(requests, expected_split, "second 1 request split");
                assert_eq!(created, initial_connections, "second 1 created connections");
                assert_eq!(attempt, initial_connections, "second 1 connection attempts");
                assert_eq!(dropped, no_connections, "second 1 dropped connections");
                assert_eq!(broken, no_connections, "second 1 broken connections");
                assert_proxy_second(
                    delta,
                    connections as u64,
                    connections as u64,
                    connections as u64,
                );
            }
            2 => {
                assert_eq!(delta.hits, qps as usize, "second 2 hits");
                assert_eq!(requests, expected_split, "second 2 request split");
                assert_eq!(created, no_connections, "second 2 created connections");
                assert_eq!(attempt, no_connections, "second 2 connection attempts");
                assert_eq!(dropped, no_connections, "second 2 dropped connections");
                assert_eq!(broken, no_connections, "second 2 broken connections");
                assert_proxy_second(delta, 0, 0, connections as u64);
            }
            3 => {
                // The target is gone; every pooled connection breaks and the
                // pool starts retrying without ever creating a new connection.
                assert_eq!(delta.hits, 0, "second 3 should have no hits");
                assert_eq!(requests, no_connections, "second 3 request split");
                assert_eq!(created, no_connections, "second 3 created connections");
                assert!(
                    delta.attempt_total() > 0,
                    "second 3 should retry while the target is down"
                );
                assert!(
                    delta.attempt_total() < MAX_DOWN_ATTEMPTS_PER_SECOND,
                    "second 3 retried {} times, retry storm is not throttled",
                    delta.attempt_total()
                );
                assert_eq!(dropped, initial_connections, "second 3 dropped connections");
                assert_eq!(broken, initial_connections, "second 3 broken connections");
                assert_proxy_second(delta, 0, 0, 0);
            }
            4..=10 => {
                assert_eq!(
                    delta.hits, 0,
                    "second {} should stay silent while the target is down",
                    delta.second
                );
                assert_eq!(
                    requests, no_connections,
                    "second {} request split",
                    delta.second
                );
                assert_eq!(
                    created, no_connections,
                    "second {} created connections",
                    delta.second
                );
                assert!(
                    delta.attempt_total() > 0,
                    "second {} should keep retrying while the target is down",
                    delta.second
                );
                assert!(
                    delta.attempt_total() < MAX_DOWN_ATTEMPTS_PER_SECOND,
                    "second {} retried {} times, retry storm is not throttled",
                    delta.second,
                    delta.attempt_total()
                );
                assert_eq!(
                    dropped, no_connections,
                    "second {} dropped connections",
                    delta.second
                );
                assert_eq!(
                    broken, no_connections,
                    "second {} broken connections",
                    delta.second
                );
                assert_proxy_second(delta, 0, 0, 0);
            }
            other => panic!("unexpected second {other}"),
        }

        assert_eq!(
            delta.pool_sizes, expected_pool,
            "second {} pool sizes should stay {:?}",
            delta.second, expected_pool
        );
    }

    // Wait for the job to finish; it should complete within the duration + tolerance
    let result = tokio::time::timeout(Duration::from_secs(15), handle).await;
    assert!(
        result.is_ok(),
        "handle_request should complete gracefully even with target down"
    );
    result.unwrap().unwrap();
    tokio::time::sleep(METRICS_SETTLE_DELAY).await;

    let total_hits = mock.hits_async().await;
    let stats = combined_stats(&[&sec1, &sec2]);
    println!(
        "target_down_permanently - total: {}, stats: {:?}",
        total_hits, stats
    );

    // Only the two seconds before the outage delivered traffic.
    assert_eq!(total_hits, 2 * qps as usize, "total hits");

    // Only the initial connections should have reached the target; every
    // reconnect after the outage is refused before it can be forwarded.
    assert_proxy_connection_counts(&proxy, &stats, connections as u64);

    assert_eq!(
        stats.request_count, total_hits as u64,
        "sum of secondary request counts should equal target hits"
    );
    assert_eq!(
        stats.connections_created, connections as u64,
        "no replacement connection should be created while the target is down"
    );
    assert_eq!(
        stats.connections_broken, connections as u64,
        "every initial connection should have broken during the outage"
    );
    assert_eq!(
        stats.connections_dropped, connections as u64,
        "every broken connection should have been dropped"
    );
    assert!(
        stats.connections_attempt > stats.connections_created,
        "should have more attempts than successes (failed reconnects): attempt={}, created={}",
        stats.connections_attempt,
        stats.connections_created
    );
    assert_eq!(stats.pool_size, connections as f64, "pool size");
    assert_eq!(stats.connections_busy, 0.0, "busy connections");
}

/// Target flaps: up(0–2s) → down(2–3s) → up(3–5s) → down(5–6s) → up(6–8s).
/// Verifies:
///   - the pool survives multiple failure/recovery cycles
///   - broken connections are detected each time
///   - new connections are created to refill the pool
///   - total throughput is degraded but not zero
#[tokio::test(flavor = "multi_thread")]
async fn target_intermittent() {
    init_logger();
    let mock_server = httpmock::MockServer::start_async().await;
    let mock = ok_mock(&mock_server);
    let proxy = TcpProxy::start(mock_server.port()).await;

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();

    let cluster = ready_cluster(&[p1, p2]).await;
    let (duration, qps, connections) = (8, 10u32, 4u32);
    let (request, _job_id) =
        make_request_with_connections(proxy.port, duration, qps, Some(connections));

    let handle = tokio::spawn(handle_request(request, cluster));

    // Sample once per second while driving the flap schedule:
    // 0–2s up, 2–3s down, 3–5s up, 5–6s down, 6–8s up.
    let secondaries = [&sec1, &sec2];
    let mut samples = Vec::with_capacity(duration as usize);
    for second in 1..=duration {
        match second {
            3 => proxy.close(),
            4 => proxy.open(),
            6 => proxy.close(),
            7 => proxy.open(),
            _ => {}
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        samples.push(take_sample(&mock, &secondaries, Some(&proxy)).await);
    }
    let deltas = second_deltas(&samples);
    let expected_split = split_evenly(qps as usize, secondaries.len());
    let per_secondary_share = (qps / secondaries.len() as u32) as u64;
    let expected_pool = vec![2u64; secondaries.len()];
    let initial_connections =
        vec![(connections / secondaries.len() as u32) as u64; secondaries.len()];
    let refill_connections = vec![2u64; secondaries.len()];
    let no_connections = vec![0u64; secondaries.len()];

    for delta in &deltas {
        let mut requests = delta.requests.clone();
        requests.sort_unstable();
        let mut created = delta.created.clone();
        created.sort_unstable();
        let mut attempt = delta.attempt.clone();
        attempt.sort_unstable();
        let mut dropped = delta.dropped.clone();
        dropped.sort_unstable();
        let mut broken = delta.broken.clone();
        broken.sort_unstable();

        println!(
            "target_intermittent - second {}: hits = {}, requests = {:?}, created = {:?}, attempt = {:?}, dropped = {:?}, broken = {:?}, pool = {:?}, proxy = {:?}",
            delta.second,
            delta.hits,
            delta.requests,
            delta.created,
            delta.attempt,
            delta.dropped,
            delta.broken,
            delta.pool_sizes,
            delta.proxy
        );

        match delta.second {
            1 => {
                assert_eq!(
                    delta.hits, qps as usize,
                    "second 1 should receive the full rate while the target is up"
                );
                assert_eq!(requests, expected_split, "second 1 request split");
                assert_eq!(created, initial_connections, "second 1 created connections");
                assert_eq!(attempt, initial_connections, "second 1 connection attempts");
                assert_eq!(dropped, no_connections, "second 1 dropped connections");
                assert_eq!(broken, no_connections, "second 1 broken connections");
                assert_proxy_second(
                    delta,
                    connections as u64,
                    connections as u64,
                    connections as u64,
                );
            }
            2 | 5 => {
                assert_eq!(
                    delta.hits, qps as usize,
                    "second {} should receive the full rate while the target is up",
                    delta.second
                );
                assert_eq!(
                    requests, expected_split,
                    "second {} request split",
                    delta.second
                );
                assert_eq!(
                    created, no_connections,
                    "second {} created connections",
                    delta.second
                );
                assert_eq!(
                    attempt, no_connections,
                    "second {} connection attempts",
                    delta.second
                );
                assert_eq!(
                    dropped, no_connections,
                    "second {} dropped connections",
                    delta.second
                );
                assert_eq!(
                    broken, no_connections,
                    "second {} broken connections",
                    delta.second
                );
                assert_proxy_second(delta, 0, 0, connections as u64);
            }
            3 | 6 => {
                // Target down for one second: all pooled connections break.
                assert_eq!(
                    delta.hits, 0,
                    "second {} should have no hits while the target is down",
                    delta.second
                );
                assert_eq!(
                    requests, no_connections,
                    "second {} request split",
                    delta.second
                );
                assert_eq!(
                    created, no_connections,
                    "second {} created connections",
                    delta.second
                );
                assert!(
                    delta.attempt_total() > 0,
                    "second {} should retry while the target is down",
                    delta.second
                );
                assert!(
                    delta.attempt_total() < MAX_DOWN_ATTEMPTS_PER_SECOND,
                    "second {} retried {} times, retry storm is not throttled",
                    delta.second,
                    delta.attempt_total()
                );
                assert_eq!(
                    dropped, refill_connections,
                    "second {} dropped connections",
                    delta.second
                );
                assert_eq!(
                    broken, refill_connections,
                    "second {} broken connections",
                    delta.second
                );
                assert_proxy_second(delta, 0, 0, 0);
            }
            4 | 7 => {
                // Recovery after a one-second outage: refill plus one caught-up
                // cycle, then the next second is back to normal.
                assert_eq!(
                    delta.hits,
                    2 * qps as usize,
                    "second {} should recover and deliver the catch-up cycle",
                    delta.second
                );
                assert_eq!(
                    requests,
                    vec![2 * per_secondary_share; secondaries.len()],
                    "second {} should send two cycles worth of requests",
                    delta.second
                );
                assert_eq!(
                    created, refill_connections,
                    "second {} created connections",
                    delta.second
                );
                assert!(
                    delta.attempt_total() > 0,
                    "second {} should retry before the refill succeeds",
                    delta.second
                );
                assert_eq!(
                    dropped, no_connections,
                    "second {} dropped connections",
                    delta.second
                );
                assert_eq!(
                    broken, no_connections,
                    "second {} broken connections",
                    delta.second
                );
                assert_proxy_second(
                    delta,
                    connections as u64,
                    connections as u64,
                    connections as u64,
                );
            }
            8 => {
                assert_eq!(
                    delta.hits, qps as usize,
                    "second 8 should be back to the full rate"
                );
                assert_eq!(requests, expected_split, "second 8 request split");
                assert_eq!(created, no_connections, "second 8 created connections");
                assert_eq!(attempt, no_connections, "second 8 connection attempts");
                assert_eq!(dropped, no_connections, "second 8 dropped connections");
                assert_eq!(broken, no_connections, "second 8 broken connections");
                assert_proxy_second(delta, 0, 0, connections as u64);
            }
            other => panic!("unexpected second {other}"),
        }

        assert_eq!(
            delta.pool_sizes, expected_pool,
            "second {} pool sizes should stay {:?}",
            delta.second, expected_pool
        );
    }

    let result = tokio::time::timeout(Duration::from_secs(5), handle).await;
    assert!(
        result.is_ok(),
        "handle_request should complete after intermittent failures"
    );
    result.unwrap().unwrap();
    tokio::time::sleep(METRICS_SETTLE_DELAY).await;

    let total_hits = mock.hits_async().await;
    let stats = combined_stats(&[&sec1, &sec2]);
    println!(
        "target_intermittent - total: {}, stats: {:?}",
        total_hits, stats
    );

    // Every outage cycle is recovered by the following catch-up cycle, so the
    // scheduled total is delivered in full.
    assert_eq!(total_hits, qps as usize * duration as usize, "total hits");

    // Initial connections + one refill after each of the two recoveries.
    assert_proxy_connection_counts(&proxy, &stats, connections as u64 * 3);

    assert_eq!(
        stats.request_count, total_hits as u64,
        "sum of secondary request counts should equal target hits"
    );
    assert_eq!(
        stats.connections_created,
        connections as u64 * 3,
        "pool should have created the initial connections and one refill per recovery"
    );
    assert_eq!(
        stats.connections_broken,
        connections as u64 * 2,
        "both outages should have broken every pooled connection"
    );
    assert_eq!(
        stats.connections_dropped,
        connections as u64 * 2,
        "every broken connection should have been dropped"
    );
    assert!(
        stats.connections_attempt > stats.connections_created,
        "should have more attempts than successes (some fail during downtime): attempt={}, created={}",
        stats.connections_attempt,
        stats.connections_created
    );
    assert_eq!(stats.pool_size, connections as f64, "pool size");
    assert_eq!(
        stats.connections_idle, connections as f64,
        "all current connections should be idle after the job"
    );
    assert_eq!(stats.connections_busy, 0.0, "busy connections");
}
