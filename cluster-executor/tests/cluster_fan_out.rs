#![cfg(feature = "cluster")]

use cluster_executor::primary::handle_request;
use cluster_executor::secondary::primary_listener;
use cluster_executor::stop_request_by_job_id;
use cluster_mode::InstanceMode::Primary;
use cluster_mode::{Cluster, RestClusterNode, RestClusterNodeId};
use httpmock::Mock;
use more_asserts::assert_ge;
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
        let port = portpicker::pick_unused_port().expect("no free port for proxy");

        let gate_clone = gate.clone();
        let counters_clone = counters.clone();
        tokio::spawn(async move {
            let mut listener: Option<tokio::net::TcpListener> = None;
            loop {
                if !gate_clone.load(Ordering::SeqCst) {
                    // Dropping the listener makes new TCP connections fail with
                    // ECONNREFUSED, like a target that is actually down.
                    listener = None;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                if listener.is_none() {
                    listener = Some(
                        tokio::net::TcpListener::bind(("127.0.0.1", port))
                            .await
                            .expect("proxy bind failed"),
                    );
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

fn assert_in_range<T>(value: T, min: T, max: T, what: &str)
where
    T: PartialOrd + std::fmt::Display,
{
    assert!(
        min <= value && value <= max,
        "{what}: {value} not in {min}..={max}"
    );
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

async fn collect_hit_counts(mock: &Mock<'_>, duration: u32) -> Vec<usize> {
    let mut hit_counts = vec![];
    for _ in 1..=duration {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let hits = mock.hits_async().await;
        hit_counts.push(hits);
    }
    hit_counts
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
        samples.push(SecondSample {
            total_hits: mock.hits_async().await,
            secondary_stats: secondaries.iter().map(|s| s.read_stats()).collect(),
            proxy_stats: proxy.map(TcpProxy::stats),
        });
    }
    samples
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

    let executor = async {
        // put join in async block otherwise join will wait for both futures to complete
        let (_, _) = tokio::join!(handle_request(request, cluster), async {
            tokio::time::sleep(Duration::from_millis(2500)).await;
            sec1.kill();
        });
    };

    let (_, hit_res) = tokio::join!(executor, collect_hit_counts(&mock, duration));
    tokio::time::sleep(METRICS_SETTLE_DELAY).await;

    assert_eq!(hit_res[0..=1], [qps, qps * 2]);
    let request_in_lost_second = qps * 2 + ((qps / 3) * 2);
    assert_ge!(hit_res[2], request_in_lost_second);
    let less_req_due_to_dead_secondary = (qps * 3) - request_in_lost_second;
    println!(
        "less_req_due_to_dead_secondary: {}, original expectation: {}, actual request: {} ",
        less_req_due_to_dead_secondary,
        qps * 3,
        request_in_lost_second
    );
    assert_eq!(
        hit_res[3..],
        [
            qps * 4 - less_req_due_to_dead_secondary,
            qps * 5 - less_req_due_to_dead_secondary,
            qps * 6 - less_req_due_to_dead_secondary
        ]
    );

    let total_hits = mock.hits_async().await;
    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    let stats3 = sec3.read_stats();

    println!(
        "lost_secondary - total: {}, sec1 (killed): {:?}, sec2: {:?}, sec3: {:?}",
        total_hits, stats1, stats2, stats3
    );

    // Target still receives about the full total (6s * 9 qps = ~54)
    assert_in_range(total_hits, 45, 60, "total hits");

    // The dead secondary sent only a small share
    assert!(
        stats1.request_count < 15,
        "killed secondary sent too many requests: {}",
        stats1.request_count
    );
    // sec1 had created 2 connections before being killed
    assert_eq!(
        stats1.connections_created, 2,
        "killed secondary should have created 2 connections"
    );
    assert_eq!(
        stats1.pool_size, 2.0,
        "killed secondary pool size should have been 2.0"
    );

    // Survivors scaled up from 2 to 3 connections and each sent clearly
    // more than a third of the requests.
    for (name, stats) in [("survivor 2", &stats2), ("survivor 3", &stats3)] {
        assert!(
            stats.request_count > 18,
            "{name} sent too few requests: {}",
            stats.request_count
        );
        assert_eq!(
            stats.pool_size, 3.0,
            "{name} pool size should have scaled to 3.0"
        );
        assert_eq!(stats.connections_created, 3, "{name} connection count");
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

    let (request, job_id) = make_request_with_connections(mock_server.port(), 30, 4, Some(4));

    let cluster = ready_cluster(&[p1, p2]).await;

    let handle = tokio::spawn(handle_request(request, cluster));

    // Check hit count matches expectation every second:
    // Second 1
    tokio::time::sleep(Duration::from_secs(1)).await;
    let hits1 = mock.hits_async().await;
    println!("stopped_job - second 1: hits = {}", hits1);
    assert_in_range(hits1, 2, 6, "stopped_job second 1");

    // Second 2
    tokio::time::sleep(Duration::from_secs(1)).await;
    let hits2 = mock.hits_async().await;
    println!("stopped_job - second 2: hits = {}", hits2);
    assert_in_range(hits2, 5, 11, "stopped_job second 2");

    // Stop the job a few seconds in (at 2.5s)
    tokio::time::sleep(Duration::from_millis(500)).await;
    stop_request_by_job_id(&job_id).await;

    // Primary returns well before the planned duration (30s)
    let res = tokio::time::timeout(Duration::from_secs(10), handle).await;
    assert!(
        res.is_ok(),
        "handle_request did not finish within timeout after stop"
    );

    let hits_at_finish = mock.hits_async().await;
    // Some requests were sent before the stop, but well short of 30s * 4 = 120
    assert!(hits_at_finish > 0, "no requests sent before stop");
    assert!(
        hits_at_finish < 60,
        "too many requests sent despite stop: {}",
        hits_at_finish
    );

    // Nothing more reaches the target after the primary finishes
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
        assert_pool(stats, name, 2.0, 2);
        assert_eq!(stats.connections_dropped, 0, "{name} dropped connections");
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

    let hit_counts = collect_hit_counts(&mock, duration).await;
    assert_eq!(&hit_counts, &[10, 20, 30, 40]);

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

    assert_in_range(total_hits, 35, 45, "total hits");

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

    // Phase 1: Normal operation (0–2s)
    tokio::time::sleep(Duration::from_secs(2)).await;
    let hits_at_2s = mock.hits_async().await;
    println!("target_down_and_recovery - hits at 2s: {}", hits_at_2s);

    // Phase 2: Take down the target (2–4s)
    proxy.close();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let hits_at_4s = mock.hits_async().await;
    println!(
        "target_down_and_recovery - hits at 4s (down): {}",
        hits_at_4s
    );

    // Phase 3: Bring target back (4–8s)
    proxy.open();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let hits_at_8s = mock.hits_async().await;
    println!(
        "target_down_and_recovery - hits at 8s (recovered): {}",
        hits_at_8s
    );

    // Wait for handle_request to finish
    let result = tokio::time::timeout(Duration::from_secs(5), handle).await;
    assert!(
        result.is_ok(),
        "handle_request should complete after duration"
    );
    tokio::time::sleep(METRICS_SETTLE_DELAY).await;

    let stats = combined_stats(&[&sec1, &sec2]);
    println!("target_down_and_recovery - stats: {:?}", stats);

    // Initial connections + one refill after the target recovers.
    assert_proxy_connection_counts(&proxy, &stats, connections as u64 * 2);

    // --- Throughput assertions ---
    // Before outage: ~20 hits in 2s (10 qps)
    assert!(
        hits_at_2s >= 15,
        "should have significant hits before outage: got {}",
        hits_at_2s
    );

    // During outage: minimal new hits (some in-flight may complete)
    let hits_during_down = hits_at_4s - hits_at_2s;
    println!(
        "target_down_and_recovery - hits during downtime: {}",
        hits_during_down
    );
    assert!(
        hits_during_down < 10,
        "too many hits during downtime: {}",
        hits_during_down
    );

    // After recovery: significant new hits
    let hits_after_recovery = hits_at_8s - hits_at_4s;
    assert!(
        hits_after_recovery >= 10,
        "should have recovered and sent requests: recovery hits = {}",
        hits_after_recovery
    );

    // --- Connection metrics assertions ---
    assert!(
        stats.connections_broken > 0,
        "should have detected broken connections during outage, got broken={}",
        stats.connections_broken
    );
    assert!(
        stats.connections_attempt > stats.connections_created,
        "pool should have attempted reconnection: attempt={}, created={}",
        stats.connections_attempt,
        stats.connections_created
    );
    assert!(
        stats.connections_created >= connections as u64,
        "pool should have refilled after recovery: created={}, configured={}",
        stats.connections_created,
        connections
    );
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

    // Phase 1: Normal operation (0–2s)
    tokio::time::sleep(Duration::from_secs(2)).await;
    let hits_at_2s = mock.hits_async().await;
    println!("target_down_permanently - hits at 2s: {}", hits_at_2s);

    // Phase 2: Take down the target permanently
    proxy.close();

    // Wait for the job to finish; it should complete within the duration + tolerance
    let result = tokio::time::timeout(Duration::from_secs(15), handle).await;
    assert!(
        result.is_ok(),
        "handle_request should complete gracefully even with target down"
    );
    tokio::time::sleep(METRICS_SETTLE_DELAY).await;

    let final_hits = mock.hits_async().await;
    let stats = combined_stats(&[&sec1, &sec2]);
    println!(
        "target_down_permanently - final hits: {}, stats: {:?}",
        final_hits, stats
    );

    // Only the initial connections should have reached the target; every
    // reconnect after the outage is refused before it can be forwarded.
    assert_proxy_connection_counts(&proxy, &stats, connections as u64);

    // --- Throughput assertions ---
    // Had ~20 hits before outage
    assert!(
        hits_at_2s >= 15,
        "should have significant hits before outage: got {}",
        hits_at_2s
    );

    // Total hits well short of full run (10s * 10qps = 100)
    assert!(
        final_hits < 50,
        "total hits should be much less than full run: got {}",
        final_hits
    );

    // No significant hits after the outage
    let hits_after_down = final_hits - hits_at_2s;
    println!(
        "target_down_permanently - hits after down: {}",
        hits_after_down
    );
    assert!(
        hits_after_down < 10,
        "should not have many hits after permanent down: got {}",
        hits_after_down
    );

    // --- Connection metrics assertions ---
    assert!(
        stats.connections_broken > 0,
        "should have detected broken connections, got broken={}",
        stats.connections_broken
    );

    // Many re-connection attempts that fail
    assert!(
        stats.connections_attempt > stats.connections_created,
        "should have more attempts than successes (failed reconnects): attempt={}, created={}",
        stats.connections_attempt,
        stats.connections_created
    );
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

    // Flap schedule:
    // 0–2s: up (already open)
    tokio::time::sleep(Duration::from_secs(2)).await;
    let hits_up1 = mock.hits_async().await;
    println!("target_intermittent - hits at 2s (up): {}", hits_up1);

    // 2–3s: down
    proxy.close();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let hits_down1 = mock.hits_async().await;
    println!("target_intermittent - hits at 3s (down): {}", hits_down1);

    // 3–5s: up
    proxy.open();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let hits_up2 = mock.hits_async().await;
    println!("target_intermittent - hits at 5s (up): {}", hits_up2);

    // 5–6s: down
    proxy.close();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let hits_down2 = mock.hits_async().await;
    println!("target_intermittent - hits at 6s (down): {}", hits_down2);

    // 6–8s: up
    proxy.open();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let hits_up3 = mock.hits_async().await;
    println!("target_intermittent - hits at 8s (up): {}", hits_up3);

    let result = tokio::time::timeout(Duration::from_secs(5), handle).await;
    assert!(
        result.is_ok(),
        "handle_request should complete after intermittent failures"
    );
    tokio::time::sleep(METRICS_SETTLE_DELAY).await;

    let final_hits = mock.hits_async().await;
    let stats = combined_stats(&[&sec1, &sec2]);
    println!(
        "target_intermittent - final: {}, stats: {:?}",
        final_hits, stats
    );

    // Initial connections + one refill after each of the two recoveries.
    assert_proxy_connection_counts(&proxy, &stats, connections as u64 * 3);

    // --- Throughput assertions ---
    // First up phase should have produced hits
    assert!(
        hits_up1 >= 10,
        "should have hits during first up phase: {}",
        hits_up1
    );

    // During first down, minimal new hits
    let delta_down1 = hits_down1 - hits_up1;
    assert!(
        delta_down1 < 10,
        "too many hits during first down phase: {}",
        delta_down1
    );

    // Recovery during second up phase
    let delta_up2 = hits_up2 - hits_down1;
    assert!(
        delta_up2 >= 5,
        "should recover during second up phase: got {} new hits",
        delta_up2
    );

    // During second down, minimal new hits
    let delta_down2 = hits_down2 - hits_up2;
    assert!(
        delta_down2 < 10,
        "too many hits during second down phase: {}",
        delta_down2
    );

    // Recovery during third up phase
    let delta_up3 = hits_up3 - hits_down2;
    assert!(
        delta_up3 >= 5,
        "should recover during third up phase: got {} new hits",
        delta_up3
    );

    // Total: degraded but substantial (> 30 out of theoretical 80)
    assert!(
        final_hits > 30,
        "total hits should be significant despite flapping: {}",
        final_hits
    );
    // Catch-up after recovery can deliver all scheduled requests, so the outage
    // is visible in the per-phase deltas above rather than in the final total.
    assert!(
        final_hits <= 80,
        "total hits should not exceed the scheduled requests: {}",
        final_hits
    );

    // --- Connection metrics assertions ---
    assert!(
        stats.connections_broken > 0,
        "should have broken connections from repeated outages: broken={}",
        stats.connections_broken
    );

    // Pool should have created more connections than the initial config
    // because it refills after each outage.
    assert!(
        stats.connections_created > connections as u64,
        "pool should have created replacement connections: created={}, initial config={}",
        stats.connections_created,
        connections
    );
    assert!(
        stats.connections_attempt > stats.connections_created,
        "should have more attempts than successes (some fail during downtime): attempt={}, created={}",
        stats.connections_attempt,
        stats.connections_created
    );
}
