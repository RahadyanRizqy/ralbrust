use serde::{Deserialize, Serialize};

/// Raw resource metrics pushed from a child node (`ralb-exporter`) to the
/// parent load balancer (`ralb-lb`) over a persistent raw TCP binary stream.
///
/// - `cpu_usage`: normalized CPU utilization ratio in `[0.0, 1.0]`
/// - `mem_usage`: memory utilization ratio `used_mem / max_mem` in `[0.0, 1.0]`
/// - `rx_bytes` / `tx_bytes`: cumulative network byte counters
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NodeMetrics {
    pub node_id: String,
    pub timestamp: i64,
    pub cpu_usage: f64,
    pub mem_usage: f64,
    pub max_mem: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

/// Network throughput rates in bytes/second.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct ActiveRates {
    pub rx: f64,
    pub tx: f64,
}

/// Intermediate per-node computed statistics prior to cluster-wide weight distribution.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NodeComputedStats {
    pub metrics: NodeMetrics,
    pub rates: ActiveRates,
    pub bw_usage: f64,
    /// Composite Resource Usage `RU = cpu_usage + mem_usage + bw_usage` in `[0.0, 3.0]`.
    pub resource_usage: f64,
    /// RALB availability score `3.0 - RU` in `[0.0, 3.0]`:
    /// lowest score = highest load (most busy), highest score = lowest load (least busy).
    pub score: f64,
}

/// Final RALB score & proportional weight assignment for a child node (no priority field).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NodeRank {
    pub node_id: String,
    pub cpu_usage: f64,
    pub mem_usage: f64,
    pub max_mem: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// RALB availability score in `[0.0, 3.0]`:
    /// lower score = heavier load (most busy); higher score = lighter load (least busy).
    pub score: f64,
    /// Direct proportional weight derived from `score / sum(scores) * total_weight`.
    pub weight: u32,
    pub rx_rate: f64,
    pub tx_rate: f64,
    pub bw_usage: f64,
    pub healthy: bool,
    pub last_seen: i64,
}
