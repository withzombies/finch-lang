//! Standard LSP `Content-Length` JSON-RPC 2.0 framing over `BufRead` and `Write`.

use core::fmt;
use std::io::{self, BufRead, Write};

use serde::Serialize;
use serde_json::Value;

use crate::protocol::{
    IncomingMessage, NotificationMessage, OutgoingNotification, RawIncomingMessage, RequestMessage,
    ResponseMessage,
};

/// Upper bound on a single JSON-RPC frame (64 MiB) to prevent unbounded allocation
/// on malformed `Content-Length` headers.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Errors produced while reading or writing LSP frames.
#[derive(Debug)]
pub enum TransportError {
    /// Underlying I/O failure.
    Io(io::Error),
    /// Malformed or missing `Content-Length` header.
    InvalidHeader(String),
    /// Frame body exceeded [`MAX_FRAME_BYTES`].
    FrameTooLarge(usize),
    /// Frame body was not valid JSON-RPC 2.0.
    InvalidJson(serde_json::Error),
    /// Parsed JSON did not match a valid request, notification, or response shape.
    InvalidMessage(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "transport I/O error: {err}"),
            Self::InvalidHeader(msg) => write!(f, "invalid LSP header: {msg}"),
            Self::FrameTooLarge(len) => {
                write!(
                    f,
                    "LSP frame of {len} bytes exceeds limit ({MAX_FRAME_BYTES})"
                )
            }
            Self::InvalidJson(err) => write!(f, "invalid JSON-RPC payload: {err}"),
            Self::InvalidMessage(msg) => write!(f, "invalid JSON-RPC message: {msg}"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<io::Error> for TransportError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Reads one `Content-Length`-framed JSON-RPC payload from `reader`.
///
/// Returns `Ok(None)` on clean EOF before any header line is read.
/// Recovers cleanly on malformed headers or JSON without panicking.
pub fn read_message<R: BufRead>(reader: &mut R) -> Result<Option<IncomingMessage>, TransportError> {
    let mut content_length: Option<usize> = None;
    let mut saw_any_header = false;
    let mut line = String::new();

    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 {
            if !saw_any_header {
                return Ok(None);
            }
            return Err(TransportError::InvalidHeader(
                "unexpected EOF inside LSP headers".to_string(),
            ));
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if !saw_any_header {
                // Skip stray blank lines between frames gracefully.
                continue;
            }
            break;
        }

        saw_any_header = true;
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let parsed = value.trim().parse::<usize>().map_err(|_| {
                    TransportError::InvalidHeader(format!(
                        "non-numeric Content-Length `{}`",
                        value.trim()
                    ))
                })?;
                content_length = Some(parsed);
            }
            // Other headers (e.g., Content-Type) are tolerated per LSP 3.17.
        } else {
            return Err(TransportError::InvalidHeader(format!(
                "missing `:` separator in header line `{trimmed}`"
            )));
        }
    }

    let length = content_length.ok_or_else(|| {
        TransportError::InvalidHeader("missing required Content-Length header".to_string())
    })?;
    if length > MAX_FRAME_BYTES {
        return Err(TransportError::FrameTooLarge(length));
    }

    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;

    let raw: RawIncomingMessage =
        serde_json::from_slice(&body).map_err(TransportError::InvalidJson)?;

    match (raw.id, raw.method) {
        (Some(id), Some(method)) => Ok(Some(IncomingMessage::Request(RequestMessage {
            id,
            method,
            params: raw.params.unwrap_or(Value::Null),
        }))),
        (None, Some(method)) => Ok(Some(IncomingMessage::Notification(NotificationMessage {
            method,
            params: raw.params.unwrap_or(Value::Null),
        }))),
        (Some(_), None) => Ok(Some(IncomingMessage::Response)),
        (None, None) => Err(TransportError::InvalidMessage(
            "message had neither `id` nor `method`".to_string(),
        )),
    }
}

/// Writes one `Content-Length`-framed JSON-RPC payload to `writer` and flushes.
pub fn write_frame<W: Write, T: Serialize>(
    writer: &mut W,
    message: &T,
) -> Result<(), TransportError> {
    let payload = serde_json::to_vec(message).map_err(TransportError::InvalidJson)?;
    write!(writer, "Content-Length: {}\r\n\r\n", payload.len())?;
    writer.write_all(&payload)?;
    writer.flush()?;
    Ok(())
}

/// Writes a [`ResponseMessage`] frame.
pub fn write_response<W: Write>(
    writer: &mut W,
    response: &ResponseMessage,
) -> Result<(), TransportError> {
    write_frame(writer, response)
}

/// Writes an [`OutgoingNotification`] frame.
pub fn write_notification<W: Write>(
    writer: &mut W,
    notification: &OutgoingNotification,
) -> Result<(), TransportError> {
    write_frame(writer, notification)
}
