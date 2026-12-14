use std::{
    cell::RefCell,
    io::{self, Read, Seek, Write},
    sync::{Arc, atomic::AtomicBool},
};

use bincode::Options;
use rusqlite::Connection;
use serde::{
    Serialize, Serializer,
    de::DeserializeOwned,
    ser::{Error as _, SerializeSeq, SerializeStruct},
};

use super::{EntryDelta, storage::Stamp};
use super::{
    Error,
    generated::{InsertCommit, InsertCommitChunk, PageCommitDelta, ReadCommitChunk},
    queries::{ReadQuery, WriteQuery},
    storage::{
        JournalRoot, MAX_PAYLOAD_BYTES, NativePath, Record, StagedJournalRoot, decode_issue_kind,
    },
};
use crate::snapshot::{EntryId, ScanIssue, SnapshotTimes};

// Keep this in sync with the constraint in sql/commit_chunks.sql.
const CHUNK_BYTES: usize = 256 * 1024;

// A single journal record is bounded independently of the size of its commit.
// This is a decoder limit, not a bound on the number of entries in a revision.
const ITEM_BYTES: u64 = 1024 * 1024;
const ISSUE_FRAGMENT_BYTES: usize = 64 * 1024;

fn item<T: DeserializeOwned>(reader: &mut ChunkReader<'_>) -> Result<T, Error> {
    bounded_item(reader)
}

fn bounded_item<T: DeserializeOwned>(reader: &mut impl Read) -> Result<T, Error> {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(ITEM_BYTES)
        .deserialize_from(reader)
        .map_err(|error| match error.as_ref() {
            bincode::ErrorKind::SizeLimit => {
                Error::limit("semantic replay item", ITEM_BYTES as u32, "encoded bytes")
            }
            _ => Error::Encoding(error),
        })
}

fn copy_cancelled(
    reader: &mut impl Read,
    writer: &mut impl Write,
    cancelled: &AtomicBool,
) -> Result<u64, Error> {
    let mut buffer = [0_u8; 64 * 1024];
    let mut copied = 0_u64;
    loop {
        super::retire::check_cancelled(cancelled)?;
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok(copied);
        }
        writer.write_all(&buffer[..count])?;
        copied = copied
            .checked_add(count as u64)
            .ok_or(Error::Invalid("journal copy size overflow"))?;
    }
}

/// Rewrite a legacy inline journal through SQLite's incremental BLOB API.
/// This retains the original format and copies unaffected roots byte-for-byte.
pub(super) fn remove_legacy_root(
    connection: &Connection,
    revision: i64,
    format: i64,
    removed: &NativePath,
    staging: &std::path::Path,
    cancelled: &AtomicBool,
) -> Result<bool, Error> {
    if !matches!(format, 1 | 2) {
        return Err(Error::Invalid("unsupported legacy journal format"));
    }
    let mut blob = connection.blob_open("main", "commits", "data", revision, true)?;
    let size =
        u64::try_from(blob.len()).map_err(|_| Error::Invalid("invalid legacy journal size"))?;
    let roots: u64 = bounded_item(&mut blob)?;
    if roots > 4096 {
        return Err(Error::Invalid("too many legacy journal roots"));
    }
    let mut kept = Vec::new();
    let mut changed = false;
    for _ in 0..roots {
        super::retire::check_cancelled(cancelled)?;
        let start = blob.stream_position()?;
        let root: NativePath = bounded_item(&mut blob)?;
        let selected = root == *removed;
        if selected && changed {
            return Err(Error::Invalid("duplicate legacy journal root"));
        }
        changed |= selected;
        let upserts: u64 = bounded_item(&mut blob)?;
        if upserts > size {
            return Err(Error::Invalid("invalid legacy journal entry count"));
        }
        for _ in 0..upserts {
            super::retire::check_cancelled(cancelled)?;
            let _: Record = bounded_item(&mut blob)?;
        }
        let removals: u64 = bounded_item(&mut blob)?;
        if removals > size {
            return Err(Error::Invalid("invalid legacy journal removal count"));
        }
        for _ in 0..removals {
            super::retire::check_cancelled(cancelled)?;
            let _: EntryId = bounded_item(&mut blob)?;
        }
        let _: Stamp = bounded_item(&mut blob)?;
        match bounded_item::<u8>(&mut blob)? {
            0 => {}
            1 => skip_legacy_scan(&mut blob, size, cancelled)?,
            _ => return Err(Error::Invalid("invalid legacy journal scan option")),
        }
        if format == 2 {
            let subtrees: u64 = bounded_item(&mut blob)?;
            if subtrees > size {
                return Err(Error::Invalid("invalid legacy subtree count"));
            }
            for _ in 0..subtrees {
                super::retire::check_cancelled(cancelled)?;
                let _: EntryId = bounded_item(&mut blob)?;
                let _: NativePath = bounded_item(&mut blob)?;
                skip_legacy_scan(&mut blob, size, cancelled)?;
            }
        }
        let end = blob.stream_position()?;
        if end < start || end > size {
            return Err(Error::Invalid("invalid legacy root range"));
        }
        if !selected {
            kept.push((start, end));
        }
    }
    if blob.stream_position()? != size {
        return Err(Error::Invalid("legacy journal has trailing bytes"));
    }
    if !changed {
        return Ok(false);
    }
    let mut temporary = tempfile::tempfile_in(staging)?;
    bincode::serialize_into(&mut temporary, &(kept.len() as u64))?;
    for (start, end) in kept {
        blob.seek(io::SeekFrom::Start(start))?;
        let length = end - start;
        if copy_cancelled(&mut (&mut blob).take(length), &mut temporary, cancelled)? != length {
            return Err(Error::Invalid("truncated legacy journal root"));
        }
    }
    drop(blob);
    let size = temporary.stream_position()?;
    let sqlite_size = i32::try_from(size)
        .map_err(|_| Error::Invalid("legacy journal exceeds SQLite BLOB limit"))?;
    temporary.rewind()?;
    if connection.execute(
        "UPDATE commits SET data = zeroblob(?1) WHERE revision = ?2 AND format = ?3",
        rusqlite::params![sqlite_size, revision, format],
    )? != 1
    {
        return Err(Error::Invalid("legacy journal changed while retiring root"));
    }
    let mut output = connection.blob_open("main", "commits", "data", revision, false)?;
    if copy_cancelled(&mut temporary, &mut output, cancelled)? != size {
        return Err(Error::Invalid("rewritten legacy journal size changed"));
    }
    output.flush()?;
    Ok(true)
}

fn skip_legacy_scan(
    reader: &mut impl Read,
    size: u64,
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    let _: [Stamp; 3] = bounded_item(reader)?;
    let issues: u64 = bounded_item(reader)?;
    if issues > size {
        return Err(Error::Invalid("invalid legacy issue count"));
    }
    for _ in 0..issues {
        super::retire::check_cancelled(cancelled)?;
        let _: NativePath = bounded_item(reader)?;
        let _: String = bounded_item(reader)?;
        let length: u64 = bounded_item(reader)?;
        if length >= u64::from(MAX_PAYLOAD_BYTES) || length > size {
            return Err(Error::limit(
                "legacy scan issue",
                MAX_PAYLOAD_BYTES,
                "encoded bytes",
            ));
        }
        let mut remaining = length;
        let mut carry = [0; 3];
        let mut carry_len = 0;
        let mut buffer = [0; 8192];
        while remaining != 0 {
            super::retire::check_cancelled(cancelled)?;
            let count = usize::try_from(remaining.min(buffer.len() as u64))
                .map_err(|_| Error::Invalid("invalid issue length"))?;
            reader.read_exact(&mut buffer[..count])?;
            (carry, carry_len) = validate_issue_utf8(carry, carry_len, &buffer[..count])?;
            remaining -= count as u64;
        }
        if carry_len != 0 {
            return Err(Error::Invalid("invalid scan issue UTF-8"));
        }
    }
    Ok(())
}

/// Locate removals without retaining upserts. The journal stores upserts first,
/// but the public replay contract applies removals first. `budget` bounds the
/// number of decoded records in this step; callers resume from the returned
/// byte position and remaining count.
fn seek_removals(
    connection: &Connection,
    cache: &ChunkCache,
    revision: i64,
    size: usize,
    offset: usize,
    remaining: u64,
    budget: u32,
) -> Result<(usize, u64), Error> {
    if budget == 0 {
        return Err(Error::Invalid("zero journal decode budget"));
    }
    let mut reader = ChunkReader::at_cached(connection, revision, size, offset, cache)
        .map_err(|error| Error::Encoding(Box::new(bincode::ErrorKind::Io(error))))?;
    let count = remaining.min(u64::from(budget));
    let mut processed = 0;
    for _ in 0..count {
        let _: Record = item(&mut reader)?;
        processed += 1;
        if size - reader.remaining - offset >= 4 * 1024 * 1024 {
            break;
        }
    }
    Ok((size - reader.remaining, remaining - processed))
}

/// Decode exactly one scan issue; callers retain the remaining issue count in
/// their cursor instead of decoding the journal's entire issue vector.
fn issue(reader: &mut ChunkReader<'_>) -> Result<ScanIssue, Error> {
    let (path, kind, message): (NativePath, String, String) = item(reader)?;
    Ok(ScanIssue {
        path: path.decode()?,
        kind: decode_issue_kind(&kind),
        message,
    })
}

fn validate_issue_utf8(
    pending: [u8; 3],
    pending_len: u8,
    bytes: &[u8],
) -> Result<([u8; 3], u8), Error> {
    if pending_len as usize > pending.len() {
        return Err(Error::Invalid("invalid scan issue UTF-8 state"));
    }
    let mut combined = Vec::with_capacity(pending_len as usize + bytes.len());
    combined.extend_from_slice(&pending[..pending_len as usize]);
    combined.extend_from_slice(bytes);
    let mut next = [0; 3];
    match std::str::from_utf8(&combined) {
        Ok(_) => Ok((next, 0)),
        Err(error) if error.error_len().is_none() => {
            let tail = &combined[error.valid_up_to()..];
            if tail.len() > next.len() {
                return Err(Error::Invalid("invalid scan issue UTF-8"));
            }
            next[..tail.len()].copy_from_slice(tail);
            Ok((next, tail.len() as u8))
        }
        Err(_) => Err(Error::Invalid("invalid scan issue UTF-8")),
    }
}

/// The decoder's events form one atomic revision. Scan issues are individual
/// events so a large issue vector never has to be materialized.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SemanticEvent {
    Root {
        #[serde(with = "crate::api::codec::path")]
        path: std::path::PathBuf,
    },
    Entry(EntryDelta),
    Reference {
        #[serde(with = "crate::api::codec::time")]
        time: std::time::SystemTime,
    },
    ScanBegin {
        subtree: Option<SemanticSubtree>,
        times: SnapshotTimes,
    },
    ScanIssue(ScanIssue),
    ScanIssueBegin {
        #[serde(with = "crate::api::codec::path")]
        path: std::path::PathBuf,
        #[serde(with = "crate::api::codec::issue_kind")]
        kind: io::ErrorKind,
        message_bytes: u64,
    },
    ScanIssueChunk {
        offset: u64,
        data_hex: String,
    },
    ScanIssueEnd,
    ScanEnd,
    RootEnd,
    End,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SemanticSubtree {
    pub entry: EntryId,
    #[serde(with = "crate::api::codec::path")]
    pub path: std::path::PathBuf,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
enum Phase {
    Start,
    Root,
    Seek {
        start: usize,
        count: u64,
        remaining: u64,
    },
    Remove {
        start: usize,
        count: u64,
        remaining: u64,
    },
    Upsert {
        remaining: u64,
        after: usize,
    },
    Reference,
    RootScan,
    Issues {
        remaining: u64,
        subtrees: Option<u64>,
    },
    SubtreeCount,
    Subtree {
        remaining: u64,
    },
    RootEnd,
    Done,
    IssueFragments {
        remaining_issues: u64,
        subtrees: Option<u64>,
        message_bytes: u64,
        emitted: u64,
        pending: [u8; 3],
        pending_len: u8,
    },
    IssueEnd {
        remaining_issues: u64,
        subtrees: Option<u64>,
    },
}

/// This cursor carries only fixed-size counters and offsets. A caller may
/// persist it between bounded steps while reopening the read transaction.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct SemanticCursor {
    offset: usize,
    roots: u64,
    phase: Phase,
}

impl Default for SemanticCursor {
    fn default() -> Self {
        Self {
            offset: 0,
            roots: 0,
            phase: Phase::Start,
        }
    }
}

fn scan_header(reader: &mut ChunkReader<'_>) -> Result<(SnapshotTimes, u64), Error> {
    let [started, finished, reference]: [Stamp; 3] = item(reader)?;
    Ok((
        SnapshotTimes {
            started_at: started.decode()?,
            finished_at: finished.decode()?,
            reference_at: reference.decode()?,
        },
        item(reader)?,
    ))
}

impl SemanticCursor {
    /// A step decodes at most one semantic item or one bounded seek batch.
    /// `None` is progress without an event, never an implicit end marker.
    pub(super) fn step(
        &mut self,
        connection: &Connection,
        cache: &ChunkCache,
        revision: i64,
        size: usize,
        budget: u32,
        fragment_issues: bool,
    ) -> Result<Option<SemanticEvent>, Error> {
        if budget == 0 {
            return Err(Error::Invalid("zero journal decode budget"));
        }
        let mut next = self.clone();
        let mut reader = ChunkReader::at_cached(connection, revision, size, next.offset, cache)
            .map_err(|error| Error::Encoding(Box::new(bincode::ErrorKind::Io(error))))?;
        let mut jumped = false;
        let event = match next.phase.clone() {
            Phase::Start => {
                next.roots = item(&mut reader)?;
                next.phase = Phase::Root;
                None
            }
            Phase::Root if next.roots == 0 => {
                if reader.remaining != 0 {
                    return Err(Error::Invalid("commit journal has trailing bytes"));
                }
                next.phase = Phase::Done;
                Some(SemanticEvent::End)
            }
            Phase::Root => {
                let root: NativePath = item(&mut reader)?;
                let count: u64 = item(&mut reader)?;
                let start = size - reader.remaining;
                next.phase = Phase::Seek {
                    start,
                    count,
                    remaining: count,
                };
                Some(SemanticEvent::Root {
                    path: root.decode()?,
                })
            }
            Phase::Seek {
                start,
                count,
                remaining,
            } => {
                let (offset, left) = seek_removals(
                    connection,
                    cache,
                    revision,
                    size,
                    next.offset,
                    remaining,
                    budget,
                )?;
                next.offset = offset;
                jumped = true;
                if left == 0 {
                    let mut removals = ChunkReader::at_cached(
                        connection, revision, size, offset, cache,
                    )
                    .map_err(|error| Error::Encoding(Box::new(bincode::ErrorKind::Io(error))))?;
                    let n = item(&mut removals)?;
                    next.offset = size - removals.remaining;
                    next.phase = Phase::Remove {
                        start,
                        count,
                        remaining: n,
                    };
                } else {
                    next.phase = Phase::Seek {
                        start,
                        count,
                        remaining: left,
                    };
                }
                None
            }
            Phase::Remove {
                start,
                count,
                remaining: 0,
            } => {
                let after = next.offset;
                next.offset = start;
                jumped = true;
                next.phase = Phase::Upsert {
                    remaining: count,
                    after,
                };
                None
            }
            Phase::Remove {
                start,
                count,
                remaining,
            } => {
                let id = item(&mut reader)?;
                next.phase = Phase::Remove {
                    start,
                    count,
                    remaining: remaining - 1,
                };
                Some(SemanticEvent::Entry(EntryDelta::Remove(id)))
            }
            Phase::Upsert {
                remaining: 0,
                after,
            } => {
                next.offset = after;
                jumped = true;
                next.phase = Phase::Reference;
                None
            }
            Phase::Upsert { remaining, after } => {
                let record: Record = item(&mut reader)?;
                next.phase = Phase::Upsert {
                    remaining: remaining - 1,
                    after,
                };
                Some(SemanticEvent::Entry(EntryDelta::Upsert(Box::new(
                    record.indexed()?,
                ))))
            }
            Phase::Reference => {
                let reference: Stamp = item(&mut reader)?;
                next.phase = Phase::RootScan;
                Some(SemanticEvent::Reference {
                    time: reference.decode()?,
                })
            }
            Phase::RootScan => match item::<u8>(&mut reader)? {
                0 => {
                    next.phase = Phase::SubtreeCount;
                    None
                }
                1 => {
                    let (times, remaining) = scan_header(&mut reader)?;
                    next.phase = Phase::Issues {
                        remaining,
                        subtrees: None,
                    };
                    Some(SemanticEvent::ScanBegin {
                        subtree: None,
                        times,
                    })
                }
                _ => return Err(Error::Invalid("invalid journal scan option")),
            },
            Phase::Issues {
                remaining: 0,
                subtrees,
            } => {
                next.phase = match subtrees {
                    None => Phase::SubtreeCount,
                    Some(remaining) => Phase::Subtree { remaining },
                };
                Some(SemanticEvent::ScanEnd)
            }
            Phase::Issues {
                remaining,
                subtrees,
            } => {
                if fragment_issues {
                    let path: NativePath = item(&mut reader)?;
                    let kind: String = item(&mut reader)?;
                    let message_bytes: u64 = item(&mut reader)?;
                    if message_bytes >= u64::from(MAX_PAYLOAD_BYTES) {
                        return Err(Error::limit(
                            "scan issue message",
                            MAX_PAYLOAD_BYTES,
                            "encoded bytes",
                        ));
                    }
                    if message_bytes > reader.remaining as u64 {
                        return Err(Error::Invalid("truncated scan issue message"));
                    }
                    let path = path.decode()?;
                    let kind = decode_issue_kind(&kind);
                    if message_bytes <= ISSUE_FRAGMENT_BYTES as u64 {
                        let mut bytes = vec![0; message_bytes as usize];
                        reader.read_exact(&mut bytes).map_err(|error| {
                            Error::Encoding(Box::new(bincode::ErrorKind::Io(error)))
                        })?;
                        let message = String::from_utf8(bytes)
                            .map_err(|_| Error::Invalid("invalid scan issue UTF-8"))?;
                        next.phase = Phase::Issues {
                            remaining: remaining - 1,
                            subtrees,
                        };
                        Some(SemanticEvent::ScanIssue(ScanIssue {
                            path,
                            kind,
                            message,
                        }))
                    } else {
                        next.phase = Phase::IssueFragments {
                            remaining_issues: remaining - 1,
                            subtrees,
                            message_bytes,
                            emitted: 0,
                            pending: [0; 3],
                            pending_len: 0,
                        };
                        Some(SemanticEvent::ScanIssueBegin {
                            path,
                            kind,
                            message_bytes,
                        })
                    }
                } else {
                    let result = issue(&mut reader)?;
                    next.phase = Phase::Issues {
                        remaining: remaining - 1,
                        subtrees,
                    };
                    Some(SemanticEvent::ScanIssue(result))
                }
            }
            Phase::IssueFragments {
                remaining_issues,
                subtrees,
                message_bytes,
                emitted,
                pending,
                pending_len,
            } => {
                if emitted >= message_bytes {
                    return Err(Error::Invalid("invalid scan issue fragment offset"));
                }
                let count =
                    usize::try_from((message_bytes - emitted).min(ISSUE_FRAGMENT_BYTES as u64))
                        .map_err(|_| Error::Invalid("invalid scan issue length"))?;
                let mut bytes = vec![0; count];
                reader
                    .read_exact(&mut bytes)
                    .map_err(|error| Error::Encoding(Box::new(bincode::ErrorKind::Io(error))))?;
                let (pending, pending_len) = validate_issue_utf8(pending, pending_len, &bytes)?;
                let after = emitted + count as u64;
                if after == message_bytes {
                    if pending_len != 0 {
                        return Err(Error::Invalid("invalid scan issue UTF-8"));
                    }
                    next.phase = Phase::IssueEnd {
                        remaining_issues,
                        subtrees,
                    };
                } else {
                    next.phase = Phase::IssueFragments {
                        remaining_issues,
                        subtrees,
                        message_bytes,
                        emitted: after,
                        pending,
                        pending_len,
                    };
                }
                Some(SemanticEvent::ScanIssueChunk {
                    offset: emitted,
                    data_hex: hex::encode(bytes),
                })
            }
            Phase::IssueEnd {
                remaining_issues,
                subtrees,
            } => {
                next.phase = Phase::Issues {
                    remaining: remaining_issues,
                    subtrees,
                };
                Some(SemanticEvent::ScanIssueEnd)
            }
            Phase::SubtreeCount => {
                let remaining = item(&mut reader)?;
                next.phase = Phase::Subtree { remaining };
                None
            }
            Phase::Subtree { remaining: 0 } => {
                next.phase = Phase::RootEnd;
                None
            }
            Phase::Subtree { remaining } => {
                let id = item(&mut reader)?;
                let path: NativePath = item(&mut reader)?;
                let (times, issues) = scan_header(&mut reader)?;
                next.phase = Phase::Issues {
                    remaining: issues,
                    subtrees: Some(remaining - 1),
                };
                Some(SemanticEvent::ScanBegin {
                    subtree: Some(SemanticSubtree {
                        entry: id,
                        path: path.decode()?,
                    }),
                    times,
                })
            }
            Phase::RootEnd => {
                next.roots -= 1;
                next.phase = Phase::Root;
                Some(SemanticEvent::RootEnd)
            }
            Phase::Done => return Err(Error::Invalid("journal already decoded")),
        };
        if !jumped {
            next.offset = size - reader.remaining;
        }
        *self = next;
        Ok(event)
    }
}

#[cfg(test)]
pub(super) fn write(
    connection: &Connection,
    revision: i64,
    roots: &[JournalRoot],
) -> Result<(), Error> {
    write_serialized(connection, revision, roots)
}

pub(super) fn write_staged(
    connection: &Connection,
    revision: i64,
    roots: &[StagedJournalRoot],
) -> Result<(), Error> {
    write_serialized(connection, revision, &StagedJournal { connection, roots })
}

fn write_serialized<T: Serialize + ?Sized>(
    connection: &Connection,
    revision: i64,
    roots: &T,
) -> Result<(), Error> {
    let size = i64::try_from(bincode::serialized_size(roots)?)
        .map_err(|_| Error::Invalid("commit journal exceeds SQLite integer range"))?;
    InsertCommit::builder()
        .revision(revision)
        .payload_size(Some(size))
        .build()
        .execute(connection)?;

    let mut writer = ChunkWriter {
        connection,
        revision,
        ordinal: 0,
        buffer: Vec::with_capacity(CHUNK_BYTES),
    };
    bincode::serialize_into(&mut writer, roots)?;
    writer
        .flush()
        .map_err(|error| Error::Encoding(Box::new(bincode::ErrorKind::Io(error))))?;
    Ok(())
}

/// Remove one root from a chunked journal while preserving the exact bytes of
/// every other root. Decoding and copying are bounded independently of the
/// number of entries in the revision; the temporary file lives beside the DB.
pub(super) fn remove_root(
    connection: &Connection,
    revision: i64,
    size: usize,
    removed: &NativePath,
    staging: &std::path::Path,
    cancelled: &AtomicBool,
) -> Result<bool, Error> {
    let decoder = SemanticDecoder::new(connection, revision, size);
    let mut cursor = SemanticCursor::default();
    let mut active: Option<(usize, bool)> = None;
    let mut kept = Vec::new();
    let mut changed = false;
    let mut roots_seen = 0_usize;
    loop {
        super::retire::check_cancelled(cancelled)?;
        let before = cursor.offset;
        match decoder.step(&mut cursor, 256, true)? {
            Some(SemanticEvent::Root { path }) => {
                roots_seen += 1;
                if active.is_some() || roots_seen > 4096 {
                    return Err(Error::Invalid("invalid journal root sequence"));
                }
                let selected = NativePath::new(&path) == *removed;
                if selected && changed {
                    return Err(Error::Invalid("duplicate journal root"));
                }
                changed |= selected;
                active = Some((before, selected));
            }
            Some(SemanticEvent::RootEnd) => {
                let (start, selected) = active
                    .take()
                    .ok_or(Error::Invalid("invalid journal root boundary"))?;
                if cursor.offset < start {
                    return Err(Error::Invalid("invalid journal root range"));
                }
                if !selected {
                    kept.push((start, cursor.offset));
                }
            }
            Some(SemanticEvent::End) => {
                if active.is_some() {
                    return Err(Error::Invalid("unfinished journal root"));
                }
                break;
            }
            _ => {}
        }
    }
    if !changed {
        return Ok(false);
    }
    let mut temporary = tempfile::tempfile_in(staging)?;
    bincode::serialize_into(&mut temporary, &(kept.len() as u64))?;
    for (start, end) in kept {
        let length = end
            .checked_sub(start)
            .ok_or(Error::Invalid("invalid journal root range"))?;
        let reader = ChunkReader::at(connection, revision, size, start)?;
        let copied = copy_cancelled(&mut reader.take(length as u64), &mut temporary, cancelled)?;
        if copied != length as u64 {
            return Err(Error::Invalid("truncated journal root"));
        }
    }
    let length = temporary.stream_position()?;
    let length = i64::try_from(length)
        .map_err(|_| Error::Invalid("rewritten journal exceeds SQLite integer range"))?;
    temporary.rewind()?;
    connection.execute("DELETE FROM commit_chunks WHERE revision = ?1", [revision])?;
    if connection.execute(
        "UPDATE commits SET payload_size = ?1 WHERE revision = ?2 AND format = 3",
        rusqlite::params![length, revision],
    )? != 1
    {
        return Err(Error::Invalid("journal changed while retiring root"));
    }
    let mut writer = ChunkWriter {
        connection,
        revision,
        ordinal: 0,
        buffer: Vec::with_capacity(CHUNK_BYTES),
    };
    let written = copy_cancelled(&mut temporary, &mut writer, cancelled)?;
    writer.flush()?;
    if written != length as u64 {
        return Err(Error::Invalid("rewritten journal size changed"));
    }
    Ok(true)
}

struct StagedJournal<'a> {
    connection: &'a Connection,
    roots: &'a [StagedJournalRoot],
}

impl Serialize for StagedJournal<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.roots.len()))?;
        for root in self.roots {
            sequence.serialize_element(&StagedRoot {
                connection: self.connection,
                root,
            })?;
        }
        sequence.end()
    }
}

struct StagedRoot<'a> {
    connection: &'a Connection,
    root: &'a StagedJournalRoot,
}

impl Serialize for StagedRoot<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serializer.serialize_struct("JournalRoot", 6)?;
        value.serialize_field("root", &self.root.root)?;
        value.serialize_field(
            "upsert",
            &StagedDelta {
                connection: self.connection,
                root: &self.root.root,
                kind: 1,
                count: self.root.upsert_count,
            },
        )?;
        value.serialize_field(
            "removed",
            &StagedDelta {
                connection: self.connection,
                root: &self.root.root,
                kind: 0,
                count: self.root.removed_count,
            },
        )?;
        value.serialize_field("reference", &self.root.reference)?;
        value.serialize_field("scan", &self.root.scan)?;
        value.serialize_field("subtree_scans", &self.root.subtree_scans)?;
        value.end()
    }
}

struct StagedDelta<'a> {
    connection: &'a Connection,
    root: &'a NativePath,
    kind: i64,
    count: usize,
}

impl Serialize for StagedDelta<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.count))?;
        let mut after = 0_i64;
        let mut visited = 0;
        loop {
            let page = PageCommitDelta::builder()
                .root(&self.root.0)
                .kind(self.kind)
                .after(after)
                .limit(512)
                .build()
                .map(self.connection, Ok::<_, rusqlite::Error>)
                .map_err(S::Error::custom)?;
            if page.is_empty() {
                break;
            }
            for item in page {
                after = item.entry;
                visited += 1;
                if visited > self.count {
                    return Err(S::Error::custom("staged commit has extra entries"));
                }
                if self.kind == 0 {
                    let id = u64::try_from(item.entry).map_err(S::Error::custom)?;
                    sequence.serialize_element(&EntryId(id))?;
                } else {
                    let record: Record =
                        bincode::deserialize(&item.data).map_err(S::Error::custom)?;
                    sequence.serialize_element(&record)?;
                }
            }
        }
        if visited != self.count {
            return Err(S::Error::custom("staged commit is incomplete"));
        }
        sequence.end()
    }
}

struct ChunkWriter<'a> {
    connection: &'a Connection,
    revision: i64,
    ordinal: i64,
    buffer: Vec<u8>,
}

impl Write for ChunkWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = bytes.len().min(CHUNK_BYTES - self.buffer.len());
        self.buffer.extend_from_slice(&bytes[..count]);
        if self.buffer.len() == CHUNK_BYTES {
            self.flush()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        InsertCommitChunk::builder()
            .revision(self.revision)
            .ordinal(self.ordinal)
            .data(&self.buffer)
            .build()
            .execute(self.connection)
            .map_err(io::Error::other)?;
        self.ordinal += 1;
        self.buffer.clear();
        Ok(())
    }
}

pub(super) fn read(
    connection: &Connection,
    revision: i64,
    size: i64,
) -> Result<Vec<JournalRoot>, Error> {
    if !(0..=i64::from(MAX_PAYLOAD_BYTES)).contains(&size) {
        return Err(Error::limit(
            "commit journal",
            MAX_PAYLOAD_BYTES,
            "encoded bytes",
        ));
    }
    let mut reader = ChunkReader::at(connection, revision, size as usize, 0)
        .map_err(|error| Error::Encoding(Box::new(bincode::ErrorKind::Io(error))))?;
    let journal = bincode::deserialize_from(&mut reader)?;
    if reader.remaining != 0 {
        return Err(Error::Invalid("commit journal has trailing bytes"));
    }
    Ok(journal)
}

type CachedChunk = (i64, i64, Arc<[u8]>);
#[derive(Default)]
pub(crate) struct ChunkCache(RefCell<Option<CachedChunk>>);

pub(crate) struct SemanticDecoder<'a> {
    connection: &'a Connection,
    revision: i64,
    size: usize,
    cache: ChunkCache,
}

impl<'a> SemanticDecoder<'a> {
    pub(crate) fn new(connection: &'a Connection, revision: i64, size: usize) -> Self {
        Self {
            connection,
            revision,
            size,
            cache: ChunkCache::default(),
        }
    }

    pub(crate) fn step(
        &self,
        cursor: &mut SemanticCursor,
        budget: u32,
        fragment_issues: bool,
    ) -> Result<Option<SemanticEvent>, Error> {
        cursor.step(
            self.connection,
            &self.cache,
            self.revision,
            self.size,
            budget,
            fragment_issues,
        )
    }
}

struct ChunkReader<'a> {
    connection: &'a Connection,
    cache: Option<&'a ChunkCache>,
    revision: i64,
    ordinal: i64,
    remaining: usize,
    buffer: io::Cursor<Arc<[u8]>>,
}

impl<'a> ChunkReader<'a> {
    /// Open a journal at a byte offset without reading earlier chunks.
    fn at(
        connection: &'a Connection,
        revision: i64,
        size: usize,
        offset: usize,
    ) -> io::Result<Self> {
        Self::open(connection, revision, size, offset, None)
    }

    fn at_cached(
        connection: &'a Connection,
        revision: i64,
        size: usize,
        offset: usize,
        cache: &'a ChunkCache,
    ) -> io::Result<Self> {
        Self::open(connection, revision, size, offset, Some(cache))
    }

    fn open(
        connection: &'a Connection,
        revision: i64,
        size: usize,
        offset: usize,
        cache: Option<&'a ChunkCache>,
    ) -> io::Result<Self> {
        if offset > size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "journal offset exceeds size",
            ));
        }
        let ordinal = offset / CHUNK_BYTES;
        let within = offset % CHUNK_BYTES;
        let mut reader = Self {
            connection,
            cache,
            revision,
            ordinal: i64::try_from(ordinal).map_err(io::Error::other)?,
            remaining: size - ordinal * CHUNK_BYTES,
            buffer: io::Cursor::new(Arc::from([])),
        };
        if within != 0 {
            reader.load()?;
            reader.buffer.set_position(within as u64);
            reader.remaining -= within;
        }
        Ok(reader)
    }

    fn load(&mut self) -> io::Result<()> {
        let cached = self.cache.and_then(|cache| {
            cache
                .0
                .borrow()
                .as_ref()
                .and_then(|(revision, ordinal, bytes)| {
                    (*revision == self.revision && *ordinal == self.ordinal)
                        .then(|| Arc::clone(bytes))
                })
        });
        let bytes = if let Some(bytes) = cached {
            bytes
        } else {
            let row = ReadCommitChunk::builder()
                .revision(self.revision)
                .ordinal(self.ordinal)
                .build()
                .one(self.connection)
                .map_err(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => {
                        io::Error::new(io::ErrorKind::NotFound, "journal chunk missing")
                    }
                    other => io::Error::other(other),
                })?;
            let bytes: Arc<[u8]> = row.data.into();
            if let Some(cache) = self.cache {
                *cache.0.borrow_mut() = Some((self.revision, self.ordinal, Arc::clone(&bytes)));
            }
            bytes
        };
        if bytes.len() != self.remaining.min(CHUNK_BYTES) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid commit chunk length",
            ));
        }
        self.ordinal += 1;
        self.buffer = io::Cursor::new(bytes);
        Ok(())
    }
}

impl Read for ChunkReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.remaining == 0 {
            return Ok(0);
        }
        if self.buffer.position() as usize == self.buffer.get_ref().len() {
            self.load()?;
        }
        let count = self.buffer.read(out)?;
        self.remaining -= count;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_remove_event_round_trips_json() {
        let event = SemanticEvent::Entry(EntryDelta::Remove(EntryId(42)));
        let encoded = serde_json::to_vec(&event).unwrap();
        let decoded: SemanticEvent = serde_json::from_slice(&encoded).unwrap();
        assert!(matches!(
            decoded,
            SemanticEvent::Entry(EntryDelta::Remove(EntryId(42)))
        ));
    }

    #[test]
    fn staged_journal_matches_legacy_bincode_across_pages() {
        use crate::index::{Index, generated::InsertCommitDelta, queries::WriteQuery};
        use std::{fs, ops::ControlFlow};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index
            .prepare_scan_mode(&root, None, 1, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap().unwrap();
        let read = index.read().unwrap();
        let key = NativePath::new(&root);
        let template = super::super::storage::by_path(&read.connection, &key, &key)
            .unwrap()
            .unwrap();
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../../sql/commit_before.sql"))
            .unwrap();
        let mut upsert = Vec::new();
        for value in 1..=600_u64 {
            let mut record = template.clone();
            record.id = EntryId(value);
            let bytes = bincode::serialize(&record).unwrap();
            InsertCommitDelta::builder()
                .root(&key.0)
                .kind(1)
                .entry(value as i64)
                .data(&bytes)
                .build()
                .execute(&connection)
                .unwrap();
            upsert.push(record);
        }
        let removed = vec![EntryId(601), EntryId(602)];
        for id in &removed {
            InsertCommitDelta::builder()
                .root(&key.0)
                .kind(0)
                .entry(id.0 as i64)
                .data(&[])
                .build()
                .execute(&connection)
                .unwrap();
        }
        let reference = Stamp(123);
        let legacy = vec![JournalRoot {
            root: key.clone(),
            upsert,
            removed,
            reference,
            scan: None,
            subtree_scans: Vec::new(),
        }];
        let staged = [StagedJournalRoot {
            root: key,
            upsert_count: 600,
            removed_count: 2,
            reference,
            scan: None,
            subtree_scans: Vec::new(),
        }];
        assert_eq!(
            bincode::serialize(&legacy).unwrap(),
            bincode::serialize(&StagedJournal {
                connection: &connection,
                roots: &staged
            })
            .unwrap()
        );
    }

    mod extensive {
        use super::*;

        #[tokio::test]
        #[ignore = "extensive"]
        async fn oversized_revision_streams_as_bounded_semantic_pages() {
            use crate::{
                api::{
                    Api, Client, ListenerConfig, Refresh, RefreshReply, SemanticReplayRequest,
                    StreamEvent,
                },
                index::{Index, Revision},
            };
            use std::{
                fs,
                ops::ControlFlow,
                path::{Path, PathBuf},
                sync::Arc,
            };

            struct NoRefresh(PathBuf);
            impl Refresh for NoRefresh {
                fn roots(&self) -> Vec<PathBuf> {
                    vec![self.0.clone()]
                }
                fn request(&self, _: &Path) -> RefreshReply {
                    RefreshReply::Busy
                }
            }
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("root");
            fs::create_dir(&root).unwrap();
            fs::write(root.join("file"), b"x").unwrap();
            let database = temp.path().join("index.sqlite");
            let index = Index::open(&database).unwrap();
            let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
            index.commit(&[update]).unwrap();
            let times = index
                .read()
                .unwrap()
                .snapshot(&root)
                .unwrap()
                .unwrap()
                .times();
            let connection = Connection::open(&database).unwrap();
            let size: i64 = connection
                .query_row(
                    "SELECT payload_size FROM commits WHERE revision=1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let mut journal = read(&connection, 1, size).unwrap();
            let mut record = journal[0].upsert[0].clone();
            record.path = NativePath::new(&root.join("x".repeat(1500)));
            journal[0].upsert = vec![record; 6_000];
            journal[0].removed.clear();
            let issues: Vec<_> = (0..2_000)
                .map(|n| ScanIssue {
                    path: root.join(format!("issue-{n}")),
                    kind: io::ErrorKind::PermissionDenied,
                    message: "x".repeat(512),
                })
                .collect();
            journal[0].scan = Some(crate::index::storage::Scan::new(times, &issues));
            drop(issues);
            journal[0].subtree_scans.clear();
            write(&connection, 2, &journal).unwrap();
            connection
                .execute("UPDATE state SET revision=2", [])
                .unwrap();
            let bytes: i64 = connection
                .query_row(
                    "SELECT payload_size FROM commits WHERE revision=2",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(bytes > 16 * 1024 * 1024);
            drop(journal);
            drop(connection);

            let api = Api::new(index, Arc::new(NoRefresh(root.clone()))).unwrap();
            let bound = ListenerConfig {
                port: 0,
                ..Default::default()
            }
            .bind(api)
            .await
            .unwrap();
            let address = bound.addresses()[0];
            let server = tokio::spawn(bound.serve(std::future::pending()));
            let client = Client::new(&format!("http://{address}"), None, None).unwrap();
            {
                use futures_util::{SinkExt, StreamExt};
                use tokio_tungstenite::tungstenite::Message;
                let socket = tokio::net::TcpStream::connect(address).await.unwrap();
                let (mut raw, _) = tokio_tungstenite::client_async(
                    format!("ws://{address}/v1/stream?after=0&semantic=true"),
                    socket,
                )
                .await
                .unwrap();
                loop {
                    let message = raw.next().await.unwrap().unwrap();
                    if let Message::Text(text) = message
                        && matches!(
                            serde_json::from_str::<StreamEvent>(&text).unwrap(),
                            StreamEvent::Commit { .. }
                        )
                    {
                        break;
                    }
                }
                let next_commit = async {
                    loop {
                        let message = raw.next().await.unwrap().unwrap();
                        if let Message::Text(text) = message
                            && matches!(
                                serde_json::from_str::<StreamEvent>(&text).unwrap(),
                                StreamEvent::CommitPaged { .. }
                            )
                        {
                            break;
                        }
                    }
                };
                assert!(
                    tokio::time::timeout(std::time::Duration::from_millis(250), next_commit)
                        .await
                        .is_err()
                );
                raw.send(Message::Text(r#"{"ack":1}"#.into()))
                    .await
                    .unwrap();
                loop {
                    let message =
                        tokio::time::timeout(std::time::Duration::from_secs(5), raw.next())
                            .await
                            .unwrap()
                            .unwrap()
                            .unwrap();
                    if let Message::Text(text) = message
                        && matches!(
                            serde_json::from_str::<StreamEvent>(&text).unwrap(),
                            StreamEvent::CommitPaged {
                                revision: Revision(2)
                            }
                        )
                    {
                        break;
                    }
                }
                raw.send(Message::Text(r#"{"progress":2,"ordinal":0}"#.into()))
                    .await
                    .unwrap();
                raw.send(Message::Text(r#"{"ack":2}"#.into()))
                    .await
                    .unwrap();
                raw.send(Message::Ping(Vec::new().into())).await.unwrap();
                loop {
                    let message =
                        tokio::time::timeout(std::time::Duration::from_secs(5), raw.next())
                            .await
                            .unwrap()
                            .unwrap()
                            .unwrap();
                    if matches!(message, Message::Pong(_)) {
                        break;
                    }
                }
            }
            let mut stream = client.subscribe_semantic(Revision(1)).await.unwrap();
            assert!(matches!(
                stream.recv_deferred().await.unwrap(),
                StreamEvent::Ready { .. }
            ));
            assert!(matches!(
                stream.recv_deferred().await.unwrap(),
                StreamEvent::CommitPaged {
                    revision: Revision(2)
                }
            ));
            // Exceed the ordinary stream heartbeat interval while the client is
            // occupied with paged replay and is not reading websocket frames.
            tokio::time::sleep(std::time::Duration::from_secs(16)).await;
            assert!(stream.recv_deferred().await.is_err());
            let mut request = SemanticReplayRequest {
                revision: Revision(2),
                ordinal: 0,
                cursor: None,
            };
            let mut ordinal = 0;
            let mut entries = 0;
            let mut issues = 0;
            loop {
                let page = client
                    .semantic_replay(&request)
                    .await
                    .unwrap_or_else(|error| panic!("semantic page {ordinal}: {error}"));
                assert_eq!(page.ordinal, ordinal);
                assert!(serde_json::to_vec(&page).unwrap().len() <= 1024 * 1024);
                entries += page
                    .events
                    .iter()
                    .filter(|event| matches!(event, SemanticEvent::Entry(_)))
                    .count();
                issues += page
                    .events
                    .iter()
                    .filter(|event| matches!(event, SemanticEvent::ScanIssue(_)))
                    .count();
                stream.replay_progress(Revision(2), ordinal).await.unwrap();
                match page.next {
                    Some(cursor) => {
                        request.cursor = Some(cursor);
                        ordinal += 1;
                        request.ordinal = ordinal;
                    }
                    None => {
                        assert!(matches!(page.events.last(), Some(SemanticEvent::End)));
                        break;
                    }
                }
            }
            assert_eq!(entries, 6_000);
            assert_eq!(issues, 2_000);
            stream.acknowledge(Revision(2)).await.unwrap();

            // A writer-valid issue above the replay item cap is an explicit
            // unavailable revision, never a partially completed report.
            let connection = Connection::open(&database).unwrap();
            let size: i64 = connection
                .query_row(
                    "SELECT payload_size FROM commits WHERE revision=1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let mut journal = read(&connection, 1, size).unwrap();
            let message = format!("{}€{}", "x".repeat(65_535), "y".repeat(1024 * 1024));
            let issue = ScanIssue {
                path: root.join("large-issue"),
                kind: io::ErrorKind::Other,
                message: message.clone(),
            };
            journal[0].scan = Some(crate::index::storage::Scan::new(times, &[issue]));
            write(&connection, 3, &journal).unwrap();
            connection
                .execute("UPDATE state SET revision=3", [])
                .unwrap();
            drop(connection);
            let request = SemanticReplayRequest {
                revision: Revision(3),
                ordinal: 0,
                cursor: None,
            };
            assert!(matches!(client.semantic_replay(&request).await,
                Err(crate::api::Error::Response { status: 422, ref code, .. }) if code == "index_limit"));
            let mut request = request;
            let mut reconstructed = Vec::new();
            let mut begun = false;
            let mut finished = false;
            loop {
                let page = client.semantic_replay_v2(&request).await.unwrap();
                assert_eq!(page.ordinal, request.ordinal);
                assert!(serde_json::to_vec(&page).unwrap().len() <= 1024 * 1024);
                if request.cursor.is_some() {
                    assert!(client.semantic_replay(&request).await.is_err());
                    let repeated = client.semantic_replay_v2(&request).await.unwrap();
                    assert_eq!(
                        serde_json::to_value(&page).unwrap(),
                        serde_json::to_value(&repeated).unwrap()
                    );
                }
                let mut end_revision = false;
                for event in page.events {
                    match event {
                        SemanticEvent::ScanIssueBegin {
                            path,
                            kind,
                            message_bytes,
                        } => {
                            assert!(!begun);
                            assert_eq!(path, root.join("large-issue"));
                            assert_eq!(kind, io::ErrorKind::Other);
                            assert_eq!(message_bytes, message.len() as u64);
                            begun = true;
                        }
                        SemanticEvent::ScanIssueChunk { offset, data_hex } => {
                            assert!(begun && !finished);
                            assert_eq!(offset, reconstructed.len() as u64);
                            let bytes = hex::decode(data_hex).unwrap();
                            assert!(bytes.len() <= ISSUE_FRAGMENT_BYTES);
                            reconstructed.extend_from_slice(&bytes);
                        }
                        SemanticEvent::ScanIssueEnd => {
                            assert!(begun && !finished);
                            finished = true;
                        }
                        SemanticEvent::End => end_revision = true,
                        _ => {}
                    }
                }
                match page.next {
                    Some(cursor) => {
                        assert!(!end_revision);
                        request.ordinal += 1;
                        request.cursor = Some(cursor);
                    }
                    None => {
                        assert!(end_revision && finished);
                        break;
                    }
                }
            }
            assert_eq!(reconstructed, message.as_bytes());
            server.abort();
        }
    }

    #[test]
    fn fragmented_issue_rejects_declared_message_at_writer_report_limit() {
        for (length, exceeds) in [
            (u64::from(MAX_PAYLOAD_BYTES) - 1, false),
            (u64::from(MAX_PAYLOAD_BYTES), true),
        ] {
            let bytes = bincode::serialize(&(
                NativePath::new(std::path::Path::new("issue")),
                "Other".to_owned(),
                length,
            ))
            .unwrap();
            let connection = Connection::open_in_memory().unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE commit_chunks (revision INTEGER, ordinal INTEGER, data BLOB);",
                )
                .unwrap();
            connection
                .execute("INSERT INTO commit_chunks VALUES (1, 0, ?1)", [&bytes])
                .unwrap();
            let cache = ChunkCache::default();
            let mut cursor = SemanticCursor {
                offset: 0,
                roots: 1,
                phase: Phase::Issues {
                    remaining: 1,
                    subtrees: None,
                },
            };
            let result = cursor.step(&connection, &cache, 1, bytes.len(), 1, true);
            if exceeds {
                assert!(matches!(
                    result,
                    Err(Error::LimitExceeded {
                        operation: "scan issue message",
                        ..
                    })
                ));
            } else {
                assert!(matches!(
                    result,
                    Err(Error::Invalid("truncated scan issue message"))
                ));
            }
        }
    }

    #[test]
    fn fragment_utf8_validation_carries_partial_sequences_and_rejects_corruption() {
        let (pending, len) = validate_issue_utf8([0; 3], 0, &[b'a', 0xe2]).unwrap();
        assert_eq!(len, 1);
        let (pending, len) = validate_issue_utf8(pending, len, &[0x82]).unwrap();
        assert_eq!(len, 2);
        let (_, len) = validate_issue_utf8(pending, len, &[0xac, b'b']).unwrap();
        assert_eq!(len, 0);
        assert!(validate_issue_utf8([0; 3], 0, &[0xff]).is_err());
        assert!(validate_issue_utf8([0xe2, 0, 0], 1, b"x").is_err());
    }

    #[test]
    fn corrupt_or_truncated_fragmented_issue_never_completes() {
        fn run(mut bytes: Vec<u8>, truncate: bool) {
            if truncate {
                bytes.pop().unwrap();
            } else {
                *bytes.last_mut().unwrap() = 0xff;
            }
            let connection = Connection::open_in_memory().unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE commit_chunks (revision INTEGER, ordinal INTEGER, data BLOB);",
                )
                .unwrap();
            for (ordinal, chunk) in bytes.chunks(CHUNK_BYTES).enumerate() {
                connection
                    .execute(
                        "INSERT INTO commit_chunks VALUES (1, ?1, ?2)",
                        rusqlite::params![ordinal as i64, chunk],
                    )
                    .unwrap();
            }
            let cache = ChunkCache::default();
            let mut cursor = SemanticCursor {
                offset: 0,
                roots: 1,
                phase: Phase::Issues {
                    remaining: 1,
                    subtrees: None,
                },
            };
            let mut failed = false;
            for _ in 0..10 {
                match cursor.step(&connection, &cache, 1, bytes.len(), 1, true) {
                    Err(Error::Invalid(_)) => {
                        assert!(matches!(
                            cursor.step(&connection, &cache, 1, bytes.len(), 1, true),
                            Err(Error::Invalid(_))
                        ));
                        failed = true;
                        break;
                    }
                    Err(error) => panic!("unexpected error: {error}"),
                    Ok(Some(SemanticEvent::ScanIssueEnd | SemanticEvent::End)) => {
                        panic!("corrupt issue completed")
                    }
                    Ok(_) => {}
                }
            }
            assert!(failed);
        }
        let bytes = bincode::serialize(&(
            NativePath::new(std::path::Path::new("issue")),
            "Other".to_owned(),
            "x".repeat(ISSUE_FRAGMENT_BYTES + 1),
        ))
        .unwrap();
        run(bytes.clone(), false);
        run(bytes, true);
    }

    #[test]
    fn writer_valid_large_issue_fails_replay_explicitly() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE commit_chunks (revision INTEGER, ordinal INTEGER, data BLOB);",
            )
            .unwrap();
        let bytes = bincode::serialize(&(
            NativePath::new(std::path::Path::new("issue")),
            "Other".to_owned(),
            "x".repeat(1024 * 1024),
        ))
        .unwrap();
        assert!(bytes.len() < MAX_PAYLOAD_BYTES as usize);
        for (ordinal, chunk) in bytes.chunks(CHUNK_BYTES).enumerate() {
            connection
                .execute(
                    "INSERT INTO commit_chunks VALUES (1, ?1, ?2)",
                    rusqlite::params![ordinal as i64, chunk],
                )
                .unwrap();
        }
        let mut reader = ChunkReader::at(&connection, 1, bytes.len(), 0).unwrap();
        assert!(matches!(
            issue(&mut reader),
            Err(Error::LimitExceeded {
                operation: "semantic replay item",
                ..
            })
        ));
    }

    #[test]
    fn decodes_scan_issues_one_at_a_time() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE commit_chunks (revision INTEGER, ordinal INTEGER, data BLOB);",
            )
            .unwrap();
        let rows = vec![
            (
                NativePath::new(std::path::Path::new("first")),
                "PermissionDenied".to_owned(),
                "one".to_owned(),
            ),
            (
                NativePath::new(std::path::Path::new("second")),
                "NotFound".to_owned(),
                "two".to_owned(),
            ),
        ];
        let bytes = bincode::serialize(&rows).unwrap();
        connection
            .execute("INSERT INTO commit_chunks VALUES (1, 0, ?1)", [&bytes])
            .unwrap();
        let mut reader = ChunkReader::at(&connection, 1, bytes.len(), 0).unwrap();
        let count: u64 = item(&mut reader).unwrap();
        assert_eq!(count, 2);
        let first = issue(&mut reader).unwrap();
        assert_eq!(first.path, std::path::Path::new("first"));
        assert_eq!(first.kind, io::ErrorKind::PermissionDenied);
        let offset = bytes.len() - reader.remaining;
        let mut resumed = ChunkReader::at(&connection, 1, bytes.len(), offset).unwrap();
        let second = issue(&mut resumed).unwrap();
        assert_eq!(second.path, std::path::Path::new("second"));
        assert_eq!(second.message, "two");
        assert_eq!(resumed.remaining, 0);
    }

    #[test]
    fn seeks_over_upserts_in_bounded_steps() {
        use crate::index::{Index, storage::NativePath};
        use std::{fs, ops::ControlFlow};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), b"a").unwrap();
        fs::write(root.join("b"), b"b").unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let commit = index.commit(&[update]).unwrap().unwrap();
        let connection = Connection::open(database).unwrap();
        let size: i64 = connection
            .query_row(
                "SELECT payload_size FROM commits WHERE revision=?1",
                [commit.revision.0 as i64],
                |row| row.get(0),
            )
            .unwrap();
        let size = usize::try_from(size).unwrap();
        let mut reader = ChunkReader::at(&connection, commit.revision.0 as i64, size, 0).unwrap();
        let roots: u64 = item(&mut reader).unwrap();
        assert_eq!(roots, 1);
        let stored_root: NativePath = item(&mut reader).unwrap();
        assert_eq!(stored_root.decode().unwrap(), root);
        let upserts: u64 = item(&mut reader).unwrap();
        assert!(upserts >= 3);
        let first = size - reader.remaining;
        let cache = ChunkCache::default();
        let mut offset = first;
        let mut remaining = upserts;
        while remaining != 0 {
            let (next, left) = seek_removals(
                &connection,
                &cache,
                commit.revision.0 as i64,
                size,
                offset,
                remaining,
                1,
            )
            .unwrap();
            assert!(next > offset);
            assert_eq!(left + 1, remaining);
            offset = next;
            remaining = left;
        }
        let mut reader =
            ChunkReader::at(&connection, commit.revision.0 as i64, size, offset).unwrap();
        let removals: u64 = item(&mut reader).unwrap();
        assert_eq!(removals, 0);

        let mut cursor = SemanticCursor::default();
        let mut entries = Vec::new();
        let mut roots = Vec::new();
        let mut reference = None;
        let mut scans = 0;
        loop {
            match cursor
                .step(
                    &connection,
                    &cache,
                    commit.revision.0 as i64,
                    size,
                    1,
                    false,
                )
                .unwrap()
            {
                Some(SemanticEvent::Root { path }) => roots.push(path),
                Some(SemanticEvent::Entry(entry)) => entries.push(entry),
                Some(SemanticEvent::Reference { time }) => reference = Some(time),
                Some(SemanticEvent::ScanBegin { subtree, times }) => {
                    assert!(subtree.is_none());
                    assert_eq!(
                        Some(times),
                        commit.roots[0]
                            .completed_scan
                            .as_ref()
                            .map(|scan| scan.times)
                    );
                    scans += 1;
                }
                Some(SemanticEvent::ScanIssue(issue)) => panic!("unexpected issue: {issue:?}"),
                Some(
                    SemanticEvent::ScanIssueBegin { .. }
                    | SemanticEvent::ScanIssueChunk { .. }
                    | SemanticEvent::ScanIssueEnd,
                ) => panic!("unexpected fragment in v1"),
                Some(SemanticEvent::End) => break,
                Some(SemanticEvent::ScanEnd | SemanticEvent::RootEnd) | None => {}
            }
        }
        assert_eq!(roots.as_slice(), std::slice::from_ref(&root));
        assert_eq!(entries, commit.roots[0].entries);
        assert_eq!(reference, Some(commit.roots[0].reference_at));
        assert_eq!(scans, usize::from(commit.roots[0].completed_scan.is_some()));
        fs::remove_file(root.join("a")).unwrap();
        fs::write(root.join("b"), b"changed").unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let changed = index.commit(&[update]).unwrap().unwrap();
        assert!(
            changed.roots[0]
                .entries
                .iter()
                .any(|entry| matches!(entry, EntryDelta::Remove(_)))
        );
        let size: i64 = connection
            .query_row(
                "SELECT payload_size FROM commits WHERE revision=?1",
                [changed.revision.0 as i64],
                |row| row.get(0),
            )
            .unwrap();
        let mut cursor = SemanticCursor::default();
        let mut entries = Vec::new();
        loop {
            match cursor
                .step(
                    &connection,
                    &cache,
                    changed.revision.0 as i64,
                    size as usize,
                    1,
                    false,
                )
                .unwrap()
            {
                Some(SemanticEvent::Entry(entry)) => entries.push(entry),
                Some(SemanticEvent::End) => break,
                _ => {}
            }
        }
        assert_eq!(entries, changed.roots[0].entries);
    }

    #[test]
    fn chunk_reader_resumes_at_offsets_and_rejects_missing_chunks() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE commit_chunks (revision INTEGER, ordinal INTEGER, data BLOB);",
            )
            .unwrap();
        let first = vec![1_u8; CHUNK_BYTES];
        let second = vec![2_u8; 31];
        connection
            .execute("INSERT INTO commit_chunks VALUES (1, 0, ?1)", [&first])
            .unwrap();
        connection
            .execute("INSERT INTO commit_chunks VALUES (1, 1, ?1)", [&second])
            .unwrap();
        let size = first.len() + second.len();
        let mut reader = ChunkReader::at(&connection, 1, size, CHUNK_BYTES - 2).unwrap();
        let mut result = Vec::new();
        reader.read_to_end(&mut result).unwrap();
        assert_eq!(result, [vec![1; 2], second].concat());
        assert!(ChunkReader::at(&connection, 1, size, size + 1).is_err());
        let mut reader = ChunkReader::at(&connection, 1, size, size).unwrap();
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        connection
            .execute("DELETE FROM commit_chunks WHERE ordinal=1", [])
            .unwrap();
        let mut reader = ChunkReader::at(&connection, 1, size, CHUNK_BYTES).unwrap();
        assert!(reader.read_to_end(&mut Vec::new()).is_err());
        connection
            .execute(
                "INSERT INTO commit_chunks VALUES (1, 1, ?1)",
                [&vec![2_u8; 30]],
            )
            .unwrap();
        let mut reader = ChunkReader::at(&connection, 1, size, CHUNK_BYTES).unwrap();
        assert!(reader.read_to_end(&mut Vec::new()).is_err());
    }
}
