use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::{ChildNode, RalbConfig};
use crate::error::{RalbError, Result};
use crate::logging::LoggingConfig;

/// Load balancing selection strategy configured under `backend`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BalanceMode {
    /// Weighted distribution directly proportional to live RALB scores.
    #[default]
    RalbWeighted,
    /// Always route new/unpinned requests to the single highest-score (least-busy) server.
    LeastBusy,
}

/// Sticky cookie persistence policy (`cookie SERVERID insert indirect nocache`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CookieConfig {
    pub name: String,
    pub insert: bool,
    pub indirect: bool,
    pub nocache: bool,
}

/// Active HTTP health check configuration (`healthcheck GET /course`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HttpCheckConfig {
    pub method: String,
    pub path: String,
}

/// HTTP proxy timeout settings (`timeout connect|client|server` under `global`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TimeoutsConfig {
    pub connect_ms: u64,
    pub client_ms: u64,
    pub server_ms: u64,
}

impl Default for TimeoutsConfig {
    fn default() -> Self {
        Self {
            connect_ms: 5_000,
            client_ms: 50_000,
            server_ms: 50_000,
        }
    }
}

/// HTTP frontend listener configuration (`frontend <name>`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FrontendConfig {
    pub name: String,
    pub bind: String,
    pub forward_for: bool,
}

/// Admin API & Stats UI configuration (`stats` section).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct StatsFrontendConfig {
    pub bind: String,
    pub enabled: bool,
    pub uri: String,
    pub refresh_secs: u64,
}

impl Default for StatsFrontendConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:8081".to_string(),
            enabled: false,
            uri: "/stats".to_string(),
            refresh_secs: 2,
        }
    }
}

/// Backend child server entry (`server laos-1 10.0.0.201:80 cookie s1 check inter 2s rise 3 fall 2`).
/// Weights are calculated dynamically by RALB from live exporter metrics.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BackendServerConfig {
    pub name: String,
    pub addr: String,
    pub check: bool,
    pub inter_ms: u64,
    pub rise: u32,
    pub fall: u32,
    pub cookie: Option<String>,
}

/// Backend pool configuration (`backend <name>`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BackendConfig {
    pub name: String,
    pub strategy: BalanceMode,
    pub healthcheck: Option<HttpCheckConfig>,
    pub cookie: Option<CookieConfig>,
    pub servers: Vec<BackendServerConfig>,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            name: "web_servers".to_string(),
            strategy: BalanceMode::RalbWeighted,
            healthcheck: None,
            cookie: None,
            servers: Vec::new(),
        }
    }
}

/// Full parsed `ralb.cfg` document structured cleanly for this RALB load balancer.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RalbCfgFile {
    pub logging: LoggingConfig,
    pub timeouts: TimeoutsConfig,
    pub ralb: RalbConfig,
    pub frontend: Option<FrontendConfig>,
    pub stats: StatsFrontendConfig,
    pub backend: BackendConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Section {
    None,
    Global,
    Ralb,
    Frontend(String),
    Stats,
    Backend(String),
}

impl RalbCfgFile {
    /// Loads and parses a `ralb.cfg` file from disk.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let content = fs::read_to_string(path.as_ref()).map_err(|e| {
            RalbError::Config(format!(
                "failed to read config file '{}': {e}",
                path.as_ref().display()
            ))
        })?;
        Self::parse(&content)
    }

    /// Parses `ralb.cfg` text into structured RALB configuration.
    pub fn parse(content: &str) -> Result<Self> {
        let mut logging = LoggingConfig::default();
        let mut timeouts = TimeoutsConfig::default();
        let mut ralb = RalbConfig::default();
        let mut frontend: Option<FrontendConfig> = None;
        let mut stats = StatsFrontendConfig::default();
        let mut backend = BackendConfig::default();
        let mut has_stats_section = false;

        let mut section = Section::None;

        for (line_idx, raw_line) in content.lines().enumerate() {
            let line_no = line_idx + 1;
            let stripped = strip_comment(raw_line).trim();
            if stripped.is_empty() {
                continue;
            }

            let tokens: Vec<&str> = stripped.split_whitespace().collect();
            if tokens.is_empty() {
                continue;
            }

            match tokens[0] {
                "global" => {
                    section = Section::Global;
                    continue;
                }
                "ralb" => {
                    section = Section::Ralb;
                    continue;
                }
                "stats" if tokens.len() == 1 => {
                    section = Section::Stats;
                    has_stats_section = true;
                    continue;
                }
                "frontend" => {
                    let name = tokens.get(1).copied().unwrap_or("http_in");
                    section = Section::Frontend(name.to_string());
                    frontend = Some(FrontendConfig {
                        name: name.to_string(),
                        bind: "0.0.0.0:80".to_string(),
                        forward_for: true,
                    });
                    continue;
                }
                "backend" => {
                    let name = tokens.get(1).copied().unwrap_or("web_servers");
                    section = Section::Backend(name.to_string());
                    backend.name = name.to_string();
                    continue;
                }
                _ => {}
            }

            match &section {
                Section::Global => {
                    parse_global_directive(&tokens, &mut logging, &mut timeouts, line_no)?;
                }
                Section::Ralb => parse_ralb_directive(&tokens, &mut ralb, line_no)?,
                Section::Stats => parse_stats_directive(&tokens, &mut stats, line_no)?,
                Section::Frontend(_) => {
                    if let Some(ref mut fe) = frontend {
                        parse_frontend_directive(&tokens, fe, line_no)?;
                    }
                }
                Section::Backend(_) => parse_backend_directive(&tokens, &mut backend, line_no)?,
                Section::None => {
                    return Err(RalbError::Config(format!(
                        "line {line_no}: directive '{}' outside any section",
                        tokens[0]
                    )));
                }
            }
        }

        if has_stats_section {
            let (host, port) = split_bind_addr(&stats.bind, "0.0.0.0", ralb.admin_port);
            if ralb.bind_addr == "0.0.0.0" && host != "0.0.0.0" {
                ralb.bind_addr = host;
            }
            ralb.admin_port = port;
            ralb.stats_ui_enabled = stats.enabled;
        } else {
            stats.bind = ralb.admin_listen_addr();
            stats.enabled = ralb.stats_ui_enabled;
        }

        if !backend.servers.is_empty() {
            ralb.child_nodes = backend
                .servers
                .iter()
                .map(|s| ChildNode {
                    node_id: s.name.clone(),
                    addr: s.addr.clone(),
                })
                .collect();
        }

        Ok(Self {
            logging,
            timeouts,
            ralb,
            frontend,
            stats,
            backend,
        })
    }
}

fn strip_comment(line: &str) -> &str {
    match line.find('#') {
        Some(idx) => &line[..idx],
        None => line,
    }
}

fn parse_global_directive(
    tokens: &[&str],
    logging: &mut LoggingConfig,
    timeouts: &mut TimeoutsConfig,
    line_no: usize,
) -> Result<()> {
    match tokens[0] {
        "logging" | "logger" => {
            if let Some(v) = tokens.get(1).and_then(|s| parse_toggle(s)) {
                logging.enabled = v;
            }
        }
        "log_level" => {
            if let Some(v) = tokens.get(1) {
                logging.level = (*v).to_string();
            }
        }
        "log_to_file" => {
            if let Some(v) = tokens.get(1).and_then(|s| parse_toggle(s)) {
                logging.log_to_file = v;
            }
        }
        "log_dir" => {
            if let Some(v) = tokens.get(1) {
                logging.log_dir = (*v).to_string();
            }
        }
        "csv_logging" => {
            if let Some(v) = tokens.get(1).and_then(|s| parse_toggle(s)) {
                logging.csv_enabled = v;
            }
        }
        "data_dir" => {
            if let Some(v) = tokens.get(1) {
                logging.data_dir = (*v).to_string();
            }
        }
        "timeout" if tokens.len() >= 3 => {
            let ms = parse_duration_ms(tokens[2]).ok_or_else(|| {
                RalbError::Config(format!(
                    "line {line_no}: invalid timeout duration '{}'",
                    tokens[2]
                ))
            })?;
            match tokens[1] {
                "connect" => timeouts.connect_ms = ms,
                "client" => timeouts.client_ms = ms,
                "server" => timeouts.server_ms = ms,
                other => {
                    return Err(RalbError::Config(format!(
                        "line {line_no}: unknown timeout target '{other}' (expected connect|client|server)"
                    )));
                }
            }
        }
        other => {
            return Err(RalbError::Config(format!(
                "line {line_no}: unknown directive '{other}' in [global]"
            )));
        }
    }
    Ok(())
}

fn parse_ralb_directive(tokens: &[&str], ralb: &mut RalbConfig, line_no: usize) -> Result<()> {
    match tokens[0] {
        "bind" => {
            let raw = tokens.get(1).ok_or_else(|| {
                RalbError::Config(format!("line {line_no}: ralb bind requires '<ip:port>'"))
            })?;
            let normalized = normalize_bind(raw);
            let (host, port) = split_bind_addr(&normalized, &ralb.bind_addr, ralb.lb_port);
            ralb.bind_addr = host;
            ralb.lb_port = port;
        }
        "total_weight" => {
            let v = tokens.get(1).ok_or_else(|| {
                RalbError::Config(format!("line {line_no}: total_weight requires an integer"))
            })?;
            ralb.total_weight = v.parse::<u32>().map_err(|_| {
                RalbError::Config(format!("line {line_no}: invalid total_weight '{v}'"))
            })?;
        }
        "net_iface_rate" => {
            let v = tokens.get(1).ok_or_else(|| {
                RalbError::Config(format!("line {line_no}: net_iface_rate requires a number"))
            })?;
            ralb.net_iface_rate = v.parse::<f64>().map_err(|_| {
                RalbError::Config(format!("line {line_no}: invalid net_iface_rate '{v}'"))
            })?;
        }
        "strict_mode" => {
            if let Some(v) = tokens.get(1).and_then(|s| parse_toggle(s)) {
                ralb.strict_mode = v;
            }
        }
        "scrape_interval" => {
            if let Some(v) = tokens.get(1).and_then(|s| parse_duration_ms(s)) {
                ralb.scrape_interval_ms = v;
            }
        }
        "stale_timeout" => {
            if let Some(v) = tokens.get(1).and_then(|s| parse_duration_secs(s)) {
                ralb.stale_timeout_secs = v as i64;
            }
        }
        "tcp_keepalive" => {
            if let Some(v) = tokens.get(1).and_then(|s| parse_duration_secs(s)) {
                ralb.tcp_keepalive_secs = v;
            }
        }
        other => {
            return Err(RalbError::Config(format!(
                "line {line_no}: unknown directive '{other}' in [ralb]"
            )));
        }
    }
    Ok(())
}

fn parse_frontend_directive(
    tokens: &[&str],
    fe: &mut FrontendConfig,
    line_no: usize,
) -> Result<()> {
    match tokens[0] {
        "bind" => {
            let raw = tokens.get(1).ok_or_else(|| {
                RalbError::Config(format!("line {line_no}: frontend bind requires '<ip:port>'"))
            })?;
            fe.bind = normalize_bind(raw);
        }
        "forward_for" => {
            if let Some(v) = tokens.get(1).and_then(|s| parse_toggle(s)) {
                fe.forward_for = v;
            }
        }
        other => {
            return Err(RalbError::Config(format!(
                "line {line_no}: unknown directive '{other}' in [frontend]"
            )));
        }
    }
    Ok(())
}

fn parse_stats_directive(
    tokens: &[&str],
    stats: &mut StatsFrontendConfig,
    line_no: usize,
) -> Result<()> {
    match tokens[0] {
        "bind" => {
            let raw = tokens.get(1).ok_or_else(|| {
                RalbError::Config(format!("line {line_no}: stats bind requires '<ip:port>'"))
            })?;
            stats.bind = normalize_bind(raw);
        }
        "ui" => {
            if let Some(v) = tokens.get(1).and_then(|s| parse_toggle(s)) {
                stats.enabled = v;
            }
        }
        "uri" => {
            if let Some(uri) = tokens.get(1) {
                stats.uri = if uri.starts_with('/') {
                    (*uri).to_string()
                } else {
                    format!("/{uri}")
                };
            }
        }
        "refresh" => {
            if let Some(dur) = tokens.get(1).and_then(|s| parse_duration_secs(s)) {
                stats.refresh_secs = dur;
            }
        }
        other => {
            return Err(RalbError::Config(format!(
                "line {line_no}: unknown directive '{other}' in [stats]"
            )));
        }
    }
    Ok(())
}

fn parse_backend_directive(
    tokens: &[&str],
    backend: &mut BackendConfig,
    line_no: usize,
) -> Result<()> {
    match tokens[0] {
        "strategy" => {
            let algo = tokens.get(1).ok_or_else(|| {
                RalbError::Config(format!(
                    "line {line_no}: strategy requires 'weighted' or 'least_busy'"
                ))
            })?;
            backend.strategy = match algo.to_ascii_lowercase().as_str() {
                "weighted" | "ralb" => BalanceMode::RalbWeighted,
                "least_busy" | "leastbusy" => BalanceMode::LeastBusy,
                other => {
                    return Err(RalbError::Config(format!(
                        "line {line_no}: unknown strategy '{other}' (expected weighted|least_busy)"
                    )));
                }
            };
        }
        "healthcheck" => {
            let (method, path) = match (tokens.get(1), tokens.get(2)) {
                (Some(m), Some(p)) => ((*m).to_string(), (*p).to_string()),
                (Some(p), None) if p.starts_with('/') => ("GET".to_string(), (*p).to_string()),
                _ => {
                    return Err(RalbError::Config(format!(
                        "line {line_no}: healthcheck requires '<METHOD> <PATH>', e.g. 'healthcheck GET /course'"
                    )));
                }
            };
            backend.healthcheck = Some(HttpCheckConfig { method, path });
        }
        "cookie" => {
            let name = tokens.get(1).ok_or_else(|| {
                RalbError::Config(format!(
                    "line {line_no}: cookie requires '<NAME> [insert] [indirect] [nocache]'"
                ))
            })?;
            let flags = &tokens[2..];
            backend.cookie = Some(CookieConfig {
                name: (*name).to_string(),
                insert: flags.contains(&"insert"),
                indirect: flags.contains(&"indirect"),
                nocache: flags.contains(&"nocache"),
            });
        }
        "server" => {
            if tokens.len() < 3 {
                return Err(RalbError::Config(format!(
                    "line {line_no}: server directive requires '<node_id> <ip:port>'"
                )));
            }
            let mut srv = BackendServerConfig {
                name: tokens[1].to_string(),
                addr: tokens[2].to_string(),
                check: false,
                inter_ms: 2_000,
                rise: 2,
                fall: 3,
                cookie: None,
            };

            let mut i = 3;
            while i < tokens.len() {
                match tokens[i] {
                    "check" => {
                        srv.check = true;
                        i += 1;
                    }
                    "inter" => {
                        if let Some(v) = tokens.get(i + 1).and_then(|s| parse_duration_ms(s)) {
                            srv.inter_ms = v.max(200);
                        }
                        i += 2;
                    }
                    "rise" => {
                        if let Some(v) = tokens.get(i + 1).and_then(|s| s.parse::<u32>().ok()) {
                            srv.rise = v.max(1);
                        }
                        i += 2;
                    }
                    "fall" => {
                        if let Some(v) = tokens.get(i + 1).and_then(|s| s.parse::<u32>().ok()) {
                            srv.fall = v.max(1);
                        }
                        i += 2;
                    }
                    "cookie" => {
                        if let Some(v) = tokens.get(i + 1) {
                            srv.cookie = Some((*v).to_string());
                        }
                        i += 2;
                    }
                    other => {
                        return Err(RalbError::Config(format!(
                            "line {line_no}: unknown server option '{other}'"
                        )));
                    }
                }
            }

            backend.servers.push(srv);
        }
        other => {
            return Err(RalbError::Config(format!(
                "line {line_no}: unknown directive '{other}' in [backend]"
            )));
        }
    }
    Ok(())
}

fn parse_toggle(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" | "enable" | "enabled" => Some(true),
        "false" | "0" | "no" | "off" | "disable" | "disabled" => Some(false),
        _ => None,
    }
}

/// Parses human durations (`5000` -> 5000ms, `2s` -> 2000ms, `500ms` -> 500ms, `1m` -> 60000ms).
pub fn parse_duration_ms(raw: &str) -> Option<u64> {
    let s = raw.trim().to_ascii_lowercase();
    if let Some(num) = s.strip_suffix("ms") {
        num.parse::<u64>().ok()
    } else if let Some(num) = s.strip_suffix('s') {
        num.parse::<u64>().ok().map(|v| v.saturating_mul(1_000))
    } else if let Some(num) = s.strip_suffix('m') {
        num.parse::<u64>().ok().map(|v| v.saturating_mul(60_000))
    } else {
        s.parse::<u64>().ok()
    }
}

fn parse_duration_secs(raw: &str) -> Option<u64> {
    let s = raw.trim().to_ascii_lowercase();
    if let Some(num) = s.strip_suffix("ms") {
        num.parse::<u64>().ok().map(|v| v / 1_000)
    } else if let Some(num) = s.strip_suffix('s') {
        num.parse::<u64>().ok()
    } else if let Some(num) = s.strip_suffix('m') {
        num.parse::<u64>().ok().map(|v| v.saturating_mul(60))
    } else {
        s.parse::<u64>().ok()
    }
}

fn normalize_bind(raw: &str) -> String {
    if let Some(port) = raw.strip_prefix("*:") {
        format!("0.0.0.0:{port}")
    } else if raw.starts_with(':') {
        format!("0.0.0.0{raw}")
    } else {
        raw.to_string()
    }
}

fn split_bind_addr(bind: &str, default_host: &str, default_port: u16) -> (String, u16) {
    let normalized = normalize_bind(bind);
    if let Some((host, port_str)) = normalized.rsplit_once(':') {
        if let Ok(port) = port_str.parse::<u16>() {
            let h = if host.is_empty() {
                default_host.to_string()
            } else {
                host.to_string()
            };
            return (h, port);
        }
    }
    (default_host.to_string(), default_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ralb_cfg_tailored_format() {
        let sample = r#"
global
    logging enabled
    log_level debug
    log_to_file true
    csv_logging disabled
    timeout connect 5s
    timeout client  50s
    timeout server  50s

ralb
    bind 0.0.0.0:9090
    total_weight 256
    net_iface_rate 12500000
    strict_mode false
    stale_timeout 10s
    tcp_keepalive 60s

frontend http_in
    bind 0.0.0.0:80
    forward_for enabled

stats
    bind 0.0.0.0:8080
    ui enabled
    uri /stats
    refresh 2s

backend web_servers
    strategy weighted
    healthcheck GET /course
    cookie SERVERID insert indirect nocache
    server laos-1 10.0.0.201:80 cookie s1 check inter 2s rise 3 fall 2
    server laos-2 10.0.0.202:80 cookie s2 check inter 2s rise 3 fall 2
"#;

        let parsed = RalbCfgFile::parse(sample).expect("parse ralb.cfg");
        assert!(parsed.logging.enabled);
        assert_eq!(parsed.logging.level, "debug");
        assert!(!parsed.logging.csv_enabled);
        assert_eq!(parsed.timeouts.connect_ms, 5_000);
        assert_eq!(parsed.timeouts.client_ms, 50_000);
        assert_eq!(parsed.timeouts.server_ms, 50_000);

        assert_eq!(parsed.ralb.lb_port, 9090);
        assert_eq!(parsed.ralb.total_weight, 256);

        let fe = parsed.frontend.expect("frontend parsed");
        assert_eq!(fe.name, "http_in");
        assert_eq!(fe.bind, "0.0.0.0:80");
        assert!(fe.forward_for);

        assert_eq!(parsed.stats.bind, "0.0.0.0:8080");
        assert!(parsed.stats.enabled);
        assert_eq!(parsed.stats.uri, "/stats");
        assert_eq!(parsed.stats.refresh_secs, 2);

        assert_eq!(parsed.backend.name, "web_servers");
        assert_eq!(parsed.backend.strategy, BalanceMode::RalbWeighted);
        assert_eq!(
            parsed.backend.healthcheck,
            Some(HttpCheckConfig {
                method: "GET".to_string(),
                path: "/course".to_string(),
            })
        );
        assert_eq!(
            parsed.backend.cookie,
            Some(CookieConfig {
                name: "SERVERID".to_string(),
                insert: true,
                indirect: true,
                nocache: true,
            })
        );
        assert_eq!(parsed.backend.servers.len(), 2);
        assert_eq!(parsed.backend.servers[0].name, "laos-1");
        assert_eq!(parsed.backend.servers[0].addr, "10.0.0.201:80");
        assert!(parsed.backend.servers[0].check);
        assert_eq!(parsed.backend.servers[0].inter_ms, 2_000);
        assert_eq!(parsed.backend.servers[0].rise, 3);
        assert_eq!(parsed.backend.servers[0].fall, 2);
        assert_eq!(parsed.backend.servers[0].cookie.as_deref(), Some("s1"));
    }
}
