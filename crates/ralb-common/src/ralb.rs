use std::collections::HashMap;

use crate::metrics::{ActiveRates, NodeComputedStats, NodeMetrics, NodeRank};

/// Maximum composite resource usage across the 3 normalized dimensions
/// (`cpu_usage`, `mem_usage`, `bw_usage`, each clamped to `[0.0, 1.0]`).
pub const MAX_RESOURCE_USAGE: f64 = 3.0;

/// Computes network rates (with stale-rate tolerance), bandwidth usage,
/// composite resource usage (`RU`), and the RALB availability score for a single node.
///
/// Aligned with RALB theory (Bouflous et al., 2023):
/// - `RU = clamp(cpu_usage, 0..1) + clamp(mem_usage, 0..1) + clamp(bw_usage, 0..1)`
/// - `score = 3.0 - RU = (1 - cpu_usage) + (1 - mem_usage) + (1 - bw_usage)`
///
/// Semantics:
/// - **Lowest score** (`→ 0.0`) = **highest load** (most busy)
/// - **Highest score** (`→ 3.0`) = **lowest load** (least busy)
pub fn calc_node_stats(
    current: &NodeMetrics,
    previous: Option<&NodeMetrics>,
    delta_secs: f64,
    net_iface_rate: f64,
    last_valid_rates: &mut HashMap<String, ActiveRates>,
) -> NodeComputedStats {
    let last_valid = last_valid_rates
        .get(&current.node_id)
        .copied()
        .unwrap_or_default();

    let mut rx_rate = last_valid.rx;
    let mut tx_rate = last_valid.tx;

    if let Some(prev) = previous {
        if delta_secs > 0.0 && delta_secs.is_finite() {
            if current.rx_bytes > prev.rx_bytes {
                let new_rx = (current.rx_bytes - prev.rx_bytes) as f64 / delta_secs;
                if new_rx > 0.0 && new_rx.is_finite() {
                    rx_rate = new_rx;
                }
            }
            if current.tx_bytes > prev.tx_bytes {
                let new_tx = (current.tx_bytes - prev.tx_bytes) as f64 / delta_secs;
                if new_tx > 0.0 && new_tx.is_finite() {
                    tx_rate = new_tx;
                }
            }
        }
    }

    let rates = ActiveRates {
        rx: rx_rate,
        tx: tx_rate,
    };

    if rx_rate > 0.0 || tx_rate > 0.0 {
        last_valid_rates.insert(current.node_id.clone(), rates);
    }

    let bw_usage = if net_iface_rate > 0.0 && net_iface_rate.is_finite() {
        ((rx_rate + tx_rate) / net_iface_rate).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let cpu_clamped = current.cpu_usage.clamp(0.0, 1.0);
    let mem_clamped = current.mem_usage.clamp(0.0, 1.0);
    let resource_usage = cpu_clamped + mem_clamped + bw_usage;
    let score = calc_ralb_score(cpu_clamped, mem_clamped, bw_usage);

    NodeComputedStats {
        metrics: current.clone(),
        rates,
        bw_usage,
        resource_usage,
        score,
    }
}

/// Core RALB availability score:
/// `score = (1.0 - cpu_usage) + (1.0 - mem_usage) + (1.0 - bw_usage)`
/// (equivalently `3.0 - (cpu_usage + mem_usage + bw_usage)`).
///
/// - **Lowest score** = **highest load** (most busy).
/// - **Highest score** = **lowest load** (least busy, most available capacity).
#[inline]
pub fn calc_ralb_score(cpu_usage: f64, mem_usage: f64, bw_usage: f64) -> f64 {
    let ru = cpu_usage.clamp(0.0, 1.0) + mem_usage.clamp(0.0, 1.0) + bw_usage.clamp(0.0, 1.0);
    (MAX_RESOURCE_USAGE - ru).max(0.0)
}

/// Computes RALB score-proportional weights directly from each healthy node's
/// RALB score — **without** any intermediate priority ranking.
///
/// Formula:
/// ```text
/// weight_i = round((score_i / sum(scores)) * total_weight)
/// ```
///
/// - Highest score (least busy) receives the largest weight.
/// - Lowest score (highest load) receives the smallest weight.
/// - Output is ordered descending by `score` (least busy node first).
/// - If all healthy nodes are completely saturated (`sum(scores) == 0.0`),
///   `total_weight` is split evenly as a safe fallback.
pub fn calc_score_and_weights(stats: &[NodeComputedStats], total_weight: u32) -> Vec<NodeRank> {
    if stats.is_empty() {
        return Vec::new();
    }

    let mut ordered: Vec<&NodeComputedStats> = stats.iter().collect();
    // Sort descending by score: highest score (least busy) first, lowest score (busiest) last.
    ordered.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.metrics.node_id.cmp(&b.metrics.node_id))
    });

    let total_score: f64 = ordered.iter().map(|s| s.score.max(0.0)).sum();
    let equal_fallback = if ordered.is_empty() {
        0
    } else {
        (total_weight as f64 / ordered.len() as f64).round() as u32
    };

    ordered
        .into_iter()
        .map(|item| {
            let weight = if total_score > 0.0 && total_score.is_finite() {
                ((item.score.max(0.0) / total_score) * total_weight as f64).round() as u32
            } else {
                equal_fallback
            };

            NodeRank {
                node_id: item.metrics.node_id.clone(),
                cpu_usage: item.metrics.cpu_usage,
                mem_usage: item.metrics.mem_usage,
                max_mem: item.metrics.max_mem,
                rx_bytes: item.metrics.rx_bytes,
                tx_bytes: item.metrics.tx_bytes,
                score: item.score,
                weight,
                rx_rate: item.rates.rx,
                tx_rate: item.rates.tx,
                bw_usage: item.bw_usage,
                healthy: true,
                last_seen: item.metrics.timestamp,
            }
        })
        .collect()
}

/// **STRICT mode** weight validation.
///
/// Update is valid only if **every** previously known node changed weight.
/// Nodes without prior history are skipped. Returns `false` if `current` is empty
/// or any previously tracked node has the exact same weight as the previous round.
pub fn validate_weights_strict(current: &[NodeRank], previous: &HashMap<String, u32>) -> bool {
    if current.is_empty() {
        return false;
    }

    for rank in current {
        if let Some(&prev_weight) = previous.get(&rank.node_id) {
            if rank.weight == prev_weight {
                return false;
            }
        }
    }

    true
}

/// **LOOSE mode** weight validation.
///
/// Update is valid if **at least one** node is newly seen or has a different
/// weight from the previous round. Returns `false` if all weights are identical
/// (or if `current` is empty).
pub fn validate_weights_loose(current: &[NodeRank], previous: &HashMap<String, u32>) -> bool {
    for rank in current {
        match previous.get(&rank.node_id) {
            None => return true,
            Some(&prev_weight) if rank.weight != prev_weight => return true,
            _ => {}
        }
    }
    false
}

/// Dispatches weight validation to either STRICT or LOOSE mode.
pub fn validate_weights(
    current: &[NodeRank],
    previous: &HashMap<String, u32>,
    strict_mode: bool,
) -> bool {
    if strict_mode {
        validate_weights_strict(current, previous)
    } else {
        validate_weights_loose(current, previous)
    }
}

/// Selects the least-busy healthy node — i.e., the node with the **highest RALB score**
/// (and highest weight as tie-breaker).
pub fn select_least_busy(ranks: &[NodeRank]) -> Option<&NodeRank> {
    ranks
        .iter()
        .filter(|r| r.healthy)
        .max_by(|a, b| {
            a.score
                .total_cmp(&b.score)
                .then_with(|| a.weight.cmp(&b.weight))
                .then_with(|| b.node_id.cmp(&a.node_id))
        })
}

/// Selects a healthy node proportionally according to its RALB `weight` using
/// a deterministic ticket (`ticket % sum(weights)`).
pub fn select_weighted(ranks: &[NodeRank], ticket: u64) -> Option<&NodeRank> {
    let healthy: Vec<&NodeRank> = ranks.iter().filter(|r| r.healthy).collect();
    if healthy.is_empty() {
        return None;
    }

    let total_weight: u64 = healthy.iter().map(|r| u64::from(r.weight)).sum();
    if total_weight == 0 {
        return select_least_busy(ranks);
    }

    let mut target = ticket % total_weight;
    for node in &healthy {
        let w = u64::from(node.weight);
        if target < w {
            return Some(*node);
        }
        target -= w;
    }

    healthy.first().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_metrics(id: &str, cpu: f64, mem: f64, rx: u64, tx: u64, ts: i64) -> NodeMetrics {
        NodeMetrics {
            node_id: id.to_string(),
            timestamp: ts,
            cpu_usage: cpu,
            mem_usage: mem,
            max_mem: 8 * 1024 * 1024 * 1024,
            rx_bytes: rx,
            tx_bytes: tx,
        }
    }

    #[test]
    fn computes_availability_score_and_stale_rate_fallback() {
        let mut last_valid = HashMap::new();
        let net_iface_rate = 12_500_000.0;

        let prev = mk_metrics("node-01", 0.2, 0.3, 1_000_000, 500_000, 100);
        let curr = mk_metrics("node-01", 0.25, 0.35, 2_250_000, 1_750_000, 101);

        // delta = 1.0s => rx_rate = 1_250_000, tx_rate = 1_250_000 => bw_usage = 0.2
        // RU = 0.25 + 0.35 + 0.20 = 0.80 => score = 3.0 - 0.80 = 2.20
        let stats = calc_node_stats(&curr, Some(&prev), 1.0, net_iface_rate, &mut last_valid);
        assert!((stats.rates.rx - 1_250_000.0).abs() < 1e-6);
        assert!((stats.rates.tx - 1_250_000.0).abs() < 1e-6);
        assert!((stats.bw_usage - 0.2).abs() < 1e-6);
        assert!((stats.resource_usage - 0.8).abs() < 1e-6);
        assert!((stats.score - 2.2).abs() < 1e-6);

        // Stale counters (no byte increase) must fall back to last_valid_rates
        let stale = mk_metrics("node-01", 0.25, 0.35, 2_250_000, 1_750_000, 102);
        let stale_stats =
            calc_node_stats(&stale, Some(&curr), 1.0, net_iface_rate, &mut last_valid);
        assert!((stale_stats.rates.rx - 1_250_000.0).abs() < 1e-6);
        assert!((stale_stats.rates.tx - 1_250_000.0).abs() < 1e-6);
        assert!((stale_stats.score - 2.2).abs() < 1e-6);
    }

    #[test]
    fn lowest_score_means_high_load_and_weights_scale_directly_from_score() {
        let mut last_valid = HashMap::new();
        // node-01: heavy load (RU = 1.80 -> score = 1.20, lowest score = high load)
        let m1 = mk_metrics("node-01", 0.90, 0.90, 0, 0, 1);
        // node-02: light load (RU = 0.30 -> score = 2.70, highest score = least busy)
        let m2 = mk_metrics("node-02", 0.10, 0.20, 0, 0, 1);
        // node-03: medium load (RU = 0.90 -> score = 2.10)
        let m3 = mk_metrics("node-03", 0.40, 0.50, 0, 0, 1);

        let stats = vec![
            calc_node_stats(&m1, None, 1.0, 12_500_000.0, &mut last_valid),
            calc_node_stats(&m2, None, 1.0, 12_500_000.0, &mut last_valid),
            calc_node_stats(&m3, None, 1.0, 12_500_000.0, &mut last_valid),
        ];

        let ranks = calc_score_and_weights(&stats, 256);
        assert_eq!(ranks.len(), 3);

        // Ordered by score descending: least busy (highest score) first, busiest (lowest score) last
        assert_eq!(ranks[0].node_id, "node-02");
        assert_eq!(ranks[1].node_id, "node-03");
        assert_eq!(ranks[2].node_id, "node-01");

        // Total score = 2.70 + 2.10 + 1.20 = 6.00
        // Weights: 2.70/6*256 = 115, 2.10/6*256 = 90, 1.20/6*256 = 51
        assert_eq!(ranks[0].weight, 115);
        assert_eq!(ranks[1].weight, 90);
        assert_eq!(ranks[2].weight, 51);
        assert!(ranks[0].weight > ranks[1].weight);
        assert!(ranks[1].weight > ranks[2].weight);

        let sum: u32 = ranks.iter().map(|r| r.weight).sum();
        assert!((sum as i32 - 256).abs() <= 1);

        // Least busy selection picks highest-score node (node-02)
        assert_eq!(select_least_busy(&ranks).unwrap().node_id, "node-02");
    }

    #[test]
    fn strict_and_loose_validation_work_on_weights() {
        let ranks = vec![
            NodeRank {
                node_id: "n1".into(),
                cpu_usage: 0.1,
                mem_usage: 0.2,
                max_mem: 1024,
                rx_bytes: 0,
                tx_bytes: 0,
                score: 2.7,
                weight: 160,
                rx_rate: 0.0,
                tx_rate: 0.0,
                bw_usage: 0.0,
                healthy: true,
                last_seen: 1,
            },
            NodeRank {
                node_id: "n2".into(),
                cpu_usage: 0.7,
                mem_usage: 0.7,
                max_mem: 1024,
                rx_bytes: 0,
                tx_bytes: 0,
                score: 1.6,
                weight: 96,
                rx_rate: 0.0,
                tx_rate: 0.0,
                bw_usage: 0.0,
                healthy: true,
                last_seen: 1,
            },
        ];

        // STRICT: all changed -> valid; one unchanged -> invalid
        let prev_all_diff = HashMap::from([("n1".into(), 96), ("n2".into(), 160)]);
        assert!(validate_weights_strict(&ranks, &prev_all_diff));
        let prev_one_same = HashMap::from([("n1".into(), 160), ("n2".into(), 80)]);
        assert!(!validate_weights_strict(&ranks, &prev_one_same));

        // LOOSE: all identical -> invalid; one changed -> valid
        let prev_same = HashMap::from([("n1".into(), 160), ("n2".into(), 96)]);
        assert!(!validate_weights_loose(&ranks, &prev_same));
        assert!(validate_weights_loose(&ranks, &prev_one_same));
    }

    #[test]
    fn weighted_selection_respects_weights() {
        let ranks = vec![
            NodeRank {
                node_id: "n1".into(),
                cpu_usage: 0.1,
                mem_usage: 0.1,
                max_mem: 1024,
                rx_bytes: 0,
                tx_bytes: 0,
                score: 2.8,
                weight: 3,
                rx_rate: 0.0,
                tx_rate: 0.0,
                bw_usage: 0.0,
                healthy: true,
                last_seen: 1,
            },
            NodeRank {
                node_id: "n2".into(),
                cpu_usage: 0.8,
                mem_usage: 0.8,
                max_mem: 1024,
                rx_bytes: 0,
                tx_bytes: 0,
                score: 1.4,
                weight: 1,
                rx_rate: 0.0,
                tx_rate: 0.0,
                bw_usage: 0.0,
                healthy: true,
                last_seen: 1,
            },
        ];

        assert_eq!(select_weighted(&ranks, 0).unwrap().node_id, "n1");
        assert_eq!(select_weighted(&ranks, 1).unwrap().node_id, "n1");
        assert_eq!(select_weighted(&ranks, 2).unwrap().node_id, "n1");
        assert_eq!(select_weighted(&ranks, 3).unwrap().node_id, "n2");
    }
}
