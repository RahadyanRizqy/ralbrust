use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use ralb_common::{
    calc_node_stats, calc_score_and_weights, select_least_busy, select_weighted, validate_weights,
    ActiveRates, BackendServerConfig, NodeComputedStats, NodeMetrics, NodeRank, RalbConfig,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::csv_logger::{CsvMetricRow, CsvMetricsLogger};

/// Atomic traffic counters for frontend or backend servers (zero-lock hot path).
#[derive(Default, Debug)]
pub struct TrafficCounters {
    pub sessions_cur: AtomicU64,
    pub sessions_max: AtomicU64,
    pub sessions_total: AtomicU64,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
}

impl TrafficCounters {
    pub fn on_session_start(&self) {
        let cur = self.sessions_cur.fetch_add(1, Ordering::Relaxed) + 1;
        self.sessions_total.fetch_add(1, Ordering::Relaxed);
        let mut prev_max = self.sessions_max.load(Ordering::Relaxed);
        while cur > prev_max {
            match self.sessions_max.compare_exchange_weak(
                prev_max,
                cur,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => prev_max = actual,
            }
        }
    }

    pub fn on_session_end(&self, bytes_in: u64, bytes_out: u64) {
        let mut cur = self.sessions_cur.load(Ordering::Relaxed);
        while cur > 0 {
            match self.sessions_cur.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        self.bytes_in.fetch_add(bytes_in, Ordering::Relaxed);
        self.bytes_out.fetch_add(bytes_out, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> TrafficSnapshot {
        TrafficSnapshot {
            sessions_cur: self.sessions_cur.load(Ordering::Relaxed),
            sessions_max: self.sessions_max.load(Ordering::Relaxed),
            sessions_total: self.sessions_total.load(Ordering::Relaxed),
            bytes_in: self.bytes_in.load(Ordering::Relaxed),
            bytes_out: self.bytes_out.load(Ordering::Relaxed),
        }
    }
}

/// Immutable snapshot of traffic counters for JSON & Stats UI rendering.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrafficSnapshot {
    pub sessions_cur: u64,
    pub sessions_max: u64,
    pub sessions_total: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

/// Response payload for `GET /health` and the Stats UI process summary.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HealthResponse {
    pub status: String,
    pub pid: u32,
    pub uptime_secs: u64,
    pub mode: String,
    pub total_weight: u32,
    pub net_iface_rate: f64,
    pub nodes: usize,
    pub connected: usize,
    pub healthy: usize,
    pub ingest_count: u64,
    pub update_count: u64,
    pub selected_node: Option<String>,
    pub frontend_name: String,
    pub frontend_bind: Option<String>,
    pub backend_name: String,
    pub frontend_traffic: TrafficSnapshot,
}

/// Response element for `GET /stats` & `/api/stats` (score & weight only, no priority field).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NodeStatsResponse {
    pub node_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cookie: Option<String>,
    pub cpu_usage: f64,
    pub mem_usage: f64,
    pub max_mem: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub score: Option<f64>,
    pub weight: u32,
    pub rx_rate: f64,
    pub tx_rate: f64,
    pub bw_usage: f64,
    pub healthy: bool,
    pub check_status: String,
    pub last_seen: i64,
    pub traffic: TrafficSnapshot,
}

/// Response payload for `GET /select` and internal proxy routing.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SelectedNode {
    pub node_id: String,
    pub score: f64,
    pub weight: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cookie: Option<String>,
}

#[derive(Clone, Debug)]
struct NodeEntry {
    addr: Option<String>,
    cookie: Option<String>,
    http_check_enabled: bool,
    http_check_ok: bool,
    check_status: String,
    last_metrics: Option<NodeMetrics>,
    last_received: Option<Instant>,
    last_computed: Option<NodeComputedStats>,
    exporter_connected: bool,
    exporter_ever_connected: bool,
    healthy: bool,
    traffic: Arc<TrafficCounters>,
}

impl NodeEntry {
    fn new(addr: Option<String>, cookie: Option<String>, http_check_enabled: bool) -> Self {
        Self {
            addr,
            cookie,
            http_check_enabled,
            http_check_ok: !http_check_enabled,
            check_status: if http_check_enabled {
                "INI".to_string()
            } else {
                "-".to_string()
            },
            last_metrics: None,
            last_received: None,
            last_computed: None,
            exporter_connected: false,
            exporter_ever_connected: false,
            healthy: false,
            traffic: Arc::new(TrafficCounters::default()),
        }
    }

    fn recompute_health(&mut self) {
        if self.http_check_enabled {
            // If HTTP check is enabled, HTTP check must be OK; if an exporter is also
            // active for this node, it must not have disconnected/gone stale.
            let exporter_ok = !self.exporter_ever_connected || self.exporter_connected;
            self.healthy = self.http_check_ok && exporter_ok;
        } else {
            self.healthy = self.exporter_connected || self.last_metrics.is_some();
        }
    }
}

struct BalancerState {
    nodes: HashMap<String, NodeEntry>,
    node_order: Vec<String>,
    last_valid_rates: HashMap<String, ActiveRates>,
    active_weights: HashMap<String, u32>,
    ranks: Vec<NodeRank>,
    ingest_count: u64,
    update_count: u64,
}

/// Thread-safe RALB state engine coordinating:
/// - Binary metrics ingested from `ralb-exporter`
/// - Active HTTP health checks (`option httpchk`)
/// - Sticky cookie lookup (`cookie SERVERID insert indirect nocache`)
/// - Direct score-proportional RALB weights (`lowest score = high load`, no `priority`)
/// - Lock-free frontend & per-server HTTP traffic counters
pub struct RalbBalancer {
    config: RalbConfig,
    frontend_name: String,
    frontend_bind: Option<String>,
    backend_name: String,
    started_at: Instant,
    frontend_traffic: Arc<TrafficCounters>,
    state: RwLock<BalancerState>,
    selection_counter: AtomicU64,
    csv_logger: Option<Arc<CsvMetricsLogger>>,
}

impl RalbBalancer {
    pub fn new(config: RalbConfig) -> Self {
        Self::with_options(config, None, "myfrontend".to_string(), None, "web_servers".to_string(), &[])
    }

    pub fn with_csv_logger(config: RalbConfig, csv_logger: Option<Arc<CsvMetricsLogger>>) -> Self {
        Self::with_options(
            config,
            csv_logger,
            "myfrontend".to_string(),
            None,
            "web_servers".to_string(),
            &[],
        )
    }

    pub fn with_options(
        config: RalbConfig,
        csv_logger: Option<Arc<CsvMetricsLogger>>,
        frontend_name: String,
        frontend_bind: Option<String>,
        backend_name: String,
        backend_servers: &[BackendServerConfig],
    ) -> Self {
        let mut nodes = HashMap::new();
        let mut node_order = Vec::new();

        if !backend_servers.is_empty() {
            for srv in backend_servers {
                node_order.push(srv.name.clone());
                nodes.insert(
                    srv.name.clone(),
                    NodeEntry::new(Some(srv.addr.clone()), srv.cookie.clone(), srv.check),
                );
            }
        } else {
            for child in &config.child_nodes {
                node_order.push(child.node_id.clone());
                nodes.insert(
                    child.node_id.clone(),
                    NodeEntry::new(Some(child.addr.clone()), None, false),
                );
            }
        }

        let balancer = Self {
            config,
            frontend_name,
            frontend_bind,
            backend_name,
            started_at: Instant::now(),
            frontend_traffic: Arc::new(TrafficCounters::default()),
            state: RwLock::new(BalancerState {
                nodes,
                node_order,
                last_valid_rates: HashMap::new(),
                active_weights: HashMap::new(),
                ranks: Vec::new(),
                ingest_count: 0,
                update_count: 0,
            }),
            selection_counter: AtomicU64::new(0),
            csv_logger,
        };

        {
            let mut state = balancer.state.write().expect("balancer RwLock poisoned");
            balancer.recalculate_locked(&mut state);
        }

        balancer
    }

    pub fn config(&self) -> &RalbConfig {
        &self.config
    }

    pub fn frontend_traffic(&self) -> Arc<TrafficCounters> {
        Arc::clone(&self.frontend_traffic)
    }

    pub fn server_traffic(&self, node_id: &str) -> Option<Arc<TrafficCounters>> {
        let state = self.state.read().expect("balancer RwLock poisoned");
        state.nodes.get(node_id).map(|e| Arc::clone(&e.traffic))
    }

    /// Updates active HTTP health check status for a backend server.
    pub fn update_http_check(&self, node_id: &str, ok: bool, status_text: String) {
        let mut state = self.state.write().expect("balancer RwLock poisoned");
        let changed = if let Some(entry) = state.nodes.get_mut(node_id) {
            let prev_healthy = entry.healthy;
            entry.http_check_ok = ok;
            entry.check_status = status_text;
            entry.recompute_health();
            prev_healthy != entry.healthy
        } else {
            false
        };

        if changed {
            if !ok {
                state.active_weights.remove(node_id);
            }
            self.recalculate_locked(&mut state);
        }
    }

    /// Processes an incoming [`NodeMetrics`] frame from a child exporter,
    /// recalculates RALB scores and score-proportional weights, and updates active
    /// weights when STRICT/LOOSE validation passes.
    pub fn ingest_metrics(&self, metrics: NodeMetrics) {
        let now = Instant::now();
        let mut state = self.state.write().expect("balancer RwLock poisoned");
        state.ingest_count = state.ingest_count.saturating_add(1);

        let configured_addr = self
            .config
            .get_child(&metrics.node_id)
            .map(|c| c.addr.clone());

        let (prev_metrics, delta_secs) = match state.nodes.get(&metrics.node_id) {
            Some(entry) => {
                let delta = entry
                    .last_received
                    .map(|prev_inst| now.duration_since(prev_inst).as_secs_f64())
                    .filter(|d| *d > 0.0)
                    .or_else(|| {
                        entry.last_metrics.as_ref().and_then(|pm| {
                            let diff = metrics.timestamp - pm.timestamp;
                            (diff > 0).then_some(diff as f64)
                        })
                    })
                    .unwrap_or(self.config.scrape_interval_ms as f64 / 1000.0);
                (entry.last_metrics.clone(), delta)
            }
            None => (None, self.config.scrape_interval_ms as f64 / 1000.0),
        };

        let computed = calc_node_stats(
            &metrics,
            prev_metrics.as_ref(),
            delta_secs,
            self.config.net_iface_rate,
            &mut state.last_valid_rates,
        );

        let node_id = metrics.node_id.clone();
        if !state.nodes.contains_key(&node_id) {
            state.node_order.push(node_id.clone());
        }

        let entry = state
            .nodes
            .entry(node_id)
            .or_insert_with(|| NodeEntry::new(configured_addr, None, false));

        entry.last_metrics = Some(metrics);
        entry.last_received = Some(now);
        entry.last_computed = Some(computed);
        entry.exporter_connected = true;
        entry.exporter_ever_connected = true;
        entry.recompute_health();

        self.recalculate_locked(&mut state);
    }

    /// Marks a child node as disconnected & unhealthy when its persistent TCP
    /// connection drops, and recalculates weights among remaining healthy nodes.
    pub fn on_node_disconnected(&self, node_id: &str) {
        let mut state = self.state.write().expect("balancer RwLock poisoned");
        if let Some(entry) = state.nodes.get_mut(node_id) {
            entry.exporter_connected = false;
            entry.healthy = false;
        }
        state.active_weights.remove(node_id);
        self.recalculate_locked(&mut state);
    }

    /// Marks any exporter-backed node silent for longer than `stale_timeout_secs`
    /// as unhealthy and updates weights.
    pub fn sweep_stale_nodes(&self) {
        if self.config.stale_timeout_secs <= 0 {
            return;
        }
        let max_age = Duration::from_secs(self.config.stale_timeout_secs as u64);
        let now = Instant::now();

        let mut state = self.state.write().expect("balancer RwLock poisoned");
        let mut stale_ids = Vec::new();

        for (id, entry) in &mut state.nodes {
            if entry.exporter_ever_connected && entry.exporter_connected {
                let is_stale = entry
                    .last_received
                    .map(|t| now.duration_since(t) > max_age)
                    .unwrap_or(true);
                if is_stale {
                    entry.exporter_connected = false;
                    entry.healthy = false;
                    stale_ids.push(id.clone());
                }
            }
        }

        if !stale_ids.is_empty() {
            for id in &stale_ids {
                state.active_weights.remove(id);
                warn!(node_id = %id, "[WARN] marked node unhealthy due to stale metrics");
            }
            self.recalculate_locked(&mut state);
        }
    }

    /// Looks up a healthy server pinned to the given sticky cookie value (e.g. `s1`).
    /// Returns `None` if no server matches or if the pinned server is currently DOWN.
    pub fn select_by_cookie(&self, cookie_val: &str) -> Option<SelectedNode> {
        let state = self.state.read().expect("balancer RwLock poisoned");
        let (node_id, entry) = state.nodes.iter().find(|(_, e)| {
            e.healthy && e.cookie.as_deref() == Some(cookie_val)
        })?;

        let (score, weight) = state
            .ranks
            .iter()
            .find(|r| r.node_id == *node_id)
            .map(|r| (r.score, r.weight))
            .unwrap_or((0.0, 1));

        Some(SelectedNode {
            node_id: node_id.clone(),
            score,
            weight,
            addr: entry.addr.clone(),
            cookie: entry.cookie.clone(),
        })
    }

    /// Selects a healthy node according to RALB, optionally excluding a failed node
    /// during automatic failover retry.
    pub fn select_node_excluding(
        &self,
        weighted: bool,
        exclude_node_id: Option<&str>,
    ) -> Option<SelectedNode> {
        let state = self.state.read().expect("balancer RwLock poisoned");
        let candidates: Vec<NodeRank> = match exclude_node_id {
            Some(excluded) => state
                .ranks
                .iter()
                .filter(|r| r.healthy && r.node_id != excluded)
                .cloned()
                .collect(),
            None => state.ranks.clone(),
        };

        let chosen = if weighted {
            let ticket = self.selection_counter.fetch_add(1, Ordering::Relaxed);
            select_weighted(&candidates, ticket)
        } else {
            select_least_busy(&candidates)
        }?;

        let entry = state.nodes.get(&chosen.node_id);
        Some(SelectedNode {
            node_id: chosen.node_id.clone(),
            score: chosen.score,
            weight: chosen.weight,
            addr: entry.and_then(|e| e.addr.clone()),
            cookie: entry.and_then(|e| e.cookie.clone()),
        })
    }

    /// Selects the target child node according to RALB.
    pub fn select_node(&self, weighted: bool) -> Option<SelectedNode> {
        self.select_node_excluding(weighted, None)
    }

    /// Returns a snapshot suitable for `GET /health` and the Stats UI header.
    pub fn health_snapshot(&self) -> HealthResponse {
        let state = self.state.read().expect("balancer RwLock poisoned");
        let nodes = state.nodes.len();
        let connected = state.nodes.values().filter(|n| n.exporter_connected).count();
        let healthy = state.nodes.values().filter(|n| n.healthy).count();
        let selected_node = select_least_busy(&state.ranks).map(|r| r.node_id.clone());

        HealthResponse {
            status: "ok".to_string(),
            pid: std::process::id(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            mode: if self.config.strict_mode {
                "STRICT".to_string()
            } else {
                "LOOSE".to_string()
            },
            total_weight: self.config.total_weight,
            net_iface_rate: self.config.net_iface_rate,
            nodes,
            connected,
            healthy,
            ingest_count: state.ingest_count,
            update_count: state.update_count,
            selected_node,
            frontend_name: self.frontend_name.clone(),
            frontend_bind: self.frontend_bind.clone(),
            backend_name: self.backend_name.clone(),
            frontend_traffic: self.frontend_traffic.snapshot(),
        }
    }

    /// Returns per-node statistics suitable for `GET /stats` and the Stats UI table.
    pub fn stats_snapshot(&self) -> Vec<NodeStatsResponse> {
        let state = self.state.read().expect("balancer RwLock poisoned");
        let mut out = Vec::with_capacity(state.nodes.len());
        let mut emitted = std::collections::HashSet::with_capacity(state.nodes.len());

        // Healthy nodes first, ordered by RALB score descending (highest score = least busy).
        for rank in &state.ranks {
            emitted.insert(rank.node_id.clone());
            let entry = state.nodes.get(&rank.node_id);
            let has_metrics = entry.and_then(|e| e.last_metrics.as_ref()).is_some();
            out.push(NodeStatsResponse {
                node_id: rank.node_id.clone(),
                addr: entry.and_then(|e| e.addr.clone()),
                cookie: entry.and_then(|e| e.cookie.clone()),
                cpu_usage: rank.cpu_usage,
                mem_usage: rank.mem_usage,
                max_mem: rank.max_mem,
                rx_bytes: rank.rx_bytes,
                tx_bytes: rank.tx_bytes,
                score: has_metrics.then_some(rank.score),
                weight: rank.weight,
                rx_rate: rank.rx_rate,
                tx_rate: rank.tx_rate,
                bw_usage: rank.bw_usage,
                healthy: rank.healthy,
                check_status: entry
                    .map(|e| e.check_status.clone())
                    .unwrap_or_else(|| "-".to_string()),
                last_seen: rank.last_seen,
                traffic: entry
                    .map(|e| e.traffic.snapshot())
                    .unwrap_or_default(),
            });
        }

        // Remaining unhealthy/disconnected nodes in configured order.
        for node_id in &state.node_order {
            if emitted.contains(node_id) {
                continue;
            }
            if let Some(entry) = state.nodes.get(node_id) {
                let (last_seen, max_mem, rx_bytes, tx_bytes) = entry
                    .last_metrics
                    .as_ref()
                    .map(|m| (m.timestamp, m.max_mem, m.rx_bytes, m.tx_bytes))
                    .unwrap_or((0, 0, 0, 0));
                out.push(NodeStatsResponse {
                    node_id: node_id.clone(),
                    addr: entry.addr.clone(),
                    cookie: entry.cookie.clone(),
                    cpu_usage: 0.0,
                    mem_usage: 0.0,
                    max_mem,
                    rx_bytes,
                    tx_bytes,
                    score: None,
                    weight: 0,
                    rx_rate: 0.0,
                    tx_rate: 0.0,
                    bw_usage: 0.0,
                    healthy: false,
                    check_status: entry.check_status.clone(),
                    last_seen,
                    traffic: entry.traffic.snapshot(),
                });
            }
        }

        out
    }

    pub fn update_count(&self) -> u64 {
        self.state
            .read()
            .expect("balancer RwLock poisoned")
            .update_count
    }

    fn recalculate_locked(&self, state: &mut BalancerState) {
        let mut ralb_stats: Vec<NodeComputedStats> = Vec::new();
        let mut static_fallback: Vec<NodeRank> = Vec::new();

        for node_id in &state.node_order {
            let Some(entry) = state.nodes.get(node_id) else {
                continue;
            };
            if !entry.healthy {
                continue;
            }
            if let Some(ref computed) = entry.last_computed {
                ralb_stats.push(computed.clone());
            } else {
                // Healthy via HTTP check before exporter metrics arrive:
                // participate with neutral fallback weight 1 until RALB computes live weights.
                static_fallback.push(NodeRank {
                    node_id: node_id.clone(),
                    cpu_usage: 0.0,
                    mem_usage: 0.0,
                    max_mem: 0,
                    rx_bytes: 0,
                    tx_bytes: 0,
                    score: 0.0,
                    weight: 1,
                    rx_rate: 0.0,
                    tx_rate: 0.0,
                    bw_usage: 0.0,
                    healthy: true,
                    last_seen: 0,
                });
            }
        }

        if ralb_stats.is_empty() && static_fallback.is_empty() {
            state.ranks.clear();
            return;
        }

        let mut candidate_ranks = if !ralb_stats.is_empty() {
            let mut computed_ranks =
                calc_score_and_weights(&ralb_stats, self.config.total_weight);

            let should_update = validate_weights(
                &computed_ranks,
                &state.active_weights,
                self.config.strict_mode,
            );

            if should_update {
                state.update_count = state.update_count.saturating_add(1);
                state.active_weights.clear();
                for rank in &computed_ranks {
                    state.active_weights.insert(rank.node_id.clone(), rank.weight);
                }
                let mode = if self.config.strict_mode {
                    "STRICT"
                } else {
                    "LOOSE"
                };
                info!(
                    mode,
                    update_count = state.update_count,
                    ingest_count = state.ingest_count,
                    best_node = %computed_ranks[0].node_id,
                    best_score = format_args!("{:.4}", computed_ranks[0].score),
                    best_weight = computed_ranks[0].weight,
                    healthy_nodes = computed_ranks.len(),
                    "[SUCCESS] RALB weights updated"
                );
            } else {
                debug!(
                    ingest_count = state.ingest_count,
                    "RALB weight update skipped (anti-flapping validation)"
                );
                for rank in &mut computed_ranks {
                    if let Some(&prev_weight) = state.active_weights.get(&rank.node_id) {
                        rank.weight = prev_weight;
                    }
                }
            }

            if let Some(ref csv_logger) = self.csv_logger {
                for rank in &computed_ranks {
                    csv_logger.record(CsvMetricRow {
                        ingest_count: state.ingest_count,
                        update_count: state.update_count,
                        node_id: rank.node_id.clone(),
                        cpu_usage: rank.cpu_usage,
                        mem_usage: rank.mem_usage,
                        max_mem: rank.max_mem,
                        rx_bytes: rank.rx_bytes,
                        tx_bytes: rank.tx_bytes,
                        rx_rate: rank.rx_rate,
                        tx_rate: rank.tx_rate,
                        bw_usage: rank.bw_usage,
                        net_iface_rate: self.config.net_iface_rate,
                        score: rank.score,
                        weight: rank.weight,
                        healthy: rank.healthy,
                        unix_timestamp: rank.last_seen,
                    });
                }
            }

            computed_ranks
        } else {
            Vec::new()
        };

        candidate_ranks.extend(static_fallback);
        state.ranks = candidate_ranks;
    }
}
