use std::sync::Arc;
use std::time::Duration;

use ralb_common::{write_message, Message, NodeMetrics, RalbConfig};
use ralb_lb::balancer::RalbBalancer;
use ralb_lb::tcp_server::run_tcp_server;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::sleep;

fn sample_metrics(node_id: &str, cpu: f64, mem: f64, rx: u64, tx: u64, ts: i64) -> NodeMetrics {
    NodeMetrics {
        node_id: node_id.to_string(),
        timestamp: ts,
        cpu_usage: cpu,
        mem_usage: mem,
        max_mem: 4 * 1024 * 1024 * 1024,
        rx_bytes: rx,
        tx_bytes: tx,
    }
}

#[tokio::test]
async fn tcp_exporters_push_binary_metrics_and_lb_selects_least_busy() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral TCP listener");
    let addr = listener.local_addr().expect("local addr");

    let balancer = Arc::new(RalbBalancer::new(RalbConfig::default()));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let server = tokio::spawn(run_tcp_server(
        listener,
        Arc::clone(&balancer),
        shutdown_rx,
    ));

    // Connect two dummy exporters via persistent raw TCP
    let mut exp1 = TcpStream::connect(addr).await.expect("connect exp1");
    let mut exp2 = TcpStream::connect(addr).await.expect("connect exp2");

    // node-01: heavy load (RU = 1.30 -> lower RALB score = 1.70)
    write_message(
        &mut exp1,
        &Message::Metrics(sample_metrics("node-01", 0.70, 0.60, 1_000, 1_000, 100)),
    )
    .await
    .expect("push node-01 metrics");

    // node-02: light load (RU = 0.40 -> higher RALB score = 2.60 = least busy)
    write_message(
        &mut exp2,
        &Message::Metrics(sample_metrics("node-02", 0.15, 0.25, 1_000, 1_000, 100)),
    )
    .await
    .expect("push node-02 metrics");

    sleep(Duration::from_millis(50)).await;

    let health = balancer.health_snapshot();
    assert_eq!(health.nodes, 2);
    assert_eq!(health.connected, 2);
    assert_eq!(health.healthy, 2);
    assert_eq!(health.selected_node.as_deref(), Some("node-02"));

    let selected = balancer.select_node(false).expect("select least busy node");
    assert_eq!(selected.node_id, "node-02");
    assert!(selected.score > 2.0);

    let stats = balancer.stats_snapshot();
    assert_eq!(stats.len(), 2);
    // Highest score (least busy) first, lowest score (highest load) second
    assert_eq!(stats[0].node_id, "node-02");
    assert_eq!(stats[1].node_id, "node-01");
    assert!(stats[0].score.unwrap() > stats[1].score.unwrap());
    assert!(stats[0].weight > stats[1].weight);

    // Simulate TCP disconnect of the least-busy node (node-02)
    drop(exp2);
    sleep(Duration::from_millis(50)).await;

    let health_after = balancer.health_snapshot();
    assert_eq!(health_after.connected, 1);
    assert_eq!(health_after.healthy, 1);

    // Remaining healthy node (node-01) must now be selected
    let failover = balancer
        .select_node(false)
        .expect("select remaining healthy node");
    assert_eq!(failover.node_id, "node-01");

    let stats_after = balancer.stats_snapshot();
    let dropped = stats_after
        .iter()
        .find(|s| s.node_id == "node-02")
        .expect("node-02 present in stats");
    assert!(!dropped.healthy);
    assert!(dropped.score.is_none());
    assert_eq!(dropped.weight, 0);

    // Reconnect node-02 and verify recovery
    let mut exp2_reconnected = TcpStream::connect(addr)
        .await
        .expect("reconnect exp2");
    write_message(
        &mut exp2_reconnected,
        &Message::Metrics(sample_metrics("node-02", 0.10, 0.20, 2_000, 2_000, 101)),
    )
    .await
    .expect("push reconnected node-02 metrics");

    sleep(Duration::from_millis(50)).await;

    let recovered = balancer
        .select_node(false)
        .expect("select recovered node");
    assert_eq!(recovered.node_id, "node-02");

    drop(exp1);
    drop(exp2_reconnected);
    let _ = shutdown_tx.send(true);
    let _ = server.await;
}
