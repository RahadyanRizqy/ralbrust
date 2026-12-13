# PRD.md — RALB Rust Remake (Container & VM, Komunikasi Latensi Minimal)

> Remake algoritma **Resource-Aware Least Busy (RALB)** dari implementasi Go (`reference-ralb-go/`) ke **Rust**, untuk lingkungan **Container dan VM**, dengan komunikasi parent ↔ child yang dirancang untuk **delay (latensi) se-minimal mungkin** (raw TCP persistensi + serialisasi biner, bukan HTTP/JSON).

---

## 1. Ringkasan Eksekutif

Proyek membangun dua komponen Rust yang saling terintegrasi dengan komunikasi rendah latensi:

| Komponen | Tempat Berjalan | Tugas Utama |
|----------|-----------------|-------------|
| **`ralb-exporter`** | Setiap child node (container / VM) | Mengumpulkan metrik resource lokal (CPU, RAM, load/antrean, jaringan) dan mengirimkannya ke parent melalui koneksi TCP persistens dalam format biner. |
| **`ralb-lb`** | Parent node | Memelihara koneksi TCP ke semua child node, menerima metrik, menghitung skor RALB, memilih node paling sedikit beban (least busy), serta menyediakan endpoint status untuk pemantauan. |

Komunikasi antar node menggunakan **raw TCP socket dengan koneksi persistens** dan **serialisasi biner (bincode)** untuk menghindari overhead HTTP header dan parsing JSON berulang, sehingga delay antar node dikecilkan maksimal.

---

## 2. Sumber Referensi

| Referensi | Lokasi | Peran |
|-----------|--------|-------|
| Instruksi tugas Rust | `RALB_RUST.md` | Arsitektur exporter + LB, deliverables, kriteria selesai |
| Implementasi Go asli | `reference-ralb-go/` | Logika RALB, struktur data, alur perhitungan skor/bobot |
| Jurnal RALB (Bouflous et al. 2023) | `7 (Q2 2023) Resource-Aware Least Busy (RALB) Strategy for Load Balancing in Containerized Cloud Systems.pdf` | Definisi metrik beban & rumus pembobotan sumber daya |
| Skripsi lokal | `212410103087_Rahadyan Rizqy_SKRIPSI_Watermark UNEJ.pdf` | Konteks studi kasus dan asumsi metodologi |

---

## 3. Batasan Eksekusi (Scope)

Berdasarkan klarifikasi, proyek ini **dihasilkan untuk Container dan VM saja**:

1. **Tidak tertuju khusus pada Proxmox VE API** — tidak perlu endpoint `/api2/json/cluster/resources?type=vm` maupun kredensial Proxmox seperti implementasi Go asli.
2. **Tidak wajib terintegrasi dengan HAProxy via socat** — perintah `set weight` melalui `socat stdio` adalah detail implementasi Go yang dapat diabaikan atau diganti dengan mekanisme routing internal Rust.
3. **Fokus pada dua komponen Rust:**
   - `ralb-exporter` berjalan di setiap child node (container atau VM) dan mengekspos metrik resource melalui koneksi TCP biner rendah latensi.
   - `ralb-lb` berjalan di parent node, memelihara koneksi TCP ke child, menghitung skor RALB, lalu memilih node terbaik untuk diteruskan permintaan.

Inti logika RALB (skor berbasis resource + pemilihan least busy) dipertahankan, tetapi komunikasi disesuaikan untuk latensi minimum tanpa ketergantungan kuat pada Proxmox dan HAProxy.

---

## 4. Arsitektur Komunikasi Rendah Latensi

### 4.1 Transport Layer: Raw TCP Persisten

- Setiap `ralb-lb` membuka **satu koneksi TCP persistens** ke setiap `ralb-exporter` child node dan **mempertahankannya** sepanjang proses berjalan.
- Tidak ada handshake TCP per scrape (berbeda HTTP tanpa keep-alive).
- Tidak ada overhead header HTTP, tidak ada parsing JSON tiap paket.
- Jika koneksi terputus, LB mencoba reconnect secara otomatis dengan backoff.

### 4.2 Framing & Serialisasi Biner

- Menggunakan **length-delimited framing** (4-byte big-endian panjang payload + payload biner) sehingga penerima tahu batas pesan secara pasti.
- Serialisasi dengan **bincode** (atau serupa) untuk representasi biner yang padat dan cepat di Rust.
- Tidak ada konversi ke string/JSON di jalur data kritis.

### 4.3 Pola Komunikasi

Dua opsi dapat dipilih pada implementasi:

| Pola | Deskripsi | Latensi |
|------|-----------|---------|
| **Push (disarankan)** | Exporter terus-menerus mengirim `NodeMetrics` ke LB sesuai interval collecte (misal 500 ms – 1 detik) tanpa menunggu request LB. | Paling rendah; LB selalu memiliki data terbaru. |
| **Pull (request-response)** | LB mengirim `MetricRequest` ke exporter, exporter balas dengan `NodeMetrics` segera. | Sedikit lebih tinggi karena round-trip, tapi tetap rendah karena TCP persistens dan biner. |

Saran default: **push** untuk metrik, karena LB tidak perlu menunggu dan dapat menghitung skor segera saat data tiba.

### 4.4 Alur Data (Push)

```
Exporter ──[TCP connect]──> LB        (satu kali saat startup)
Exporter ──[len + bincode(NodeMetrics)]──> LB   (berkelanjutan)
LB ──[hitung skor RALB]──> memori lokal
LB ──[pilih node terbaik]──> siap forward request
```

---

## 5. Algoritma RALB (Pemetaan Go → Rust)

### 5.1 Metrik yang dikumpulkan per node

| Metrik | Sumber | Rumus (dari Go `CalcPreviousStats`) | Rentang |
|--------|--------|-------------------------------------|---------|
| `cpu_usage` | Sistem lokal | Nilai rasio CPU (sudah 0.0–1.0 di Go) | 0.0 – 1.0 |
| `mem_usage` | Sistem lokal | `mem / max_mem` | 0.0 – 1.0 |
| `rx_rate` | Jaringan kumulatif | `(cum_net_in_now − cum_net_in_prev) / delta` | bytes/detik |
| `tx_rate` | Jaringan kumulatif | `(cum_net_out_now − cum_net_out_prev) / delta` | bytes/detik |
| `bw_usage` | Jaringan | `(rx_rate + tx_rate) / net_iface_rate` | 0.0 – 1.0 |

### 5.2 Perhitungan rate jaringan (toleransi stale)

```
delta = now - prevTime (dalam detik)

rx_rate = (cum_net_in_now − cum_net_in_prev) / delta
tx_rate = (cum_net_out_now − cum_net_out_prev) / delta

Aturan:
- Jika tidak ada data sebelumnya atau hasil <= 0 → gunakan last_valid_rates
- Simpan last_valid_rates hanya jika rx_rate > 0 atau tx_rate > 0
```

### 5.3 Skor RALB (skor total beban node)

```
score = cpu_usage + mem_usage + bw_usage
```

Semakin rendah skor, semakin sedikit beban node tersebut (**least busy**). Skor dihitung dengan presensi float64.

### 5.4 Peringkat & Bobot Proporsional (dari Go `CalcScorePriorityWeight` + `DistributeWeights`)

1. Urutkan semua node berdasarkan **skor ascending** (skor terendah = prioritas 1 = paling sedikit beban).
2. Prioritas ditetapkan `1 .. n` diurutkan.
3. Bobot didistribusikan proporsional dari deret `(1, 2, ..., n)` ke `total_weight`:

   ```
   base[i] = i + 1
   sum = n * (n + 1) / 2
   weight[i] = round(base[i] / sum * total_weight)
   ```

4. Hasil bobot diurutkan **descending**, lalu dipetakan: prioritas 1 (paling sedikit beban) menerima **bobot terbesar**.
5. `total_weight` default = 256 (dari `HAPROXY_WEIGHT` di Go).

### 5.5 Validasi Bobot Sebelum Update (dari Go `weighting.go`)

- **STRICT mode:** update berlaku hanya jika **semua** bobot berbeda dari putaran sebelumnya. Jika ada satu bobot yang sama → batalkan update.
- **LOOSE mode:** update berlaku jika **kurangnya satu** bobot berbeda dari sebelumnya (atau ada node baru/belum pernah dicek). Jika semua sama → batalkan update.
- Tujuan: menghindari flapping / perubahan bobot yang tidak signifikan.

### 5.6 Pemilihan Node Target

- Node dengan **skor terendah (prioritas 1)** dipilih sebagai target permintaan.
- Alternatif untuk uji coba: pemilihan acak berbobot (weighted random) menggunakan bobot yang dihitung.

---

## 6. Struktur Proyek (Cargo Workspace)

```
ralbrust/
├── Cargo.toml              # workspace root
├── PRD.md                  # berkas ini
├── PROJECT_BLUEPRINT.md    # opsional, bisa diarsipkan
├── README.md               # panduan jalan (build & run)
├── .env.example            # contoh variabel lingkungan
├── crates/
│   ├── ralb-common/        # tipe data, konfigurasi, utilitas bersama
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── config.rs   # pemuatan env + default
│   │       ├── protocol.rs # definisi pesan biner (bincode) + framing
│   │       ├── metrics.rs  # NodeMetrics, NodeRank, RalbScore
│   │       ├── ralb.rs     # logika hitung skor, peringkat, bobot, validasi
│   │       └── error.rs
│   ├── ralb-exporter/      # binary: metrics exporter pada child node
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── main.rs
│   │       ├── collector.rs  # pengambilan metrik sistem (cpu, mem, net)
│   │       └── tcp_client.rs # koneksi TCP persistens ke LB + push metrik
│   └── ralb-lb/            # binary: parent load balancer
│       ├── Cargo.toml
│       └── src/
│           ├── main.rs
│           ├── tcp_server.rs # terima koneksi dari exporter, terima metrik biner
│           ├── balancer.rs   # hitung skor RALB + pilih node
│           ├── proxy.rs      # forward / redirect ke node target (opsional)
│           └── health.rs     # endpoint status sederhana (HTTP ringan atau TCP admin)
└── tests/                  # integration test (opsional)
```

Dependensi crate:
- `ralb-exporter` → `ralb-common`, `tokio`, `bincode`
- `ralb-lb` → `ralb-common`, `tokio`, `bincode`
- `tests` → `ralb-common`, `ralb-lb`

---

## 7. Model Data (dalam `ralb-common`)

```rust
// Pesan biner dari exporter ke LB (via bincode)
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NodeMetrics {
    pub node_id: String,
    pub timestamp: i64,              // unix seconds
    pub cpu_usage: f64,              // 0.0 - 1.0
    pub mem_usage: f64,              // mem / max_mem
    pub max_mem: u64,
    pub rx_bytes: u64,               // kumulatif
    pub tx_bytes: u64,               // kumulatif
}

// Hasil perhitungan RALB per node (di LB)
pub struct NodeRank {
    pub node_id: String,
    pub score: f64,
    pub priority: usize,             // 1 = least busy
    pub weight: u32,
    pub rx_rate: f64,                // bytes/sec
    pub tx_rate: f64,                // bytes/sec
    pub bw_usage: f64,
    pub healthy: bool,
    pub last_seen: i64,
}

// Konfigurasi bersama
pub struct RalbConfig {
    pub scrape_interval_ms: u64,     // interval push exporter
    pub request_timeout_ms: u64,     // timeout operasi admin jika ada
    pub max_retries: u32,
    pub total_weight: u32,           // default 256
    pub strict_mode: bool,           // default false (LOOSE)
    pub net_iface_rate: f64,         // bytes/sec, default 12.500.000
    pub child_nodes: Vec<ChildNode>, // daftar tujuan TCP di LB
    pub bind_addr: String,
    pub lb_port: u16,                // port listen LB untuk exporter
    pub admin_port: u16,             // port opsional untuk health/stats HTTP ringan
}

pub struct ChildNode {
    pub node_id: String,
    pub addr: String,                // "ip:port" tujuan TCP exporter
}
```

Framing (contoh di `protocol.rs`):
```
[4 byte: panjang payload big-endian] [payload bincode]
```

---

## 8. Konfigurasi

Prioritas: **variabel lingkungan > file `.env` > default nilai**.

Contoh `.env`:

```env
# === Exporter (child node) ===
EXPORTER_NODE_ID=node-01
EXPORTER_LB_ADDR=192.168.1.10:8080   # alamat parent LB (tcp connect)
COLLECT_INTERVAL_MS=1000

# === Load Balancer (parent node) ===
LB_BIND_ADDR=0.0.0.0
LB_PORT=8080                         # port listen untuk exporter TCP
ADMIN_PORT=8081                      # opsional: HTTP ringan untuk /health, /stats
TOTAL_WEIGHT=256
STRICT_MODE=false
NET_IFACE_RATE=12500000
CHILD_NODES=node-01:192.168.1.11:9100,node-02:192.168.1.12:9100
```

Format `CHILD_NODES`: `id:ip:port` dipisahkan koma, dipetakan ke `Vec<ChildNode>`.

---

## 9. Kontrak Admin (Opsional, HTTP Ringan)

Karena jalur data utama adalah TCP biner, endpoint HTTP hanya untuk admin/pemantauan (bukan jalur metrik kritis):

### `GET /health`
```json
{ "status": "ok", "nodes": 3, "connected": 3 }
```

### `GET /stats`
```json
[
  { "node_id": "node-02", "score": 0.45, "priority": 1, "weight": 128, "healthy": true },
  { "node_id": "node-01", "score": 0.78, "priority": 2, "weight": 64, "healthy": true },
  { "node_id": "node-03", "score": null, "priority": null, "weight": 0, "healthy": false }
]
```

### `GET /select`
Mengembalikan `node_id` terbaik saat ini (skor terendah / bobot terbesar).

---

## 10. Rencana Implementasi per Crate

### `ralb-common`
- [ ] Tipe data: `NodeMetrics`, `NodeRank`, `ChildNode`, `RalbConfig`
- [ ] Definisi pesan biner + framing length-delimited (`protocol.rs`)
- [ ] Pemuatan konfigurasi dari env / `.env` dengan default
- [ ] Logika RALB: hitung rate, skor, peringkat, bobot proporsional, validasi strict/loose
- [ ] Error tipe yang cocok untuk kedua binary

### `ralb-exporter`
- [ ] Pengambilan metrik sistem: CPU (rasio), memori (digunakan/maks), jaringan (kumulatif in/out)
  - Catatan: pada Windows, pengambilan metrik sistem mungkin perlu crate spesifik atau asumsi nilai placeholder saat pengembangan awal.
- [ ] Koneksi TCP persistens ke LB (`tokio::net::TcpStream`)
- [ ] Push metrik biner secara berkala sesuai interval
- [ ] Handle error koneksi tanpa mematikan proses (reconnect otomatis)
- [ ] Loop pengumpulan dan push berkala

### `ralb-lb`
- [ ] Server TCP terima koneksi dari banyak exporter sekaligus (`tokio::net::TcpListener`)
- [ ] Menerima streaming metrik biner dari setiap exporter, decode per node
- [ ] Balancer: hitung skor RALB per node saat metrik baru tiba, peringkat, bobot, validasi, pilih node terbaik
- [ ] State: simpan skor/bobot per node antara update untuk validasi strict/loose
- [ ] Server admin HTTP ringan (opsional): `/health`, `/stats`, `/select`
- [ ] Forward / redirect ke node target (opsional, tahap lanjutan)

---

## 11. Strategi Pengujian

- **Unit test (`ralb-common`):**
  - Hitung skor RALB dari metrik input (skor = cpu + mem + bw).
  - Peringkat ascending berdasarkan skor.
  - Bobot proporsional: prioritas 1 mendapat bobot terbesar, jumlah bobot ≈ total_weight.
  - Validasi strict: semua bobot berbeda → valid; ada satu sama → invalid.
  - Validasi loose: setidaknya satu berbeda → valid; semua sama → invalid.
  - Dekode/encode pesan biner lengkap tanpa kehilangan data.
- **Integration test:**
  - Jalankan exporter dummy + lb di localhost via TCP, verifikasi LB menerima metrik dan `/select` mengembalikan node yang benar.
  - Simulasi putus koneksi TCP → LB harus reconnect dan tetap menampilkan node lainnya sebagai healthy.
- **Cara menjalankan:** `cargo test --workspace`

---

## 12. Build & Run

```bash
# Build seluruh workspace
cargo build --release

# Jalankan exporter pada child node (contoh node-01)
EXPORTER_NODE_ID=node-01 EXPORTER_LB_ADDR=192.168.1.10:8080 cargo run -p ralb-exporter

# Jalankan load balancer pada parent node
LB_PORT=8080 ADMIN_PORT=8081 cargo run -p ralb-lb

# Uji coba admin (opsional)
curl http://localhost:8081/health
curl http://localhost:8081/stats
curl http://localhost:8081/select
```

---

## 13. Asumsi & Catatan (Deviasi dari `ralb-go`)

1. **Tidak ada Proxmox API / HAProxy.** Go asli mengambil metrik dari Proxmox VE API dan menulis bobot ke HAProxy via `socat`. Rust versi ini menggunakan TCP biner murni antara exporter dan LB.
2. **Komunikasi bukan HTTP/JSON.** Jalur data utama adalah raw TCP biner untuk latensi minimum. HTTP hanya dipakai untuk admin ringan (opsional).
3. **CPU sebagai rasio (0–1).** Dalam Go, `vm.CPU` langsung dijumlahkan dalam skor. Kita asumsikan exporter sudah menyediakan CPU dalam rasio 0.0–1.0 (jika dari sistem dalam persen, dibagi 100 terlebih dahulu).
4. **Bobot digunakan untuk seleksi, bukan HAProxy.** Karena tidak ada HAProxy socket, bobot dipakai untuk pemilihan node terbaik.
5. **Metrik sistem di Windows.** Pengambilan CPU/memori/jaringan asli pada Windows mungkin membutuhkan crate tambahan atau WMI. Untuk pengembangan awal, boleh menggunakan nilai simulasi/placeholder.

---

## 14. Milestone

| Milestone | Deskripsi |
|-----------|-----------|
| **M1** | Audit & Pemetaan logika: referensi Go dianalisis, rumus RALB dipetakan ke tipe Rust (PRD.md + PROJECT_BLUEPRINT.md) |
| **M2** | `ralb-common` + unit test skor/peringkat/bobot/validasi + protokol biner |
| **M3** | `ralb-exporter` berjalan: TCP persistens ke LB + push metrik biner |
| **M4** | `ralb-lb` berjalan: TCP server, terima streaming metrik, hitung skor, pilih node, admin endpoint |
| **M5** | Integration test exporter ↔ LB via TCP + dokumentasi `README.md` |
| **M6** | `cargo build` tanpa error, semua kriteria selesai dari `RALB_RUST.md` terpenuhi |

---

> **Status:** PRD siap sebagai panduan implementasi remake Go → Rust. Komunikasi antar node menggunakan raw TCP persistensi + bincode untuk delay minimal. Belum ada kode Rust yang diimplementasikan atau diuji (menunggu ketersediaan VM/container untuk pengujian integrasi akhir).