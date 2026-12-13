use std::collections::HashMap;

use crate::metrics::{ActiveRates, NodeComputedStats, NodeMetrics, NodeRank};

/// Computes network rates (with stale-rate tolerance), bandwidth usage, and the
/// composite RALB resource load score for a single node.
///
/// Mirrors `funcs.CalcPreviousStats` from `reference-ralb-go/funcs/previous.go`:
/// - `rx_rate = (rx_now - rx_prev) / delta_secs`
/// - `tx_rate = (tx_now - tx_prev) / delta_secs`
/// - If there is no previous sample or computed delta <= 0, falls back to
///   `last_valid_rates`.
/// - Updates `last_valid_rates` only when `rx_rate > 0 || tx_rate > 0`.
/// - `bw_usage = (rx_rate + tx_rate) / net_iface_rate`
/// - `score = cpu_usage + mem_usage + bw_usage`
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
        (rx_rate + tx_rate) / net_iface_rate
    } else {
        0.0
    };

    let score = calc_ralb_score(current.cpu_usage, current.mem_usage, bw_usage);

    NodeComputedStats {
        metrics: current.clone(),
        rates,
        bw_usage,
        score,
    }
}

/// Core RALB composite load score:
/// `score = cpu_usage + mem_usage + bw_usage`.
///
/// Lower score means a less busy node (**least busy**).
#[inline]
pub fn calc_ralb_score(cpu_usage: f64, mem_usage: f64, bw_usage: f64) -> f64 {
    cpu_usage + mem_usage + bw_usage
}

/// Distributes `total_weight` proportionally across `n` ranks using the
/// arithmetic series `1, 2, ..., n`, sorted descending so that priority `1`
/// (least busy) receives the largest weight.
///
/// Mirrors `funcs.DistributeWeights` from `reference-ralb-go/funcs/sorting.go`:
/// ```text
/// base[i] = i + 1
/// sum = n * (n + 1) / 2
/// weight[i] = round(base[i] / sum * total_weight)
/// ```
/// Returns a map of `priority (1..=n) -> weight`.
pub fn distribute_weights(node_count: usize, total_weight: u32) -> HashMap<usize, u32> {
    let mut distributed = HashMap::with_capacity(node_count);
    if node_count == 0 {
        return distributed;
    }

    let sum = (node_count * (node_count + 1)) / 2;
    let mut weights: Vec<u32> = (1..=node_count)
        .map(|val| {
            let ratio = val as f64 / sum as f64;
            (ratio * total_weight as f64).round() as u32
        })
        .collect();

    // Sort descending so priority 1 (least busy) gets the highest weight.
    weights.sort_unstable_by(|a, b| b.cmp(a));

    for (idx, w) in weights.into_iter().enumerate() {
        distributed.insert(idx + 1, w);
    }

    distributed
}

/// Ranks healthy nodes by ascending RALB score (lowest score = priority 1) and
/// assigns proportional weights via [`distribute_weights`].
///
/// Mirrors `funcs.CalcScorePriorityWeight` from `reference-ralb-go/funcs/sorting.go`.
pub fn calc_score_priority_weight(
    stats: &[NodeComputedStats],
    total_weight: u32,
) -> Vec<NodeRank> {
    if stats.is_empty() {
        return Vec::new();
    }

    let mut ordered: Vec<&NodeComputedStats> = stats.iter().collect();
    ordered.sort_by(|a, b| {
        a.score
            .total_cmp(&b.score)
            .then_with(|| a.metrics.node_id.cmp(&b.metrics.node_id))
    });

    let weights = distribute_weights(ordered.len(), total_weight);

    ordered
        .into_iter()
        .enumerate()
        .map(|(idx, item)| {
            let priority = idx + 1;
            NodeRank {
                node_id: item.metrics.node_id.clone(),
                score: item.score,
                priority,
                weight: weights.get(&priority).copied().unwrap_or(0),
                rx_rate: item.rates.rx,
                tx_rate: item.rates.tx,
                bw_usage: item.bw_usage,
                healthy: true,
                last_seen: item.metrics.timestamp,
            }
        })
        .collect()
}

/// **STRICT mode** weight validation (`AllWeightValidation` in Go).
///
/// Update is valid only if **every** previously known node changed weight.
/// Nodes without prior history are skipped (matching Go's `!ok { continue }`).
/// Returns `false` if `current` is empty or any previously tracked node has the
/// exact same weight as the previous round.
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

/// **LOOSE mode** weight validation (`SomeWeightValidation` in Go).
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

/// Selects the least-busy healthy node (lowest RALB score / priority 1).
pub fn select_least_busy(ranks: &[NodeRank]) -> Option<&NodeRank> {
    ranks
        .iter()
        .filter(|r| r.healthy)
        .min_by(|a, b| {
            a.score
                .total_cmp(&b.score)
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| a.node_id.cmp(&b.node_id))
        })
}

/// Selects a healthy node proportionally according to its RALB `weight` using
/// a deterministic ticket (`ticket % sum(weights)`).
///
/// Useful for weighted traffic distribution or testing without an external
/// HAProxy instance, without requiring an external RNG crate.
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
    fn computes_ralb_score_and_stale_rate_fallback() {
        let mut last_valid = HashMap::new();
        let net_iface_rate = 12_500_000.0;

        let prev = mk_metrics("node-01", 0.2, 0.3, 1_000_000, 500_000, 100);
        let curr = mk_metrics("node-01", 0.25, 0.35, 2_250_000, 1_750_000, 101);

        // delta = 1.0s => rx_rate = 1_250_000, tx_rate = 1_250_000 => bw_usage = 0.2
        let stats = calc_node_stats(&curr, Some(&prev), 1.0, net_iface_rate, &mut last_valid);
        assert!((stats.rates.rx - 1_250_000.0).abs() < 1e-6);
        assert!((stats.rates.tx - 1_250_000.0).abs() < 1e-6);
        assert!((stats.bw_usage - 0.2).abs() < 1e-6);
        assert!((stats.score - 0.8).abs() < 1e-6);

        // Stale counters (no byte increase) must fall back to last_valid_rates
        let stale = mk_metrics("node-01", 0.25, 0.35, 2_250_000, 1_750_000, 102);
        let stale_stats =
            calc_node_stats(&stale, Some(&curr), 1.0, net_iface_rate, &mut last_valid);
        assert!((stale_stats.rates.rx - 1_250_000.0).abs() < 1e-6);
        assert!((stale_stats.rates.tx - 1_250_000.0).abs() < 1e-6);
        assert!((stale_stats.bw_usage - 0.2).abs() < 1e-6);
    }

    #[test]
    fn ranks_ascending_and_distributes_weights_proportionally() {
        let mut last_valid = HashMap::new();
        let m1 = mk_metrics("node-01", 0.50, 0.40, 0, 0, 1); // score 0.90
        let m2 = mk_metrics("node-02", 0.10, 0.20, 0, 0, 1); // score 0.30 (least busy)
        let m3 = mk_metrics("node-03", 0.30, 0.30, 0, 0, 1); // score 0.60

        let stats = vec![
            calc_node_stats(&m1, None, 1.0, 12_500_000.0, &mut last_valid),
            calc_node_stats(&m2, None, 1.0, 12_500_000.0, &mut last_valid),
            calc_node_stats(&m3, None, 1.0, 12_500_000.0, &mut last_valid),
        ];

        let ranks = calc_score_priority_weight(&stats, 256);
        assert_eq!(ranks.len(), 3);

        // Ascending score -> priority 1, 2, 3
        assert_eq!(ranks[0].node_id, "node-02");
        assert_eq!(ranks[0].priority, 1);
        assert_eq!(ranks[1].node_id, "node-03");
        assert_eq!(ranks[1].priority, 2);
        assert_eq!(ranks[2].node_id, "node-01");
        assert_eq!(ranks[2].priority, 3);

        // Series (1, 2, 3), sum = 6:
        // round(3/6 * 256) = 128, round(2/6 * 256) = 85, round(1/6 * 256) = 43
        assert_eq!(ranks[0].weight, 128);
        assert_eq!(ranks[1].weight, 85);
        assert_eq!(ranks[2].weight, 43);
        let sum: u32 = ranks.iter().map(|r| r.weight).sum();
        assert!((sum as i32 - 256).abs() <= 1);

        // Least busy selection picks priority 1
        assert_eq!(select_least_busy(&ranks).unwrap().node_id, "node-02");
    }

    #[test]
    fn strict_validation_requires_all_weights_to_change() {
        let ranks = vec![
            NodeRank {
                node_id: "n1".into(),
                score: 0.2,
                priority: 1,
                weight: 128,
                rx_rate: 0.0,
                tx_rate: 0.0,
                bw_usage: 0.0,
                healthy: true,
                last_seen: 1,
            },
            NodeRank {
                node_id: "n2".into(),
                score: 0.5,
                priority: 2,
                weight: 85,
                rx_rate: 0.0,
                tx_rate: 0.0,
                bw_usage: 0.0,
                healthy: true,
                last_seen: 1,
            },
        ];

        // All changed -> valid
        let prev_all_diff = HashMap::from([("n1".into(), 85), ("n2".into(), 128)]);
        assert!(validate_weights_strict(&ranks, &prev_all_diff));

        // One unchanged -> invalid
        let prev_one_same = HashMap::from([("n1".into(), 128), ("n2".into(), 43)]);
        assert!(!validate_weights_strict(&ranks, &prev_one_same));
    }

    #[test]
    fn loose_validation_requires_at_least_one_change() {
        let ranks = vec![
            NodeRank {
                node_id: "n1".into(),
                score: 0.2,
                priority: 1,
                weight: 128,
                rx_rate: 0.0,
                tx_rate: 0.0,
                bw_usage: 0.0,
                healthy: true,
                last_seen: 1,
            },
            NodeRank {
                node_id: "n2".into(),
                score: 0.5,
                priority: 2,
                weight: 85,
                rx_rate: 0.0,
                tx_rate: 0.0,
                bw_usage: 0.0,
                healthy: true,
                last_seen: 1,
            },
        ];

        // All identical -> invalid
        let prev_same = HashMap::from([("n1".into(), 128), ("n2".into(), 85)]);
        assert!(!validate_weights_loose(&ranks, &prev_same));

        // At least one changed -> valid
        let prev_one_diff = HashMap::from([("n1".into(), 128), ("n2".into(), 43)]);
        assert!(validate_weights_loose(&ranks, &prev_one_diff));

        // Unseen node -> valid
        let prev_partial = HashMap::from([("n1".into(), 128)]);
        assert!(validate_weights_loose(&ranks, &prev_partial));
    }

    #[test]
    fn weighted_selection_respects_weights() {
        let ranks = vec![
            NodeRank {
                node_id: "n1".into(),
                score: 0.1,
                priority: 1,
                weight: 3,
                rx_rate: 0.0,
                tx_rate: 0.0,
                bw_usage: 0.0,
                healthy: true,
                last_seen: 1,
            },
            NodeRank {
                node_id: "n2".into(),
                score: 0.8,
                priority: 2,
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
