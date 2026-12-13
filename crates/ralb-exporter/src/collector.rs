use std::time::{SystemTime, UNIX_EPOCH};

use ralb_common::NodeMetrics;
#[cfg(target_os = "linux")]
use tracing::warn;

/// Collects local host/container resource metrics (CPU ratio, memory ratio,
/// cumulative network RX/TX bytes) safely without terminating the exporter on
/// transient OS read errors.
pub struct MetricsCollector {
    node_id: String,
    last_snapshot: Option<NodeMetrics>,
    #[cfg(target_os = "linux")]
    prev_cpu: Option<CpuTicks>,
    #[cfg(not(target_os = "linux"))]
    sim_tick: u64,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
struct CpuTicks {
    busy: u64,
    total: u64,
}

impl MetricsCollector {
    pub fn new(node_id: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            last_snapshot: None,
            #[cfg(target_os = "linux")]
            prev_cpu: read_proc_stat_cpu().ok(),
            #[cfg(not(target_os = "linux"))]
            sim_tick: 0,
        }
    }

    /// Collects a fresh [`NodeMetrics`] sample.
    ///
    /// On Linux (containers and VMs), reads `/proc/stat`, cgroup v2/v1 or
    /// `/proc/meminfo`, and `/proc/net/dev`.
    /// On non-Linux hosts (e.g., Windows during local development), produces
    /// deterministic simulated metrics as specified in PRD Sections 10 & 13.
    pub fn collect(&mut self) -> NodeMetrics {
        let timestamp = unix_timestamp_secs();

        #[cfg(target_os = "linux")]
        let snapshot = self.collect_linux(timestamp);

        #[cfg(not(target_os = "linux"))]
        let snapshot = self.collect_simulated(timestamp);

        self.last_snapshot = Some(snapshot.clone());
        snapshot
    }

    #[cfg(target_os = "linux")]
    fn collect_linux(&mut self, timestamp: i64) -> NodeMetrics {
        let prev = self.last_snapshot.as_ref();

        let cpu_usage = match read_proc_stat_cpu() {
            Ok(curr) => {
                let ratio = if let Some(prev_ticks) = self.prev_cpu {
                    let total_delta = curr.total.saturating_sub(prev_ticks.total);
                    let busy_delta = curr.busy.saturating_sub(prev_ticks.busy);
                    if total_delta > 0 {
                        (busy_delta as f64 / total_delta as f64).clamp(0.0, 1.0)
                    } else {
                        prev.map(|p| p.cpu_usage).unwrap_or(0.0)
                    }
                } else {
                    0.0
                };
                self.prev_cpu = Some(curr);
                ratio
            }
            Err(err) => {
                warn!("failed to read /proc/stat: {err}; reusing previous cpu_usage");
                prev.map(|p| p.cpu_usage).unwrap_or(0.0)
            }
        };

        let (mem_usage, max_mem) = match read_linux_memory() {
            Ok(mem) => mem,
            Err(err) => {
                warn!("failed to read memory stats: {err}; reusing previous memory values");
                prev.map(|p| (p.mem_usage, p.max_mem)).unwrap_or((0.0, 0))
            }
        };

        let (rx_bytes, tx_bytes) = match read_proc_net_dev() {
            Ok(net) => net,
            Err(err) => {
                warn!("failed to read /proc/net/dev: {err}; reusing previous network counters");
                prev.map(|p| (p.rx_bytes, p.tx_bytes)).unwrap_or((0, 0))
            }
        };

        NodeMetrics {
            node_id: self.node_id.clone(),
            timestamp,
            cpu_usage,
            mem_usage,
            max_mem,
            rx_bytes,
            tx_bytes,
        }
    }

    /// Deterministic placeholder metrics for non-Linux development hosts (e.g., Windows).
    #[cfg(not(target_os = "linux"))]
    fn collect_simulated(&mut self, timestamp: i64) -> NodeMetrics {
        self.sim_tick = self.sim_tick.wrapping_add(1);

        // Derive a stable per-node offset from node_id bytes so multiple local
        // exporters produce distinguishable load profiles.
        let id_seed: u64 = self
            .node_id
            .bytes()
            .fold(0u64, |acc, b| acc.wrapping_mul(31).wrapping_add(u64::from(b)));

        let phase = ((self.sim_tick.wrapping_add(id_seed % 17)) % 20) as f64 / 20.0;
        let base_cpu = 0.15 + ((id_seed % 5) as f64) * 0.08;
        let base_mem = 0.25 + ((id_seed % 4) as f64) * 0.07;

        let cpu_usage = (base_cpu + 0.15 * (phase * std::f64::consts::TAU).sin().abs())
            .clamp(0.0, 1.0);
        let mem_usage = (base_mem + 0.05 * (phase * std::f64::consts::TAU).cos().abs())
            .clamp(0.0, 1.0);

        let max_mem: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB placeholder
        let step_rx: u64 = 250_000 + (id_seed % 5) * 100_000;
        let step_tx: u64 = 180_000 + (id_seed % 3) * 80_000;

        let (prev_rx, prev_tx) = self
            .last_snapshot
            .as_ref()
            .map(|p| (p.rx_bytes, p.tx_bytes))
            .unwrap_or((0, 0));

        NodeMetrics {
            node_id: self.node_id.clone(),
            timestamp,
            cpu_usage,
            mem_usage,
            max_mem,
            rx_bytes: prev_rx.saturating_add(step_rx),
            tx_bytes: prev_tx.saturating_add(step_tx),
        }
    }
}

fn unix_timestamp_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn read_proc_stat_cpu() -> std::io::Result<CpuTicks> {
    let content = std::fs::read_to_string("/proc/stat")?;
    let first_line = content.lines().next().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "empty /proc/stat")
    })?;

    let mut parts = first_line.split_whitespace();
    let label = parts.next().unwrap_or_default();
    if label != "cpu" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unexpected /proc/stat format",
        ));
    }

    let values: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
    if values.len() < 4 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "insufficient fields in /proc/stat",
        ));
    }

    // user, nice, system, idle, iowait, irq, softirq, steal
    let idle = values[3].saturating_add(values.get(4).copied().unwrap_or(0));
    let total: u64 = values.iter().take(8).copied().sum();
    let busy = total.saturating_sub(idle);

    Ok(CpuTicks { busy, total })
}

/// Reads memory utilization, preferring container cgroup v2/v1 limits when
/// bounded below host memory, and falling back to `/proc/meminfo` for VMs.
#[cfg(target_os = "linux")]
fn read_linux_memory() -> std::io::Result<(f64, u64)> {
    let (host_used, host_total) = read_proc_meminfo()?;

    // Try cgroup v2 first (modern Docker / containerd / LXC)
    if let (Ok(max_raw), Ok(cur_raw)) = (
        std::fs::read_to_string("/sys/fs/cgroup/memory.max"),
        std::fs::read_to_string("/sys/fs/cgroup/memory.current"),
    ) {
        let max_trimmed = max_raw.trim();
        if max_trimmed != "max" {
            if let (Ok(limit), Ok(current)) = (
                max_trimmed.parse::<u64>(),
                cur_raw.trim().parse::<u64>(),
            ) {
                if limit > 0 && limit < host_total {
                    let ratio = (current as f64 / limit as f64).clamp(0.0, 1.0);
                    return Ok((ratio, limit));
                }
            }
        }
    }

    // Try cgroup v1 fallback
    if let (Ok(max_raw), Ok(cur_raw)) = (
        std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
        std::fs::read_to_string("/sys/fs/cgroup/memory/memory.usage_in_bytes"),
    ) {
        if let (Ok(limit), Ok(current)) = (
            max_raw.trim().parse::<u64>(),
            cur_raw.trim().parse::<u64>(),
        ) {
            if limit > 0 && limit < host_total {
                let ratio = (current as f64 / limit as f64).clamp(0.0, 1.0);
                return Ok((ratio, limit));
            }
        }
    }

    let ratio = if host_total > 0 {
        (host_used as f64 / host_total as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Ok((ratio, host_total))
}

#[cfg(target_os = "linux")]
fn read_proc_meminfo() -> std::io::Result<(u64, u64)> {
    let content = std::fs::read_to_string("/proc/meminfo")?;
    let mut mem_total_kb: Option<u64> = None;
    let mut mem_available_kb: Option<u64> = None;
    let mut mem_free_kb: Option<u64> = None;

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            mem_total_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            mem_available_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemFree:") {
            mem_free_kb = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        }
    }

    let total_kb = mem_total_kb.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "missing MemTotal")
    })?;
    let avail_kb = mem_available_kb.or(mem_free_kb).unwrap_or(0);
    let used_kb = total_kb.saturating_sub(avail_kb);

    Ok((used_kb.saturating_mul(1024), total_kb.saturating_mul(1024)))
}

#[cfg(target_os = "linux")]
fn read_proc_net_dev() -> std::io::Result<(u64, u64)> {
    let content = std::fs::read_to_string("/proc/net/dev")?;
    let mut total_rx: u64 = 0;
    let mut total_tx: u64 = 0;

    for line in content.lines().skip(2) {
        let Some((iface, stats)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let cols: Vec<u64> = stats
            .split_whitespace()
            .filter_map(|v| v.parse::<u64>().ok())
            .collect();
        if cols.len() >= 9 {
            total_rx = total_rx.saturating_add(cols[0]);
            total_tx = total_tx.saturating_add(cols[8]);
        }
    }

    Ok((total_rx, total_tx))
}
