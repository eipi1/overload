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
use std::sync::atomic::{AtomicBool, Ordering};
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

// ---------------------------------------------------------------------------
// TCP proxy – sits between secondaries and the target mock server.
// A gate (AtomicBool) controls whether new connections are forwarded or refused.
// ---------------------------------------------------------------------------
enum ProxyCommand {
    Close,
    Open,
}

struct TcpProxy {
    port: u16,
    gate: Arc<AtomicBool>,
    command_tx: tokio::sync::mpsc::UnboundedSender<ProxyCommand>,
}

impl TcpProxy {
    async fn start(target_port: u16) -> Self {
        let gate = Arc::new(AtomicBool::new(true));
        let port = portpicker::pick_unused_port().expect("no free port for proxy");
        let (command_tx, mut command_rx) = tokio::sync::mpsc::unbounded_channel();

        let gate_clone = gate.clone();
        tokio::spawn(async move {
            let mut listener = Some(
                tokio::net::TcpListener::bind(("127.0.0.1", port))
                    .await
                    .expect("proxy bind failed"),
            );

            enum Action {
                Command(Option<ProxyCommand>),
                Accepted(std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>),
            }

            loop {
                let action = if let Some(listener) = listener.as_ref() {
                    tokio::select! {
                        command = command_rx.recv() => Action::Command(command),
                        accepted = listener.accept() => Action::Accepted(accepted),
                    }
                } else {
                    Action::Command(command_rx.recv().await)
                };

                match action {
                    Action::Command(Some(ProxyCommand::Close)) => {
                        // Dropping the listener makes new TCP connections fail with
                        // ECONNREFUSED, like a target that is actually down.
                        listener = None;
                    }
                    Action::Command(Some(ProxyCommand::Open)) => {
                        if listener.is_none() {
                            listener = Some(
                                tokio::net::TcpListener::bind(("127.0.0.1", port))
                                    .await
                                    .expect("proxy rebind failed"),
                            );
                        }
                    }
                    Action::Command(None) => break,
                    Action::Accepted(Ok((mut client, _))) => {
                        if !gate_clone.load(Ordering::SeqCst) {
                            // Gate closed – immediately reset the connection
                            let _ = client.shutdown().await;
                            continue;
                        }
                        let gate_inner = gate_clone.clone();
                        tokio::spawn(forward_proxy_connection(client, target_port, gate_inner));
                    }
                    Action::Accepted(Err(_)) => {}
                }
            }
        });

        Self {
            port,
            gate,
            command_tx,
        }
    }

    fn close(&self) {
        self.gate.store(false, Ordering::SeqCst);
        let _ = self.command_tx.send(ProxyCommand::Close);
    }

    fn open(&self) {
        self.gate.store(true, Ordering::SeqCst);
        let _ = self.command_tx.send(ProxyCommand::Open);
    }
}

async fn forward_proxy_connection(
    mut client: tokio::net::TcpStream,
    target_port: u16,
    gate: Arc<AtomicBool>,
) {
    let target = tokio::net::TcpStream::connect(("127.0.0.1", target_port)).await;
    let Ok(target) = target else {
        let _ = client.shutdown().await;
        return;
    };
    // Forward until either side closes.
    // A separate task polls the gate and shuts down both halves.
    let (mut cr, mut cw) = client.into_split();
    let (mut tr, mut tw) = target.into_split();

    let gate_poll = gate.clone();
    let shutdown = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if !gate_poll.load(Ordering::SeqCst) {
                return; // signal to abort
            }
        }
    });

    let mut c2t = tokio::spawn(async move { tokio::io::copy(&mut cr, &mut tw).await });
    let mut t2c = tokio::spawn(async move { tokio::io::copy(&mut tr, &mut cw).await });

    tokio::select! {
        _ = shutdown => {
            // Gate closed – tasks will be dropped/aborted on the next await
            c2t.abort();
            t2c.abort();
        }
        _ = &mut c2t => { t2c.abort(); }
        _ = &mut t2c => { c2t.abort(); }
    };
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

    #[allow(dead_code)]
    fn read_count(&self) -> u64 {
        self.read_stats().request_count
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for SecondaryHandle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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

#[tokio::test]
#[ignore]
async fn secondary_worker() {
    let Ok(port_str) = std::env::var("SECONDARY_PORT") else {
        return;
    };
    let port: u16 = port_str.parse().unwrap();
    let count_file = std::env::var("COUNT_FILE").unwrap();

    let cf = count_file.clone();
    tokio::spawn(async move {
        let mut last_stats = SecondaryStats::default();
        let initial_json = serde_json::to_string(&last_stats).unwrap();
        let _ = std::fs::write(&cf, &initial_json);
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let mut stats = SecondaryStats::default();
            let mut found = false;
            for mf in overload_metrics::METRICS_FACTORY.registry().gather() {
                match mf.get_name() {
                    "upstream_request_count" => {
                        for m in mf.get_metric() {
                            let val = m.get_counter().get_value() as u64;
                            if val > 0 {
                                stats.request_count += val;
                                found = true;
                            }
                        }
                    }
                    "connection_pool_new_connection_success" => {
                        for m in mf.get_metric() {
                            let val = m.get_counter().get_value() as u64;
                            if val > 0 {
                                stats.connections_created += val;
                                found = true;
                            }
                        }
                    }
                    "connection_pool_new_connection_attempt" => {
                        for m in mf.get_metric() {
                            let val = m.get_counter().get_value() as u64;
                            if val > 0 {
                                stats.connections_attempt += val;
                                found = true;
                            }
                        }
                    }
                    "connection_pool_size" => {
                        for m in mf.get_metric() {
                            let val = m.get_gauge().get_value();
                            if val > 0.0 {
                                stats.pool_size = val;
                                found = true;
                            }
                        }
                    }
                    "connection_pool_connection_idle" => {
                        for m in mf.get_metric() {
                            let val = m.get_gauge().get_value();
                            stats.connections_idle += val;
                            if val > 0.0 {
                                found = true;
                            }
                        }
                    }
                    "connection_pool_connection_busy" => {
                        for m in mf.get_metric() {
                            let val = m.get_gauge().get_value();
                            stats.connections_busy += val;
                        }
                    }
                    "connection_pool_connection_dropped" => {
                        for m in mf.get_metric() {
                            let val = m.get_counter().get_value() as u64;
                            if val > 0 {
                                stats.connections_dropped += val;
                                found = true;
                            }
                        }
                    }
                    "connection_pool_connection_broken" => {
                        for m in mf.get_metric() {
                            let val = m.get_counter().get_value() as u64;
                            if val > 0 {
                                stats.connections_broken += val;
                                found = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if found {
                last_stats.request_count = last_stats.request_count.max(stats.request_count);
                last_stats.connections_created = last_stats
                    .connections_created
                    .max(stats.connections_created);
                last_stats.connections_attempt = last_stats
                    .connections_attempt
                    .max(stats.connections_attempt);
                last_stats.pool_size = last_stats.pool_size.max(stats.pool_size);
                last_stats.connections_idle = stats.connections_idle;
                last_stats.connections_busy = stats.connections_busy;
                last_stats.connections_dropped = last_stats
                    .connections_dropped
                    .max(stats.connections_dropped);
                last_stats.connections_broken =
                    last_stats.connections_broken.max(stats.connections_broken);

                if let Ok(json) = serde_json::to_string(&last_stats) {
                    let tmp = format!("{}.tmp", &cf);
                    if std::fs::write(&tmp, json).is_ok() {
                        let _ = std::fs::rename(&tmp, &cf);
                    }
                }
            }
        }
    });

    primary_listener(port, &overload_metrics::METRICS_FACTORY).await;
}

fn make_cluster_node(remoc_port: u16) -> RestClusterNode {
    let id = Uuid::new_v4().to_string();
    let port1 = Port::new(
        Some("http-endpoint".to_string()),
        8080,
        "tcp".to_string(),
        Some("http".to_string()),
    );
    let port2 = Port::new(
        Some("tcp-remoc".to_string()),
        remoc_port as u32,
        "tcp".to_string(),
        Some("tcp".to_string()),
    );
    RestClusterNode::new(
        RestClusterNodeId::from(id.clone()),
        ServiceInstance::new(
            Some(id.clone()),
            Some("test".to_string()),
            Some("127.0.0.1".to_string()),
            Some(vec![port1, port2]),
            false,
            Some("http://127.0.0.1:8080".to_string()),
            HashMap::new(),
            Some("HTTP".to_string()),
        ),
    )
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
        "qps": {
            "ConstantRate": {
                "countPerSec": qps
            }
        },
        "req": {
            "RequestList": {
                "data": [
                    {
                        "method": "GET",
                        "url": "/test"
                    }
                ]
            }
        },
        "target": {
            "host": "127.0.0.1",
            "port": target_port,
            "protocol": "HTTP"
        }
    });
    if let Some(conns) = concurrent_connections {
        val["concurrentConnection"] = serde_json::json!({
            "ConstantRate": {
                "countPerSec": conns
            }
        });
    }
    (
        serde_json::from_value::<overload_http::Request>(val).unwrap(),
        job_id,
    )
}

fn make_request(target_port: u16, duration: u32, qps: u32) -> (overload_http::Request, String) {
    make_request_with_connections(target_port, duration, qps, None)
}

fn get_cluster(ports: &[u16]) -> Arc<Cluster<RestClusterNode>> {
    let nodes: Vec<RestClusterNode> = ports.iter().map(|&p| make_cluster_node(p)).collect();
    let cluster = Cluster::_new(Primary, nodes.into_iter().collect::<HashSet<_>>());
    Arc::new(cluster)
}

static INIT: Once = Once::new();
pub fn init_logger() {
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
    let mock = mock_server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/test");
        then.status(200).body("ok");
    });

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();
    let (sec3, p3) = spawn_secondary();

    tokio::time::sleep(Duration::from_millis(200)).await;

    let cluster = get_cluster(&[p1, p2, p3]);
    let (duration, qps, connections) = (4, 10, 6);
    let (request, _job_id) =
        make_request_with_connections(mock_server.port(), duration, qps, Some(connections));

    let handle = tokio::spawn(handle_request(request, cluster));

    // Check hit count matches expectation every second
    let hit_counts = collect_hit_counts(&mock, duration).await;

    assert_eq!(&hit_counts, &[10, 20, 30, 40]);

    handle.await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let total_hits = mock.hits_async().await;
    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    let stats3 = sec3.read_stats();

    println!(
        "fair_split - total: {}, sec1: {:?}, sec2: {:?}, sec3: {:?}",
        total_hits, stats1, stats2, stats3
    );

    // Target receives about the expected total (4s * 10 qps = ~40)
    assert!(
        (35..=45).contains(&total_hits),
        "total hits {} not in 35..=45",
        total_hits
    );

    // Each secondary carries roughly a third
    assert!(
        (10..=17).contains(&stats1.request_count),
        "sec1 count {} not in roughly a third",
        stats1.request_count
    );
    assert!(
        (10..=17).contains(&stats2.request_count),
        "sec2 count {} not in roughly a third",
        stats2.request_count
    );
    assert!(
        (10..=17).contains(&stats3.request_count),
        "sec3 count {} not in roughly a third",
        stats3.request_count
    );

    // Validate connection distribution (6 connections split across 3 secondaries = 2 each)
    assert_eq!(stats1.pool_size, 2.0, "sec1 pool size should be 2.0");
    assert_eq!(stats2.pool_size, 2.0, "sec2 pool size should be 2.0");
    assert_eq!(stats3.pool_size, 2.0, "sec3 pool size should be 2.0");

    assert_eq!(stats1.connections_created, 2, "sec1 connections created");
    assert_eq!(stats2.connections_created, 2, "sec2 connections created");
    assert_eq!(stats3.connections_created, 2, "sec3 connections created");

    let total_connections_created =
        stats1.connections_created + stats2.connections_created + stats3.connections_created;
    assert_eq!(
        total_connections_created, connections as u64,
        "total connections created should equal configured connections"
    );

    // All connections idle after completion
    assert_eq!(
        stats1.connections_idle, 2.0,
        "sec1 connections should be idle"
    );
    assert_eq!(
        stats2.connections_idle, 2.0,
        "sec2 connections should be idle"
    );
    assert_eq!(
        stats3.connections_idle, 2.0,
        "sec3 connections should be idle"
    );
    assert_eq!(
        stats1.connections_busy, 0.0,
        "sec1 should have no busy connections"
    );
    assert_eq!(
        stats2.connections_busy, 0.0,
        "sec2 should have no busy connections"
    );
    assert_eq!(
        stats3.connections_busy, 0.0,
        "sec3 should have no busy connections"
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

#[tokio::test(flavor = "multi_thread")]
async fn lost_secondary() {
    init_logger();
    let mock_server = httpmock::MockServer::start_async().await;
    let mock = mock_server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/test");
        then.status(200).body("ok");
    });

    let (mut sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();
    let (sec3, p3) = spawn_secondary();

    tokio::time::sleep(Duration::from_millis(200)).await;

    let cluster = get_cluster(&[p1, p2, p3]);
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
    tokio::time::sleep(Duration::from_millis(300)).await;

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
    assert!(
        (45..=60).contains(&total_hits),
        "total hits {} not near 54",
        total_hits
    );

    // The dead secondary sent only a small share
    assert!(
        stats1.request_count < 15,
        "killed secondary sent too many requests: {}",
        stats1.request_count
    );

    // The two survivors each sent clearly more than a third (> 18)
    assert!(
        stats2.request_count > 18,
        "survivor 2 sent too few requests: {}",
        stats2.request_count
    );
    assert!(
        stats3.request_count > 18,
        "survivor 3 sent too few requests: {}",
        stats3.request_count
    );

    // Connection count validations:
    // sec1 had created 2 connections before being killed
    assert_eq!(
        stats1.connections_created, 2,
        "killed secondary should have created 2 connections"
    );
    assert_eq!(
        stats1.pool_size, 2.0,
        "killed secondary pool size should have been 2.0"
    );

    // Survivors scaled up from 2 to 3 connections
    assert_eq!(
        stats2.pool_size, 3.0,
        "survivor 2 pool size should have scaled to 3.0"
    );
    assert_eq!(
        stats3.pool_size, 3.0,
        "survivor 3 pool size should have scaled to 3.0"
    );
    assert_eq!(
        stats2.connections_created, 3,
        "survivor 2 should have created 3 connections in total"
    );
    assert_eq!(
        stats3.connections_created, 3,
        "survivor 3 should have created 3 connections in total"
    );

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
    let mock = mock_server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/test");
        then.status(200).body("ok");
    });

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();

    tokio::time::sleep(Duration::from_millis(200)).await;

    let (request, job_id) = make_request_with_connections(mock_server.port(), 30, 4, Some(4));

    let cluster = get_cluster(&[p1, p2]);

    let handle = tokio::spawn(handle_request(request, cluster));

    // Check hit count matches expectation every second:
    // Second 1
    tokio::time::sleep(Duration::from_secs(1)).await;
    let hits1 = mock.hits_async().await;
    println!("stopped_job - second 1: hits = {}", hits1);
    assert!(
        (2..=6).contains(&hits1),
        "stopped_job second 1: hits {} not within 2..=6",
        hits1
    );

    // Second 2
    tokio::time::sleep(Duration::from_secs(1)).await;
    let hits2 = mock.hits_async().await;
    println!("stopped_job - second 2: hits = {}", hits2);
    assert!(
        (5..=11).contains(&hits2),
        "stopped_job second 2: hits {} not within 5..=11",
        hits2
    );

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

    // Connection count validations: 4 connections split across 2 secondaries = 2 each
    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    println!("stopped_job - sec1: {:?}, sec2: {:?}", stats1, stats2);

    assert_eq!(stats1.pool_size, 2.0, "sec1 pool size should be 2.0");
    assert_eq!(stats2.pool_size, 2.0, "sec2 pool size should be 2.0");
    assert_eq!(stats1.connections_created, 2, "sec1 connections created");
    assert_eq!(stats2.connections_created, 2, "sec2 connections created");

    // All connections returned to idle when stopped
    assert_eq!(
        stats1.connections_idle, 2.0,
        "sec1 connections should be idle"
    );
    assert_eq!(
        stats2.connections_idle, 2.0,
        "sec2 connections should be idle"
    );
    assert_eq!(
        stats1.connections_busy, 0.0,
        "sec1 busy connections should be 0"
    );
    assert_eq!(
        stats2.connections_busy, 0.0,
        "sec2 busy connections should be 0"
    );
    assert_eq!(
        stats1.connections_dropped, 0,
        "sec1 dropped connections should be 0"
    );
    assert_eq!(
        stats2.connections_dropped, 0,
        "sec2 dropped connections should be 0"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fair_split_elastic() {
    init_logger();
    let mock_server = httpmock::MockServer::start_async().await;
    let mock = mock_server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/test");
        then.status(200).body("ok");
    });

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();
    let (sec3, p3) = spawn_secondary();

    tokio::time::sleep(Duration::from_millis(200)).await;

    let cluster = get_cluster(&[p1, p2, p3]);
    let (duration, qps) = (4, 10);
    // None -> default elastic connection pool
    let (request, _job_id) = make_request(mock_server.port(), duration, qps);

    let handle = tokio::spawn(handle_request(request, cluster));

    let hit_counts = collect_hit_counts(&mock, duration).await;
    assert_eq!(&hit_counts, &[10, 20, 30, 40]);

    handle.await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let total_hits = mock.hits_async().await;
    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    let stats3 = sec3.read_stats();

    println!(
        "fair_split_elastic - total: {}, sec1: {:?}, sec2: {:?}, sec3: {:?}",
        total_hits, stats1, stats2, stats3
    );

    assert!(
        (35..=45).contains(&total_hits),
        "total hits {} not in 35..=45",
        total_hits
    );

    // In elastic mode, pool_size remains 0 (unbounded/elastic)
    assert_eq!(stats1.pool_size, 0.0, "elastic pool size should be 0.0");
    assert_eq!(stats2.pool_size, 0.0, "elastic pool size should be 0.0");
    assert_eq!(stats3.pool_size, 0.0, "elastic pool size should be 0.0");

    // Elastic pool creates connections on demand as needed
    assert!(
        stats1.connections_created >= 1,
        "sec1 should create at least 1 connection"
    );
    assert!(
        stats2.connections_created >= 1,
        "sec2 should create at least 1 connection"
    );
    assert!(
        stats3.connections_created >= 1,
        "sec3 should create at least 1 connection"
    );

    // All created connections returned to idle
    assert_eq!(
        stats1.connections_idle, stats1.connections_created as f64,
        "all sec1 created connections should be idle"
    );
    assert_eq!(
        stats2.connections_idle, stats2.connections_created as f64,
        "all sec2 created connections should be idle"
    );
    assert_eq!(
        stats3.connections_idle, stats3.connections_created as f64,
        "all sec3 created connections should be idle"
    );
    assert_eq!(
        stats1.connections_busy, 0.0,
        "sec1 busy connections should be 0"
    );
    assert_eq!(
        stats2.connections_busy, 0.0,
        "sec2 busy connections should be 0"
    );
    assert_eq!(
        stats3.connections_busy, 0.0,
        "sec3 busy connections should be 0"
    );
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
    let mock = mock_server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/test");
        then.status(200).body("ok");
    });

    let proxy = TcpProxy::start(mock_server.port()).await;

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();

    tokio::time::sleep(Duration::from_millis(200)).await;

    let cluster = get_cluster(&[p1, p2]);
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
    tokio::time::sleep(Duration::from_millis(300)).await;

    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    println!(
        "target_down_and_recovery - sec1: {:?}, sec2: {:?}",
        stats1, stats2
    );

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
    let total_broken = stats1.connections_broken + stats2.connections_broken;
    assert!(
        total_broken > 0,
        "should have detected broken connections during outage, got broken={}",
        total_broken
    );

    let total_attempt = stats1.connections_attempt + stats2.connections_attempt;
    let total_created = stats1.connections_created + stats2.connections_created;
    assert!(
        total_attempt > total_created || total_created > connections as u64,
        "pool should have attempted reconnection: attempt={}, created={}, configured={}",
        total_attempt,
        total_created,
        connections
    );

    // Pool should have refilled after recovery (created >= initial config)
    assert!(
        total_created >= connections as u64,
        "pool should have refilled after recovery: created={}, configured={}",
        total_created,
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
    let mock = mock_server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/test");
        then.status(200).body("ok");
    });

    let proxy = TcpProxy::start(mock_server.port()).await;

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();

    tokio::time::sleep(Duration::from_millis(200)).await;

    let cluster = get_cluster(&[p1, p2]);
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
    tokio::time::sleep(Duration::from_millis(300)).await;

    let final_hits = mock.hits_async().await;
    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    println!(
        "target_down_permanently - final hits: {}, sec1: {:?}, sec2: {:?}",
        final_hits, stats1, stats2
    );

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
    let total_broken = stats1.connections_broken + stats2.connections_broken;
    assert!(
        total_broken > 0,
        "should have detected broken connections, got broken={}",
        total_broken
    );

    // Many re-connection attempts that fail
    let total_attempt = stats1.connections_attempt + stats2.connections_attempt;
    let total_created = stats1.connections_created + stats2.connections_created;
    assert!(
        total_attempt > total_created,
        "should have more attempts than successes (failed reconnects): attempt={}, created={}",
        total_attempt,
        total_created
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
    let mock = mock_server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/test");
        then.status(200).body("ok");
    });

    let proxy = TcpProxy::start(mock_server.port()).await;

    let (sec1, p1) = spawn_secondary();
    let (sec2, p2) = spawn_secondary();

    tokio::time::sleep(Duration::from_millis(200)).await;

    let cluster = get_cluster(&[p1, p2]);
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
    tokio::time::sleep(Duration::from_millis(300)).await;

    let final_hits = mock.hits_async().await;
    let stats1 = sec1.read_stats();
    let stats2 = sec2.read_stats();
    println!(
        "target_intermittent - final: {}, sec1: {:?}, sec2: {:?}",
        final_hits, stats1, stats2
    );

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
    let total_broken = stats1.connections_broken + stats2.connections_broken;
    assert!(
        total_broken > 0,
        "should have broken connections from repeated outages: broken={}",
        total_broken
    );

    // Pool should have created more connections than the initial config
    // because it refills after each outage
    let total_created = stats1.connections_created + stats2.connections_created;
    assert!(
        total_created > connections as u64,
        "pool should have created replacement connections: created={}, initial config={}",
        total_created,
        connections
    );

    let total_attempt = stats1.connections_attempt + stats2.connections_attempt;
    assert!(
        total_attempt > total_created,
        "should have more attempts than successes (some fail during downtime): attempt={}, created={}",
        total_attempt,
        total_created
    );
}
