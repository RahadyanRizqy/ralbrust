use std::sync::Arc;
use std::time::Duration;

use ralb_common::{init_logging, LoggingConfig, RalbConfig};
use ralb_lb::balancer::RalbBalancer;
use ralb_lb::csv_logger::CsvMetricsLogger;
use ralb_lb::health::run_admin_server;
use ralb_lb::proxy::run_tcp_proxy;
use ralb_lb::tcp_server::run_tcp_server;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{interval, MissedTickBehavior};
use tracing::{error, info, warn};

#[tokio::main]
async fn main() {
    let config = RalbConfig::from_env();
    let log_config = LoggingConfig::from_env();
    let _log_guard = init_logging("ralb-lb", &log_config);

    if let Some(ref guard) = _log_guard {
        if let Some(path) = guard.file_path() {
            info!(log_file = %path.display(), "[SUCCESS] file logging initialized");
        }
    }

    let csv_logger = if log_config.csv_enabled {
        match CsvMetricsLogger::start(&log_config.data_dir) {
            Ok(logger) => {
                info!(csv_file = %logger.path().display(), "[SUCCESS] CSV metrics logger initialized");
                Some(Arc::new(logger))
            }
            Err(err) => {
                warn!(
                    data_dir = %log_config.data_dir,
                    error = %err,
                    "[WARN] failed to initialize CSV metrics logger; continuing without CSV"
                );
                None
            }
        }
    } else {
        None
    };

    let lb_addr = config.lb_listen_addr();
    let admin_addr = config.admin_listen_addr();
    let proxy_addr = config
        .proxy_port
        .map(|port| format!("{}:{}", config.bind_addr, port));

    info!(
        lb_addr = %lb_addr,
        admin_addr = %admin_addr,
        stats_ui_enabled = config.stats_ui_enabled,
        proxy_addr = ?proxy_addr,
        total_weight = config.total_weight,
        strict_mode = config.strict_mode,
        net_iface_rate = config.net_iface_rate,
        configured_children = config.child_nodes.len(),
        "[SUCCESS] starting ralb-lb"
    );

    let tcp_listener = match TcpListener::bind(&lb_addr).await {
        Ok(l) => {
            info!(addr = %lb_addr, "[SUCCESS] TCP exporter listener bound");
            l
        }
        Err(err) => {
            error!(addr = %lb_addr, error = %err, "[ERROR] failed to bind TCP exporter listener");
            std::process::exit(1);
        }
    };

    let admin_listener = match TcpListener::bind(&admin_addr).await {
        Ok(l) => {
            info!(addr = %admin_addr, "[SUCCESS] HTTP admin listener bound");
            l
        }
        Err(err) => {
            error!(addr = %admin_addr, error = %err, "[ERROR] failed to bind HTTP admin listener");
            std::process::exit(1);
        }
    };

    let proxy_listener = match proxy_addr {
        Some(ref addr) => match TcpListener::bind(addr).await {
            Ok(l) => {
                info!(addr = %addr, "[SUCCESS] optional TCP proxy listener bound");
                Some(l)
            }
            Err(err) => {
                error!(addr = %addr, error = %err, "[ERROR] failed to bind optional TCP proxy listener");
                std::process::exit(1);
            }
        },
        None => None,
    };

    let balancer = Arc::new(RalbBalancer::with_csv_logger(config, csv_logger));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Spawn stale-node sweeper so silent nodes are marked unhealthy promptly.
    let sweeper_handle = {
        let balancer = Arc::clone(&balancer);
        let mut shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut ticker = interval(Duration::from_secs(2));
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => balancer.sweep_stale_nodes(),
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    };

    let tcp_handle = tokio::spawn(run_tcp_server(
        tcp_listener,
        Arc::clone(&balancer),
        shutdown_rx.clone(),
    ));

    let admin_handle = tokio::spawn(run_admin_server(
        admin_listener,
        Arc::clone(&balancer),
        shutdown_rx.clone(),
    ));

    let proxy_handle = proxy_listener.map(|listener| {
        tokio::spawn(run_tcp_proxy(
            listener,
            Arc::clone(&balancer),
            shutdown_rx.clone(),
        ))
    });

    if tokio::signal::ctrl_c().await.is_ok() {
        info!("received Ctrl+C signal; initiating graceful shutdown");
        let _ = shutdown_tx.send(true);
    }

    let _ = tcp_handle.await;
    let _ = admin_handle.await;
    let _ = sweeper_handle.await;
    if let Some(handle) = proxy_handle {
        let _ = handle.await;
    }

    info!("[SUCCESS] ralb-lb stopped cleanly");
}
