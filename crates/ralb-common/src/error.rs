use thiserror::Error;

/// Unified error type shared across `ralb-common`, `ralb-exporter`, and `ralb-lb`.
#[derive(Debug, Error)]
pub enum RalbError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("binary serialization error: {0}")]
    Serialization(#[from] bincode::Error),

    #[error("invalid protocol frame: {0}")]
    Protocol(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("metrics collection error: {0}")]
    Collection(String),

    #[error("no healthy backend nodes available")]
    NoHealthyNodes,
}

pub type Result<T> = std::result::Result<T, RalbError>;
