use super::{
    generated::*,
    queries::{self, ReadQuery, WriteQuery},
    *,
};
use crate::operation_metrics::{measured, measured_as};
use crate::snapshot::{ByteAttribution, ByteSizes, Counts, EntryKind, ObjectId, SnapshotTimes};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    time::{Duration, UNIX_EPOCH},
};

const APPLICATION_ID: i64 = 0x5a44_5354;
const VERSION: i64 = 3;
const EXTENSION_SCHEMA_VERSION: i64 = 2;
pub(crate) const MAX_ENTRIES: u32 = 100_000;
pub(super) const MAX_SCAN_ISSUES: u32 = 4096;
pub(super) const MAX_MATERIALIZED_BYTES: u32 = 64 * 1024 * 1024;
const MAX_ROOTS: u32 = 4096;
const MAX_REPORTS: u32 = 4096;
const MAX_ANCESTORS: u32 = 4096;
const MAX_PAGE_ROWS: u32 = 4096;
pub(super) const MAX_PAYLOAD_BYTES: u32 = 32 * 1024 * 1024;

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

pub(super) fn encode_payload(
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
macro_rules! sqlite_sql {
    ($file:literal) => {
        include_str!(concat!("../../sql/", $file, ".sql"))
    };
}

pub(super) fn open(path: &Path) -> Result<Index, Error> {
    let database = std::path::absolute(path)?;
    let mut connection = connect(&database, true, true)?;
    if schema_version(&connection)? > VERSION {
        return Err(Error::Invalid("unsupported index schema version"));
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
            migrate_v1(&tx)?;
            migrate_v2(&tx)?;
        }
        2 => migrate_v2(&tx)?,
        VERSION => {}
        _ => return Err(Error::Invalid("unsupported index schema version")),
    }
    tx.commit()?;
    Ok(Index {
        database,
        pinned: None,
    })
}

fn migrate_v1(connection: &Connection) -> Result<(), Error> {
    queries::batch(connection, "MigrateV1", sqlite_sql!("migrate_v1"))?;
    let has_incarnation: bool = queries::sqlite_row(
        connection,
        "HasIncarnation",
        sqlite_sql!("has_incarnation"),
        |row| row.get(0),
    )?;
    if !has_incarnation {
        queries::batch(connection, "AddIncarnation", sqlite_sql!("add_incarnation"))?;
    }
    queries::batch(
        connection,
        "CreateSubtreeScans",
        sqlite_sql!("subtree_scans"),
    )?;
    // Bound the migration's memory even for a large existing index.
    let mut after = 0;
    loop {
        let page = MigrationEntries::builder()
            .after(after)
            .build()
            .map(connection, |row| {
                record(row.id, row.path, row.parent, &row.data)
            })?;
        if page.is_empty() {
            break;
        }
        for entry in page {
            after = entry.id.0 as i64;
            if let Some(key) = extension_for(&entry.path, entry.data.metadata.kind)? {
                SetEntryExtension::builder()
                    .extension(Some(&key))
                    .id(after)
                    .build()
                    .execute(connection)?;
            }
        }
    }
    queries::batch(
        connection,
        "CreateExtensionIndex",
        sqlite_sql!("extension_index"),
    )?;
    Ok(())
}

fn migrate_v2(connection: &Connection) -> Result<(), Error> {
    queries::batch(connection, "MigrateV2", sqlite_sql!("migrate_v2"))?;
    queries::batch(
        connection,
        "CreateCommitChunks",
        sqlite_sql!("commit_chunks"),
    )?;
    connection.pragma_update(None, "user_version", VERSION)?;
    Ok(())
}

pub(super) fn extension_for(path: &NativePath, kind: EntryKind) -> Result<Option<Vec<u8>>, Error> {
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

pub(super) fn connect(path: &Path, write: bool, create: bool) -> Result<Connection, Error> {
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

pub(super) fn watermark(connection: &Connection) -> Result<Revision, Error> {
    let rows = ReadWatermark.map(connection, |row| Ok::<_, Error>(row.revision))?;
    match rows.as_slice() {
        [revision] if *revision >= 0 => Ok(Revision(*revision as u64)),
        _ => Err(Error::Invalid("invalid index watermark")),
    }
}

pub(super) fn read(path: &Path) -> Result<Read, Error> {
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

pub(super) fn normalized(path: &Path) -> Result<PathBuf, Error> {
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
pub(super) struct Metadata {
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
pub(super) struct Rollup {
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
pub(super) struct Data {
    pub metadata: Metadata,
    pub rollup: Rollup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Record {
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

pub(super) fn record(
    id: i64,
    path: Vec<u8>,
    parent: Option<i64>,
    bytes: &[u8],
) -> Result<Record, Error> {
    Ok(Record {
        id: EntryId(id as u64),
        path: NativePath(path),
        parent: parent.map(|id| EntryId(id as u64)),
        data: bincode::deserialize(bytes)?,
    })
}

pub(super) fn descendants_range(scope: &Path) -> (Vec<u8>, Vec<u8>) {
    // Appending a component asks Path to handle volume roots and separators.
    let mut start = NativePath::new(&scope.join("x")).0;
    start.truncate(start.len() - if cfg!(windows) { 2 } else { 1 });
    let mut end = start.clone();
    *end.last_mut().expect("absolute descendant prefix") += 1;
    (start, end)
}

pub(super) fn by_path(
    connection: &Connection,
    root: &NativePath,
    path: &NativePath,
) -> Result<Option<Record>, Error> {
    FindEntryByPath::builder()
        .root(&root.0)
        .path(&path.0)
        .build()
        .optional(connection)?
        .map(|row| record(row.id, row.path, row.parent, &row.data))
        .transpose()
}

pub(super) fn by_id(
    connection: &Connection,
    root: &NativePath,
    id: EntryId,
) -> Result<Option<Record>, Error> {
    FindEntryById::builder()
        .root(&root.0)
        .id(id.0 as i64)
        .build()
        .optional(connection)?
        .map(|row| record(row.id, row.path, row.parent, &row.data))
        .transpose()
}

pub(super) fn children(
    connection: &Connection,
    root: &NativePath,
    id: EntryId,
) -> Result<Vec<Record>, Error> {
    ListChildren::builder()
        .root(&root.0)
        .parent(Some(id.0 as i64))
        .limit(i64::from(MAX_ENTRIES) + 1)
        .build()
        .map_bounded(connection, MAX_ENTRIES, |row| {
            record(row.id, row.path, row.parent, &row.data)
        })
}

pub(super) fn subtree(
    connection: &Connection,
    root: &NativePath,
    id: EntryId,
) -> Result<Vec<Record>, Error> {
    ListSubtree::builder()
        .root(&root.0)
        .id(id.0 as i64)
        .limit(i64::from(MAX_ENTRIES) + 1)
        .build()
        .map_bounded(connection, MAX_ENTRIES, |row| {
            record(row.id, row.path, row.parent, &row.data)
        })
}

pub(super) fn root_revision(connection: &Connection, root: &NativePath) -> Result<Revision, Error> {
    Ok(Revision(
        ReadRootRevision::builder()
            .path(&root.0)
            .build()
            .optional(connection)?
            .map_or(0, |row| row.revision) as u64,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Scan {
    times: [Stamp; 3],
    issues: Vec<(NativePath, String, String)>,
}

macro_rules! issue_kinds {
    ($name:expr; $($variant:ident),* $(,)?) => {
        match $name {
            $(stringify!($variant) => io::ErrorKind::$variant,)*
            _ => io::ErrorKind::Other,
        }
    };
}

impl Scan {
    pub fn reference(&self) -> Stamp {
        self.times[2]
    }

    pub fn new(times: SnapshotTimes, issues: &[ScanIssue]) -> Self {
        Self {
            times: [
                times.started_at.into(),
                times.finished_at.into(),
                times.reference_at.into(),
            ],
            issues: issues
                .iter()
                .map(|issue| {
                    (
                        NativePath::new(&issue.path),
                        format!("{:?}", issue.kind),
                        issue.message.clone(),
                    )
                })
                .collect(),
        }
    }

    pub(super) fn decode(self) -> Result<CompletedScan, Error> {
        let [started_at, finished_at, reference_at] = self.times;
        Ok(CompletedScan {
            times: SnapshotTimes {
                started_at: started_at.decode()?,
                finished_at: finished_at.decode()?,
                reference_at: reference_at.decode()?,
            },
            issues: self
                .issues
                .into_iter()
                .map(|(path, kind, message)| {
                    let kind = decode_issue_kind(&kind);
                    Ok(ScanIssue {
                        path: path.decode()?,
                        kind,
                        message,
                    })
                })
                .collect::<Result<_, Error>>()?,
        })
    }
}

pub(crate) fn decode_issue_kind(kind: &str) -> io::ErrorKind {
    issue_kinds!(kind;
                    NotFound, PermissionDenied, ConnectionRefused, ConnectionReset, HostUnreachable,
                    NetworkUnreachable, ConnectionAborted, NotConnected, AddrInUse, AddrNotAvailable,
                    NetworkDown, BrokenPipe, AlreadyExists, WouldBlock, NotADirectory, IsADirectory,
                    DirectoryNotEmpty, ReadOnlyFilesystem, StaleNetworkFileHandle, InvalidInput,
                    InvalidData, TimedOut, WriteZero, StorageFull, NotSeekable, QuotaExceeded,
                    FileTooLarge, ResourceBusy, ExecutableFileBusy, Deadlock, CrossesDevices,
                    TooManyLinks, InvalidFilename, ArgumentListTooLong, Interrupted, Unsupported,
                    UnexpectedEof, OutOfMemory,
    )
}

#[derive(Serialize, Deserialize)]
pub(super) struct JournalRoot {
    pub root: NativePath,
    pub upsert: Vec<Record>,
    pub removed: Vec<EntryId>,
    pub reference: Stamp,
    pub scan: Option<Scan>,
    pub subtree_scans: Vec<StoredSubtreeScan>,
}

pub(super) struct StagedJournalRoot {
    pub root: NativePath,
    pub upsert_count: usize,
    pub removed_count: usize,
    pub reference: Stamp,
    pub scan: Option<Scan>,
    pub subtree_scans: Vec<StoredSubtreeScan>,
}

#[derive(Deserialize)]
struct JournalRootV1 {
    root: NativePath,
    upsert: Vec<Record>,
    removed: Vec<EntryId>,
    reference: Stamp,
    scan: Option<Scan>,
}

fn journal(format: i64, bytes: &[u8]) -> Result<Vec<JournalRoot>, Error> {
    match format {
        1 => Ok(bincode::deserialize::<Vec<JournalRootV1>>(bytes)?
            .into_iter()
            .map(|old| JournalRoot {
                root: old.root,
                upsert: old.upsert,
                removed: old.removed,
                reference: old.reference,
                scan: old.scan,
                subtree_scans: Vec::new(),
            })
            .collect()),
        2 => Ok(bincode::deserialize(bytes)?),
        _ => Err(Error::Invalid("unsupported index journal format")),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct StoredSubtreeScan {
    pub entry: EntryId,
    pub path: NativePath,
    pub scan: Scan,
}

impl StoredSubtreeScan {
    fn decode(self) -> Result<CompletedSubtreeScan, Error> {
        Ok(CompletedSubtreeScan {
            entry: self.entry,
            path: self.path.decode()?,
            scan: self.scan.decode()?,
        })
    }
}

pub(super) fn commit_record(
    revision: Revision,
    journal: Vec<JournalRoot>,
) -> Result<Commit, Error> {
    let roots = journal
        .into_iter()
        .map(|root| {
            let mut entries: Vec<_> = root.removed.into_iter().map(EntryDelta::Remove).collect();
            for entry in root.upsert {
                entries.push(EntryDelta::Upsert(Box::new(entry.indexed()?)));
            }
            Ok(RootDelta {
                root: root.root.decode()?,
                entries,
                reference_at: root.reference.decode()?,
                completed_scan: root.scan.map(Scan::decode).transpose()?,
                subtree_scans: root
                    .subtree_scans
                    .into_iter()
                    .map(StoredSubtreeScan::decode)
                    .collect::<Result<_, Error>>()?,
            })
        })
        .collect::<Result<_, Error>>()?;
    Ok(Commit { revision, roots })
}

fn decode_reference(row: ReadRootReferenceRow) -> Result<SystemTime, Error> {
    let bytes = row.reference.ok_or_else(|| {
        rusqlite::Error::InvalidColumnType(0, "reference".into(), rusqlite::types::Type::Null)
    })?;
    bincode::deserialize::<Stamp>(&bytes)?.decode()
}

impl Read {
    pub(crate) fn semantic_decoder(
        &self,
        revision: Revision,
    ) -> Result<Option<super::replay::SemanticDecoder<'_>>, Error> {
        if revision > self.watermark || schema_version(&self.connection)? < VERSION {
            return Ok(None);
        }
        let revision =
            i64::try_from(revision.0).map_err(|_| Error::Invalid("invalid journal revision"))?;
        let Some(size) = ReadChunkedCommitSize::builder()
            .revision(revision)
            .build()
            .optional(&self.connection)?
            .and_then(|row| row.payload_size)
        else {
            return Ok(None);
        };
        let size = usize::try_from(size).map_err(|_| Error::Invalid("invalid journal size"))?;
        Ok(Some(super::replay::SemanticDecoder::new(
            &self.connection,
            revision,
            size,
        )))
    }
    pub fn roots(&self) -> Result<Vec<PathBuf>, Error> {
        ListRoots::builder()
            .limit(i64::from(MAX_ROOTS) + 1)
            .build()
            .map_bounded(&self.connection, MAX_ROOTS, |row| {
                NativePath(row.path).decode()
            })
    }

    pub fn root_revision(&self, root: &Path) -> Result<Revision, Error> {
        root_revision(&self.connection, &NativePath::new(&normalized(root)?))
    }

    pub fn root_reference(&self, root: &Path) -> Result<Option<SystemTime>, Error> {
        self.reference_at(root)
    }

    pub fn by_path(&self, root: &Path, path: &Path) -> Result<Option<IndexedEntry>, Error> {
        by_path(
            &self.connection,
            &NativePath::new(&normalized(root)?),
            &NativePath::new(&normalized(path)?),
        )?
        .map(Record::indexed)
        .transpose()
    }

    pub fn entry(&self, root: &Path, id: EntryId) -> Result<Option<IndexedEntry>, Error> {
        by_id(&self.connection, &NativePath::new(&normalized(root)?), id)?
            .map(Record::indexed)
            .transpose()
    }

    /// Return a bounded set of indexed paths for one filesystem object.
    /// Callers must establish coverage and the source volume before treating
    /// an empty result as evidence that the object is outside the root.
    pub(crate) fn paths_for_object(
        &self,
        root: &Path,
        object: ObjectId,
        limit: u32,
    ) -> Result<Vec<PathBuf>, Error> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let key = bincode::serialize(&object)?;
        PageCommitObjectAliases::builder()
            .root(&root.0)
            .object_key(Some(&key))
            .after(0)
            .limit(i64::from(limit) + 1)
            .build()
            .map_bounded(&self.connection, limit, |row| {
                let id = EntryId(
                    u64::try_from(row.id).map_err(|_| Error::Invalid("invalid alias entry ID"))?,
                );
                by_id(&self.connection, &root, id)?
                    .ok_or(Error::Invalid("index alias is missing"))?
                    .path
                    .decode()
            })
    }

    pub fn children(&self, root: &Path, id: EntryId) -> Result<Vec<IndexedEntry>, Error> {
        children(&self.connection, &NativePath::new(&normalized(root)?), id)?
            .into_iter()
            .map(Record::indexed)
            .collect()
    }

    /// Includes the requested node and returns it and its descendants in entry-ID order.
    pub fn subtree(&self, root: &Path, id: EntryId) -> Result<Vec<IndexedEntry>, Error> {
        subtree(&self.connection, &NativePath::new(&normalized(root)?), id)?
            .into_iter()
            .map(Record::indexed)
            .collect()
    }

    /// Materialize one indexed directory without loading unrelated branches.
    pub(crate) fn snapshot_subtree(
        &self,
        root: &Path,
        id: EntryId,
    ) -> Result<Option<Snapshot>, Error> {
        let Some(directory) = self
            .entry(root, id)?
            .filter(|entry| entry.entry.kind == EntryKind::Directory)
        else {
            return Ok(None);
        };
        let reference_at = self
            .root_reference(root)?
            .ok_or(Error::Invalid("indexed root has no reference time"))?;
        let scan = self.completed_scan(root)?;
        let times = scan.as_ref().map_or(
            SnapshotTimes {
                started_at: reference_at,
                finished_at: reference_at,
                reference_at,
            },
            |scan| SnapshotTimes {
                reference_at,
                ..scan.times
            },
        );
        let mut issues = scan.map_or_else(Vec::new, |scan| scan.issues);
        for scan in self.completed_subtree_scans(root)? {
            issues.retain(|issue| !issue.path.starts_with(&scan.path));
            issues.extend(scan.scan.issues);
        }
        issues.retain(|issue| issue.path.starts_with(&directory.entry.path));
        let entries: Vec<_> = self
            .subtree(root, id)?
            .into_iter()
            .map(|indexed| {
                let mut entry = indexed.entry;
                if entry.id == id {
                    entry.parent = None;
                }
                entry
            })
            .collect();
        Snapshot::new(id, entries, times, ByteAttribution::OncePerObject, issues)
            .map(Some)
            .map_err(Error::Snapshot)
    }

    /// Read a stable page of one root in ascending entry-ID order. Pass the last
    /// returned ID as the next cursor and keep the same Read for every page.
    pub fn entries_after(
        &self,
        root: &Path,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let cursor = after.map_or(0, |id| i64::try_from(id.0).unwrap_or(i64::MAX));
        PageEntries::builder()
            .root(&root.0)
            .after(cursor)
            .limit(limit.into())
            .build()
            .map_bounded(&self.connection, limit, |row| {
                record(row.id, row.path, row.parent, &row.data)?.indexed()
            })
    }

    /// Visit a bounded ID-ordered page without materializing all its entries.
    pub(crate) fn visit_entries_after<E: From<Error>>(
        &self,
        root: &Path,
        after: Option<EntryId>,
        limit: u32,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let cursor = after.map_or(0, |id| i64::try_from(id.0).unwrap_or(i64::MAX));
        PageEntries::builder()
            .root(&root.0)
            .after(cursor)
            .limit(limit.into())
            .build()
            .visit(&self.connection, |row| {
                visit(record(row.id, row.path, row.parent, &row.data)?.indexed()?)
            })
    }

    /// Page a directory's direct children in entry-ID order within this pinned read.
    /// The parent entry provides the recursive rollup without reading its children.
    pub fn children_after(
        &self,
        root: &Path,
        directory: EntryId,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let directory =
            i64::try_from(directory.0).map_err(|_| Error::Invalid("invalid directory entry ID"))?;
        let cursor = after.map_or(0, |id| i64::try_from(id.0).unwrap_or(i64::MAX));
        PageChildren::builder()
            .root(&root.0)
            .directory(Some(directory))
            .after(cursor)
            .limit(limit.into())
            .build()
            .map_bounded(&self.connection, limit, |row| {
                record(row.id, row.path, row.parent, &row.data)?.indexed()
            })
    }

    /// Read the nearest children preceding a cursor, in descending ID order.
    pub(crate) fn children_before(
        &self,
        root: &Path,
        directory: EntryId,
        before: EntryId,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let directory =
            i64::try_from(directory.0).map_err(|_| Error::Invalid("invalid directory entry ID"))?;
        let before = i64::try_from(before.0).unwrap_or(i64::MAX);
        PagePreviousChildren::builder()
            .root(&root.0)
            .directory(Some(directory))
            .before(before)
            .limit(limit.into())
            .build()
            .map_bounded(&self.connection, limit, |row| {
                record(row.id, row.path, row.parent, &row.data)?.indexed()
            })
    }

    /// Visit entries in the native database path order, starting at an inclusive
    /// path key. A scope limits the indexed range to the exact path and its
    /// descendants. Returns false if that scope has no committed entry.
    pub(crate) fn visit_query_entries<E: From<Error>>(
        &self,
        root: &Path,
        scope: Option<&Path>,
        start: Option<&[u8]>,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<ControlFlow<()>, E>,
    ) -> Result<bool, E> {
        let root = NativePath::new(&normalized(root)?);
        let start = start.unwrap_or_default();
        let mut end = None;
        let mut lower = start;
        let bounds;
        if let Some(scope) = scope {
            let scope = normalized(scope)?;
            let key = NativePath::new(&scope);
            let Some(exact) = by_path(&self.connection, &root, &key)? else {
                return Ok(false);
            };
            if key.0.as_slice() >= start && visit(exact.indexed()?)?.is_break() {
                return Ok(true);
            }
            bounds = descendants_range(&scope);
            lower = start.max(&bounds.0);
            end = Some(bounds.1.as_slice());
        }
        let mut decode =
            |id, path, parent, data: Vec<u8>| visit(record(id, path, parent, &data)?.indexed()?);
        match end {
            Some(end) => VisitScopedEntries::builder()
                .root(&root.0)
                .lower(lower)
                .upper(end)
                .build()
                .visit(&self.connection, |row| {
                    decode(row.id, row.path, row.parent, row.data)
                })?,
            None => VisitRootEntries::builder()
                .root(&root.0)
                .lower(lower)
                .build()
                .visit(&self.connection, |row| {
                    decode(row.id, row.path, row.parent, row.data)
                })?,
        }
        Ok(true)
    }

    /// Count entries whose subtree measurement is unknown in a pinned scope.
    /// The scan uses bounded memory and can be interrupted between records.
    pub fn count_unknown_in_scope(
        &self,
        root: &Path,
        scope: &Path,
        metric: crate::snapshot::ByteMetric,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<usize>, Error> {
        self.count_unknown_in_scope_with(root, scope, metric, cancelled, &mut |_| {})
    }

    pub(crate) fn count_unknown_in_scope_with(
        &self,
        root: &Path,
        scope: &Path,
        metric: crate::snapshot::ByteMetric,
        cancelled: &dyn Fn() -> bool,
        inspect: &mut dyn FnMut(&IndexedEntry),
    ) -> Result<Option<usize>, Error> {
        let root = normalized(root)?;
        let scope = normalized(scope)?;
        if !scope.starts_with(&root) {
            return Err(Error::Invalid("map scope is outside its indexed root"));
        }
        let check = || -> Result<(), Error> {
            if cancelled() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "map size count cancelled",
                )
                .into())
            } else {
                Ok(())
            }
        };
        check()?;
        let mut count = 0_usize;
        let found =
            self.visit_query_entries::<Error>(&root, Some(&scope), None, &mut |indexed| {
                check()?;
                inspect(&indexed);
                if indexed.entry.subtree_bytes.get(metric) == crate::snapshot::Bytes::Unknown {
                    count = count
                        .checked_add(1)
                        .ok_or(Error::Invalid("map unknown count overflow"))?;
                }
                Ok(ControlFlow::Continue(()))
            })?;
        check()?;
        Ok(found.then_some(count))
    }

    /// Page regular files by their classified suffix, without the leading dot.
    /// Pass None for the No extension group. Continue with the last entry ID on
    /// the same pinned read to keep pagination consistent.
    pub fn entries_by_extension(
        &self,
        root: &Path,
        extension: Option<&OsStr>,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let cursor = after.map_or(0, |id| i64::try_from(id.0).unwrap_or(i64::MAX));
        PageExtensionEntries::builder()
            .root(&root.0)
            .extension(Some(&extension_key(extension)))
            .after(cursor)
            .limit(limit.into())
            .build()
            .map_bounded(&self.connection, limit, |row| {
                record(row.id, row.path, row.parent, &row.data)?.indexed()
            })
    }

    /// Read the committed suffix keys and the attributed snapshot from the same
    /// transaction. `None` as the browse ID selects the indexed root. A nested
    /// browse limits the suffix query to its native descendant path range.
    pub fn snapshot_with_file_types(
        &self,
        root: &Path,
        browse: Option<EntryId>,
    ) -> Result<Option<(Snapshot, crate::file_type::FileTypeIndex)>, Error> {
        use crate::file_type::{FileTypeIndex, SuffixRules, TypeKey, metrics::Source};
        use std::collections::HashMap;

        let Some(snapshot) = self.snapshot(root)? else {
            return Ok(None);
        };
        let browse = browse.unwrap_or(snapshot.root().id);
        let Some(directory) = snapshot
            .entry(browse)
            .filter(|entry| entry.kind == EntryKind::Directory)
        else {
            return Ok(None);
        };
        let revision = self.root_revision(root)?;
        if schema_version(&self.connection)? < EXTENSION_SCHEMA_VERSION {
            let types = FileTypeIndex::build(
                &snapshot,
                browse,
                Some(revision),
                Source::LegacySqlite,
                |entry| Some(SuffixRules.classify(&entry.path)),
            );
            return Ok(types.map(|types| (snapshot, types)));
        }
        let root = NativePath::new(&normalized(root)?);
        let decode_key = |id: i64, extension: Option<Vec<u8>>| {
            let bytes = extension.ok_or(Error::Invalid("missing indexed suffix key"))?;
            let key = NativePath(bytes).decode()?.into_os_string();
            let key = if key.is_empty() {
                TypeKey::NoExtension
            } else {
                TypeKey::Extension(key)
            };
            Ok((EntryId(id as u64), key))
        };
        let limit = i64::from(MAX_ENTRIES) + 1;
        let keys = if browse == snapshot.root().id {
            ListRootTypeKeys::builder()
                .root(&root.0)
                .limit(limit)
                .build()
                .map_bounded(&self.connection, MAX_ENTRIES, |row| {
                    decode_key(row.id, row.extension)
                })
        } else {
            let (lower, upper) = descendants_range(&directory.path);
            ListSubtreeTypeKeys::builder()
                .root(&root.0)
                .lower(&lower)
                .upper(&upper)
                .limit(limit)
                .build()
                .map_bounded(&self.connection, MAX_ENTRIES, |row| {
                    decode_key(row.id, row.extension)
                })
        }?;
        let mut keys: HashMap<_, _> = keys.into_iter().collect();
        let types =
            FileTypeIndex::build(&snapshot, browse, Some(revision), Source::Sqlite, |entry| {
                keys.remove(&entry.id)
            })
            .ok_or(Error::Invalid(
                "missing committed suffix key for indexed file",
            ))?;
        Ok(Some((snapshot, types)))
    }

    /// The requested entry followed by its parents, nearest first.
    pub fn ancestry(&self, root: &Path, id: EntryId) -> Result<Vec<IndexedEntry>, Error> {
        let root = NativePath::new(&normalized(root)?);
        let mut next = Some(id);
        let mut result = Vec::new();
        let mut bytes = 0_i64;
        while let Some(id) = next {
            let Some(entry) = by_id(&self.connection, &root, id)? else {
                break;
            };
            if result.len() == MAX_ANCESTORS as usize {
                return Err(Error::limit("index ancestry", MAX_ANCESTORS, "entries"));
            }
            let size = bincode::serialized_size(&entry.data)?
                .checked_add(entry.path.0.len() as u64)
                .and_then(|size| i64::try_from(size).ok())
                .ok_or_else(|| {
                    Error::limit("index ancestry", MAX_PAYLOAD_BYTES, "encoded bytes")
                })?;
            if size > i64::from(MAX_PAYLOAD_BYTES) {
                return Err(Error::limit(
                    "index ancestry",
                    MAX_PAYLOAD_BYTES,
                    "encoded bytes",
                ));
            }
            charge_payload("index ancestry", &mut bytes, size)?;
            next = entry.parent;
            result.push(entry.indexed()?);
        }
        Ok(result)
    }

    pub fn completed_scan(&self, root: &Path) -> Result<Option<CompletedScan>, Error> {
        let root = NativePath::new(&normalized(root)?);
        let row = ReadRootScan::builder()
            .path(&root.0)
            .max_bytes(MAX_PAYLOAD_BYTES.into())
            .build()
            .optional(&self.connection)?;
        row.filter(|row| row.size >= 0)
            .map(|row| {
                charge_payload("root scan report", &mut 0, row.size)?;
                bincode::deserialize::<Scan>(&row.scan)?.decode()
            })
            .transpose()
    }

    /// Return the latest recorded scan issues affecting an indexed scope.
    pub fn scoped_scan_issues(
        &self,
        root: &Path,
        scope: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<ScanIssue>, Error> {
        let root = normalized(root)?;
        let scope = normalized(scope)?;
        if !scope.starts_with(&root) {
            return Err(Error::Invalid("snapshot scope is outside its indexed root"));
        }
        let scan = self.completed_scan(&root)?;
        let missing_report = scan.is_none();
        let mut issues = scan.map_or_else(Vec::new, |scan| scan.issues);
        for scan in self.completed_subtree_scans_with(&root, cancelled)? {
            issues.retain(|issue| !issue.path.starts_with(&scan.path));
            issues.extend(scan.scan.issues);
        }
        issues.retain(|issue| issue.path.starts_with(&scope));
        if missing_report {
            self.visit_query_entries::<Error>(&root, Some(&scope), None, &mut |indexed| {
                if cancelled() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "map issue loading cancelled",
                    )
                    .into());
                }
                describe_unreported_gaps(std::iter::once(&indexed.entry), &mut issues);
                Ok(ControlFlow::Continue(()))
            })?;
        }
        Ok(issues)
    }

    /// Last committed scan of this directory while it occupied its indexed path.
    pub fn completed_subtree_scan(
        &self,
        root: &Path,
        entry: EntryId,
    ) -> Result<Option<CompletedSubtreeScan>, Error> {
        let root = NativePath::new(&normalized(root)?);
        ReadSubtreeScan::builder()
            .root(&root.0)
            .entry(entry.0 as i64)
            .max_bytes(MAX_PAYLOAD_BYTES.into())
            .build()
            .optional(&self.connection)?
            .map(|row| {
                charge_payload("subtree scan report", &mut 0, row.size)?;
                StoredSubtreeScan {
                    entry,
                    path: NativePath(row.path),
                    scan: bincode::deserialize(&row.scan)?,
                }
                .decode()
            })
            .transpose()
    }

    pub fn reference_at(&self, root: &Path) -> Result<Option<SystemTime>, Error> {
        let root = NativePath::new(&normalized(root)?);
        ReadRootReference::builder()
            .path(&root.0)
            .build()
            .optional(&self.connection)?
            .map(decode_reference)
            .transpose()
    }

    pub fn snapshot(&self, root: &Path) -> Result<Option<Snapshot>, Error> {
        self.snapshot_with(root, |_| Ok(()))
    }

    /// Materialize only a scoped subtree, keeping the source root's scan evidence.
    pub fn snapshot_scope(&self, root: &Path, scope: &Path) -> Result<Option<Snapshot>, Error> {
        self.snapshot_scope_with(root, scope, |_| Ok(()))
    }

    pub(crate) fn snapshot_scope_with(
        &self,
        root: &Path,
        scope: &Path,
        mut inspect: impl FnMut(&IndexedEntry) -> Result<(), Error>,
    ) -> Result<Option<Snapshot>, Error> {
        let root = normalized(root)?;
        let scope = normalized(scope)?;
        if !scope.starts_with(&root) {
            return Err(Error::Invalid("snapshot scope is outside its indexed root"));
        }
        let Some(indexed) = self.by_path(&root, &scope)? else {
            return Ok(None);
        };
        if indexed.entry.kind != EntryKind::Directory {
            return Err(Error::Invalid("snapshot scope is not a directory"));
        }
        let indexed_root_id = indexed.entry.id;
        let scan = self.completed_scan(&root)?;
        let initial_without_report = scan.is_none();
        let root_key = NativePath::new(&root);
        let reference_at = decode_reference(
            ReadRootReference::builder()
                .path(&root_key.0)
                .build()
                .one(&self.connection)?,
        )?;
        let (times, mut issues) = scan.map_or_else(
            || {
                (
                    SnapshotTimes {
                        started_at: reference_at,
                        finished_at: reference_at,
                        reference_at,
                    },
                    Vec::new(),
                )
            },
            |scan| {
                (
                    SnapshotTimes {
                        reference_at,
                        ..scan.times
                    },
                    scan.issues,
                )
            },
        );
        for scan in self.completed_subtree_scans(&root)? {
            issues.retain(|issue| !issue.path.starts_with(&scan.path));
            issues.extend(scan.scan.issues);
        }
        issues.retain(|issue| issue.path.starts_with(&scope));
        let mut entries = Vec::new();
        let mut bytes = 0_u64;
        self.visit_query_entries::<Error>(&root, Some(&scope), None, &mut |indexed| {
            if entries.len() >= MAX_ENTRIES as usize {
                return Err(Error::limit("scoped snapshot", MAX_ENTRIES, "entries"));
            }
            bytes = bytes.saturating_add(bincode::serialized_size(&indexed)?);
            if bytes > u64::from(MAX_MATERIALIZED_BYTES) {
                return Err(Error::limit(
                    "scoped snapshot",
                    MAX_MATERIALIZED_BYTES,
                    "bytes",
                ));
            }
            inspect(&indexed)?;
            let mut entry = indexed.entry;
            if entry.id == indexed_root_id {
                entry.parent = None;
            }
            entries.push(entry);
            Ok(ControlFlow::Continue(()))
        })?;
        if initial_without_report {
            describe_unreported_gaps(entries.iter(), &mut issues);
        }
        Snapshot::new(
            indexed_root_id,
            entries,
            times,
            ByteAttribution::OncePerObject,
            issues,
        )
        .map(Some)
        .map_err(Error::Snapshot)
    }

    /// Inspect link evidence while building the same pinned snapshot used by the map.
    pub(crate) fn snapshot_with(
        &self,
        root: &Path,
        inspect: impl FnMut(&IndexedEntry) -> Result<(), Error>,
    ) -> Result<Option<Snapshot>, Error> {
        use crate::telemetry::Outcome;

        measured_as(
            "sqlite.snapshot",
            || self.snapshot_impl(root, inspect),
            |result| match result {
                Ok(_) => Outcome::Success,
                Err(Error::Scan(error)) if error.kind() == std::io::ErrorKind::Interrupted => {
                    Outcome::Cancelled
                }
                Err(_) => Outcome::Error,
            },
        )
    }

    /// Stop materializing a snapshot when its foreground request is cancelled.
    #[doc(hidden)]
    pub fn snapshot_cancellable(
        &self,
        root: &Path,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<Snapshot>, Error> {
        self.snapshot_cancellable_with_progress(root, cancelled, || {})
    }

    /// Report each entry materialized while honoring foreground cancellation.
    #[doc(hidden)]
    pub fn snapshot_cancellable_with_progress(
        &self,
        root: &Path,
        cancelled: &std::sync::atomic::AtomicBool,
        mut advance: impl FnMut(),
    ) -> Result<Option<Snapshot>, Error> {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Error::Scan(io::Error::from(io::ErrorKind::Interrupted)));
        }
        self.snapshot_with(root, |_| {
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                Err(Error::Scan(io::Error::from(io::ErrorKind::Interrupted)))
            } else {
                advance();
                Ok(())
            }
        })
    }

    fn snapshot_impl(
        &self,
        root: &Path,
        mut inspect: impl FnMut(&IndexedEntry) -> Result<(), Error>,
    ) -> Result<Option<Snapshot>, Error> {
        let root = NativePath::new(&normalized(root)?);
        let Some(entry) = by_path(&self.connection, &root, &root)? else {
            return Ok(None);
        };
        let scan = self.completed_scan(&root.decode()?)?;
        let initial_without_report = scan.is_none();
        let reference_at = decode_reference(
            ReadRootReference::builder()
                .path(&root.0)
                .build()
                .one(&self.connection)?,
        )?;
        let (times, mut issues) = scan.map_or_else(
            || {
                (
                    SnapshotTimes {
                        started_at: reference_at,
                        finished_at: reference_at,
                        reference_at,
                    },
                    Vec::new(),
                )
            },
            |scan| {
                (
                    SnapshotTimes {
                        reference_at,
                        ..scan.times
                    },
                    scan.issues,
                )
            },
        );
        for scan in self.completed_subtree_scans(&root.decode()?)? {
            issues.retain(|issue| !issue.path.starts_with(&scan.path));
            issues.extend(scan.scan.issues);
        }
        let entries = ListRootEntries::builder()
            .root(&root.0)
            .limit(i64::from(MAX_ENTRIES) + 1)
            .build()
            .map_bounded(&self.connection, MAX_ENTRIES, |row| -> Result<_, Error> {
                let indexed = record(row.id, row.path, row.parent, &row.data)?.indexed()?;
                inspect(&indexed)?;
                Ok(indexed.entry)
            })?;
        if initial_without_report {
            describe_unreported_gaps(entries.iter(), &mut issues);
        }
        Snapshot::new(
            entry.id,
            entries,
            times,
            ByteAttribution::OncePerObject,
            issues,
        )
        .map(Some)
        .map_err(Error::Snapshot)
    }

    /// Current branch reports in overlay order, from earliest to latest scan.
    pub fn completed_subtree_scans(&self, root: &Path) -> Result<Vec<CompletedSubtreeScan>, Error> {
        self.completed_subtree_scans_with(root, &|| false)
    }

    pub(crate) fn completed_subtree_scans_with(
        &self,
        root: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<CompletedSubtreeScan>, Error> {
        let root = NativePath::new(&normalized(root)?);
        // Version 1 stored only full-root scan reports.
        if schema_version(&self.connection)? == 1 {
            return Ok(Vec::new());
        }
        let mut total = 0;
        let mut scans = ListSubtreeScans::builder()
            .root(&root.0)
            .limit(i64::from(MAX_REPORTS) + 1)
            .max_bytes(MAX_PAYLOAD_BYTES.into())
            .build()
            .map_bounded(&self.connection, MAX_REPORTS, |row| {
                if cancelled() {
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
                charge_payload("subtree scan reports", &mut total, row.size)?;
                StoredSubtreeScan {
                    entry: EntryId(row.entry as u64),
                    path: NativePath(row.path),
                    scan: bincode::deserialize(&row.scan)?,
                }
                .decode()
            })?;
        scans.sort_by_key(|scan| scan.scan.times.finished_at);
        Ok(scans)
    }

    /// Ordered global commits after a consumer watermark, bounded by this read's watermark.
    pub fn commits_after(&self, after: Revision, limit: u32) -> Result<Vec<Commit>, Error> {
        measured("sqlite.replay", || self.read_commits_after(after, limit))
    }

    fn read_commits_after(&self, after: Revision, limit: u32) -> Result<Vec<Commit>, Error> {
        check_page(limit)?;
        if after > self.watermark {
            return Err(Error::Invalid("consumer watermark is ahead of the index"));
        }
        let mut total = 0;
        if schema_version(&self.connection)? < VERSION {
            return PageLegacyCommits::builder()
                .after(after.0 as i64)
                .through(self.watermark.0 as i64)
                .limit(limit.into())
                .max_bytes(MAX_PAYLOAD_BYTES.into())
                .build()
                .map(&self.connection, |row| {
                    charge_payload("commit replay page", &mut total, row.size)?;
                    commit_record(
                        Revision(row.revision as u64),
                        journal(row.format, &row.data)?,
                    )
                });
        }
        PageCommits::builder()
            .after(after.0 as i64)
            .through(self.watermark.0 as i64)
            .max_bytes(MAX_PAYLOAD_BYTES.into())
            .limit(limit.into())
            .build()
            .map(&self.connection, |row| {
                charge_payload("commit replay page", &mut total, row.size)?;
                commit_record(
                    Revision(row.revision as u64),
                    if row.format == 3 {
                        super::replay::read(&self.connection, row.revision, row.size)?
                    } else {
                        journal(row.format, &row.data)?
                    },
                )
            })
    }

    pub(crate) fn commit_chunk(
        &self,
        revision: Revision,
        ordinal: u32,
    ) -> Result<Option<(u64, Vec<u8>)>, Error> {
        if revision > self.watermark || schema_version(&self.connection)? < VERSION {
            return Ok(None);
        }
        let Some(size) = ReadChunkedCommitSize::builder()
            .revision(revision.0 as i64)
            .build()
            .optional(&self.connection)?
            .and_then(|row| row.payload_size)
        else {
            return Ok(None);
        };
        Ok(ReadCommitChunk::builder()
            .revision(revision.0 as i64)
            .ordinal(ordinal.into())
            .build()
            .optional(&self.connection)?
            .map(|row| (size as u64, row.data)))
    }

    pub(crate) fn commit_size(&self, revision: Revision) -> Result<Option<i64>, Error> {
        if schema_version(&self.connection)? < VERSION {
            return Ok(ReadLegacyCommitSize::builder()
                .revision(revision.0 as i64)
                .build()
                .optional(&self.connection)?
                .map(|row| row.size));
        }
        Ok(ReadCommitSize::builder()
            .revision(revision.0 as i64)
            .build()
            .optional(&self.connection)?
            .map(|row| row.size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_type::SuffixRules;

    #[test]
    fn object_path_lookup_is_root_scoped_and_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let other = temp.path().join("other");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&other).unwrap();
        let first = root.join("first");
        let second = root.join("second");
        let third = other.join("third");
        std::fs::write(&first, b"fixture").unwrap();
        std::fs::hard_link(&first, &second).unwrap();
        std::fs::hard_link(&first, &third).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap().unwrap();
        let read = index.read().unwrap();
        let object = read
            .by_path(&root, &first)
            .unwrap()
            .unwrap()
            .entry
            .object
            .unwrap();
        let mut paths = read.paths_for_object(&root, object, 2).unwrap();
        paths.sort();
        assert_eq!(paths, vec![first, second]);
        assert!(read.paths_for_object(&root, object, 1).is_err());
        let missing = ObjectId {
            volume: object.volume,
            file: object.file.wrapping_add(1),
        };
        assert!(read.paths_for_object(&root, missing, 2).unwrap().is_empty());
    }

    #[test]
    fn descendant_range_preserves_component_boundaries_and_native_names() {
        #[cfg(windows)]
        let root = Path::new(r"C:\");
        #[cfg(unix)]
        let root = Path::new("/");
        #[cfg(windows)]
        let native = {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(&[0xd800, b'x' as u16])
        };
        #[cfg(unix)]
        let native = {
            use std::os::unix::ffi::OsStringExt;
            std::ffi::OsString::from_vec(vec![0xff, b'x'])
        };
        let scope = root.join("branch");
        let (lower, upper) = descendants_range(&scope);
        let within = |path: &Path| {
            let key = NativePath::new(path).0;
            key.as_slice() >= lower.as_slice() && key.as_slice() < upper.as_slice()
        };
        assert!(within(&scope.join(&native)));
        assert!(within(&scope.join("nested").join("file")));
        assert!(!within(&scope));
        assert!(!within(&root.join("branch-extra").join("file")));
        let (root_lower, root_upper) = descendants_range(root);
        let child = NativePath::new(&scope).0;
        assert!(child >= root_lower && child < root_upper);
    }

    #[test]
    fn nested_file_type_reads_only_decode_keys_in_the_browse_subtree() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let inside = root.join("nested/inside.PDF");
        let outside = root.join("nested-other/outside.JPG");
        for file in [&inside, &outside] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"fixture").unwrap();
        }
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap().unwrap();
        {
            let connection = connect(&database, true, false).unwrap();
            let outside = NativePath::new(&normalized(&outside).unwrap());
            assert_eq!(
                connection
                    .execute("UPDATE entries SET extension=7 WHERE path=?", [&outside.0],)
                    .unwrap(),
                1
            );
        }
        let read = index.read().unwrap();
        let snapshot = read.snapshot(&root).unwrap().unwrap();
        let nested = snapshot
            .entries()
            .find(|entry| entry.path.ends_with("nested"))
            .unwrap();
        let (snapshot, types) = read
            .snapshot_with_file_types(&root, Some(nested.id))
            .unwrap()
            .unwrap();
        let key = SuffixRules.classify(&inside);
        let members = types.members(&key);
        assert_eq!(members.len(), 1);
        assert!(
            snapshot
                .entry(members[0])
                .unwrap()
                .path
                .ends_with("nested/inside.PDF")
        );
        assert!(read.snapshot_with_file_types(&root, None).is_err());
    }

    #[test]
    fn recursive_query_rejects_overflow_and_excludes_other_roots() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(sqlite_sql!("schema")).unwrap();
        connection
            .execute_batch(
                "INSERT INTO roots(path,revision) VALUES (x'01',1), (x'02',1);
             INSERT INTO entries(id,root,path,parent,data) VALUES
               (1,x'01',x'11',NULL,x'00'), (2,x'01',x'12',1,x'00'),
               (3,x'01',x'13',2,x'00'), (4,x'02',x'21',1,x'00');",
            )
            .unwrap();
        let read = |limit| {
            ListSubtree::builder()
                .root(&[1])
                .id(1)
                .limit(i64::from(limit) + 1)
                .build()
                .map_bounded(&connection, limit, |row| Ok(row.id))
        };
        assert_eq!(read(3).unwrap(), [1, 2, 3]);
        assert!(matches!(
            read(2),
            Err(Error::LimitExceeded {
                operation: "ListSubtree",
                limit: 2,
                unit: "rows",
            })
        ));
    }

    #[test]
    fn replay_bounds_pages_and_omits_oversize_blobs_in_sql() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(sqlite_sql!("schema")).unwrap();
        connection.execute_batch(
            "INSERT INTO commits(revision,data,format) VALUES (1,zeroblob(3),2), (2,zeroblob(5),2);",
        ).unwrap();
        let rows = PageCommits::builder()
            .after(0)
            .through(2)
            .limit(2)
            .max_bytes(3)
            .build()
            .map(&connection, |row| {
                Ok::<_, Error>((row.data.len(), row.size))
            })
            .unwrap();
        assert_eq!(rows, [(3, 3), (0, 5)]);
        let read = Read {
            connection,
            watermark: Revision(2),
            _pinned: None,
        };
        assert!(matches!(
            read.commits_after(Revision(0), MAX_PAGE_ROWS + 1),
            Err(Error::LimitExceeded {
                operation: "index page",
                unit: "rows",
                ..
            })
        ));
        let mut total = i64::from(MAX_PAYLOAD_BYTES) - 3;
        charge_payload("commit replay page", &mut total, 3).unwrap();
        assert!(matches!(
            charge_payload("commit replay page", &mut total, 1),
            Err(Error::LimitExceeded {
                operation: "commit replay page",
                unit: "encoded bytes",
                ..
            })
        ));
    }

    #[test]
    fn managed_scan_crosses_staging_batches_and_replays_multiple_chunks() {
        use std::fs;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        for directory in 0..5 {
            let branch = root.join(directory.to_string());
            fs::create_dir(&branch).unwrap();
            for file in 0..260 {
                let name = format!("tiny-{file:04}-{}.txt", "a".repeat(72));
                fs::write(branch.join(name), b"x").unwrap();
            }
        }
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        assert!(fs::read_dir(temp.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("zdirstat-scan-")
        }));
        let commit = index.commit(&[update]).unwrap().unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap();
        assert_eq!(root_entry.entry.descendants.files, 1300);
        assert_eq!(root_entry.entry.descendants.directories, 5);
        let first_page = read
            .children_after(&root, root_entry.entry.id, None, 2)
            .unwrap();
        let second_page = read
            .children_after(&root, root_entry.entry.id, Some(first_page[1].entry.id), 2)
            .unwrap();
        let previous = read
            .children_before(&root, root_entry.entry.id, second_page[0].entry.id, 2)
            .unwrap();
        assert_eq!(
            previous.iter().rev().collect::<Vec<_>>(),
            first_page.iter().collect::<Vec<_>>()
        );
        let first = read.commit_chunk(commit.revision, 0).unwrap().unwrap();
        let last = read.commit_chunk(commit.revision, 1).unwrap().unwrap();
        assert_eq!(first.0, last.0);
        assert_eq!(first.1.len(), 256 * 1024);
        assert_eq!(read.commits_after(Revision(0), 1).unwrap(), [commit]);
    }

    #[test]
    fn migrates_v1_extensions_and_replays_existing_commits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("book.PDF"), b"pdf").unwrap();
        std::fs::write(root.join("backup.TAR.GZ"), b"tarball").unwrap();
        std::fs::write(root.join(".profile"), b"profile").unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let original = index.commit(&[scan]).unwrap().unwrap();
        let connection = connect(&database, true, false).unwrap();
        let size = ReadCommitSize::builder()
            .revision(1)
            .build()
            .one(&connection)
            .unwrap()
            .size;
        // Recreate the previous layout and journal serialization from these rows.
        let old: Vec<_> = super::super::replay::read(&connection, 1, size)
            .unwrap()
            .into_iter()
            .map(|root| {
                (
                    root.root,
                    root.upsert,
                    root.removed,
                    root.reference,
                    root.scan,
                )
            })
            .collect();
        connection
            .execute(
                "UPDATE commits SET data=?",
                [bincode::serialize(&old).unwrap()],
            )
            .unwrap();
        connection
            .execute_batch(
                "DROP INDEX files_by_extension;
             ALTER TABLE entries DROP COLUMN extension;
             DROP TABLE commit_chunks;
             ALTER TABLE commits DROP COLUMN payload_size;
             ALTER TABLE commits DROP COLUMN format;
             ALTER TABLE clocks DROP COLUMN incarnation;
             DROP TABLE subtree_scans;
             PRAGMA user_version=1;",
            )
            .unwrap();
        drop(connection);
        {
            use crate::candidates::{Report, Rules};

            let read = Index::read_existing(&database).unwrap();
            let rules = Rules {
                large_bytes: 1,
                ..Rules::default()
            };
            let candidates = Report::from_index(&read, &root, &rules).unwrap().unwrap();
            assert_eq!(candidates.revision, Some(original.revision));
            assert_eq!(candidates.candidates().len(), 3);
            let (snapshot, types) = read.snapshot_with_file_types(&root, None).unwrap().unwrap();
            assert_eq!(types.scope().revision, Some(original.revision));
            for file in ["book.PDF", "backup.TAR.GZ", ".profile"] {
                let key = SuffixRules.classify(Path::new(file));
                let members = types.members(&key);
                assert_eq!(members.len(), 1, "{file}");
                assert_eq!(snapshot.entry(members[0]).unwrap().path, root.join(file));
            }
            assert_eq!(schema_version(&read.connection).unwrap(), 1);
        }
        let migrated = Index::open(&database).unwrap();
        let read = migrated.read().unwrap();
        assert_eq!(read.watermark(), original.revision);
        assert_eq!(read.commits_after(Revision(0), 10).unwrap(), [original]);
        assert_eq!(
            read.entries_by_extension(&root, Some(OsStr::new("pdf")), None, 10)
                .unwrap()[0]
                .entry
                .path,
            root.join("book.PDF")
        );
        assert_eq!(
            read.entries_by_extension(&root, None, None, 10).unwrap()[0]
                .entry
                .path,
            root.join(".profile")
        );
        let followup = migrated.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        assert_eq!(
            migrated.commit(&[followup]).unwrap().unwrap().revision,
            Revision(2)
        );
        assert_eq!(
            migrated
                .read()
                .unwrap()
                .commits_after(Revision(0), 10)
                .unwrap()
                .len(),
            2
        );
    }
    #[test]
    fn candidate_issue_overlay_resolves_missing_paths_and_rejects_unavailable_evidence() {
        use crate::{
            candidates::indexed_issue_ancestors,
            index::Index,
            snapshot::{ScanIssue, SnapshotTimes},
        };
        use std::{
            fs,
            ops::ControlFlow,
            time::{Duration, UNIX_EPOCH},
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b/nested")).unwrap();
        let database = temp.path().join("index.sqlite");
        let index = Index::open(&database).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let a = read
            .by_path(&root, &root.join("a"))
            .unwrap()
            .unwrap()
            .entry
            .id;
        let b = read
            .by_path(&root, &root.join("b"))
            .unwrap()
            .unwrap()
            .entry
            .id;
        drop(read);
        for id in [a, b] {
            index
                .commit(&[index
                    .scan_subtree(&root, id, |_| ControlFlow::Continue(()))
                    .unwrap()])
                .unwrap();
        }
        let issue = |path| ScanIssue {
            path,
            kind: std::io::ErrorKind::PermissionDenied,
            message: "test".into(),
        };
        let make = |second, issues: Vec<ScanIssue>| {
            let time = UNIX_EPOCH + Duration::from_secs(second);
            bincode::serialize(&Scan::new(
                SnapshotTimes {
                    started_at: time,
                    finished_at: time,
                    reference_at: time,
                },
                &issues,
            ))
            .unwrap()
        };
        let connection = Connection::open(&database).unwrap();
        let key = NativePath::new(&root).0;
        connection
            .execute(
                "UPDATE roots SET scan=?1 WHERE path=?2",
                rusqlite::params![
                    make(
                        1,
                        vec![
                            issue(root.join("a/old")),
                            issue(root.join("b/old")),
                            issue(root.join("orphan/missing"))
                        ]
                    ),
                    key
                ],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE subtree_scans SET scan=?1 WHERE entry=?2",
                rusqlite::params![make(2, vec![]), a.0 as i64],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE subtree_scans SET scan=?1 WHERE entry=?2",
                rusqlite::params![
                    make(3, vec![issue(root.join("b/nested/missing"))]),
                    b.0 as i64
                ],
            )
            .unwrap();
        let read = index.read().unwrap();
        let issues = indexed_issue_ancestors(&read, &root, &|| false).unwrap();
        assert_eq!(
            issues,
            [root.clone(), root.join("b/nested")].into_iter().collect()
        );
        assert!(
            matches!(indexed_issue_ancestors(&read,&root,&||true),Err(Error::Scan(error)) if error.kind()==std::io::ErrorKind::Interrupted)
        );
        drop(read);
        connection
            .execute(
                "UPDATE roots SET scan=NULL WHERE path=?1",
                rusqlite::params![NativePath::new(&root).0],
            )
            .unwrap();
        assert!(matches!(
            indexed_issue_ancestors(&index.read().unwrap(), &root, &|| false),
            Err(Error::Invalid("candidate scan evidence unavailable"))
        ));
        connection
            .execute(
                "UPDATE roots SET scan=zeroblob(?1) WHERE path=?2",
                rusqlite::params![i64::from(MAX_PAYLOAD_BYTES) + 1, NativePath::new(&root).0],
            )
            .unwrap();
        assert!(matches!(
            indexed_issue_ancestors(&index.read().unwrap(), &root, &|| false),
            Err(Error::LimitExceeded { .. })
        ));
    }
    mod extensive {
        use super::*;
        use crate::{candidates::effective_index_issue_paths, index::Index, snapshot::ScanIssue};
        use std::{
            cell::Cell,
            fs,
            ops::ControlFlow,
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicU64, Ordering},
            },
            time::{Duration, Instant},
        };
        #[cfg(windows)]
        fn working_set() -> u64 {
            use windows_sys::Win32::System::{
                ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
                Threading::GetCurrentProcess,
            };
            let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            let mut counters = PROCESS_MEMORY_COUNTERS {
                cb: size,
                ..Default::default()
            };
            // The pseudo-handle and counters describe this test process.
            assert_ne!(
                unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) },
                0
            );
            counters.WorkingSetSize as u64
        }
        #[cfg(not(windows))]
        fn working_set() -> u64 {
            0
        }
        #[test]
        #[ignore = "extensive"]
        fn candidate_overlay_near_legacy_limits_is_cancellable_and_measured() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("root");
            fs::create_dir(&root).unwrap();
            for i in 0..4096 {
                fs::create_dir(root.join(format!("d{i:04}"))).unwrap();
            }
            let database = temp.path().join("db");
            let index = Index::open(&database).unwrap();
            index
                .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
                .unwrap();
            let read = index.read().unwrap();
            let times = read.completed_scan(&root).unwrap().unwrap().times;
            let mut after = None;
            let mut dirs = Vec::new();
            loop {
                let rows = read.entries_after(&root, after, 512).unwrap();
                if rows.is_empty() {
                    break;
                }
                after = rows.last().map(|row| row.entry.id);
                dirs.extend(rows.into_iter().filter(|row| row.entry.path != root));
            }
            drop(read);
            assert_eq!(dirs.len(), 4096);
            let mut db = Connection::open(&database).unwrap();
            let tx = db.transaction().unwrap();
            let text = "x".repeat(7000);
            let mut root_issues = Vec::new();
            let mut total_bytes = 0usize;
            for row in &dirs {
                let issue = ScanIssue {
                    path: row.entry.path.join("missing-subtree"),
                    kind: std::io::ErrorKind::PermissionDenied,
                    message: text.clone(),
                };
                let blob = bincode::serialize(&Scan::new(times, &[issue])).unwrap();
                total_bytes += blob.len();
                tx.execute(
                    "INSERT INTO subtree_scans(root,entry,path,scan) VALUES (?1,?2,?3,?4)",
                    rusqlite::params![
                        NativePath::new(&root).0,
                        row.entry.id.0 as i64,
                        NativePath::new(&row.entry.path).0,
                        blob
                    ],
                )
                .unwrap();
                root_issues.push(ScanIssue {
                    path: row.entry.path.join("missing-root"),
                    kind: std::io::ErrorKind::PermissionDenied,
                    message: text.clone(),
                });
            }
            assert!(total_bytes > 28 * 1024 * 1024 && total_bytes < MAX_PAYLOAD_BYTES as usize);
            let root_blob = bincode::serialize(&Scan::new(times, &root_issues)).unwrap();
            let root_bytes = root_blob.len();
            assert!(root_bytes > 28 * 1024 * 1024 && root_bytes < MAX_PAYLOAD_BYTES as usize);
            tx.execute(
                "UPDATE roots SET scan=?1 WHERE path=?2",
                rusqlite::params![root_blob, NativePath::new(&root).0],
            )
            .unwrap();
            tx.commit().unwrap();
            drop(root_issues);
            drop(db);
            let read = index.read().unwrap();
            let before = working_set();
            let peak = Arc::new(AtomicU64::new(before));
            let done = Arc::new(AtomicBool::new(false));
            let sampler = {
                let peak = Arc::clone(&peak);
                let done = Arc::clone(&done);
                std::thread::spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        peak.fetch_max(working_set(), Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(2));
                    }
                })
            };
            let started = Instant::now();
            let paths = effective_index_issue_paths(&read, &root, &|| false).unwrap();
            let elapsed = started.elapsed();
            done.store(true, Ordering::Relaxed);
            sampler.join().unwrap();
            assert_eq!(paths.len(), 4096);
            assert!(
                paths
                    .iter()
                    .all(|path| path.file_name().unwrap() == "missing-subtree")
            );
            let calls = Cell::new(0usize);
            let cancelled = effective_index_issue_paths(&read, &root, &|| {
                calls.set(calls.get() + 1);
                calls.get() > 32
            });
            assert!(
                matches!(cancelled,Err(Error::Scan(error)) if error.kind()==std::io::ErrorKind::Interrupted)
            );
            eprintln!(
                "candidate overlay reports=4096 root_bytes={root_bytes} subtree_bytes={total_bytes} elapsed_ms={} baseline_working_set={} peak_sampled_working_set={}",
                elapsed.as_millis(),
                before,
                peak.load(Ordering::Relaxed)
            );
            drop(paths);
            drop(read);
            // Exercise the same byte limit with many short issues, not only long messages.
            let sample = ScanIssue {
                path: dirs[0].entry.path.join("x000"),
                kind: std::io::ErrorKind::PermissionDenied,
                message: String::new(),
            };
            let empty = bincode::serialize(&Scan::new(times, &[])).unwrap().len();
            let one = bincode::serialize(&Scan::new(times, &[sample]))
                .unwrap()
                .len()
                - empty;
            let per_report = (((MAX_PAYLOAD_BYTES as usize - 2 * 1024 * 1024) / 4096)
                .saturating_sub(empty)
                / one)
                .clamp(2, 128);
            let mut db = Connection::open(&database).unwrap();
            let tx = db.transaction().unwrap();
            let mut small_bytes = 0usize;
            for row in &dirs {
                let issues = (0..per_report)
                    .map(|i| ScanIssue {
                        path: row.entry.path.join(format!("x{i:03}")),
                        kind: std::io::ErrorKind::PermissionDenied,
                        message: String::new(),
                    })
                    .collect::<Vec<_>>();
                let blob = bincode::serialize(&Scan::new(times, &issues)).unwrap();
                small_bytes += blob.len();
                tx.execute(
                    "UPDATE subtree_scans SET scan=?1 WHERE entry=?2",
                    rusqlite::params![blob, row.entry.id.0 as i64],
                )
                .unwrap();
            }
            tx.commit().unwrap();
            drop(db);
            assert!(small_bytes < MAX_PAYLOAD_BYTES as usize);
            let read = index.read().unwrap();
            let before = working_set();
            let peak = Arc::new(AtomicU64::new(before));
            let done = Arc::new(AtomicBool::new(false));
            let sampler = {
                let peak = Arc::clone(&peak);
                let done = Arc::clone(&done);
                std::thread::spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        peak.fetch_max(working_set(), Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(2));
                    }
                })
            };
            let started = Instant::now();
            let mut stage = crate::index::candidate_stage::CandidateStage::new(
                temp.path(),
                &read,
                root.clone(),
                crate::candidates::Rules::default(),
                &|| false,
            )
            .unwrap()
            .unwrap();
            let stage_elapsed = started.elapsed();
            done.store(true, Ordering::Relaxed);
            sampler.join().unwrap();
            let first = stage.build(&read, 0, &|| false).unwrap();
            assert_eq!(
                first.phase,
                crate::index::candidate_stage::CandidatePhase::Issues
            );
            assert!(!first.complete);
            let calls = Cell::new(0usize);
            let cancelled = crate::index::candidate_stage::CandidateStage::new(
                temp.path(),
                &read,
                root.clone(),
                crate::candidates::Rules::default(),
                &|| {
                    calls.set(calls.get() + 1);
                    calls.get() > 32
                },
            );
            assert!(
                matches!(cancelled,Err(Error::Scan(error)) if error.kind()==std::io::ErrorKind::Interrupted)
            );
            let late_calls = Cell::new(0usize);
            let cancellation_at = Cell::new(None::<Instant>);
            let late_cancel = effective_index_issue_paths(&read, &root, &|| {
                late_calls.set(late_calls.get() + 1);
                if late_calls.get() > 8300 {
                    cancellation_at.set(Some(Instant::now()));
                    true
                } else {
                    false
                }
            });
            let cancel_delay = cancellation_at.get().unwrap().elapsed();
            assert!(
                matches!(late_cancel,Err(Error::Scan(error)) if error.kind()==std::io::ErrorKind::Interrupted)
            );
            eprintln!(
                "candidate overlay cancellation_checks={} cancellation_return_us={}",
                late_calls.get(),
                cancel_delay.as_micros()
            );
            eprintln!(
                "candidate short issues reports=4096 issues={} root_bytes={root_bytes} subtree_bytes={small_bytes} stage_start_ms={} baseline_working_set={} peak_sampled_working_set={}",
                4096 * per_report,
                stage_elapsed.as_millis(),
                before,
                peak.load(Ordering::Relaxed)
            );
        }
    }
}
