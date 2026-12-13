use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::balancer::RalbBalancer;

/// Optional raw TCP reverse proxy that forwards client connections directly to
/// the currently selected least-busy child node's configured `addr` (`CHILD_NODES`).
pub async fn run_tcp_proxy(
    listener: TcpListener,
    balancer: Arc<RalbBalancer>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((client, peer)) => {
                        let balancer_clone = Arc::clone(&balancer);
                        tokio::spawn(async move {
                            forward_connection(client, peer, balancer_clone).await;
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "TCP proxy accept failed");
                    }
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    info!("stopping optional TCP proxy");
                    break;
                }
            }
        }
    }
}

async fn forward_connection(
    mut client: TcpStream,
    peer: SocketAddr,
    balancer: Arc<RalbBalancer>,
) {
    let Some(target) = balancer.select_node(false) else {
        warn!(peer = %peer, "dropping proxy connection: no healthy backend node");
        return;
    };

    let Some(addr) = target.addr else {
        warn!(
            peer = %peer,
            node_id = %target.node_id,
            "dropping proxy connection: selected node has no configured addr in CHILD_NODES"
        );
        return;
    };

    let _ = client.set_nodelay(true);

    let mut upstream = match TcpStream::connect(&addr).await {
        Ok(stream) => {
            let _ = stream.set_nodelay(true);
            stream
        }
        Err(err) => {
            error!(
                peer = %peer,
                node_id = %target.node_id,
                upstream = %addr,
                error = %err,
                "[ERROR] failed to connect to selected backend"
            );
            return;
        }
    };

    debug!(
        peer = %peer,
        node_id = %target.node_id,
        upstream = %addr,
        score = target.score,
        "[SUCCESS] forwarding TCP stream to least-busy node"
    );

    if let Err(err) = copy_bidirectional(&mut client, &mut upstream).await {
        debug!(peer = %peer, upstream = %addr, error = %err, "proxy stream closed");
    }
}
