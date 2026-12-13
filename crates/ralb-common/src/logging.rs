use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

const LOG_CHANNEL_CAPACITY: usize = 4096;

/// Toggleable logging configuration shared by `ralb-exporter` and `ralb-lb`.
///
/// Controlled via environment variables / `.env`:
/// - `LOGGING_ENABLED` (alias `LOGGER`): master switch (`true` / `false`, default `false`)
/// - `LOG_LEVEL`: `trace` | `debug` | `info` | `warn` | `error` (default `info`)
/// - `LOG_TO_FILE`: also mirror logs to `<LOG_DIR>/<service>_<unix_ts>.log` (default `true`)
/// - `LOG_DIR`: directory for `.log` files (default `logs`)
/// - `CSV_LOGGING_ENABLED`: enable CSV metrics recording on `ralb-lb` (default `false`)
/// - `DATA_DIR`: directory for `.csv` metric files (default `data`)
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LoggingConfig {
    pub enabled: bool,
    pub level: String,
    pub log_to_file: bool,
    pub log_dir: String,
    pub csv_enabled: bool,
    pub data_dir: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            level: "info".to_string(),
            log_to_file: true,
            log_dir: "logs".to_string(),
            csv_enabled: false,
            data_dir: "data".to_string(),
        }
    }
}

impl LoggingConfig {
    /// Loads logging settings from environment variables (reading `.env` first if present).
    pub fn from_env() -> Self {
        let _ = dotenvy::dotenv();
        Self::from_env_vars(|key| env::var(key).ok())
    }

    /// Loads logging settings using a custom lookup closure (useful for unit tests).
    pub fn from_env_vars<F>(get: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let defaults = Self::default();

        let enabled = get("LOGGING_ENABLED")
            .or_else(|| get("LOGGER"))
            .and_then(|v| parse_bool_str(&v))
            .unwrap_or(defaults.enabled);

        let level = get("LOG_LEVEL")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(defaults.level);

        let log_to_file = get("LOG_TO_FILE")
            .and_then(|v| parse_bool_str(&v))
            .unwrap_or(defaults.log_to_file);

        let log_dir = get("LOG_DIR")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(defaults.log_dir);

        let csv_enabled = get("CSV_LOGGING_ENABLED")
            .and_then(|v| parse_bool_str(&v))
            .unwrap_or(defaults.csv_enabled);

        let data_dir = get("DATA_DIR")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(defaults.data_dir);

        Self {
            enabled,
            level,
            log_to_file,
            log_dir,
            csv_enabled,
            data_dir,
        }
    }
}

/// Guard returned by [`init_logging`] that flushes and joins the background
/// file-writer thread cleanly upon drop.
pub struct LogGuard {
    file_path: Option<PathBuf>,
    sender: Option<SyncSender<Vec<u8>>>,
    worker: Option<JoinHandle<()>>,
}

impl LogGuard {
    /// Returns the active log file path when `log_to_file` is enabled and initialized.
    pub fn file_path(&self) -> Option<&PathBuf> {
        self.file_path.as_ref()
    }
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        // Closing sender signals the background writer thread to flush and exit.
        self.sender.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Initializes structured logging when `config.enabled` is `true`.
///
/// - When `config.enabled == false`, no subscriber or log file is created,
///   making all `tracing` instrumentation virtually zero-cost.
/// - When `config.enabled == true`, logs are emitted to `stdout`, and if
///   `config.log_to_file == true`, also mirrored asynchronously via a bounded
///   non-blocking channel to `<log_dir>/<service_name>_<unix_ts>.log` so disk
///   I/O never stalls the critical TCP metric path.
pub fn init_logging(service_name: &str, config: &LoggingConfig) -> Option<LogGuard> {
    if !config.enabled {
        return None;
    }

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(config.level.clone()));

    if config.log_to_file {
        match spawn_file_writer(service_name, &config.log_dir) {
            Ok((path, sender, worker)) => {
                let make_writer = TeeMakeWriter {
                    file_tx: sender.clone(),
                };
                let _ = tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_target(false)
                    .with_ansi(false)
                    .with_writer(make_writer)
                    .try_init();

                return Some(LogGuard {
                    file_path: Some(path),
                    sender: Some(sender),
                    worker: Some(worker),
                });
            }
            Err(err) => {
                // Fall back to stdout-only logging rather than failing startup.
                eprintln!(
                    "warning: failed to initialize file logger in '{}': {err}; falling back to stdout",
                    config.log_dir
                );
            }
        }
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    Some(LogGuard {
        file_path: None,
        sender: None,
        worker: None,
    })
}

fn spawn_file_writer(
    service_name: &str,
    log_dir: &str,
) -> io::Result<(PathBuf, SyncSender<Vec<u8>>, JoinHandle<()>)> {
    fs::create_dir_all(log_dir)?;

    let sanitized_name: String = service_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let path = PathBuf::from(log_dir).join(format!("{sanitized_name}_{ts}.log"));
    let file = OpenOptions::new().create(true).append(true).open(&path)?;

    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(LOG_CHANNEL_CAPACITY);
    let worker = thread::Builder::new()
        .name(format!("log-writer-{sanitized_name}"))
        .spawn(move || {
            let mut writer = BufWriter::new(file);
            while let Ok(chunk) = rx.recv() {
                let _ = writer.write_all(&chunk);
                let _ = writer.flush();
            }
            let _ = writer.flush();
        })?;

    Ok((path, tx, worker))
}

#[derive(Clone)]
struct TeeMakeWriter {
    file_tx: SyncSender<Vec<u8>>,
}

struct TeeWriter {
    buf: Vec<u8>,
    file_tx: SyncSender<Vec<u8>>,
}

impl<'a> MakeWriter<'a> for TeeMakeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            buf: Vec::with_capacity(256),
            file_tx: self.file_tx.clone(),
        }
    }
}

impl Write for TeeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for TeeWriter {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(&self.buf);
        let _ = stdout.flush();
        // Non-blocking send: drop log chunk rather than stalling hot paths if disk lags.
        let payload = std::mem::take(&mut self.buf);
        let _ = self.file_tx.try_send(payload);
    }
}

fn parse_bool_str(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn logging_disabled_by_default() {
        let cfg = LoggingConfig::from_env_vars(|_| None);
        assert!(!cfg.enabled);
        assert_eq!(cfg.level, "info");
        assert!(cfg.log_to_file);
        assert_eq!(cfg.log_dir, "logs");
        assert!(!cfg.csv_enabled);
        assert_eq!(cfg.data_dir, "data");
    }

    #[test]
    fn loads_logging_overrides_and_legacy_logger_alias() {
        let mut vars = HashMap::new();
        vars.insert("LOGGER", "true");
        vars.insert("LOG_LEVEL", "debug");
        vars.insert("LOG_TO_FILE", "false");
        vars.insert("LOG_DIR", "custom_logs");
        vars.insert("CSV_LOGGING_ENABLED", "true");
        vars.insert("DATA_DIR", "metrics_out");

        let cfg = LoggingConfig::from_env_vars(|k| vars.get(k).map(|s| (*s).to_string()));
        assert!(cfg.enabled);
        assert_eq!(cfg.level, "debug");
        assert!(!cfg.log_to_file);
        assert_eq!(cfg.log_dir, "custom_logs");
        assert!(cfg.csv_enabled);
        assert_eq!(cfg.data_dir, "metrics_out");
    }

    #[test]
    fn logging_enabled_takes_precedence_over_legacy_alias() {
        let mut vars = HashMap::new();
        vars.insert("LOGGING_ENABLED", "false");
        vars.insert("LOGGER", "true");

        let cfg = LoggingConfig::from_env_vars(|k| vars.get(k).map(|s| (*s).to_string()));
        assert!(!cfg.enabled);
    }
}
