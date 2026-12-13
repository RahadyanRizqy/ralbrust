mod collector;
mod tcp_client;

use ralb_common::ExporterConfig;
use tokio::sync::watch;
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::tcp_client::ExporterTcpClient;

#[tokio::main]
async fn main() {
    init_tracing();

    let config = ExporterConfig::from_env();
    info!(
        node_id = %config.node_id,
        lb_addr = %config.lb_addr,
        collect_interval_ms = config.collect_interval_ms,
        "starting ralb-exporter"
    );

    #[cfg(not(target_os = "linux"))]
    info!("non-Linux host detected; using simulated local resource metrics");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("received Ctrl+C signal; initiating graceful shutdown");
            let _ = shutdown_tx.send(true);
        }
    });

    let client = ExporterTcpClient::new(config);
    client.run(shutdown_rx).await;
}

fn init_tracing() {
    let default_level = std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}
