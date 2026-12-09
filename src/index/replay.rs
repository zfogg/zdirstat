use std::io::{self, Read, Write};

use rusqlite::Connection;

use super::{
    Error,
    generated::{InsertCommit, InsertCommitChunk, ReadCommitChunk},
    queries::{ReadQuery, WriteQuery},
    storage::{JournalRoot, MAX_PAYLOAD_BYTES},
};

// Keep this in sync with the constraint in sql/commit_chunks.sql.
const CHUNK_BYTES: usize = 256 * 1024;

pub(super) fn write(
    connection: &Connection,
    revision: i64,
    roots: &[JournalRoot],
) -> Result<(), Error> {
    let size = bincode::serialized_size(roots)?;
    if size > u64::from(MAX_PAYLOAD_BYTES) {
        return Err(Error::limit(
            "commit journal",
            MAX_PAYLOAD_BYTES,
            "encoded bytes",
        ));
    }
    InsertCommit::builder()
        .revision(revision)
        .payload_size(Some(size as i64))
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
    let mut reader = ChunkReader {
        connection,
        revision,
        ordinal: 0,
        remaining: size as usize,
        buffer: io::Cursor::new(Vec::new()),
    };
    let journal = bincode::deserialize_from(&mut reader)?;
    if reader.remaining != 0 {
        return Err(Error::Invalid("commit journal has trailing bytes"));
    }
    Ok(journal)
}

struct ChunkReader<'a> {
    connection: &'a Connection,
    revision: i64,
    ordinal: i64,
    remaining: usize,
    buffer: io::Cursor<Vec<u8>>,
}

impl Read for ChunkReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.remaining == 0 {
            return Ok(0);
        }
        if self.buffer.position() as usize == self.buffer.get_ref().len() {
            let row = ReadCommitChunk::builder()
                .revision(self.revision)
                .ordinal(self.ordinal)
                .build()
                .one(self.connection)
                .map_err(io::Error::other)?;
            if row.data.len() != self.remaining.min(CHUNK_BYTES) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid commit chunk length",
                ));
            }
            self.ordinal += 1;
            self.buffer = io::Cursor::new(row.data);
        }
        let count = self.buffer.read(out)?;
        self.remaining -= count;
        Ok(count)
    }
}
