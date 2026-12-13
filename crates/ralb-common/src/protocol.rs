use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::{RalbError, Result};
use crate::metrics::NodeMetrics;

/// Maximum permitted binary payload size (1 MiB) to guard against malformed
/// length prefixes or memory exhaustion.
pub const MAX_FRAME_SIZE: u32 = 1024 * 1024;

/// Binary messages exchanged over the persistent raw TCP channel.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Message {
    /// Push payload carrying the latest resource metrics from a child exporter.
    Metrics(NodeMetrics),
    /// Optional pull-mode request from LB asking an exporter for immediate metrics.
    MetricRequest,
    /// Liveness probe containing sender unix timestamp (milliseconds or seconds).
    Ping { timestamp: i64 },
    /// Liveness acknowledgment echoing the ping timestamp.
    Pong { timestamp: i64 },
}

/// Serializes a [`Message`] into a length-delimited binary frame:
/// `[4-byte big-endian payload length][bincode payload]`.
pub fn encode_frame(msg: &Message) -> Result<Vec<u8>> {
    let payload = bincode::serialize(msg)?;
    let len = u32::try_from(payload.len()).map_err(|_| {
        RalbError::Protocol(format!("payload length {} exceeds u32::MAX", payload.len()))
    })?;
    if len > MAX_FRAME_SIZE {
        return Err(RalbError::Protocol(format!(
            "encoded frame size {} exceeds maximum {}",
            len, MAX_FRAME_SIZE
        )));
    }

    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Decodes a bincode payload (without the 4-byte length prefix) into a [`Message`].
pub fn decode_payload(payload: &[u8]) -> Result<Message> {
    if payload.len() > MAX_FRAME_SIZE as usize {
        return Err(RalbError::Protocol(format!(
            "payload size {} exceeds maximum {}",
            payload.len(),
            MAX_FRAME_SIZE
        )));
    }
    Ok(bincode::deserialize(payload)?)
}

/// Decodes a complete length-delimited frame (`[4-byte BE len][payload]`).
pub fn decode_frame(frame: &[u8]) -> Result<Message> {
    if frame.len() < 4 {
        return Err(RalbError::Protocol(format!(
            "frame too short: {} bytes (expected at least 4)",
            frame.len()
        )));
    }
    let len = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
    if len > MAX_FRAME_SIZE {
        return Err(RalbError::Protocol(format!(
            "frame length {} exceeds maximum {}",
            len, MAX_FRAME_SIZE
        )));
    }
    let expected = 4 + len as usize;
    if frame.len() != expected {
        return Err(RalbError::Protocol(format!(
            "frame length mismatch: header declares {} bytes, buffer has {}",
            len,
            frame.len() - 4
        )));
    }
    decode_payload(&frame[4..])
}

/// Writes a single framed binary [`Message`] to an async writer and flushes it
/// immediately to minimize end-to-end latency.
pub async fn write_message<W>(writer: &mut W, msg: &Message) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let frame = encode_frame(msg)?;
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single framed binary [`Message`] from an async reader.
///
/// Returns `Ok(None)` when the peer closes the TCP stream cleanly on a frame
/// boundary (0 bytes read while awaiting the 4-byte length header).
pub async fn read_message<R>(reader: &mut R) -> Result<Option<Message>>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; 4];
    let mut read = 0usize;

    while read < 4 {
        let n = reader.read(&mut header[read..]).await?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(RalbError::Protocol(
                "unexpected EOF while reading frame length header".into(),
            ));
        }
        read += n;
    }

    let len = u32::from_be_bytes(header);
    if len == 0 {
        return Err(RalbError::Protocol("received zero-length frame".into()));
    }
    if len > MAX_FRAME_SIZE {
        return Err(RalbError::Protocol(format!(
            "incoming frame length {} exceeds maximum {}",
            len, MAX_FRAME_SIZE
        )));
    }

    let mut payload = vec![0u8; len as usize];
    reader.read_exact(&mut payload).await?;
    let msg = decode_payload(&payload)?;
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_metrics() -> NodeMetrics {
        NodeMetrics {
            node_id: "node-01".to_string(),
            timestamp: 1_700_000_000,
            cpu_usage: 0.35,
            mem_usage: 0.42,
            max_mem: 8 * 1024 * 1024 * 1024,
            rx_bytes: 1_234_567,
            tx_bytes: 7_654_321,
        }
    }

    #[test]
    fn roundtrip_metrics_frame() {
        let msg = Message::Metrics(sample_metrics());
        let encoded = encode_frame(&msg).expect("encode should succeed");
        let declared_len =
            u32::from_be_bytes([encoded[0], encoded[1], encoded[2], encoded[3]]) as usize;
        assert_eq!(declared_len, encoded.len() - 4);

        let decoded = decode_frame(&encoded).expect("decode should succeed");
        assert_eq!(decoded, msg);
    }

    #[test]
    fn roundtrip_ping_pong_frames() {
        let ping = Message::Ping { timestamp: 42 };
        let pong = Message::Pong { timestamp: 42 };
        assert_eq!(decode_frame(&encode_frame(&ping).unwrap()).unwrap(), ping);
        assert_eq!(decode_frame(&encode_frame(&pong).unwrap()).unwrap(), pong);
    }

    #[test]
    fn rejects_oversized_frame_header() {
        let bad_len = (MAX_FRAME_SIZE + 1).to_be_bytes();
        let err = decode_frame(&bad_len).unwrap_err();
        assert!(matches!(err, RalbError::Protocol(_)));
    }
}
