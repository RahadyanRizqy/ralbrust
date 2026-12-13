use std::env;

use serde::{Deserialize, Serialize};

/// Definition of a child node (container or VM) registered in the load balancer.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ChildNode {
    pub node_id: String,
    /// Target address `"ip:port"` (used for backend forwarding / identification).
    pub addr: String,
}

/// Shared configuration for the parent load balancer (`ralb-lb`).
///
/// Resolution priority: environment variables > `.env` file > built-in defaults.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RalbConfig {
    pub scrape_interval_ms: u64,
    pub request_timeout_ms: u64,
    pub max_retries: u32,
    pub total_weight: u32,
    pub strict_mode: bool,
    pub net_iface_rate: f64,
    pub child_nodes: Vec<ChildNode>,
    pub bind_addr: String,
    pub lb_port: u16,
    pub admin_port: u16,
    /// Enable/disable the HAProxy-style HTML stats dashboard (`GET /` and `GET /ui`)
    /// on `admin_port`. When `false`, UI routes are not mounted.
    pub stats_ui_enabled: bool,
    /// Optional TCP forwarding port; when set, `ralb-lb` proxies raw TCP traffic
    /// to the selected child node's configured `addr`.
    pub proxy_port: Option<u16>,
    /// Seconds without incoming metrics before a node is marked unhealthy.
    pub stale_timeout_secs: i64,
    /// TCP keepalive idle interval in seconds.
    pub tcp_keepalive_secs: u64,
}

impl Default for RalbConfig {
    fn default() -> Self {
        Self {
            scrape_interval_ms: 1000,
            request_timeout_ms: 5000,
            max_retries: 5,
            total_weight: 256,
            strict_mode: false,
            net_iface_rate: 12_500_000.0,
            child_nodes: Vec::new(),
            bind_addr: "0.0.0.0".to_string(),
            lb_port: 8080,
            admin_port: 8081,
            stats_ui_enabled: false,
            proxy_port: None,
            stale_timeout_secs: 10,
            tcp_keepalive_secs: 60,
        }
    }
}

impl RalbConfig {
    /// Loads configuration from environment variables, reading `.env` first if present.
    /// Existing process environment variables always override `.env` entries.
    pub fn from_env() -> Self {
        let _ = dotenvy::dotenv();
        Self::from_env_vars(|key| env::var(key).ok())
    }

    /// Loads configuration using a custom lookup closure (useful for deterministic unit tests).
    pub fn from_env_vars<F>(get: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let defaults = Self::default();

        let scrape_interval_ms = parse_u64(&get, "SCRAPE_INTERVAL_MS", defaults.scrape_interval_ms);
        let request_timeout_ms = parse_u64(&get, "REQUEST_TIMEOUT_MS", defaults.request_timeout_ms);
        let max_retries = get("MAX_RETRIES")
            .or_else(|| get("MAX_RECONNECT_ATTEMPTS"))
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(defaults.max_retries);
        let total_weight = parse_u32(&get, "TOTAL_WEIGHT", defaults.total_weight);
        let strict_mode = parse_bool(&get, "STRICT_MODE", defaults.strict_mode);
        let net_iface_rate = parse_f64(&get, "NET_IFACE_RATE", defaults.net_iface_rate);
        let child_nodes = get("CHILD_NODES")
            .map(|v| parse_child_nodes(&v))
            .unwrap_or_default();
        let bind_addr = get("LB_BIND_ADDR")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(defaults.bind_addr);
        let lb_port = parse_u16(&get, "LB_PORT", defaults.lb_port);
        let admin_port = parse_u16(&get, "ADMIN_PORT", defaults.admin_port);
        let stats_ui_enabled = parse_bool(&get, "STATS_UI_ENABLED", defaults.stats_ui_enabled);
        let proxy_port = get("PROXY_PORT").and_then(|v| v.trim().parse::<u16>().ok());
        let stale_timeout_secs = parse_i64(&get, "STALE_TIMEOUT_SECS", defaults.stale_timeout_secs);
        let tcp_keepalive_secs = parse_u64(&get, "TCP_KEEPALIVE", defaults.tcp_keepalive_secs);

        Self {
            scrape_interval_ms,
            request_timeout_ms,
            max_retries,
            total_weight,
            strict_mode,
            net_iface_rate,
            child_nodes,
            bind_addr,
            lb_port,
            admin_port,
            stats_ui_enabled,
            proxy_port,
            stale_timeout_secs,
            tcp_keepalive_secs,
        }
    }

    /// Returns the socket address where `ralb-lb` listens for binary exporter connections.
    pub fn lb_listen_addr(&self) -> String {
        format!("{}:{}", self.bind_addr, self.lb_port)
    }

    /// Returns the socket address where `ralb-lb` serves lightweight HTTP admin endpoints.
    pub fn admin_listen_addr(&self) -> String {
        format!("{}:{}", self.bind_addr, self.admin_port)
    }

    /// Finds a configured child node by its `node_id`.
    pub fn get_child(&self, node_id: &str) -> Option<&ChildNode> {
        self.child_nodes.iter().find(|c| c.node_id == node_id)
    }
}

/// Configuration for the child-node metrics exporter (`ralb-exporter`).
///
/// Resolution priority: environment variables > `.env` file > built-in defaults.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ExporterConfig {
    pub node_id: String,
    pub lb_addr: String,
    pub collect_interval_ms: u64,
    pub reconnect_delay_ms: u64,
    pub max_reconnect_delay_ms: u64,
    pub tcp_keepalive_secs: u64,
}

impl Default for ExporterConfig {
    fn default() -> Self {
        Self {
            node_id: "node-01".to_string(),
            lb_addr: "127.0.0.1:8080".to_string(),
            collect_interval_ms: 1000,
            reconnect_delay_ms: 1000,
            max_reconnect_delay_ms: 30_000,
            tcp_keepalive_secs: 60,
        }
    }
}

impl ExporterConfig {
    /// Loads exporter configuration from environment variables (reading `.env` first if present).
    pub fn from_env() -> Self {
        let _ = dotenvy::dotenv();
        Self::from_env_vars(|key| env::var(key).ok())
    }

    /// Loads exporter configuration using a custom lookup closure.
    pub fn from_env_vars<F>(get: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let defaults = Self::default();
        let node_id = get("EXPORTER_NODE_ID")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(defaults.node_id);
        let lb_addr = get("EXPORTER_LB_ADDR")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(defaults.lb_addr);
        let collect_interval_ms =
            parse_u64(&get, "COLLECT_INTERVAL_MS", defaults.collect_interval_ms).max(50);
        let reconnect_delay_ms =
            parse_u64(&get, "RECONNECT_DELAY_MS", defaults.reconnect_delay_ms).max(100);
        let max_reconnect_delay_ms = parse_u64(
            &get,
            "MAX_RECONNECT_DELAY_MS",
            defaults.max_reconnect_delay_ms,
        )
        .max(reconnect_delay_ms);
        let tcp_keepalive_secs = parse_u64(&get, "TCP_KEEPALIVE", defaults.tcp_keepalive_secs);

        Self {
            node_id,
            lb_addr,
            collect_interval_ms,
            reconnect_delay_ms,
            max_reconnect_delay_ms,
            tcp_keepalive_secs,
        }
    }
}

/// Parses `CHILD_NODES` formatted as comma-separated `id:ip:port` entries.
///
/// Example: `node-01:192.168.1.11:9100,node-02:192.168.1.12:9100`
pub fn parse_child_nodes(raw: &str) -> Vec<ChildNode> {
    raw.split(',')
        .filter_map(|entry| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (id, addr) = trimmed.split_once(':')?;
            let id = id.trim();
            let addr = addr.trim();
            if id.is_empty() || addr.is_empty() {
                return None;
            }
            Some(ChildNode {
                node_id: id.to_string(),
                addr: addr.to_string(),
            })
        })
        .collect()
}

fn parse_u64<F: Fn(&str) -> Option<String>>(get: &F, key: &str, default: u64) -> u64 {
    get(key)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn parse_i64<F: Fn(&str) -> Option<String>>(get: &F, key: &str, default: i64) -> i64 {
    get(key)
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default)
}

fn parse_u32<F: Fn(&str) -> Option<String>>(get: &F, key: &str, default: u32) -> u32 {
    get(key)
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(default)
}

fn parse_u16<F: Fn(&str) -> Option<String>>(get: &F, key: &str, default: u16) -> u16 {
    get(key)
        .and_then(|v| v.trim().parse::<u16>().ok())
        .unwrap_or(default)
}

fn parse_f64<F: Fn(&str) -> Option<String>>(get: &F, key: &str, default: f64) -> f64 {
    get(key)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(default)
}

fn parse_bool<F: Fn(&str) -> Option<String>>(get: &F, key: &str, default: bool) -> bool {
    get(key)
        .and_then(|v| match v.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        })
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn parses_child_nodes_list() {
        let parsed = parse_child_nodes("node-01:192.168.1.11:9100, node-02:192.168.1.12:9100");
        assert_eq!(
            parsed,
            vec![
                ChildNode {
                    node_id: "node-01".to_string(),
                    addr: "192.168.1.11:9100".to_string(),
                },
                ChildNode {
                    node_id: "node-02".to_string(),
                    addr: "192.168.1.12:9100".to_string(),
                },
            ]
        );
    }

    #[test]
    fn loads_ralb_config_overrides_and_defaults() {
        let mut vars = HashMap::new();
        vars.insert("LB_PORT", "9090");
        vars.insert("ADMIN_PORT", "9091");
        vars.insert("TOTAL_WEIGHT", "512");
        vars.insert("STRICT_MODE", "true");
        vars.insert("NET_IFACE_RATE", "125000000");
        vars.insert("CHILD_NODES", "vm-1:10.0.0.1:8000,vm-2:10.0.0.2:8000");

        let cfg = RalbConfig::from_env_vars(|k| vars.get(k).map(|s| (*s).to_string()));
        assert_eq!(cfg.lb_port, 9090);
        assert_eq!(cfg.admin_port, 9091);
        assert_eq!(cfg.total_weight, 512);
        assert!(cfg.strict_mode);
        assert!((cfg.net_iface_rate - 125_000_000.0).abs() < f64::EPSILON);
        assert_eq!(cfg.child_nodes.len(), 2);
        assert_eq!(cfg.bind_addr, "0.0.0.0");
    }
}
