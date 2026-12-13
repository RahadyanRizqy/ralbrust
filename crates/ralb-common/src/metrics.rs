use serde::{Deserialize, Serialize};

/// Raw resource metrics pushed from a child node (`ralb-exporter`) to the
/// parent load balancer (`ralb-lb`) over a persistent raw TCP binary stream.
///
/// Field semantics match the Go reference (`reference-ralb-go/utils/types.go`):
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

/// Network throughput rates in bytes/second (maps to `utils.ActiveRates` in Go).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct ActiveRates {
    pub rx: f64,
    pub tx: f64,
}

/// Intermediate per-node computed statistics prior to cluster-wide ranking
/// (maps to `utils.VMStats` in Go).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NodeComputedStats {
    pub metrics: NodeMetrics,
    pub rates: ActiveRates,
    pub bw_usage: f64,
    pub score: f64,
}

/// Final RALB ranking & proportional weight assignment for a child node.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NodeRank {
    pub node_id: String,
    pub score: f64,
    /// 1-based rank where `1` is the least-busy node (lowest RALB score).
    pub priority: usize,
    /// Proportional weight where priority `1` receives the highest weight.
    pub weight: u32,
    pub rx_rate: f64,
    pub tx_rate: f64,
    pub bw_usage: f64,
    pub healthy: bool,
    pub last_seen: i64,
}
