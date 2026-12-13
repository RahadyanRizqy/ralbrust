use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::balancer::{HealthResponse, NodeStatsResponse};

/// Renders an ultra-lightweight, zero-JavaScript HAProxy-style Statistics Report.
///
/// Modeled after HAProxy's classic flat HTML report:
/// - Purple header + `> General process information` bar + compact color legend
/// - Frontend table (`myfrontend`) with Sessions & Bytes
/// - Backend table (`web_servers`) with per-server Sessions, Bytes, RALB CPU/Mem/BW/Score/Weight, Status & Check
/// - Pure server-side HTML + `<meta http-equiv="refresh">`, 0 bytes JS
pub fn render_stats_html(
    health: &HealthResponse,
    stats: &[NodeStatsResponse],
    stats_uri: &str,
    refresh_secs: u64,
) -> String {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut html = String::with_capacity(3072);

    let refresh_meta = if refresh_secs > 0 {
        format!(r#"<meta http-equiv="refresh" content="{refresh_secs}">"#)
    } else {
        String::new()
    };

    let uri_esc = escape_html(stats_uri);

    let _ = write!(
        html,
        r#"<!DOCTYPE html>
<html><head><meta charset="utf-8">{refresh_meta}<title>RALB Statistics Report</title>
<style>
body{{font:12px Arial,Helvetica,sans-serif;margin:10px 14px;color:#111;background:#fff}}
h1{{margin:0;font-size:18px;color:#4a3080}}
.sub{{margin:2px 0 6px;font-size:14px;font-style:italic;font-weight:bold;color:#4a3080}}
hr{{border:0;border-top:2px solid #222;margin:4px 0 8px}}
.sec{{background:#e8e8d0;color:#9e1b32;font-weight:bold;padding:3px 8px;border:1px solid #c5c5a5;margin-bottom:6px}}
.top{{display:flex;justify-content:space-between;flex-wrap:wrap;gap:10px;margin-bottom:10px}}
.info{{line-height:1.5}}
.lg{{font-size:11px;line-height:1.5;border:1px solid #bbb;padding:4px 8px;background:#fafafa}}
.sw{{display:inline-block;width:10px;height:10px;border:1px solid #666;margin-right:4px;vertical-align:middle}}
.nav{{margin:4px 0 10px;font-size:11px}}
.nav a{{margin-right:8px;color:#036}}
.tab{{display:inline-block;background:#9e143e;color:#fff;font-weight:bold;padding:2px 14px;font-size:12px}}
table{{border-collapse:collapse;width:100%;font-size:11.5px;margin-bottom:12px}}
th{{background:#20b2aa;border:1px solid #555;padding:3px 6px;text-align:center;white-space:nowrap}}
td{{border:1px solid #888;padding:3px 6px;text-align:right;white-space:nowrap}}
td.l{{text-align:left}} td.c{{text-align:center}}
tr.fe td{{background:#efefef}}
tr.best td{{background:#b8f5b8;font-weight:bold}}
tr.up td{{background:#e2ffe2}}
tr.warn td{{background:#fff4a3}}
tr.down td{{background:#ff9c9c}}
tr.be td{{background:#e8e6d5;font-weight:bold}}
</style></head><body>
<h1>RALB Load Balancer v{ver} (Rust)</h1>
<div class="sub">Statistics Report for pid {pid}</div>
<hr>
<div class="sec">&gt; General process information</div>
<div class="top">
  <div class="info">
    <b>pid</b> = {pid} | <b>uptime</b> = {up}<br>
    <b>mode</b> = {mode} | <b>total_weight</b> = {tw} | <b>net_iface_rate</b> = {iface}<br>
    <b>nodes</b> = {healthy}/{total} UP ({conn} exporter conn) | <b>ingest</b> = {ing} | <b>weight updates</b> = {upd}<br>
    <b>least busy</b> = {best}
  </div>
  <div class="lg">
    <div><span class="sw" style="background:#b8f5b8"></span>active UP (Least Busy)</div>
    <div><span class="sw" style="background:#e2ffe2"></span>active UP</div>
    <div><span class="sw" style="background:#fff4a3"></span>active UP (High Load / score &lt; 1.0)</div>
    <div><span class="sw" style="background:#ff9c9c"></span>active DOWN / Stale</div>
  </div>
</div>
<div class="nav">
  <a href="{uri_esc}?refresh={refresh_secs}">[Refresh]</a>
  <a href="{uri_esc}?refresh=2">[Auto 2s]</a>
  <a href="{uri_esc}?refresh=5">[Auto 5s]</a>
  <a href="{uri_esc}?refresh=0">[Pause]</a> |
  <a href="/health">/health</a>
  <a href="/api/stats">/api/stats</a>
  <a href="/select">/select</a>
</div>"#,
        ver = env!("CARGO_PKG_VERSION"),
        pid = health.pid,
        up = fmt_uptime(health.uptime_secs),
        mode = escape_html(&health.mode),
        tw = health.total_weight,
        iface = fmt_rate(health.net_iface_rate),
        healthy = health.healthy,
        total = health.nodes,
        conn = health.connected,
        ing = health.ingest_count,
        upd = health.update_count,
        best = health
            .selected_node
            .as_deref()
            .map(escape_html)
            .unwrap_or_else(|| "-".to_string()),
    );

    // Frontend section (matches HAProxy `frontend myfrontend`)
    let fe = &health.frontend_traffic;
    let fe_status = if health.frontend_bind.is_some() {
        "OPEN"
    } else {
        "API-ONLY"
    };
    let fe_bind_label = health
        .frontend_bind
        .as_deref()
        .map(escape_html)
        .unwrap_or_else(|| "-".to_string());

    let _ = write!(
        html,
        r#"<div class="tab">{fe_name}</div>
<table>
<thead>
  <tr><th rowspan="2">Name</th><th rowspan="2">Bind</th><th colspan="3">Sessions</th><th colspan="2">Bytes</th><th rowspan="2">Status</th></tr>
  <tr><th>Cur</th><th>Max</th><th>Total</th><th>In</th><th>Out</th></tr>
</thead>
<tbody>
  <tr class="fe"><td class="l">Frontend</td><td class="l">{fe_bind_label}</td><td>{cur}</td><td>{max}</td><td>{tot}</td><td>{bi}</td><td>{bo}</td><td class="c">{fe_status}</td></tr>
</tbody>
</table>"#,
        fe_name = escape_html(&health.frontend_name),
        cur = fe.sessions_cur,
        max = fe.sessions_max,
        tot = fe.sessions_total,
        bi = fmt_bytes(fe.bytes_in),
        bo = fmt_bytes(fe.bytes_out),
    );

    // Backend section (matches HAProxy `backend web_servers`)
    let _ = write!(
        html,
        r#"<div class="tab">{be_name}</div>
<table>
<thead>
  <tr>
    <th rowspan="2">Server</th><th rowspan="2">Cookie</th>
    <th colspan="3">Sessions</th><th colspan="2">Bytes</th>
    <th colspan="4">RALB (Score = 3 - RU)</th>
    <th rowspan="2">Weight</th><th rowspan="2">Status</th><th rowspan="2">Check</th><th rowspan="2">Last</th>
  </tr>
  <tr>
    <th>Cur</th><th>Max</th><th>Total</th><th>In</th><th>Out</th>
    <th>CPU</th><th>Mem</th><th>BW</th><th>Score</th>
  </tr>
</thead>
<tbody>"#,
        be_name = escape_html(&health.backend_name),
    );

    if stats.is_empty() {
        html.push_str(r#"<tr><td colspan="15" class="c">No backend servers configured or connected</td></tr>"#);
    } else {
        let mut tot_cur: u64 = 0;
        let mut tot_max: u64 = 0;
        let mut tot_sess: u64 = 0;
        let mut tot_in: u64 = 0;
        let mut tot_out: u64 = 0;
        let mut tot_weight: u32 = 0;

        for node in stats {
            tot_cur += node.traffic.sessions_cur;
            tot_max = tot_max.max(node.traffic.sessions_max);
            tot_sess += node.traffic.sessions_total;
            tot_in += node.traffic.bytes_in;
            tot_out += node.traffic.bytes_out;
            tot_weight = tot_weight.saturating_add(node.weight);

            let is_best =
                node.healthy && health.selected_node.as_deref() == Some(node.node_id.as_str());

            let (cls, status) = if !node.healthy {
                ("down", "DOWN")
            } else if is_best {
                ("best", "UP*")
            } else if node.score.is_some_and(|s| s < 1.0) {
                ("warn", "UP")
            } else {
                ("up", "UP")
            };

            let cookie_str = node
                .cookie
                .as_deref()
                .map(escape_html)
                .unwrap_or_else(|| "-".to_string());

            let (cpu, mem, bw, score) = if let Some(sc) = node.score {
                (
                    format!("{:.1}%", node.cpu_usage * 100.0),
                    format!("{:.1}%", node.mem_usage * 100.0),
                    format!("{:.1}%", node.bw_usage * 100.0),
                    format!("{sc:.3}"),
                )
            } else {
                (
                    "-".to_string(),
                    "-".to_string(),
                    "-".to_string(),
                    "-".to_string(),
                )
            };

            let age = if node.last_seen > 0 {
                format!("{}s", (now_secs - node.last_seen).max(0))
            } else {
                "-".to_string()
            };

            let _ = write!(
                html,
                r#"<tr class="{cls}"><td class="l">{id}</td><td class="c">{cookie_str}</td><td>{scur}</td><td>{smax}</td><td>{stot}</td><td>{bi}</td><td>{bo}</td><td>{cpu}</td><td>{mem}</td><td>{bw}</td><td>{score}</td><td>{w}</td><td class="c">{status}</td><td class="l">{chk}</td><td class="c">{age}</td></tr>"#,
                id = escape_html(&node.node_id),
                scur = node.traffic.sessions_cur,
                smax = node.traffic.sessions_max,
                stot = node.traffic.sessions_total,
                bi = fmt_bytes(node.traffic.bytes_in),
                bo = fmt_bytes(node.traffic.bytes_out),
                w = node.weight,
                chk = escape_html(&node.check_status),
            );
        }

        let _ = write!(
            html,
            r#"<tr class="be"><td class="l">Backend</td><td class="c">-</td><td>{tot_cur}</td><td>{tot_max}</td><td>{tot_sess}</td><td>{bi}</td><td>{bo}</td><td colspan="4" class="c">Lowest score = high load</td><td>{tot_weight}</td><td class="c">{up}/{all} UP</td><td class="l">-</td><td class="c">-</td></tr>"#,
            bi = fmt_bytes(tot_in),
            bo = fmt_bytes(tot_out),
            up = health.healthy,
            all = stats.len(),
        );
    }

    html.push_str("</tbody></table></body></html>");
    html
}

fn fmt_uptime(secs: u64) -> String {
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3_600;
    let m = (secs % 3_600) / 60;
    let s = secs % 60;
    format!("{d}d {h:02}h{m:02}m{s:02}s")
}

fn fmt_bytes(b: u64) -> String {
    if b == 0 {
        return "0".to_string();
    }
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = b as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{b}")
    } else {
        format!("{val:.1}{}", UNITS[idx])
    }
}

fn fmt_rate(bps: f64) -> String {
    if bps <= 0.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", fmt_bytes(bps as u64))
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
