use std::sync::Arc;
use std::time::Duration;

use ralb_common::RalbConfig;
use ralb_lb::balancer::RalbBalancer;
use ralb_lb::health::run_admin_server;
use ralb_lb::proxy::run_tcp_proxy;
use ralb_lb::tcp_server::run_tcp_server;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{interval, MissedTickBehavior};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    init_tracing();

    let config = RalbConfig::from_env();
    let lb_addr = config.lb_listen_addr();
    let admin_addr = config.admin_listen_addr();
    let proxy_addr = config
        .proxy_port
        .map(|port| format!("{}:{}", config.bind_addr, port));

    info!(
        lb_addr = %lb_addr,
        admin_addr = %admin_addr,
        proxy_addr = ?proxy_addr,
        total_weight = config.total_weight,
        strict_mode = config.strict_mode,
        net_iface_rate = config.net_iface_rate,
        configured_children = config.child_nodes.len(),
        "starting ralb-lb"
    );

    let tcp_listener = match TcpListener::bind(&lb_addr).await {
        Ok(l) => l,
        Err(err) => {
            error!(addr = %lb_addr, error = %err, "failed to bind TCP exporter listener");
            std::process::exit(1);
        }
    };

    let admin_listener = match TcpListener::bind(&admin_addr).await {
        Ok(l) => l,
        Err(err) => {
            error!(addr = %admin_addr, error = %err, "failed to bind HTTP admin listener");
            std::process::exit(1);
        }
    };

    let proxy_listener = match proxy_addr {
        Some(ref addr) => match TcpListener::bind(addr).await {
            Ok(l) => Some(l),
            Err(err) => {
                error!(addr = %addr, error = %err, "failed to bind optional TCP proxy listener");
                std::process::exit(1);
            }
        },
        None => None,
    };

    let balancer = Arc::new(RalbBalancer::new(config));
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

    info!("ralb-lb stopped cleanly");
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
