use std::time::Duration;

use ralb_common::{write_message, ExporterConfig, Message};
use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{interval, sleep, MissedTickBehavior};
use tracing::{debug, info, warn};

use crate::collector::MetricsCollector;

/// Maintains a persistent raw TCP connection from a child node to the parent
/// `ralb-lb` and continuously pushes binary-encoded [`ralb_common::NodeMetrics`]
/// frames with minimal latency.
pub struct ExporterTcpClient {
    config: ExporterConfig,
    collector: MetricsCollector,
}

impl ExporterTcpClient {
    pub fn new(config: ExporterConfig) -> Self {
        let collector = MetricsCollector::new(config.node_id.clone());
        Self { config, collector }
    }

    /// Runs the persistent connection + push loop until `shutdown` signals `true`.
    /// Connection errors trigger automatic reconnection with exponential backoff
    /// so transient network issues never terminate the exporter process.
    pub async fn run(mut self, mut shutdown: watch::Receiver<bool>) {
        let mut backoff_ms = self.config.reconnect_delay_ms;

        loop {
            if *shutdown.borrow() {
                info!(node_id = %self.config.node_id, "exporter shutting down");
                break;
            }

            info!(
                node_id = %self.config.node_id,
                lb_addr = %self.config.lb_addr,
                "connecting to parent load balancer via persistent raw TCP"
            );

            let connect_res = tokio::select! {
                res = TcpStream::connect(&self.config.lb_addr) => res,
                _ = shutdown.changed() => {
                    info!(node_id = %self.config.node_id, "shutdown received during connect");
                    break;
                }
            };

            match connect_res {
                Ok(mut stream) => {
                    configure_low_latency_socket(&stream, self.config.tcp_keepalive_secs);
                    info!(
                        node_id = %self.config.node_id,
                        lb_addr = %self.config.lb_addr,
                        interval_ms = self.config.collect_interval_ms,
                        "connected to parent LB; starting binary metric push stream"
                    );
                    // Reset backoff once connected
                    backoff_ms = self.config.reconnect_delay_ms;

                    if let Err(err) = self.push_loop(&mut stream, &mut shutdown).await {
                        warn!(
                            node_id = %self.config.node_id,
                            error = %err,
                            "TCP stream interrupted; will reconnect"
                        );
                    }
                }
                Err(err) => {
                    warn!(
                        node_id = %self.config.node_id,
                        lb_addr = %self.config.lb_addr,
                        error = %err,
                        retry_ms = backoff_ms,
                        "failed to connect to parent LB; retrying after backoff"
                    );
                }
            }

            if *shutdown.borrow() {
                break;
            }

            tokio::select! {
                _ = sleep(Duration::from_millis(backoff_ms)) => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }

            backoff_ms = (backoff_ms.saturating_mul(2)).min(self.config.max_reconnect_delay_ms);
        }
    }

    async fn push_loop(
        &mut self,
        stream: &mut TcpStream,
        shutdown: &mut watch::Receiver<bool>,
    ) -> ralb_common::Result<()> {
        let mut ticker = interval(Duration::from_millis(self.config.collect_interval_ms));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let metrics = self.collector.collect();
                    debug!(
                        node_id = %metrics.node_id,
                        cpu = metrics.cpu_usage,
                        mem = metrics.mem_usage,
                        rx = metrics.rx_bytes,
                        tx = metrics.tx_bytes,
                        "pushing binary NodeMetrics frame"
                    );
                    write_message(stream, &Message::Metrics(metrics)).await?;
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        info!(node_id = %self.config.node_id, "closing persistent TCP connection");
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Applies `TCP_NODELAY` (disables Nagle's algorithm) and TCP keepalive so each
/// small binary metric frame is transmitted immediately without buffering delay.
fn configure_low_latency_socket(stream: &TcpStream, keepalive_secs: u64) {
    if let Err(err) = stream.set_nodelay(true) {
        warn!("failed to set TCP_NODELAY: {err}");
    }

    if keepalive_secs > 0 {
        let keepalive = TcpKeepalive::new().with_time(Duration::from_secs(keepalive_secs));
        let sock_ref = SockRef::from(stream);
        if let Err(err) = sock_ref.set_tcp_keepalive(&keepalive) {
            warn!("failed to configure TCP keepalive: {err}");
        }
    }
}
