mod collector;
mod tcp_client;

use ralb_common::{init_logging, ExporterConfig, LoggingConfig};
use tokio::sync::watch;
use tracing::info;

use crate::tcp_client::ExporterTcpClient;

#[tokio::main]
async fn main() {
    let config = ExporterConfig::from_env();
    let log_config = LoggingConfig::from_env();
    let service_name = format!("ralb-exporter-{}", config.node_id);
    let _log_guard = init_logging(&service_name, &log_config);

    if let Some(ref guard) = _log_guard {
        if let Some(path) = guard.file_path() {
            info!(log_file = %path.display(), "[SUCCESS] file logging initialized");
        }
    }

    info!(
        node_id = %config.node_id,
        lb_addr = %config.lb_addr,
        collect_interval_ms = config.collect_interval_ms,
        "[SUCCESS] starting ralb-exporter"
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
    info!("[SUCCESS] ralb-exporter stopped cleanly");
}
