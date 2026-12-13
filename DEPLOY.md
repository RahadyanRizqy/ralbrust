# DEPLOY.md — Panduan Instalasi & Deploy RALB (`ralb-lb` & `ralb-exporter`)

> Dokumen ini dirancang sebagai panduan eksekusi yang jelas dan deterministik (untuk manusia maupun **AI Agent**) dalam membangun, mengonfigurasi, men-deploy, dan memverifikasi **Parent Load Balancer (`ralb-lb`)** serta **Child Metrics Exporter (`ralb-exporter`)** di lingkungan **Linux VM maupun Container**.

---

## 1. Gambaran Arsitektur & Matriks Jaringan

```text
Child Node 1 (VM/Container) ──[Raw TCP persisten + bincode push]──┐
Child Node 2 (VM/Container) ──[Raw TCP persisten + bincode push]──┼──> Parent Node (ralb-lb)
Child Node N (VM/Container) ──[Raw TCP persisten + bincode push]──┘      ├─ :8080  TCP binary ingest (LB_PORT)
                                                                         ├─ :8081  HTTP Admin + Stats UI (ADMIN_PORT)
                                                                         └─ :8082  TCP Reverse Proxy opsional (PROXY_PORT)
```

### Aturan Jaringan Penting
| Komponen | Arah Koneksi | Port Masuk (Inbound) | Port Keluar (Outbound) |
|---|---|---|---|
| **Parent (`ralb-lb`)** | Menerima stream metrik dari child | `LB_PORT` (default `8080/tcp`), `ADMIN_PORT` (default `8081/tcp`), opsional `PROXY_PORT` | Opsional ke backend `CHILD_NODES` (hanya jika `PROXY_PORT` aktif) |
| **Child (`ralb-exporter`)** | Push metrik berkala ke parent | **Tidak ada** (tidak perlu buka port masuk) | `<PARENT_IP>:<LB_PORT>` (TCP outbound) |

---

## 2. Build Binary (Cukup Sekali di Mesin Linux)

Rust menghasilkan **2 binary mandiri** (*standalone*), sehingga Rust/Cargo **tidak perlu** diinstal di setiap child node (cukup salin binary `ralb-exporter` selama arsitektur OS/CPU sama, misal `x86_64-unknown-linux-gnu`).

```bash
# 1. Clone repository di mesin build / parent node (Linux)
git clone https://github.com/RahadyanRizqy/ralbrust.git
cd ralbrust

# 2. (Opsional) Jalankan seluruh unit & integration test
cargo test --workspace

# 3. Build binary release teroptimasi
cargo build --release
```

Output binary:
- `target/release/ralb-lb` → deploy ke **Parent Node**
- `target/release/ralb-exporter` → deploy ke **semua Child Node**

---

## 3. Deploy Parent Node (`ralb-lb`)

### 3.1 Instalasi Binary & Direktori Kerja

```bash
sudo install -m 0755 target/release/ralb-lb /usr/local/bin/ralb-lb
sudo mkdir -p /opt/ralb
sudo cp ralb.cfg.example /opt/ralb/ralb.cfg
```

> **Mode Konfigurasi:** `ralb-lb` otomatis membaca `./ralb.cfg` (atau path dari `RALB_CONFIG=/opt/ralb/ralb.cfg`). Jika tidak ada `ralb.cfg`, `ralb-lb` fallback ke `.env` / environment variables.

### 3.2 Konfigurasi `/opt/ralb/ralb.cfg` (Struktur Blok untuk Alur RALB)

Contoh `/opt/ralb/ralb.cfg` (lengkap dengan listener biner `ralb`, HTTP Reverse Proxy + sticky cookie `SERVERID insert indirect nocache`, `healthcheck GET /course`, dan Stats UI):

```cfg
global
    logging enabled
    log_level info
    log_to_file true
    log_dir logs
    csv_logging disabled
    data_dir data
    timeout connect 5s
    timeout client  50s
    timeout server  50s

ralb
    bind 0.0.0.0:9090
    total_weight 256
    net_iface_rate 12500000
    strict_mode false
    stale_timeout 10s
    tcp_keepalive 60s

frontend http_in
    bind 0.0.0.0:80
    forward_for enabled

stats
    bind 0.0.0.0:8080
    ui enabled
    uri /stats
    refresh 2s

backend web_servers
    strategy weighted
    healthcheck GET /course
    cookie SERVERID insert indirect nocache
    server laos-1 10.0.0.201:80 cookie s1 check inter 2s rise 3 fall 2
    server laos-2 10.0.0.202:80 cookie s2 check inter 2s rise 3 fall 2
    server laos-3 10.0.0.203:80 cookie s3 check inter 2s rise 3 fall 2
    server laos-4 10.0.0.204:80 cookie s4 check inter 2s rise 3 fall 2
    server laos-5 10.0.0.205:80 cookie s5 check inter 2s rise 3 fall 2
```

*(Bobot `weight` tidak di-hardcode per server karena dihitung otomatis oleh RALB dari metrik live tiap child `ralb-exporter`.)*

**Cara kerja penjagaan sesi (session persistence):**
- User yang sudah login menerima `Set-Cookie: SERVERID=s1; Path=/; HttpOnly` (cookie aplikasi seperti `PHPSESSID` / `laravel_session` tidak disentuh/tidak hilang).
- Request berikutnya dengan `SERVERID=s1` selalu dipin ke `laos-1` selama `laos-1` sehat (`UP`), meski bobot RALB berubah dinamis untuk sesi baru.
- `indirect` menghapus hanya `SERVERID` sebelum request diteruskan ke backend; `nocache` menambah `Cache-Control: private` agar cookie tidak ter-cache proxy perantara.
- Jika VM yang dipin jatuh (`DOWN`), request otomatis failover ke VM sehat lain (dengan seluruh cookie aplikasi tetap diteruskan; jika aplikasi memakai shared session store seperti Redis/DB, login tetap bertahan saat pindah VM).

*(Alternatif tanpa `ralb.cfg`: tetap bisa memakai `/opt/ralb/.env` seperti di `.env.example`.)*

### 3.3 Referensi Lengkap Variabel Lingkungan `ralb-lb`

| Variabel | Tipe | Default | Fungsi |
|---|---|---|---|
| `LB_BIND_ADDR` | string | `0.0.0.0` | IP bind listener TCP, Admin HTTP, dan Proxy |
| `LB_PORT` | u16 | `8080` | Port TCP penerima koneksi biner dari `ralb-exporter` |
| `ADMIN_PORT` | u16 | `8081` | Port HTTP admin (`/health`, `/stats`, `/select`, dan UI jika aktif) |
| `STATS_UI_ENABLED` | bool | `false` | `true` mengaktifkan Web UI Stats (zero-JS) di `GET /` dan `GET /ui` |
| `PROXY_PORT` | u16 (opsional) | *(nonaktif)* | Jika diset, membuka TCP reverse proxy ke `addr` node terpilih |
| `CHILD_NODES` | string | *(kosong)* | Daftar pre-register `id:ip:port,id2:ip2:port2` |
| `TOTAL_WEIGHT` | u32 | `256` | Total bobot yang didistribusikan proporsional dari skor RALB |
| `NET_IFACE_RATE` | f64 | `12500000` | Kapasitas NIC dalam *bytes/sec* (`12500000` = 100 Mbps, `125000000` = 1 Gbps) |
| `STRICT_MODE` | bool | `false` | `false` (LOOSE): update jika minimal 1 bobot berubah; `true` (STRICT): semua harus berubah |
| `SCRAPE_INTERVAL_MS` | u64 | `1000` | Fallback delta waktu (ms) untuk sampel pertama |
| `STALE_TIMEOUT_SECS` | i64 | `10` | Batas detik tanpa metrik sebelum node ditandai `DOWN` (*unhealthy*) |
| `TCP_KEEPALIVE` | u64 | `60` | Interval TCP keepalive (detik) |
| `LOGGING_ENABLED` *(alias `LOGGER`)* | bool | `false` | Master switch logging (`false` = zero-overhead, tidak buat file log) |
| `LOG_LEVEL` | string | `info` | `trace`, `debug`, `info`, `warn`, `error` |
| `LOG_TO_FILE` | bool | `true` | Jika `LOGGING_ENABLED=true`, salin log non-blocking ke `<LOG_DIR>/ralb-lb_<ts>.log` |
| `LOG_DIR` | string | `logs` | Direktori file `.log` |
| `CSV_LOGGING_ENABLED` | bool | `false` | Rekam metrik & skor tiap iterasi ke `<DATA_DIR>/node_metrics_<ts>.csv` |
| `DATA_DIR` | string | `data` | Direktori file `.csv` |

### 3.4 Buka Firewall di Parent Node (contoh `ufw`)

```bash
sudo ufw allow 8080/tcp   # LB_PORT (dari jaringan child node)
sudo ufw allow 8081/tcp   # ADMIN_PORT (HTTP admin & Stats UI)
# sudo ufw allow 8082/tcp # PROXY_PORT (hanya jika diaktifkan)
```

### 3.5 Menjalankan `ralb-lb`

**Opsi A — Langsung di terminal (foreground):**
```bash
cd /opt/ralb
ralb-lb
```

**Opsi B — Sebagai service `systemd` (direkomendasikan untuk VM):**

Buat file `/etc/systemd/system/ralb-lb.service`:
```ini
[Unit]
Description=RALB Parent Load Balancer
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=/opt/ralb
EnvironmentFile=/opt/ralb/.env
ExecStart=/usr/local/bin/ralb-lb
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
```

Aktifkan & jalankan:
```bash
sudo systemctl daemon-reload
sudo systemctl enable --now ralb-lb
sudo systemctl status ralb-lb
```

---

## 4. Deploy Child Node (`ralb-exporter`)

Ulangi langkah ini pada **setiap** VM atau Container child node.

### 4.1 Kirim & Pasang Binary

Dari mesin build/parent:
```bash
scp target/release/ralb-exporter user@<CHILD_IP>:/tmp/ralb-exporter
```

Di dalam child node:
```bash
sudo install -m 0755 /tmp/ralb-exporter /usr/local/bin/ralb-exporter
rm -f /tmp/ralb-exporter
sudo mkdir -p /opt/ralb-exporter
```

### 4.2 Konfigurasi `/opt/ralb-exporter/.env`

> **PENTING untuk AI Agent:**
> - Setiap child node **wajib** memiliki `EXPORTER_NODE_ID` yang **unik** (`node-01`, `node-02`, dst.).
> - `EXPORTER_LB_ADDR` harus menunjuk ke `<IP_PARENT>:<LB_PORT>` yang dapat dijangkau dari child node.
> - Pada **Linux VM**, exporter otomatis membaca `/proc/stat`, `/proc/meminfo`, dan `/proc/net/dev`.
> - Pada **Linux Container**, exporter otomatis mendeteksi batas memori **cgroup v2** (`/sys/fs/cgroup/memory.*`) dan **cgroup v1** sebelum fallback ke `/proc/meminfo`.

Contoh `/opt/ralb-exporter/.env` (ganti `EXPORTER_NODE_ID` per node):
```env
EXPORTER_NODE_ID=node-01
EXPORTER_LB_ADDR=192.168.1.10:8080
COLLECT_INTERVAL_MS=1000
RECONNECT_DELAY_MS=1000
MAX_RECONNECT_DELAY_MS=30000
TCP_KEEPALIVE=60

# Logging (opsional)
LOGGING_ENABLED=true
LOG_LEVEL=info
LOG_TO_FILE=true
LOG_DIR=logs
```

### 4.3 Referensi Lengkap Variabel Lingkungan `ralb-exporter`

| Variabel | Tipe | Default | Fungsi |
|---|---|---|---|
| `EXPORTER_NODE_ID` | string | `node-01` | Identitas unik child node |
| `EXPORTER_LB_ADDR` | string | `127.0.0.1:8080` | Alamat `ip:port` TCP parent `ralb-lb` |
| `COLLECT_INTERVAL_MS` | u64 | `1000` | Interval koleksi & push metrik (ms, minimum `50`) |
| `RECONNECT_DELAY_MS` | u64 | `1000` | Delay awal reconnect jika koneksi ke LB putus (ms) |
| `MAX_RECONNECT_DELAY_MS` | u64 | `30000` | Batas maksimum exponential backoff reconnect (ms) |
| `TCP_KEEPALIVE` | u64 | `60` | Interval TCP keepalive (detik) |
| `LOGGING_ENABLED` *(alias `LOGGER`)* | bool | `false` | Master switch logging (`false` = senyap zero-overhead) |
| `LOG_LEVEL` | string | `info` | `trace`, `debug`, `info`, `warn`, `error` |
| `LOG_TO_FILE` | bool | `true` | Simpan log non-blocking ke `<LOG_DIR>/ralb-exporter-<id>_<ts>.log` |
| `LOG_DIR` | string | `logs` | Direktori file `.log` |

### 4.4 Menjalankan `ralb-exporter`

**Opsi A — Langsung di terminal (foreground):**
```bash
cd /opt/ralb-exporter
ralb-exporter
```

Atau tanpa file `.env` (inline env var):
```bash
EXPORTER_NODE_ID=node-01 \
EXPORTER_LB_ADDR=192.168.1.10:8080 \
COLLECT_INTERVAL_MS=1000 \
LOGGING_ENABLED=true \
ralb-exporter
```

**Opsi B — Sebagai service `systemd` (VM):**

Buat file `/etc/systemd/system/ralb-exporter.service`:
```ini
[Unit]
Description=RALB Child Node Metrics Exporter
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=/opt/ralb-exporter
EnvironmentFile=/opt/ralb-exporter/.env
ExecStart=/usr/local/bin/ralb-exporter
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
```

Aktifkan & jalankan:
```bash
sudo systemctl daemon-reload
sudo systemctl enable --now ralb-exporter
sudo systemctl status ralb-exporter
```

**Opsi C — Di dalam Container (Docker / LXC):**
- Salin binary `/usr/local/bin/ralb-exporter` ke dalam container atau mount via volume (`-v /path/to/ralb-exporter:/usr/local/bin/ralb-exporter:ro`).
- Jalankan dengan env var:
  ```bash
  docker run -d --name ralb-exp-01 \
    -e EXPORTER_NODE_ID=node-01 \
    -e EXPORTER_LB_ADDR=192.168.1.10:8080 \
    -e COLLECT_INTERVAL_MS=1000 \
    -e LOGGING_ENABLED=true \
    -v /usr/local/bin/ralb-exporter:/usr/local/bin/ralb-exporter:ro \
    debian:bookworm-slim /usr/local/bin/ralb-exporter
  ```
  *(Pastikan versi glibc container kompatibel dengan mesin build, atau build binary statis dengan target `x86_64-unknown-linux-musl`.)*

---

## 5. Checklist Verifikasi Pasca-Deploy

Jalankan perintah berikut dari Parent Node (atau mesin yang bisa mengakses `ADMIN_PORT`):

### 5.1 Cek Health & Jumlah Node Terhubung
```bash
curl -s http://<PARENT_IP>:8081/health
```
**Kriteria sukses:**
- `"status": "ok"`
- `"connected"` dan `"healthy"` sama dengan jumlah child node aktif
- `"selected_node"` berisi ID node *least busy* (bukan `null`)

### 5.2 Cek Skor RALB & Bobot Tiap Node
```bash
curl -s http://<PARENT_IP>:8081/stats
```
**Kriteria sukses:**
- Semua child node aktif tampil dengan `"healthy": true`.
- `score` berada di rentang `0.0..=3.0` (`score = 3.0 - (cpu + mem + bw)`):
  - **Skor tertinggi** = beban terendah (*least busy*) → berada di indeks pertama dengan `weight` terbesar.
  - **Skor terendah** = beban tertinggi (*most busy*) → memiliki `weight` terkecil.
- Tidak ada field `priority`.

### 5.3 Cek Seleksi Node Target
```bash
# Default: pilih node least busy (skor tertinggi)
curl -s http://<PARENT_IP>:8081/select

# Mode weighted: distribusi proporsional sesuai RALB weight
curl -s "http://<PARENT_IP>:8081/select?mode=weighted"
```
**Kriteria sukses:** HTTP `200 OK` dengan `node_id`, `score`, dan `weight` (bukan `503 Service Unavailable`).

### 5.4 Cek Web UI Stats (Jika `STATS_UI_ENABLED=true`)
- Buka di browser atau uji via `curl`:
  ```bash
  curl -I http://<PARENT_IP>:8081/
  ```
- Jika `STATS_UI_ENABLED=true` → `200 OK` (`text/html`), halaman auto-refresh tiap 2 detik (bisa dijeda lewat `/?refresh=0`).
- Jika `STATS_UI_ENABLED=false` → `404 Not Found` (sesuai konfigurasi).

### 5.5 Cek Output Log & CSV (Jika Diaktifkan)
- Jika `LOGGING_ENABLED=true` dan `LOG_TO_FILE=true`: cek `ls -la /opt/ralb/logs/` dan pastikan muncul entri `[SUCCESS] TCP exporter listener bound`, `[SUCCESS] registered exporter stream`, dan `[SUCCESS] RALB weights updated`.
- Jika `CSV_LOGGING_ENABLED=true`: cek `head -n 5 /opt/ralb/data/node_metrics_*.csv`.

---

## 6. Troubleshooting Cepat (Playbook AI Agent)

| Gejala | Penyebab Umum | Solusi |
|---|---|---|
| `ralb-exporter` log `[ERROR] failed to connect to parent LB` | `ralb-lb` belum jalan, IP/port salah, atau firewall memblokir `LB_PORT` | Cek `EXPORTER_LB_ADDR`, pastikan `ralb-lb` listen di `0.0.0.0:8080`, buka firewall `8080/tcp`. Exporter otomatis reconnect dengan backoff. |
| `GET /select` mengembalikan `503 Service Unavailable` | Belum ada child node sehat (`healthy == 0`) | Cek `GET /health` dan `GET /stats`, pastikan minimal 1 `ralb-exporter` berhasil terhubung & mengirim metrik. |
| Node berubah jadi `DOWN` (`healthy: false`) padahal exporter hidup | Jaringan terputus atau `COLLECT_INTERVAL_MS` > `STALE_TIMEOUT_SECS * 1000` | Pastikan `STALE_TIMEOUT_SECS` minimal `3x` dari `COLLECT_INTERVAL_MS` (dalam detik). |
| `GET /` mengembalikan `404 Not Found` | `STATS_UI_ENABLED` masih `false` (default) | Set `STATS_UI_ENABLED=true` di `.env` parent lalu restart `ralb-lb`. |
| Tidak ada output log di terminal / folder `logs/` kosong | `LOGGING_ENABLED` masih `false` (default) | Set `LOGGING_ENABLED=true` (dan `LOG_TO_FILE=true` untuk file log) lalu restart proses. |
| Koneksi ke `PROXY_PORT` langsung terputus | `node_id` terpilih belum punya `addr` di `CHILD_NODES` atau layanan backend di `addr` mati | Pastikan `EXPORTER_NODE_ID` cocok persis dengan `id` di `CHILD_NODES=id:ip:port` dan port backend child dapat dijangkau dari parent. |
| `GLIBC_2.xx not found` saat jalankan binary di container/VM lain | Versi glibc mesin build lebih baru dari node target | Compile di OS dengan glibc sama/lebih lama, atau compile statis memakai target `x86_64-unknown-linux-musl`. |
