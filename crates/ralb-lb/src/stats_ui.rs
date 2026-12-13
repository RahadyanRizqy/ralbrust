use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::balancer::{HealthResponse, NodeStatsResponse};

/// Renders an ultra-lightweight, zero-JavaScript HAProxy-style HTML stats page.
///
/// Uses a single server-rendered table and optional `<meta http-equiv="refresh">`
/// (default 2s; `?refresh=0` disables auto-refresh) so browser & network overhead
/// stay minimal.
pub fn render_stats_html(
    health: &HealthResponse,
    stats: &[NodeStatsResponse],
    refresh_secs: u64,
) -> String {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut html = String::with_capacity(2048);

    let refresh_meta = if refresh_secs > 0 {
        format!(r#"<meta http-equiv="refresh" content="{refresh_secs}">"#)
    } else {
        String::new()
    };

    let _ = write!(
        html,
        r#"<!DOCTYPE html>
<html><head><meta charset="utf-8">{refresh_meta}<title>RALB Stats</title>
<style>
body{{font:12px Arial,sans-serif;margin:10px;color:#111;background:#fff}}
h1{{margin:0 0 4px;font-size:16px;color:#4a3080}}
.bar{{background:#e8e8d0;padding:4px 8px;border:1px solid #ccc;margin:6px 0}}
.nav{{margin:6px 0;font-size:11px}}
.nav a{{margin-right:8px;color:#036}}
table{{border-collapse:collapse;width:100%;font-size:11.5px}}
th{{background:#20b2aa;border:1px solid #555;padding:3px 6px;text-align:center}}
td{{border:1px solid #888;padding:3px 6px;text-align:right;white-space:nowrap}}
td.l{{text-align:left}} td.c{{text-align:center}}
tr.best td{{background:#b8f5b8;font-weight:bold}}
tr.up td{{background:#e4ffe4}}
tr.warn td{{background:#fff4a3}}
tr.down td{{background:#ff9c9c}}
tr.sum td{{background:#e8e6d5;font-weight:bold}}
.lg{{margin-top:6px;font-size:11px;color:#444}}
.lg span{{display:inline-block;padding:0 5px;border:1px solid #777;margin-right:6px}}
</style></head><body>
<h1>RALB Statistics Report (pid {pid})</h1>
<div class="bar"><b>uptime</b>={up} | <b>mode</b>={mode} | <b>nodes</b>={healthy}/{total} UP ({conn} conn) | <b>total_weight</b>={tw} | <b>updates</b>={upd} | <b>best</b>={best}</div>
<div class="nav"><a href="/?refresh={refresh_secs}">[Refresh]</a><a href="/?refresh=2">[Auto 2s]</a><a href="/?refresh=5">[Auto 5s]</a><a href="/?refresh=0">[Pause]</a>|<a href="/health">/health</a><a href="/stats">/stats</a><a href="/select">/select</a></div>
<table>
<thead><tr><th>Node</th><th>Status</th><th>CPU</th><th>Mem</th><th>BW</th><th>RX/s</th><th>TX/s</th><th>Score (0..3)</th><th>Weight</th><th>Age</th></tr></thead>
<tbody>"#,
        pid = health.pid,
        up = fmt_uptime(health.uptime_secs),
        mode = escape_html(&health.mode),
        healthy = health.healthy,
        total = health.nodes,
        conn = health.connected,
        tw = health.total_weight,
        upd = health.update_count,
        best = health
            .selected_node
            .as_deref()
            .map(escape_html)
            .unwrap_or_else(|| "-".to_string()),
    );

    if stats.is_empty() {
        html.push_str(r#"<tr><td colspan="10" class="c">No nodes connected</td></tr>"#);
    } else {
        let mut weight_sum: u32 = 0;

        for node in stats {
            weight_sum = weight_sum.saturating_add(node.weight);
            let is_best =
                node.healthy && health.selected_node.as_deref() == Some(node.node_id.as_str());

            let (row_class, status) = if !node.healthy {
                ("down", "DOWN")
            } else if is_best {
                ("best", "UP*")
            } else if node.score.is_some_and(|s| s < 1.0) {
                ("warn", "UP")
            } else {
                ("up", "UP")
            };

            let age = if node.last_seen > 0 {
                format!("{}s", (now_secs - node.last_seen).max(0))
            } else {
                "-".to_string()
            };

            let score_str = node
                .score
                .map(|s| format!("{s:.4}"))
                .unwrap_or_else(|| "-".to_string());

            let (cpu, mem, bw, rx, tx) = if node.healthy {
                (
                    format!("{:.1}%", node.cpu_usage * 100.0),
                    format!("{:.1}%", node.mem_usage * 100.0),
                    format!("{:.1}%", node.bw_usage * 100.0),
                    fmt_rate(node.rx_rate),
                    fmt_rate(node.tx_rate),
                )
            } else {
                (
                    "-".to_string(),
                    "-".to_string(),
                    "-".to_string(),
                    "-".to_string(),
                    "-".to_string(),
                )
            };

            let _ = write!(
                html,
                r#"<tr class="{row_class}"><td class="l">{id}</td><td class="c">{status}</td><td>{cpu}</td><td>{mem}</td><td>{bw}</td><td>{rx}</td><td>{tx}</td><td>{score_str}</td><td>{w}</td><td class="c">{age}</td></tr>"#,
                id = escape_html(&node.node_id),
                w = node.weight,
            );
        }

        let _ = write!(
            html,
            r#"<tr class="sum"><td class="l">Total ({n})</td><td class="c">{up} UP</td><td colspan="6" class="c">RALB Score = 3.0 - (CPU + Mem + BW)</td><td>{weight_sum}</td><td class="c">-</td></tr>"#,
            n = stats.len(),
            up = health.healthy,
        );
    }

    html.push_str(
        r#"</tbody></table>
<div class="lg"><span style="background:#b8f5b8">UP* Least Busy</span><span style="background:#e4ffe4">UP</span><span style="background:#fff4a3">UP High Load (&lt;1.0)</span><span style="background:#ff9c9c">DOWN</span>Lowest score = high load.</div>
</body></html>"#,
    );

    html
}

fn fmt_uptime(secs: u64) -> String {
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3_600;
    let m = (secs % 3_600) / 60;
    let s = secs % 60;
    if d > 0 {
        format!("{d}d {h:02}h{m:02}m{s:02}s")
    } else {
        format!("{h:02}h{m:02}m{s:02}s")
    }
}

fn fmt_rate(bps: f64) -> String {
    if bps <= 0.0 {
        return "0 B".to_string();
    }
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut val = bps;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{val:.0} {}", UNITS[idx])
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}
