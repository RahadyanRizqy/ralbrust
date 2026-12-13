use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ralb_common::{read_message, write_message, Message};
use socket2::{SockRef, TcpKeepalive};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::balancer::RalbBalancer;

/// Runs the raw TCP server accepting persistent binary streams from `ralb-exporter`
/// instances concurrently.
pub async fn run_tcp_server(
    listener: TcpListener,
    balancer: Arc<RalbBalancer>,
    mut shutdown: watch::Receiver<bool>,
) {
    let keepalive_secs = balancer.config().tcp_keepalive_secs;

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, peer_addr)) => {
                        configure_low_latency_socket(&stream, keepalive_secs);
                        let balancer_clone = Arc::clone(&balancer);
                        let conn_shutdown = shutdown.clone();
                        tokio::spawn(async move {
                            handle_exporter_connection(stream, peer_addr, balancer_clone, conn_shutdown).await;
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to accept exporter TCP connection");
                    }
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    info!("stopping TCP exporter listener");
                    break;
                }
            }
        }
    }
}

async fn handle_exporter_connection(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    balancer: Arc<RalbBalancer>,
    mut shutdown: watch::Receiver<bool>,
) {
    info!(peer = %peer_addr, "exporter connected via persistent TCP");
    let mut active_node_id: Option<String> = None;

    loop {
        let msg_res = tokio::select! {
            res = read_message(&mut stream) => res,
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    debug!(peer = %peer_addr, "closing exporter connection due to shutdown");
                    break;
                }
                continue;
            }
        };

        match msg_res {
            Ok(Some(Message::Metrics(metrics))) => {
                if active_node_id.as_deref() != Some(metrics.node_id.as_str()) {
                    info!(
                        peer = %peer_addr,
                        node_id = %metrics.node_id,
                        "[SUCCESS] registered exporter stream"
                    );
                    active_node_id = Some(metrics.node_id.clone());
                }
                balancer.ingest_metrics(metrics);
            }
            Ok(Some(Message::Ping { timestamp })) => {
                if let Err(err) = write_message(&mut stream, &Message::Pong { timestamp }).await {
                    warn!(peer = %peer_addr, error = %err, "failed to send Pong");
                    break;
                }
            }
            Ok(Some(Message::Pong { .. } | Message::MetricRequest)) => {
                debug!(peer = %peer_addr, "ignored unexpected control message from exporter");
            }
            Ok(None) => {
                info!(
                    peer = %peer_addr,
                    node_id = ?active_node_id,
                    "exporter closed TCP connection cleanly"
                );
                break;
            }
            Err(err) => {
                error!(
                    peer = %peer_addr,
                    node_id = ?active_node_id,
                    error = %err,
                    "[ERROR] exporter TCP stream error; disconnecting"
                );
                break;
            }
        }
    }

    if let Some(node_id) = active_node_id {
        balancer.on_node_disconnected(&node_id);
        info!(node_id = %node_id, "marked disconnected node as unhealthy");
    }
}

fn configure_low_latency_socket(stream: &TcpStream, keepalive_secs: u64) {
    if let Err(err) = stream.set_nodelay(true) {
        warn!("failed to set TCP_NODELAY on accepted socket: {err}");
    }

    if keepalive_secs > 0 {
        let keepalive = TcpKeepalive::new().with_time(Duration::from_secs(keepalive_secs));
        let sock_ref = SockRef::from(stream);
        if let Err(err) = sock_ref.set_tcp_keepalive(&keepalive) {
            warn!("failed to set TCP keepalive on accepted socket: {err}");
        }
    }
}
