//! Bounded messages for a local indexer/server connection.
//!
//! This codec is not an authentication mechanism. The transport must restrict
//! access to the owner of the index and authenticate its peer before using it.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{RefreshReply, RootRequest, StreamEvent};

#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

/// The same upper bound used for a public WebSocket message.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const PROTOCOL_VERSION: u8 = 1;

/// Requests and their replies carry an ID so concurrent work cannot be
/// confused with a later request after a connection is replaced.
#[derive(Debug, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub version: u8,
    pub id: u64,
    pub message: T,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Roots,
    Refresh { root: RootRequest },
    Force { root: RootRequest },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Response {
    /// A fresh unpredictable value on each indexer start fences old tickets.
    Hello {
        instance: String,
    },
    Roots {
        roots: Vec<RootRequest>,
    },
    Refresh {
        reply: RefreshReply,
    },
    /// A generation is assigned only after the indexer accepts the request.
    Force {
        generation: Option<u64>,
    },
    Completed {
        generation: u64,
        error: Option<String>,
    },
    /// Preview events remain provisional; they do not advance the index.
    Event {
        event: Box<StreamEvent>,
    },
}

struct Limited(Vec<u8>);

impl Write for Limited {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_FRAME_BYTES.saturating_sub(self.0.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "local bridge frame too large",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Write one complete length-prefixed frame, rejecting oversize data before
/// writing any part of it to the connection.
pub fn write_frame<T: Serialize>(writer: &mut impl Write, id: u64, message: T) -> io::Result<()> {
    let mut body = Limited(Vec::new());
    serde_json::to_writer(
        &mut body,
        &Envelope {
            version: PROTOCOL_VERSION,
            id,
            message,
        },
    )
    .map_err(io::Error::other)?;
    writer.write_all(&(body.0.len() as u32).to_be_bytes())?;
    writer.write_all(&body.0)
}

/// Read exactly one bounded frame. A malformed length, body or protocol
/// version closes the connection instead of attempting to recover framing.
pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<Envelope<T>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid local bridge frame length",
        ));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    let frame: Envelope<T> = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if frame.version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported local bridge protocol version",
        ));
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_reject_invalid_frames() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, 42, Request::Roots).unwrap();
        let frame = read_frame::<Request>(&mut bytes.as_slice()).unwrap();
        assert_eq!(frame.id, 42);
        assert!(matches!(frame.message, Request::Roots));
        assert!(read_frame::<Request>(&mut [0xff; 4].as_slice()).is_err());
        assert!(read_frame::<Request>(&mut [0, 0, 0, 0].as_slice()).is_err());
        assert!(read_frame::<Request>(&mut [0, 0, 0, 2, b'{'].as_slice()).is_err());
        let invalid_version = br#"{"version":2,"id":1,"message":{"op":"roots"}}"#;
        let mut bad_frame = (invalid_version.len() as u32).to_be_bytes().to_vec();
        bad_frame.extend_from_slice(invalid_version);
        assert!(read_frame::<Request>(&mut bad_frame.as_slice()).is_err());
    }

    #[test]
    fn oversized_messages_never_write_a_partial_frame() {
        let mut output = Vec::new();
        let large = "x".repeat(MAX_FRAME_BYTES);
        assert!(write_frame(&mut output, 1, large).is_err());
        assert!(output.is_empty());
    }
}
