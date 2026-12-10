//! Bounded messages for a local indexer/server connection.
//!
//! This codec is not an authentication mechanism. The transport must restrict
//! access to the owner of the index and authenticate its peer before using it.

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{RefreshReply, RootRequest, StreamEvent};

#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

/// The same upper bound used for a public WebSocket message.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const PROTOCOL_VERSION: u8 = 1;
const MAX_PENDING: usize = 64;

/// Tracks outstanding forced scans for one authenticated indexer connection.
/// Replacing or losing the connection invalidates every pending request.
#[derive(Default)]
pub struct SessionFence {
    instance: Option<String>,
    pending: BTreeMap<u64, Option<u64>>,
}

impl SessionFence {
    /// Returns request IDs that must be failed by the caller.
    pub fn attach(&mut self, instance: String) -> io::Result<Vec<u64>> {
        if instance.len() != 32 || !instance.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid bridge instance",
            ));
        }
        let interrupted = self.disconnect();
        self.instance = Some(instance);
        Ok(interrupted)
    }

    pub fn disconnect(&mut self) -> Vec<u64> {
        self.instance = None;
        std::mem::take(&mut self.pending).into_keys().collect()
    }

    pub fn begin(&mut self, id: u64) -> io::Result<()> {
        if self.instance.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "indexer bridge is disconnected",
            ));
        }
        if self.pending.len() >= MAX_PENDING {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "too many bridge requests",
            ));
        }
        if self.pending.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "duplicate bridge request ID",
            ));
        }
        self.pending.insert(id, None);
        Ok(())
    }

    pub fn admit(&mut self, id: u64, generation: u64) -> io::Result<()> {
        if self
            .pending
            .values()
            .any(|value| *value == Some(generation))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate bridge generation",
            ));
        }
        let pending = self
            .pending
            .get_mut(&id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown bridge request"))?;
        if pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bridge request already admitted",
            ));
        }
        *pending = Some(generation);
        Ok(())
    }

    pub fn accepts(&self, instance: &str, generation: u64) -> bool {
        self.instance.as_deref() == Some(instance)
            && self
                .pending
                .values()
                .any(|value| *value == Some(generation))
    }

    /// Remove a request rejected before a generation was assigned.
    pub fn reject(&mut self, id: u64) -> bool {
        if self.pending.get(&id) != Some(&None) {
            return false;
        }
        self.pending.remove(&id);
        true
    }

    pub fn finish(&mut self, id: u64, instance: &str, generation: u64) -> bool {
        if self.instance.as_deref() != Some(instance)
            || self.pending.get(&id) != Some(&Some(generation))
        {
            return false;
        }
        self.pending.remove(&id);
        true
    }
}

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
    fn connection_replacement_invalidates_requests_and_old_generations() {
        let mut fence = SessionFence::default();
        let first = "1".repeat(32);
        let second = "2".repeat(32);
        assert!(fence.begin(1).is_err());
        assert!(fence.attach(first.clone()).unwrap().is_empty());
        fence.begin(1).unwrap();
        fence.admit(1, 9).unwrap();
        assert!(fence.accepts(&first, 9));
        assert!(fence.admit(1, 10).is_err());
        assert!(fence.accepts(&first, 9));
        assert!(fence.attach("invalid".into()).is_err());
        assert!(fence.accepts(&first, 9));
        assert!(!fence.finish(1, &second, 9));
        assert_eq!(fence.attach(second.clone()).unwrap(), vec![1]);
        assert!(!fence.accepts(&first, 9));
        fence.begin(2).unwrap();
        fence.admit(2, 9).unwrap();
        assert!(!fence.finish(2, &first, 9));
        assert!(fence.finish(2, &second, 9));
        assert!(!fence.finish(2, &second, 9));
    }

    #[test]
    fn pending_requests_are_bounded_and_rejections_release_capacity() {
        let mut fence = SessionFence::default();
        fence.attach("a".repeat(32)).unwrap();
        for id in 0..MAX_PENDING as u64 {
            fence.begin(id).unwrap();
        }
        assert_eq!(
            fence.begin(100).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(fence.reject(0));
        assert!(!fence.reject(0));
        fence.begin(100).unwrap();
        fence.admit(100, 7).unwrap();
        assert!(!fence.reject(100));
        assert!(fence.accepts(&"a".repeat(32), 7));
    }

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
