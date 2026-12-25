macro_rules! sqlite_sql {
    ($file:literal) => {
        include_str!(concat!("../../../sql/", $file, ".sql"))
    };
}

mod codec;
#[cfg(test)]
mod extensive;
mod journal;
mod lookup;
mod migrate;
mod read;
mod snapshot;
#[cfg(test)]
mod tests;

pub(in crate::index) use codec::{decode_data, encode_data, record};
pub(crate) use journal::decode_issue_kind;
pub(in crate::index) use journal::{
    JournalRoot, Scan, StagedJournalRoot, StoredSubtreeScan, commit_record,
};
use lookup::descendants_range;
pub(in crate::index) use lookup::{
    PathResolver, by_id, by_id_with, by_path, children, entry_name, join_native, root_id_for,
    root_revision, subtree,
};

use crate::index::{
    generated::*,
    queries::{self, ReadQuery},
    *,
};
use crate::operation_metrics::measured;
use crate::snapshot::{ByteSizes, Counts, EntryKind, ObjectId};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    time::{Duration, UNIX_EPOCH},
};

const APPLICATION_ID: i64 = 0x5a44_5354;
const VERSION: i64 = 4;
const EXTENSION_SCHEMA_VERSION: i64 = 2;
pub(crate) const MAX_ENTRIES: u32 = 100_000;
pub(in crate::index) const MAX_SCAN_ISSUES: u32 = 4096;
pub(in crate::index) const MAX_MATERIALIZED_BYTES: u32 = 64 * 1024 * 1024;
const MAX_ROOTS: u32 = 4096;
const MAX_REPORTS: u32 = 4096;
const MAX_ANCESTORS: u32 = 4096;
const MAX_PAGE_ROWS: u32 = 4096;
pub(in crate::index) const MAX_PAYLOAD_BYTES: u32 = 32 * 1024 * 1024;

// A stale directory can be committed before a scan report exists, or shown
// on a page that does not include that report. Describe the committed state
// without guessing the underlying OS error.
pub(crate) fn describe_unreported_gaps<'a>(
    entries: impl Iterator<Item = &'a Entry>,
    issues: &mut Vec<ScanIssue>,
) {
    let reported: std::collections::HashSet<_> = issues.iter().map(|issue| &issue.path).collect();
    let capacity = (MAX_SCAN_ISSUES as usize).saturating_sub(issues.len());
    let added: Vec<_> = entries.filter(|entry| {
        entry.kind == EntryKind::Directory
            && entry.stale
            && entry.coverage != Coverage::Complete
            && !reported.contains(&entry.path)
    }).take(capacity).map(|entry| ScanIssue {
        path: entry.path.clone(),
        kind: std::io::ErrorKind::Other,
        message: "directory has stale or incomplete observations; detailed scan error is unavailable in this view".into(),
    }).collect();
    drop(reported);
    issues.extend(added);
}

fn check_page(limit: u32) -> Result<(), Error> {
    if limit > MAX_PAGE_ROWS {
        return Err(Error::limit("index page", MAX_PAGE_ROWS, "rows"));
    }
    Ok(())
}

pub(in crate::index) fn encode_payload(
    operation: &'static str,
    value: &impl Serialize,
) -> Result<Vec<u8>, Error> {
    if bincode::serialized_size(value)? > u64::from(MAX_PAYLOAD_BYTES) {
        return Err(Error::limit(operation, MAX_PAYLOAD_BYTES, "encoded bytes"));
    }
    Ok(bincode::serialize(value)?)
}

fn charge_payload(operation: &'static str, total: &mut i64, size: i64) -> Result<(), Error> {
    *total += size;
    if *total > i64::from(MAX_PAYLOAD_BYTES) {
        return Err(Error::limit(operation, MAX_PAYLOAD_BYTES, "encoded bytes"));
    }
    Ok(())
}

pub(in crate::index) fn open(path: &Path) -> Result<Index, Error> {
    let database = std::path::absolute(path)?;
    let mut connection = connect(&database, true, true)?;
    let initial_version = schema_version(&connection)?;
    if initial_version > VERSION {
        return Err(Error::Invalid("unsupported index schema version"));
    }
    if initial_version == 0 {
        connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    }
    let mode: String = queries::sqlite_row(
        &connection,
        "EnableWal",
        sqlite_sql!("journal_mode"),
        |row| row.get(0),
    )?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(Error::Invalid("index requires SQLite WAL support"));
    }
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    match schema_version(&tx)? {
        0 => {
            queries::batch(&tx, "CreateSchema", sqlite_sql!("schema"))?;
            queries::batch(&tx, "CreateSubtreeScans", sqlite_sql!("subtree_scans"))?;
            queries::batch(&tx, "CreateExtensionIndex", sqlite_sql!("extension_index"))?;
            queries::batch(&tx, "CreateCommitChunks", sqlite_sql!("commit_chunks"))?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.pragma_update(None, "user_version", VERSION)?;
        }
        1 => {
            migrate::migrate_v1(&tx)?;
            migrate::migrate_v2(&tx)?;
            migrate::migrate_v3(&tx)?;
        }
        2 => {
            migrate::migrate_v2(&tx)?;
            migrate::migrate_v3(&tx)?;
        }
        3 => migrate::migrate_v3(&tx)?,
        VERSION => {}
        _ => return Err(Error::Invalid("unsupported index schema version")),
    }
    tx.commit()?;
    if initial_version > 0 && initial_version < VERSION {
        let auto_vacuum: i64 = connection.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
        if auto_vacuum != 2 {
            connection.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        }
        connection.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
    }
    Ok(Index {
        database,
        pinned: None,
        max_database_bytes: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
            crate::index::DEFAULT_DATABASE_SIZE_MAX,
        )),
    })
}

pub(in crate::index) fn extension_for(
    path: &NativePath,
    kind: EntryKind,
) -> Result<Option<Vec<u8>>, Error> {
    if kind != EntryKind::File {
        return Ok(None);
    }
    let extension = crate::file_type::extension(&path.decode()?).unwrap_or_default();
    Ok(Some(NativePath::new(Path::new(&extension)).0))
}

fn extension_key(extension: Option<&OsStr>) -> Vec<u8> {
    let mut key = extension.unwrap_or_default().to_os_string();
    key.make_ascii_lowercase();
    NativePath::new(Path::new(&key)).0
}

fn schema_version(connection: &Connection) -> Result<i64, Error> {
    // Read both metadata values in one SQLite statement, including during concurrent open.
    let (application, version, empty): (i64, i64, bool) = queries::sqlite_row(
        connection,
        "ReadSchemaVersion",
        sqlite_sql!("read_schema_version"),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if application == APPLICATION_ID || (application == 0 && version == 0 && empty) {
        return Ok(version);
    }
    Err(Error::Invalid("file is not a zdirstat index"))
}

pub(in crate::index) fn connect(
    path: &Path,
    write: bool,
    create: bool,
) -> Result<Connection, Error> {
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let flags = if create {
        flags | OpenFlags::SQLITE_OPEN_CREATE
    } else {
        flags
    };
    let connection = Connection::open_with_flags(path, flags)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    if write {
        queries::batch(
            &connection,
            "ConfigureWriter",
            sqlite_sql!("configure_writer"),
        )?;
    }
    Ok(connection)
}

pub(in crate::index) fn watermark(connection: &Connection) -> Result<Revision, Error> {
    let rows = ReadWatermark.map(connection, |row| Ok::<_, Error>(row.revision))?;
    match rows.as_slice() {
        [revision] if *revision >= 0 => Ok(Revision(*revision as u64)),
        _ => Err(Error::Invalid("invalid index watermark")),
    }
}

pub(in crate::index) fn read(path: &Path) -> Result<Read, Error> {
    measured("sqlite.read.open", || open_read(path))
}

fn open_read(path: &Path) -> Result<Read, Error> {
    let connection = connect(path, false, false)?;
    queries::batch(&connection, "BeginRead", sqlite_sql!("begin_read"))?;
    if !matches!(schema_version(&connection)?, 1 | 2 | VERSION) {
        return Err(Error::Invalid("unsupported index schema version"));
    }
    let watermark = watermark(&connection)?;
    Ok(Read {
        connection,
        watermark,
        _pinned: None,
    })
}

pub(in crate::index) fn normalized(path: &Path) -> Result<PathBuf, Error> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(Error::Invalid(
            "index paths must be absolute and contain no parent components",
        ));
    }
    Ok(path.components().collect())
}

fn decode_reference(row: ReadRootReferenceRow) -> Result<SystemTime, Error> {
    let bytes = row.reference.ok_or_else(|| {
        rusqlite::Error::InvalidColumnType(0, "reference".into(), rusqlite::types::Type::Null)
    })?;
    bincode::deserialize::<Stamp>(&bytes)?.decode()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct NativePath(pub Vec<u8>);

impl NativePath {
    pub fn new(path: &Path) -> Self {
        #[cfg(unix)]
        let bytes = {
            use std::os::unix::ffi::OsStrExt;
            path.as_os_str().as_bytes().to_vec()
        };
        #[cfg(windows)]
        let bytes = {
            use std::os::windows::ffi::OsStrExt;
            path.as_os_str()
                .encode_wide()
                .flat_map(u16::to_le_bytes)
                .collect()
        };
        Self(bytes)
    }

    pub fn decode(&self) -> Result<PathBuf, Error> {
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::OsStr::from_bytes(&self.0).to_os_string()
        };
        #[cfg(windows)]
        let name = {
            use std::os::windows::ffi::OsStringExt;
            let (pairs, remainder) = self.0.as_chunks::<2>();
            if !remainder.is_empty() {
                return Err(Error::Invalid("invalid native path encoding"));
            }
            let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
            std::ffi::OsString::from_wide(&units)
        };
        Ok(name.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Stamp(pub i128);

impl From<SystemTime> for Stamp {
    fn from(time: SystemTime) -> Self {
        Self(match time.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        })
    }
}

impl Stamp {
    pub(crate) fn decode(self) -> Result<SystemTime, Error> {
        let magnitude = self.0.unsigned_abs();
        let seconds = u64::try_from(magnitude / 1_000_000_000)
            .map_err(|_| Error::Invalid("invalid index timestamp"))?;
        let duration = Duration::new(seconds, (magnitude % 1_000_000_000) as u32);
        if self.0 < 0 {
            UNIX_EPOCH.checked_sub(duration)
        } else {
            UNIX_EPOCH.checked_add(duration)
        }
        .ok_or(Error::Invalid("invalid index timestamp"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::index) struct Metadata {
    pub kind: EntryKind,
    pub object: Option<ObjectId>,
    pub links: Option<u64>,
    pub bytes: ByteSizes,
    pub observed: Option<Stamp>,
    pub object_observed: Option<Stamp>,
    pub modified: Option<Stamp>,
    pub created: Option<Stamp>,
    pub direct: Coverage,
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::index) struct Rollup {
    pub coverage: Coverage,
    pub contribution: Option<ByteSizes>,
    pub counts: Counts,
    pub newest: Option<Stamp>,
    pub earliest: Option<Stamp>,
}

impl Default for Rollup {
    fn default() -> Self {
        Self {
            coverage: Coverage::Unobserved,
            contribution: None,
            counts: Counts::default(),
            newest: None,
            earliest: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::index) struct Data {
    pub metadata: Metadata,
    pub rollup: Rollup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::index) struct Record {
    pub id: EntryId,
    pub path: NativePath,
    pub parent: Option<EntryId>,
    pub data: Data,
}

impl Record {
    pub fn indexed(self) -> Result<IndexedEntry, Error> {
        use crate::snapshot::Bytes;
        let Data { metadata, rollup } = self.data;
        let uncovered = if rollup.coverage == Coverage::Complete {
            Bytes::Known(0)
        } else {
            Bytes::Unknown
        };
        let decode = |value: Option<Stamp>| value.map(Stamp::decode).transpose();
        Ok(IndexedEntry {
            entry: Entry {
                id: self.id,
                parent: self.parent,
                path: self.path.decode()?,
                kind: metadata.kind,
                object: metadata.object,
                observed_bytes: metadata.bytes,
                subtree_bytes: rollup.contribution.unwrap_or(ByteSizes {
                    apparent: uncovered,
                    allocated: uncovered,
                }),
                descendants: rollup.counts,
                observed_at: decode(metadata.observed)?,
                modified_at: decode(metadata.modified)?,
                created_at: decode(metadata.created)?,
                coverage: rollup.coverage,
                stale: metadata.stale,
            },
            links: metadata.links,
            direct_coverage: metadata.direct,
            newest_file_mtime: decode(rollup.newest)?,
            earliest_file_birth: decode(rollup.earliest)?,
        })
    }
}
