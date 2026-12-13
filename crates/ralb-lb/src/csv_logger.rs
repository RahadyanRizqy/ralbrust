use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

const CSV_CHANNEL_CAPACITY: usize = 4096;

/// Single metric observation row recorded to CSV when `CSV_LOGGING_ENABLED=true`.
/// Mirrors `reference-ralb-go/utils/logger.go` (`StoreCSV`) adapted for container/VM nodes.
#[derive(Clone, Debug)]
pub struct CsvMetricRow {
    pub ingest_count: u64,
    pub update_count: u64,
    pub node_id: String,
    pub cpu_usage: f64,
    pub mem_usage: f64,
    pub max_mem: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_rate: f64,
    pub tx_rate: f64,
    pub bw_usage: f64,
    pub net_iface_rate: f64,
    pub score: f64,
    pub priority: usize,
    pub weight: u32,
    pub healthy: bool,
    pub unix_timestamp: i64,
}

/// Non-blocking CSV writer that offloads disk I/O onto a dedicated background
/// thread so recording evaluation datasets never delays the TCP hot path.
pub struct CsvMetricsLogger {
    path: PathBuf,
    sender: Option<SyncSender<CsvMetricRow>>,
    worker: Option<JoinHandle<()>>,
}

impl CsvMetricsLogger {
    /// Creates `<data_dir>/node_metrics_<unix_ts>.csv`, writes the CSV header,
    /// and starts the background writer thread.
    pub fn start(data_dir: &str) -> io::Result<Self> {
        fs::create_dir_all(data_dir)?;

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let path = PathBuf::from(data_dir).join(format!("node_metrics_{ts}.csv"));
        let file = File::create(&path)?;
        let mut writer = BufWriter::new(file);

        writeln!(
            writer,
            "no,ingest,update,node_id,cpu_usage,mem_usage,max_mem,rx_bytes,tx_bytes,rx_rate,tx_rate,bw_usage,net_iface_rate,score,priority,weight,healthy,unix_timestamp"
        )?;
        writer.flush()?;

        let (tx, rx) = mpsc::sync_channel::<CsvMetricRow>(CSV_CHANNEL_CAPACITY);
        let worker = thread::Builder::new()
            .name("ralb-csv-logger".to_string())
            .spawn(move || {
                let mut row_no: u64 = 1;
                while let Ok(row) = rx.recv() {
                    let node_escaped = csv_escape(&row.node_id);
                    let _ = writeln!(
                        writer,
                        "{},{},{},{},{:.6},{:.6},{},{},{},{:.4},{:.4},{:.6},{:.2},{:.6},{},{},{},{}",
                        row_no,
                        row.ingest_count,
                        row.update_count,
                        node_escaped,
                        row.cpu_usage,
                        row.mem_usage,
                        row.max_mem,
                        row.rx_bytes,
                        row.tx_bytes,
                        row.rx_rate,
                        row.tx_rate,
                        row.bw_usage,
                        row.net_iface_rate,
                        row.score,
                        row.priority,
                        row.weight,
                        row.healthy,
                        row.unix_timestamp
                    );
                    let _ = writer.flush();
                    row_no = row_no.saturating_add(1);
                }
                let _ = writer.flush();
            })?;

        Ok(Self {
            path,
            sender: Some(tx),
            worker: Some(worker),
        })
    }

    /// Returns the created CSV file path.
    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// Enqueues a metric row for background CSV persistence without blocking.
    pub fn record(&self, row: CsvMetricRow) {
        if let Some(ref tx) = self.sender {
            let _ = tx.try_send(row);
        }
    }
}

impl Drop for CsvMetricsLogger {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn csv_escape(value: &str) -> String {
    if value.contains(',') || value.contains('"') || value.contains('\n') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}
