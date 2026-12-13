use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ralb_common::{
    init_logging, BackendConfig, FrontendConfig, LoggingConfig, RalbCfgFile, RalbConfig,
    StatsFrontendConfig, TimeoutsConfig,
};
use ralb_lb::balancer::RalbBalancer;
use ralb_lb::csv_logger::CsvMetricsLogger;
use ralb_lb::health::run_admin_server;
use ralb_lb::health_checker::spawn_health_checkers;
use ralb_lb::http_proxy::{run_http_proxy, HttpProxyConfig};
use ralb_lb::proxy::run_tcp_proxy;
use ralb_lb::tcp_server::run_tcp_server;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{interval, MissedTickBehavior};
use tracing::{error, info, warn};

struct LoadedRuntime {
    ralb: RalbConfig,
    logging: LoggingConfig,
    timeouts: TimeoutsConfig,
    frontend: Option<FrontendConfig>,
    stats: StatsFrontendConfig,
    backend: BackendConfig,
    cfg_source: Option<String>,
}

fn load_runtime_config() -> LoadedRuntime {
    let explicit_path = std::env::var("RALB_CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let candidate_path = explicit_path
        .clone()
        .or_else(|| Path::new("ralb.cfg").exists().then(|| "ralb.cfg".to_string()));

    if let Some(path) = candidate_path {
        match RalbCfgFile::from_file(&path) {
            Ok(mut parsed) => {
                // Allow explicit process env vars to override ralb.cfg toggles when set.
                apply_env_overrides(&mut parsed);
                return LoadedRuntime {
                    ralb: parsed.ralb,
                    logging: parsed.logging,
                    timeouts: parsed.timeouts,
                    frontend: parsed.frontend,
                    stats: parsed.stats,
                    backend: parsed.backend,
                    cfg_source: Some(path),
                };
            }
            Err(err) => {
                if explicit_path.is_some() {
                    eprintln!("fatal: {err}");
                    std::process::exit(1);
                }
                eprintln!("warning: failed to parse '{path}': {err}; falling back to env/.env");
            }
        }
    }

    let ralb = RalbConfig::from_env();
    let logging = LoggingConfig::from_env();
    let stats = StatsFrontendConfig {
        bind: ralb.admin_listen_addr(),
        enabled: ralb.stats_ui_enabled,
        uri: "/stats".to_string(),
        refresh_secs: 2,
    };

    LoadedRuntime {
        ralb,
        logging,
        timeouts: TimeoutsConfig::default(),
        frontend: None,
        stats,
        backend: BackendConfig::default(),
        cfg_source: None,
    }
}

fn apply_env_overrides(cfg: &mut RalbCfgFile) {
    if let Ok(v) = std::env::var("LOGGING_ENABLED").or_else(|_| std::env::var("LOGGER")) {
        if let Some(b) = parse_env_bool(&v) {
            cfg.logging.enabled = b;
        }
    }
    if let Ok(v) = std::env::var("LOG_LEVEL") {
        if !v.trim().is_empty() {
            cfg.logging.level = v;
        }
    }
    if let Ok(v) = std::env::var("CSV_LOGGING_ENABLED") {
        if let Some(b) = parse_env_bool(&v) {
            cfg.logging.csv_enabled = b;
        }
    }
    if let Ok(v) = std::env::var("STATS_UI_ENABLED") {
        if let Some(b) = parse_env_bool(&v) {
            cfg.stats.enabled = b;
            cfg.ralb.stats_ui_enabled = b;
        }
    }
    if let Ok(v) = std::env::var("STRICT_MODE") {
        if let Some(b) = parse_env_bool(&v) {
            cfg.ralb.strict_mode = b;
        }
    }
}

fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" | "enable" | "enabled" => Some(true),
        "false" | "0" | "no" | "off" | "disable" | "disabled" => Some(false),
        _ => None,
    }
}

#[tokio::main]
async fn main() {
    let runtime = load_runtime_config();
    let _log_guard = init_logging("ralb-lb", &runtime.logging);

    if let Some(ref guard) = _log_guard {
        if let Some(path) = guard.file_path() {
            info!(log_file = %path.display(), "[SUCCESS] file logging initialized");
        }
    }

    if let Some(ref src) = runtime.cfg_source {
        info!(config_file = %src, "[SUCCESS] loaded HAProxy-style ralb.cfg");
    } else {
        info!("no ralb.cfg found; loaded configuration from env / .env");
    }

    let csv_logger = if runtime.logging.csv_enabled {
        match CsvMetricsLogger::start(&runtime.logging.data_dir) {
            Ok(logger) => {
                info!(csv_file = %logger.path().display(), "[SUCCESS] CSV metrics logger initialized");
                Some(Arc::new(logger))
            }
            Err(err) => {
                warn!(
                    data_dir = %runtime.logging.data_dir,
                    error = %err,
                    "[WARN] failed to initialize CSV metrics logger; continuing without CSV"
                );
                None
            }
        }
    } else {
        None
    };

    let lb_addr = runtime.ralb.lb_listen_addr();
    let stats_addr = runtime.stats.bind.clone();
    let tcp_proxy_addr = runtime
        .ralb
        .proxy_port
        .map(|port| format!("{}:{}", runtime.ralb.bind_addr, port));

    let frontend_name = runtime
        .frontend
        .as_ref()
        .map(|f| f.name.clone())
        .unwrap_or_else(|| "myfrontend".to_string());
    let frontend_bind = runtime.frontend.as_ref().map(|f| f.bind.clone());
    let backend_name = runtime.backend.name.clone();

    info!(
        lb_metrics_addr = %lb_addr,
        stats_addr = %stats_addr,
        stats_ui_enabled = runtime.stats.enabled,
        frontend_bind = ?frontend_bind,
        total_weight = runtime.ralb.total_weight,
        strict_mode = runtime.ralb.strict_mode,
        net_iface_rate = runtime.ralb.net_iface_rate,
        servers = runtime.backend.servers.len().max(runtime.ralb.child_nodes.len()),
        "[SUCCESS] starting ralb-lb"
    );

    let tcp_listener = match TcpListener::bind(&lb_addr).await {
        Ok(l) => {
            info!(addr = %lb_addr, "[SUCCESS] binary TCP exporter listener bound");
            l
        }
        Err(err) => {
            error!(addr = %lb_addr, error = %err, "[ERROR] failed to bind binary TCP exporter listener");
            std::process::exit(1);
        }
    };

    let admin_listener = match TcpListener::bind(&stats_addr).await {
        Ok(l) => {
            info!(addr = %stats_addr, "[SUCCESS] HTTP admin/stats listener bound");
            l
        }
        Err(err) => {
            error!(addr = %stats_addr, error = %err, "[ERROR] failed to bind HTTP admin/stats listener");
            std::process::exit(1);
        }
    };

    let frontend_listener = match runtime.frontend.as_ref() {
        Some(fe) => match TcpListener::bind(&fe.bind).await {
            Ok(l) => {
                info!(frontend = %fe.name, addr = %fe.bind, "[SUCCESS] frontend proxy listener bound");
                Some(l)
            }
            Err(err) => {
                error!(frontend = %fe.name, addr = %fe.bind, error = %err, "[ERROR] failed to bind frontend listener");
                std::process::exit(1);
            }
        },
        None => None,
    };

    let raw_proxy_listener = match tcp_proxy_addr {
        Some(ref addr) => match TcpListener::bind(addr).await {
            Ok(l) => {
                info!(addr = %addr, "[SUCCESS] optional raw TCP proxy listener bound");
                Some(l)
            }
            Err(err) => {
                error!(addr = %addr, error = %err, "[ERROR] failed to bind optional TCP proxy listener");
                std::process::exit(1);
            }
        },
        None => None,
    };

    let balancer = Arc::new(RalbBalancer::with_options(
        runtime.ralb,
        csv_logger,
        frontend_name,
        frontend_bind,
        backend_name,
        &runtime.backend.servers,
    ));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Spawn active HTTP health checkers (`healthcheck GET /course` + `check inter/rise/fall`).
    let check_handles = spawn_health_checkers(
        runtime.backend.servers.clone(),
        runtime.backend.healthcheck.clone(),
        runtime.timeouts.connect_ms,
        Arc::clone(&balancer),
        shutdown_rx.clone(),
    );

    // Spawn stale-node sweeper so silent exporter nodes are marked unhealthy promptly.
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
        runtime.stats,
        shutdown_rx.clone(),
    ));

    let frontend_handle = match (frontend_listener, runtime.frontend) {
        (Some(listener), Some(fe)) => {
            let proxy_cfg = HttpProxyConfig {
                frontend: fe,
                backend: runtime.backend,
                timeouts: runtime.timeouts,
            };
            Some(tokio::spawn(run_http_proxy(
                listener,
                proxy_cfg,
                Arc::clone(&balancer),
                shutdown_rx.clone(),
            )))
        }
        _ => None,
    };

    let raw_proxy_handle = raw_proxy_listener.map(|listener| {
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
    if let Some(h) = frontend_handle {
        let _ = h.await;
    }
    if let Some(h) = raw_proxy_handle {
        let _ = h.await;
    }
    for h in check_handles {
        let _ = h.await;
    }

    info!("[SUCCESS] ralb-lb stopped cleanly");
}
