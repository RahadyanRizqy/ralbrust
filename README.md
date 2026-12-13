# RALB Rust Remake

Remake algoritma **Resource-Aware Least Busy (RALB)** dari implementasi Go ke **Rust**, untuk lingkungan **Container dan VM**, dengan komunikasi parent ↔ child yang dirancang untuk **delay (latensi) se-minimal mungkin** (raw TCP persistensi + serialisasi biner, bukan HTTP/JSON).

## 📋 Ringkasan

Proyek ini membangun dua komponen Rust yang saling terintegrasi dengan komunikasi rendah latensi:

| Komponen | Tempat Berjalan | Tugas Utama |
|----------|-----------------|-------------|
| **`ralb-exporter`** | Setiap child node (container / VM) | Mengumpulkan metrik resource lokal (CPU, RAM, load/antrean, jaringan) dan mengirimkannya ke parent melalui koneksi TCP persistens dalam format biner. |
| **`ralb-lb`** | Parent node | Memelihara koneksi TCP ke semua child node, menerima metrik, menghitung skor RALB, memilih node paling sedikit beban (least busy), serta menyediakan endpoint status untuk pemantauan. |

Komunikasi antar node menggunakan **raw TCP socket dengan koneksi persistens** dan **serialisasi biner (bincode)** untuk menghindari overhead HTTP header dan parsing JSON berulang, sehingga delay antar node dikecilkan maksimal.

## 🏗️ Arsitektur

```
Child Node (Container/VM)          Parent Node (Load Balancer)
+--------------------+              +-------------------+
| ralb-exporter      |              | ralb-lb           |
|                    |              |                   |
| CPU/Memory/Network | ~~Raw TCP~~> | TCP Server        |
| Metrics Exporter   |              |                   |
| (bincode format)   |              | Calculate Scores  |
|                    |              | Distribute Weights|
|                    |              | Select Least Busy |
+--------------------+              | Admin Endpoints   |
                                   +-------------------+
                                   | /health           |
                                   | /stats            |
                                   | /select           |
                                   +-------------------+
```

### Komunikasi

- **Transport Layer:** Raw TCP persisten (no HTTP, no keep-alive per request)
- **Framing:** Length-delimited (4-byte big-endian length + payload)
- **Serialisasi:** Bincode (compact binary format)
- **Pattern:** Push (exporter push metrics to LB automatically)

## 🚀 Build & Run

### Prerequisites

- Rust 1.70+
- Cargo (included with Rust)

### Build

```bash
# Type-check seluruh workspace tanpa menjalankan binary
cargo check --workspace --all-targets

# Build release mode dengan optimasi maksimal (saat siap deploy di VM/container)
cargo build --release
```

### Jalankan RALB

#### 1. Setup Environment Variables

```bash
# Copy example config
cp .env.example .env

# Edit .env sesuai kebutuhan lingkungan Anda
nano .env
```

#### 2. Exporter (Child Node)

Jalankan exporter pada setiap child node (container/VM):

```bash
# Node 01
EXPORTER_NODE_ID=node-01 \
EXPORTER_LB_ADDR=<parent-ip>:8080 \
COLLECT_INTERVAL_MS=1000 \
cargo run --release -p ralb-exporter

# Node 02
EXPORTER_NODE_ID=node-02 \
EXPORTER_LB_ADDR=<parent-ip>:8080 \
COLLECT_INTERVAL_MS=1000 \
cargo run --release -p ralb-exporter
```

#### 3. Load Balancer (Parent Node)

Jalankan load balancer pada parent node:

```bash
LB_BIND_ADDR=0.0.0.0 \
LB_PORT=8080 \
ADMIN_PORT=8081 \
TOTAL_WEIGHT=256 \
STRICT_MODE=false \
NET_IFACE_RATE=12500000 \
cargo run --release -p ralb-lb
```

### Admin Endpoints

Load balancer menyediakan endpoint HTTP ringan untuk pemantauan:

```bash
# Cek health status
curl http://localhost:8081/health

# Lihat stats semua node (JSON)
curl http://localhost:8081/stats

# Ambil node yang dipilih (least busy / skor tertinggi)
curl http://localhost:8081/select

# Buka Web UI Stats bergaya HAProxy (hanya aktif jika STATS_UI_ENABLED=true)
# http://localhost:8081/  atau  http://localhost:8081/ui
```

## 📊 Metric Format

### NodeMetrics (binary)

```
NodeMetrics {
    node_id: String,
    timestamp: i64,
    cpu_usage: f64,              // 0.0 - 1.0
    mem_usage: f64,              // mem / max_mem
    max_mem: u64,
    rx_bytes: u64,               // cumulative
    tx_bytes: u64,               // cumulative
}
```

### Response Format (`/stats`)

```json
[
    {
        "node_id": "node-02",
        "cpu_usage": 0.15,
        "mem_usage": 0.25,
        "max_mem": 4294967296,
        "rx_bytes": 102400,
        "tx_bytes": 51200,
        "score": 2.5877,
        "weight": 155,
        "rx_rate": 102400.0,
        "tx_rate": 51200.0,
        "bw_usage": 0.0123,
        "healthy": true,
        "last_seen": 1700000000
    }
]
```

## 🧪 Testing

### Unit & Integration Tests

```bash
# Verifikasi kompilasi semua unit & integration tests tanpa menjalankan binary/port
cargo check --workspace --all-targets

# Jalankan seluruh test saat lingkungan pengujian siap
cargo test --workspace
```

## 📁 Struktur Proyek

```
ralbrust/
├── Cargo.toml              # workspace root
├── .env.example            # contoh variabel lingkungan
├── .gitignore
├── README.md
├── PRD.md                  # Product Requirement Document
├── crates/
│   ├── ralb-common/        # tipe data, konfigurasi, logging, utilitas bersama
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── config.rs
│   │       ├── logging.rs
│   │       ├── protocol.rs
│   │       ├── metrics.rs
│   │       ├── ralb.rs
│   │       └── error.rs
│   ├── ralb-exporter/      # binary: metrics exporter
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── main.rs
│   │       ├── collector.rs
│   │       └── tcp_client.rs
│   └── ralb-lb/            # binary: parent load balancer
│       ├── Cargo.toml
│       └── src/
│           ├── lib.rs
│           ├── main.rs
│           ├── tcp_server.rs
│           ├── balancer.rs
│           ├── csv_logger.rs
│           ├── stats_ui.rs
│           ├── proxy.rs
│           └── health.rs
└── tests/                  # integration test (opsional)
```

## 🔧 Konfigurasi

### Variabel Lingkungan (Penting)

| Env Var | Deskripsi | Default |
|---------|-----------|---------|
| `EXPORTER_NODE_ID` | ID unik node ini | `node-01` |
| `EXPORTER_LB_ADDR` | Parent LB address:port | `127.0.0.1:8080` |
| `COLLECT_INTERVAL_MS` | Interval pengambilan & push metrik (ms) | `1000` |
| `LB_BIND_ADDR` | Alamat bind server LB & admin | `0.0.0.0` |
| `LB_PORT` | TCP port untuk penerimaan exporter | `8080` |
| `ADMIN_PORT` | HTTP admin port (`/health`, `/stats`, `/select`) | `8081` |
| `STATS_UI_ENABLED` | Aktifkan Web UI stats bergaya HAProxy di `GET /` & `/ui` | `false` |
| `PROXY_PORT` | Port TCP reverse proxy opsional ke node terpilih | *(nonaktif)* |
| `CHILD_NODES` | Daftar node `id:ip:port` dipisahkan koma | *(kosong)* |
| `STALE_TIMEOUT_SECS` | Batas waktu tanpa metrik sebelum node *unhealthy* | `10` |
| `TOTAL_WEIGHT` | Total weight untuk distribusi bobot | `256` |
| `NET_IFACE_RATE` | Rate interface jaringan (bytes/sec) | `12500000` |
| `STRICT_MODE` | Strict validation mode (`true` / `false`) | `false` |
| `LOGGING_ENABLED` | Aktifkan logging `[SUCCESS]`/`[WARN]`/`[ERROR]` (alias: `LOGGER`) | `false` |
| `LOG_LEVEL` | Level log (`trace`, `debug`, `info`, `warn`, `error`) | `info` |
| `LOG_TO_FILE` | Simpan salinan log non-blocking ke folder `LOG_DIR` | `true` |
| `LOG_DIR` | Direktori output file `.log` | `logs` |
| `CSV_LOGGING_ENABLED` | Rekam metrik RALB per update ke CSV pada `ralb-lb` | `false` |
| `DATA_DIR` | Direktori output file `.csv` | `data` |

### STRICT vs LOOSE Mode

- **STRICT mode:** Update bobot hanya jika SEMUA bobot berbeda dari putaran sebelumnya
  - Lebih konsisten, mengurangi flapping
  - Bobot berubah jarang

- **LOOSE mode:** Update bobot jika setidaknya SATU bobot berbeda dari sebelumnya
  - Lebih responsif
  - Bobot berubah lebih sering

## 🎯 Algoritma RALB

### 1. Metric Collection

Per node dikumpulkan:
- `cpu_usage`: Rasio CPU (0.0 - 1.0)
- `mem_usage`: Memori digunakan / memori maksimum
- `rx_rate`: Jaringan masuk rate (bytes/sec)
- `tx_rate`: Jaringan keluar rate (bytes/sec)
- `bw_usage`: Bandwidth usage = (rx_rate + tx_rate) / net_iface_rate

### 2. Score Calculation (Tanpa Priority)

Sesuai teori RALB (*Resource-Aware Least Busy*):
```
RU    = clamp(cpu_usage, 0..1) + clamp(mem_usage, 0..1) + clamp(bw_usage, 0..1)
score = 3.0 - RU   // = (1 - cpu_usage) + (1 - mem_usage) + (1 - bw_usage)
```

- **Skor terendah (`→ 0.0`)** = **beban tinggi** (*most busy*).
- **Skor tertinggi (`→ 3.0`)** = **beban rendah** (*least busy* / kapasitas tersedia paling besar).

### 3. Direct Proportional Weight Distribution

Tidak ada mekanisme `priority` perantara—bobot dihitung langsung proporsional dari skor RALB:
```
weight[i] = round((score[i] / sum(scores)) * total_weight)
```
- Node dengan **skor tertinggi** (*least busy*) otomatis mendapat **bobot terbesar** dan menjadi target utama `/select`.
- Node dengan **skor terendah** (beban tinggi) mendapat **bobot terkecil**.

### 4. Weight Validation

- **STRICT:** Valid only if ALL weights differ from previous round
- **LOOSE:** Valid if at LEAST ONE weight differs from previous round

## 📝 Referensi

- [RALB Paper](./7%20(Q2%202023)%20Resource-Aware%20Least%20Busy%20(RALB)%20Strategy%20for%20Load%20Balancing%20in%20Containerized%20Cloud%20Systems.pdf)
- [Go Original Implementation](./reference-ralb-go/)
- [Product Requirement Document](./PRD.md)

## 🤝 License

MIT License - Lihat file LICENSE atau file LICENSE di folder `crates/ralb-common/`

## Batasan Eksekusi Program
- **Jangan jalankan/eksekusi programnya (`cargo run`, menjalankan binary `ralb-exporter` / `ralb-lb`, atau menjalankan service/daemon)** karena lingkungan VM belum siap.
- **Fokus pada penulisan dan pengecekan statis kode Rust** saja: susun struktur *workspace*/*crate*, terjemahkan logika RALB dari jurnal/skripsi dan `ralb-go`, serta pastikan kode rapi, lengkap secara logika, dan siap di-*build*/*run* nanti saat VM sudah tersedia.
- **Verifikasi sebatas *compile/type-check* (`cargo check`)** bila diperlukan untuk memastikan tidak ada *error* sintaks atau tipe; hindari menjalankan proses aplikasi aktif atau tes yang mengeksekusi *binary*/*port* jaringan.


## 📧 Author

Rahadyan Rizqy
- Dikembangkan dan ditulis ulang sebagai remake ke Rust untuk minimasi latensi komunikasi antar node.

