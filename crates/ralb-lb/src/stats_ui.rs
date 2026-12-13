/// Self-contained HAProxy-inspired Statistics Report HTML page served when
/// `STATS_UI_ENABLED=true`. Polls `/health` and `/stats` directly with zero
/// external CDN dependencies so it works cleanly in isolated VM/container LANs.
pub const STATS_UI_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>RALB Statistics Report</title>
<style>
  * { box-sizing: border-box; }
  body {
    font-family: Arial, Helvetica, sans-serif;
    font-size: 12px;
    color: #111;
    background: #fff;
    margin: 12px 16px;
  }
  h1 {
    margin: 0 0 4px 0;
    font-size: 20px;
    color: #4a3080;
    font-weight: bold;
  }
  .subtitle {
    margin: 0 0 8px 0;
    font-size: 16px;
    font-style: italic;
    color: #4a3080;
    font-weight: bold;
  }
  hr.top-rule {
    border: none;
    border-top: 2px solid #222;
    margin: 6px 0 10px 0;
  }
  .section-bar {
    background: #e8e8d0;
    color: #9e1b32;
    font-weight: bold;
    font-size: 13px;
    padding: 4px 8px;
    border-bottom: 1px solid #c5c5a5;
    margin-bottom: 8px;
  }
  .info-grid {
    display: flex;
    justify-content: space-between;
    align-items: flex-start;
    gap: 16px;
    flex-wrap: wrap;
    margin-bottom: 14px;
  }
  .proc-info {
    line-height: 1.55;
    font-family: Arial, Helvetica, sans-serif;
  }
  .proc-info b { color: #000; }
  .legend {
    border: 1px solid #bbb;
    background: #fafafa;
    padding: 6px 10px;
    font-size: 11px;
    line-height: 1.6;
  }
  .legend-row {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .swatch {
    display: inline-block;
    width: 12px;
    height: 12px;
    border: 1px solid #666;
  }
  .sw-best { background: #b8f5b8; }
  .sw-up   { background: #e2ffe2; }
  .sw-warn { background: #fff4a3; }
  .sw-down { background: #ff9c9c; }
  .controls {
    margin: 6px 0 12px 0;
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .controls button, .controls select {
    font-size: 11px;
    padding: 3px 8px;
    border: 1px solid #777;
    background: #f2f2f2;
    cursor: pointer;
  }
  .controls button:hover { background: #e4e4e4; }
  .px-tab {
    display: inline-block;
    background: #9e143e;
    color: #fff;
    font-weight: bold;
    padding: 3px 16px;
    font-size: 12px;
    border-top-left-radius: 2px;
    border-top-right-radius: 2px;
  }
  table.stats {
    width: 100%;
    border-collapse: collapse;
    margin-bottom: 16px;
    font-size: 11.5px;
  }
  table.stats th {
    background: #20b2aa;
    color: #000;
    font-weight: bold;
    border: 1px solid #555;
    padding: 4px 6px;
    text-align: center;
    white-space: nowrap;
  }
  table.stats td {
    border: 1px solid #888;
    padding: 4px 6px;
    text-align: right;
    white-space: nowrap;
  }
  table.stats td.left { text-align: left; }
  table.stats td.center { text-align: center; }
  tr.row-best td { background: #b8f5b8; font-weight: bold; }
  tr.row-up td   { background: #e2ffe2; }
  tr.row-warn td { background: #fff4a3; }
  tr.row-down td { background: #ff9c9c; }
  tr.row-summary td {
    background: #e8e6d5;
    font-weight: bold;
  }
  .score-bar-wrap {
    display: inline-block;
    width: 64px;
    height: 9px;
    background: #ddd;
    border: 1px solid #777;
    vertical-align: middle;
    margin-right: 5px;
  }
  .score-bar-fill {
    height: 100%;
    background: #1f8a4c;
  }
  .badge-best {
    display: inline-block;
    background: #146c2e;
    color: #fff;
    font-size: 10px;
    padding: 1px 5px;
    border-radius: 2px;
    margin-left: 4px;
  }
  .err-banner {
    display: none;
    background: #ffd6d6;
    border: 1px solid #c00;
    color: #900;
    padding: 6px 10px;
    margin-bottom: 10px;
    font-weight: bold;
  }
  .footnote {
    font-size: 11px;
    color: #555;
    margin-top: 4px;
  }
</style>
</head>
<body>
  <h1>RALB Load Balancer v0.1.0 (Rust)</h1>
  <div class="subtitle">Statistics Report for pid <span id="hdr-pid">-</span></div>
  <hr class="top-rule">

  <div id="err-banner" class="err-banner"></div>

  <div class="section-bar">&gt; General process information</div>
  <div class="info-grid">
    <div class="proc-info">
      <div><b>pid</b> = <span id="p-pid">-</span> &nbsp;|&nbsp; <b>uptime</b> = <span id="p-uptime">-</span></div>
      <div><b>mode</b> = <span id="p-mode">-</span> &nbsp;|&nbsp; <b>total_weight</b> = <span id="p-weight">-</span> &nbsp;|&nbsp; <b>net_iface_rate</b> = <span id="p-iface">-</span></div>
      <div><b>nodes</b> = <span id="p-nodes">0</span> (connected: <span id="p-conn">0</span>, healthy: <span id="p-healthy">0</span>)</div>
      <div><b>metrics ingested</b> = <span id="p-ingest">0</span> &nbsp;|&nbsp; <b>weight updates</b> = <span id="p-updates">0</span></div>
      <div><b>least busy target</b> = <span id="p-best">-</span> &nbsp;|&nbsp; <b>last refresh</b> = <span id="p-time">-</span></div>
    </div>

    <div class="legend">
      <div class="legend-row"><span class="swatch sw-best"></span> active UP (Least Busy — Highest RALB Score)</div>
      <div class="legend-row"><span class="swatch sw-up"></span> active UP (Normal Load)</div>
      <div class="legend-row"><span class="swatch sw-warn"></span> active UP (High Load — Low RALB Score &lt; 1.0)</div>
      <div class="legend-row"><span class="swatch sw-down"></span> DOWN / Disconnected / Stale</div>
      <div style="margin-top:4px;color:#444;">RALB Score = 3.0 &minus; (CPU + Mem + BW) &nbsp;|&nbsp; Lowest Score = High Load</div>
    </div>
  </div>

  <div class="controls">
    <button type="button" onclick="refreshNow()">Refresh Now</button>
    <label>Auto-refresh:
      <select id="refresh-interval" onchange="resetTimer()">
        <option value="1000" selected>1s</option>
        <option value="2000">2s</option>
        <option value="5000">5s</option>
        <option value="0">Off</option>
      </select>
    </label>
    <a href="/health" target="_blank">JSON /health</a>
    <a href="/stats" target="_blank">JSON /stats</a>
    <a href="/select" target="_blank">JSON /select</a>
  </div>

  <div class="px-tab">ralb-backend</div>
  <table class="stats">
    <thead>
      <tr>
        <th rowspan="2">Node ID</th>
        <th rowspan="2">Address</th>
        <th rowspan="2">Status</th>
        <th colspan="3">Resource Utilization</th>
        <th colspan="4">Network (Bytes / Rate)</th>
        <th colspan="2">RALB (No Priority)</th>
        <th rowspan="2">Last Seen</th>
      </tr>
      <tr>
        <th>CPU</th>
        <th>Memory</th>
        <th>Bandwidth</th>
        <th>RX Rate</th>
        <th>TX Rate</th>
        <th>RX Total</th>
        <th>TX Total</th>
        <th>Score (0..3)</th>
        <th>Weight</th>
      </tr>
    </thead>
    <tbody id="nodes-body">
      <tr><td colspan="13" class="center">Loading metrics...</td></tr>
    </tbody>
  </table>

  <div class="footnote">
    Weight is distributed directly proportional to RALB availability score: weight<sub>i</sub> = round(score<sub>i</sub> / &Sigma;score &times; total_weight).
  </div>

<script>
let timerId = null;

function fmtUptime(sec) {
  const d = Math.floor(sec / 86400);
  const h = Math.floor((sec % 86400) / 3600);
  const m = Math.floor((sec % 3600) / 60);
  const s = sec % 60;
  return `${d}d ${String(h).padStart(2,'0')}h${String(m).padStart(2,'0')}m${String(s).padStart(2,'0')}s`;
}

function fmtBytes(b) {
  if (!b || b <= 0) return '0 B';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  const i = Math.min(units.length - 1, Math.floor(Math.log(b) / Math.log(1024)));
  return (b / Math.pow(1024, i)).toFixed(i === 0 ? 0 : 2) + ' ' + units[i];
}

function fmtRate(bps) {
  return fmtBytes(bps) + '/s';
}

function fmtPct(ratio) {
  if (ratio === null || ratio === undefined) return '-';
  return (ratio * 100).toFixed(2) + '%';
}

function fmtLastSeen(ts) {
  if (!ts) return 'never';
  const age = Math.max(0, Math.floor(Date.now() / 1000) - ts);
  return age + 's ago';
}

function esc(str) {
  return String(str)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

async function refreshNow() {
  const errEl = document.getElementById('err-banner');
  try {
    const [hRes, sRes] = await Promise.all([fetch('/health'), fetch('/stats')]);
    if (!hRes.ok || !sRes.ok) throw new Error('HTTP error fetching stats');
    const health = await hRes.json();
    const stats = await sRes.json();

    errEl.style.display = 'none';
    document.getElementById('hdr-pid').textContent = health.pid;
    document.getElementById('p-pid').textContent = health.pid;
    document.getElementById('p-uptime').textContent = fmtUptime(health.uptime_secs);
    document.getElementById('p-mode').textContent = health.mode;
    document.getElementById('p-weight').textContent = health.total_weight;
    document.getElementById('p-iface').textContent = fmtRate(health.net_iface_rate);
    document.getElementById('p-nodes').textContent = health.nodes;
    document.getElementById('p-conn').textContent = health.connected;
    document.getElementById('p-healthy').textContent = health.healthy;
    document.getElementById('p-ingest').textContent = health.ingest_count;
    document.getElementById('p-updates').textContent = health.update_count;
    document.getElementById('p-best').textContent = health.selected_node || 'none';
    document.getElementById('p-time').textContent = new Date().toLocaleTimeString();

    const tbody = document.getElementById('nodes-body');
    if (!stats.length) {
      tbody.innerHTML = '<tr><td colspan="13" class="center">No child nodes connected or configured yet.</td></tr>';
      return;
    }

    let totalWeight = 0;
    let totalRx = 0;
    let totalTx = 0;
    let healthyCount = 0;
    let rowsHtml = '';

    for (const n of stats) {
      totalWeight += n.weight || 0;
      totalRx += n.rx_bytes || 0;
      totalTx += n.tx_bytes || 0;
      if (n.healthy) healthyCount++;

      const isBest = n.healthy && health.selected_node === n.node_id;
      let cls = 'row-down';
      let statusLabel = 'DOWN';
      if (n.healthy) {
        statusLabel = 'UP';
        if (isBest) cls = 'row-best';
        else if (n.score !== null && n.score < 1.0) cls = 'row-warn';
        else cls = 'row-up';
      }

      const scorePct = n.score !== null ? Math.max(0, Math.min(100, (n.score / 3.0) * 100)) : 0;
      const scoreCell = n.score !== null
        ? `<span class="score-bar-wrap"><span class="score-bar-fill" style="width:${scorePct.toFixed(1)}%"></span></span>${n.score.toFixed(4)}`
        : '-';

      rowsHtml += `<tr class="${cls}">
        <td class="left">${esc(n.node_id)}${isBest ? '<span class="badge-best">LEAST BUSY</span>' : ''}</td>
        <td class="left">${esc(n.addr || '-')}</td>
        <td class="center">${statusLabel}</td>
        <td>${n.healthy ? fmtPct(n.cpu_usage) : '-'}</td>
        <td>${n.healthy ? fmtPct(n.mem_usage) : '-'}</td>
        <td>${n.healthy ? fmtPct(n.bw_usage) : '-'}</td>
        <td>${n.healthy ? fmtRate(n.rx_rate) : '-'}</td>
        <td>${n.healthy ? fmtRate(n.tx_rate) : '-'}</td>
        <td>${fmtBytes(n.rx_bytes)}</td>
        <td>${fmtBytes(n.tx_bytes)}</td>
        <td>${scoreCell}</td>
        <td>${n.weight}</td>
        <td class="center">${fmtLastSeen(n.last_seen)}</td>
      </tr>`;
    }

    rowsHtml += `<tr class="row-summary">
      <td class="left">Backend Summary</td>
      <td class="left">${stats.length} node(s)</td>
      <td class="center">${healthyCount} UP</td>
      <td colspan="5" class="center">Target: ${esc(health.selected_node || 'none')}</td>
      <td>${fmtBytes(totalRx)}</td>
      <td>${fmtBytes(totalTx)}</td>
      <td class="center">max 3.0</td>
      <td>${totalWeight}</td>
      <td class="center">-</td>
    </tr>`;

    tbody.innerHTML = rowsHtml;
  } catch (e) {
    errEl.textContent = 'Failed to fetch RALB stats: ' + e.message;
    errEl.style.display = 'block';
  }
}

function resetTimer() {
  if (timerId) clearInterval(timerId);
  const ms = Number(document.getElementById('refresh-interval').value);
  if (ms > 0) timerId = setInterval(refreshNow, ms);
}

refreshNow();
resetTimer();
</script>
</body>
</html>
"##;
