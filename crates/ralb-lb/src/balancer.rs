use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use ralb_common::{
    calc_node_stats, calc_score_and_weights, select_least_busy, select_weighted, validate_weights,
    ActiveRates, NodeComputedStats, NodeMetrics, NodeRank, RalbConfig,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::csv_logger::{CsvMetricRow, CsvMetricsLogger};

/// Response payload for `GET /health` (also feeds General Process Information in the Stats UI).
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
}

/// Response element for `GET /stats` (score & weight only, no priority field).
///
/// Unhealthy/disconnected nodes serialize `score: null`, `weight: 0`, and `healthy: false`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NodeStatsResponse {
    pub node_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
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
    pub last_seen: i64,
}

/// Response payload for `GET /select` (score & weight only, no priority field).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SelectedNode {
    pub node_id: String,
    pub score: f64,
    pub weight: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
}

#[derive(Clone, Debug)]
struct NodeEntry {
    addr: Option<String>,
    last_metrics: Option<NodeMetrics>,
    last_received: Option<Instant>,
    last_computed: Option<NodeComputedStats>,
    connected: bool,
    healthy: bool,
}

impl NodeEntry {
    fn new(addr: Option<String>) -> Self {
        Self {
            addr,
            last_metrics: None,
            last_received: None,
            last_computed: None,
            connected: false,
            healthy: false,
        }
    }
}

struct BalancerState {
    nodes: HashMap<String, NodeEntry>,
    last_valid_rates: HashMap<String, ActiveRates>,
    active_weights: HashMap<String, u32>,
    ranks: Vec<NodeRank>,
    ingest_count: u64,
    update_count: u64,
}

/// Thread-safe RALB state engine that ingests binary metrics from child nodes,
/// computes availability scores (`lowest score = highest load`, `highest score = least busy`)
/// and direct score-proportional weights (without priority ranking), applies STRICT/LOOSE
/// anti-flapping validation, and selects the least-busy target node.
pub struct RalbBalancer {
    config: RalbConfig,
    started_at: Instant,
    state: RwLock<BalancerState>,
    selection_counter: AtomicU64,
    csv_logger: Option<Arc<CsvMetricsLogger>>,
}

impl RalbBalancer {
    pub fn new(config: RalbConfig) -> Self {
        Self::with_csv_logger(config, None)
    }

    pub fn with_csv_logger(config: RalbConfig, csv_logger: Option<Arc<CsvMetricsLogger>>) -> Self {
        let mut nodes = HashMap::new();
        for child in &config.child_nodes {
            nodes.insert(
                child.node_id.clone(),
                NodeEntry::new(Some(child.addr.clone())),
            );
        }

        Self {
            config,
            started_at: Instant::now(),
            state: RwLock::new(BalancerState {
                nodes,
                last_valid_rates: HashMap::new(),
                active_weights: HashMap::new(),
                ranks: Vec::new(),
                ingest_count: 0,
                update_count: 0,
            }),
            selection_counter: AtomicU64::new(0),
            csv_logger,
        }
    }

    pub fn config(&self) -> &RalbConfig {
        &self.config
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

        let entry = state
            .nodes
            .entry(metrics.node_id.clone())
            .or_insert_with(|| NodeEntry::new(configured_addr));

        entry.last_metrics = Some(metrics);
        entry.last_received = Some(now);
        entry.last_computed = Some(computed);
        entry.connected = true;
        entry.healthy = true;

        self.recalculate_locked(&mut state);
    }

    /// Marks a child node as disconnected & unhealthy when its persistent TCP
    /// connection drops, and recalculates weights among remaining healthy nodes.
    pub fn on_node_disconnected(&self, node_id: &str) {
        let mut state = self.state.write().expect("balancer RwLock poisoned");
        if let Some(entry) = state.nodes.get_mut(node_id) {
            entry.connected = false;
            entry.healthy = false;
        }
        state.active_weights.remove(node_id);
        self.recalculate_locked(&mut state);
    }

    /// Marks any node that has stopped pushing metrics for longer than
    /// `config.stale_timeout_secs` as unhealthy and updates weights.
    pub fn sweep_stale_nodes(&self) {
        if self.config.stale_timeout_secs <= 0 {
            return;
        }
        let max_age = Duration::from_secs(self.config.stale_timeout_secs as u64);
        let now = Instant::now();

        let mut state = self.state.write().expect("balancer RwLock poisoned");
        let mut stale_ids = Vec::new();

        for (id, entry) in &mut state.nodes {
            if entry.healthy {
                let is_stale = entry
                    .last_received
                    .map(|t| now.duration_since(t) > max_age)
                    .unwrap_or(true);
                if is_stale {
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

    /// Returns a snapshot suitable for `GET /health` and the Stats UI header.
    pub fn health_snapshot(&self) -> HealthResponse {
        let state = self.state.read().expect("balancer RwLock poisoned");
        let nodes = state.nodes.len();
        let connected = state.nodes.values().filter(|n| n.connected).count();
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
        }
    }

    /// Returns per-node statistics suitable for `GET /stats` and the Stats UI table.
    pub fn stats_snapshot(&self) -> Vec<NodeStatsResponse> {
        let state = self.state.read().expect("balancer RwLock poisoned");
        let mut out = Vec::with_capacity(state.nodes.len());

        // Healthy nodes first, ordered by RALB score descending (highest score = least busy).
        for rank in &state.ranks {
            let addr = state
                .nodes
                .get(&rank.node_id)
                .and_then(|e| e.addr.clone());
            out.push(NodeStatsResponse {
                node_id: rank.node_id.clone(),
                addr,
                cpu_usage: rank.cpu_usage,
                mem_usage: rank.mem_usage,
                max_mem: rank.max_mem,
                rx_bytes: rank.rx_bytes,
                tx_bytes: rank.tx_bytes,
                score: Some(rank.score),
                weight: rank.weight,
                rx_rate: rank.rx_rate,
                tx_rate: rank.tx_rate,
                bw_usage: rank.bw_usage,
                healthy: rank.healthy,
                last_seen: rank.last_seen,
            });
        }

        // Unhealthy/disconnected nodes appended deterministically by node_id.
        let mut unhealthy: Vec<(&String, &NodeEntry)> = state
            .nodes
            .iter()
            .filter(|(_, entry)| !entry.healthy)
            .collect();
        unhealthy.sort_by(|a, b| a.0.cmp(b.0));

        for (node_id, entry) in unhealthy {
            let (last_seen, max_mem, rx_bytes, tx_bytes) = entry
                .last_metrics
                .as_ref()
                .map(|m| (m.timestamp, m.max_mem, m.rx_bytes, m.tx_bytes))
                .unwrap_or((0, 0, 0, 0));
            out.push(NodeStatsResponse {
                node_id: node_id.clone(),
                addr: entry.addr.clone(),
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
                last_seen,
            });
        }

        out
    }

    /// Selects the target child node according to RALB.
    ///
    /// - `weighted == false` (default): picks the least-busy node (highest RALB score).
    /// - `weighted == true`: distributes selections proportionally using RALB weights.
    pub fn select_node(&self, weighted: bool) -> Option<SelectedNode> {
        let state = self.state.read().expect("balancer RwLock poisoned");
        let chosen = if weighted {
            let ticket = self.selection_counter.fetch_add(1, Ordering::Relaxed);
            select_weighted(&state.ranks, ticket)
        } else {
            select_least_busy(&state.ranks)
        }?;

        let addr = state
            .nodes
            .get(&chosen.node_id)
            .and_then(|e| e.addr.clone());

        Some(SelectedNode {
            node_id: chosen.node_id.clone(),
            score: chosen.score,
            weight: chosen.weight,
            addr,
        })
    }

    /// Returns total accepted weight update rounds (useful for diagnostics/tests).
    pub fn update_count(&self) -> u64 {
        self.state
            .read()
            .expect("balancer RwLock poisoned")
            .update_count
    }

    fn recalculate_locked(&self, state: &mut BalancerState) {
        let healthy_stats: Vec<NodeComputedStats> = state
            .nodes
            .values()
            .filter(|entry| entry.healthy)
            .filter_map(|entry| entry.last_computed.clone())
            .collect();

        if healthy_stats.is_empty() {
            state.ranks.clear();
            return;
        }

        let mut candidate_ranks = calc_score_and_weights(&healthy_stats, self.config.total_weight);

        let should_update = validate_weights(
            &candidate_ranks,
            &state.active_weights,
            self.config.strict_mode,
        );

        if should_update {
            state.update_count = state.update_count.saturating_add(1);
            state.active_weights.clear();
            for rank in &candidate_ranks {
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
                best_node = %candidate_ranks[0].node_id,
                best_score = format_args!("{:.4}", candidate_ranks[0].score),
                best_weight = candidate_ranks[0].weight,
                healthy_nodes = candidate_ranks.len(),
                "[SUCCESS] RALB weights updated"
            );
        } else {
            debug!(
                ingest_count = state.ingest_count,
                "RALB weight update skipped (anti-flapping validation)"
            );
            // Preserve previously validated weights while keeping live scores.
            for rank in &mut candidate_ranks {
                if let Some(&prev_weight) = state.active_weights.get(&rank.node_id) {
                    rank.weight = prev_weight;
                }
            }
        }

        if let Some(ref csv_logger) = self.csv_logger {
            for rank in &candidate_ranks {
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

        state.ranks = candidate_ranks;
    }
}
