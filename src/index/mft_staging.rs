use super::{
    NativePath, Stamp,
    generated::*,
    queries::{self, ReadQuery, WriteQuery},
};
use crate::{
    scan::Observation,
    snapshot::{Bytes, Coverage, EntryKind, ObjectId},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};
use tempfile::TempPath;

const PAGE: i64 = 256;
const MFT_CHECKPOINT_SCHEMA_VERSION: i64 = 1;
const RECORD_MASK: u64 = 0x0000_ffff_ffff_ffff;
const FIRST_USER_RECORD: u64 = 24;
const CHECKPOINT_PRAGMAS: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -16384;
";
const CHECKPOINT_TABLES: [&str; 6] = [
    "mft_checkpoint_meta",
    "mft_records",
    "mft_links",
    "mft_extensions",
    "mft_paths",
    "mft_seen_dirs",
];

/// A private disk-backed MFT record, link, and path queue for one scan.
pub(crate) struct MftStage {
    connection: Connection,
    file: TempPath,
    canonical_directory: Option<PathBuf>,
    paths: i64,
    records: usize,
}

pub(crate) struct Record {
    pub reference: u64,
    pub directory: bool,
    pub reparse: bool,
    pub observation: Observation,
}

pub(crate) struct QueuedPath {
    pub position: i64,
    pub record: i64,
    pub path: PathBuf,
    pub parent: Option<i64>,
}

impl MftStage {
    pub fn new(directory: &Path) -> io::Result<Self> {
        let stage_dir = super::staging::staging_dir(directory);
        std::fs::create_dir_all(&stage_dir)?;
        let file = tempfile::Builder::new()
            .prefix("zdirstat-mft-")
            .suffix(".sqlite")
            .tempfile_in(&stage_dir)?
            .into_temp_path();
        let connection = Connection::open(&file).map_err(io::Error::other)?;
        queries::batch(
            &connection,
            "CreateMftStage",
            include_str!("../../sql/mft_stage.sql"),
        )
        .map_err(io::Error::other)?;
        queries::batch(
            &connection,
            "BeginMftStage",
            include_str!("../../sql/begin_scan_stage.sql"),
        )
        .map_err(io::Error::other)?;
        Ok(Self {
            connection,
            file,
            canonical_directory: dunce::canonicalize(&stage_dir).ok(),
            paths: 0,
            records: 0,
        })
    }

    pub fn owns_path(&self, path: &Path) -> bool {
        if crate::scan::internal_paths::contains(path) {
            return true;
        }
        let stage: &Path = self.file.as_ref();
        let Some(stage_dir) = stage.parent() else {
            return false;
        };
        if super::staging::is_exact_dir(path, stage_dir, self.canonical_directory.as_deref()) {
            return true;
        }
        let Some(base) = stage.file_name() else {
            return false;
        };
        let matching_name = path.file_name().is_some_and(|name| {
            if name == base {
                return true;
            }
            ["-journal", "-wal", "-shm"].iter().any(|suffix| {
                let mut candidate = base.to_os_string();
                candidate.push(suffix);
                name == candidate
            })
        });
        if !matching_name {
            return false;
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        super::staging::is_exact_dir(parent, stage_dir, self.canonical_directory.as_deref())
    }

    pub fn insert_record(
        &mut self,
        number: u64,
        reference: u64,
        directory: bool,
        reparse: bool,
        observation: &Observation,
    ) -> io::Result<()> {
        let number = i64::try_from(number).map_err(io::Error::other)?;
        let data = bincode::serialize(observation).map_err(io::Error::other)?;
        queries::without_tracing(|| {
            MftInsertRecord::builder()
                .number(number)
                .reference(reference as i64)
                .directory(i64::from(directory))
                .reparse(i64::from(reparse))
                .observation(&data)
                .build()
                .execute(&self.connection)
        })
        .map_err(io::Error::other)?;
        self.records += 1;
        if self.records.is_multiple_of(1024) {
            queries::without_tracing(|| {
                queries::batch(
                    &self.connection,
                    "FlushMftStage",
                    include_str!("../../sql/flush_scan_stage.sql"),
                )
            })
            .map_err(io::Error::other)?;
        }
        Ok(())
    }

    pub fn insert_link(&self, parent: u64, record: u64, name: &[u16]) -> io::Result<()> {
        let data = bincode::serialize(name).map_err(io::Error::other)?;
        queries::without_tracing(|| {
            MftInsertLink::builder()
                .parent(parent as i64)
                .record(i64::try_from(record).map_err(io::Error::other)?)
                .name(&data)
                .build()
                .execute(&self.connection)
                .map_err(io::Error::other)
        })?;
        Ok(())
    }

    pub fn insert_expected_link(&self, parent: u64, record: u64, name: &[u16]) -> io::Result<()> {
        let data = bincode::serialize(name).map_err(io::Error::other)?;
        queries::without_tracing(|| {
            MftInsertExpectedLink::builder()
                .parent(parent as i64)
                .record(i64::try_from(record).map_err(io::Error::other)?)
                .name(&data)
                .build()
                .execute(&self.connection)
                .map_err(io::Error::other)
        })?;
        Ok(())
    }

    pub fn has_missing_expected_link(&self) -> io::Result<bool> {
        Ok(
            queries::without_tracing(|| MftFindMissingExpectedLink.optional(&self.connection))
                .map_err(io::Error::other)?
                .map(|row| row.record)
                .is_some(),
        )
    }

    #[allow(dead_code)]
    pub fn has_record(&self, number: i64) -> io::Result<bool> {
        Ok(queries::without_tracing(|| {
            MftHasRecord::builder()
                .number(number)
                .build()
                .optional(&self.connection)
        })
        .map_err(io::Error::other)?
        .map(|row| row.number)
        .is_some())
    }

    pub fn record(&self, number: i64) -> io::Result<Option<Record>> {
        queries::without_tracing(|| {
            MftGetRecord::builder()
                .number(number)
                .build()
                .optional(&self.connection)
        })
        .map_err(io::Error::other)?
        .map(|row| {
            Ok(Record {
                reference: row.reference as u64,
                directory: row.directory != 0,
                reparse: row.reparse != 0,
                observation: bincode::deserialize(&row.observation).map_err(io::Error::other)?,
            })
        })
        .transpose()
    }

    pub fn has_path(&self, path: &Path) -> io::Result<bool> {
        use rusqlite::OptionalExtension;
        let native = NativePath::new(path);
        Ok(self
            .connection
            .prepare_cached("SELECT 1 FROM mft_paths WHERE path = ?1")
            .map_err(io::Error::other)?
            .query_row([&native.0], |row| row.get::<_, i64>(0))
            .optional()
            .map_err(io::Error::other)?
            .is_some())
    }

    pub fn append_path(
        &mut self,
        record: i64,
        path: &Path,
        parent: Option<i64>,
    ) -> io::Result<i64> {
        let position = self.paths;
        let native = NativePath::new(path);
        queries::without_tracing(|| {
            MftInsertPath::builder()
                .position(position)
                .record(record)
                .path(&native.0)
                .parent(parent)
                .build()
                .execute(&self.connection)
        })
        .map_err(io::Error::other)?;
        self.paths = self
            .paths
            .checked_add(1)
            .ok_or_else(|| io::Error::other("too many MFT paths"))?;
        Ok(position)
    }

    fn decode_path(
        position: i64,
        record: i64,
        path: Vec<u8>,
        parent: Option<i64>,
    ) -> io::Result<QueuedPath> {
        Ok(QueuedPath {
            position,
            record,
            path: NativePath(path).decode().map_err(io::Error::other)?,
            parent,
        })
    }

    pub fn next_path(&self) -> io::Result<Option<QueuedPath>> {
        queries::without_tracing(|| MftNextPath.optional(&self.connection))
            .map_err(io::Error::other)?
            .map(|row| Self::decode_path(row.position, row.record, row.path, row.parent))
            .transpose()
    }
    pub fn finish_path(&self, position: i64) -> io::Result<()> {
        queries::without_tracing(|| {
            MftFinishPath::builder()
                .position(position)
                .build()
                .execute(&self.connection)
        })
        .map_err(io::Error::other)?;
        Ok(())
    }
    pub fn visit_directory(&self, reference: u64) -> io::Result<()> {
        queries::without_tracing(|| {
            MftVisitDirectory::builder()
                .reference(reference as i64)
                .build()
                .execute(&self.connection)
        })
        .map_err(|_| io::Error::other("NTFS directory cycle or alias"))?;
        Ok(())
    }
    pub fn links(
        &self,
        parent: u64,
        after_record: i64,
        after_name: &[u8],
    ) -> io::Result<Vec<(i64, Vec<u8>)>> {
        queries::without_tracing(|| {
            MftPageLinks::builder()
                .parent(parent as i64)
                .after_record(after_record)
                .after_name(after_name)
                .limit(PAGE)
                .build()
                .map(&self.connection, |row| {
                    Ok::<_, rusqlite::Error>((row.record, row.name))
                })
        })
        .map_err(io::Error::other)
    }
    pub fn paths(&self, after: i64) -> io::Result<Vec<QueuedPath>> {
        queries::without_tracing(|| {
            MftPagePaths::builder()
                .after(after)
                .limit(PAGE)
                .build()
                .map(&self.connection, Ok::<_, rusqlite::Error>)
        })
        .map_err(io::Error::other)?
        .into_iter()
        .map(|row| Self::decode_path(row.position, row.record, row.path, row.parent))
        .collect()
    }
}

/// Durable execution phase of a resumable NTFS MFT scan checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MftScanPhase {
    ScanningRecords,
    StitchingExtensions,
    ResolvingPaths,
    EmittingBatches,
    Complete,
}

impl MftScanPhase {
    const fn as_i64(self) -> i64 {
        match self {
            Self::ScanningRecords => 0,
            Self::StitchingExtensions => 1,
            Self::ResolvingPaths => 2,
            Self::EmittingBatches => 3,
            Self::Complete => 4,
        }
    }

    fn from_i64(value: i64) -> Option<Self> {
        match value {
            0 => Some(Self::ScanningRecords),
            1 => Some(Self::StitchingExtensions),
            2 => Some(Self::ResolvingPaths),
            3 => Some(Self::EmittingBatches),
            4 => Some(Self::Complete),
            _ => None,
        }
    }
}

/// Volume and root identity pinning a durable per-root MFT checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MftCheckpointIdentity {
    pub root: PathBuf,
    pub root_object: ObjectId,
    pub volume_serial: u64,
    pub total_records: u64,
}

/// Persisted cursor and accounting state of an `MftCheckpoint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MftCheckpointState {
    pub phase: MftScanPhase,
    pub next_record: u64,
    pub next_ext_record: i64,
    pub stitched_extensions: u64,
    pub total_extensions: u64,
    pub next_path_position: u64,
    pub expanded_paths: u64,
    pub emitted_cursor: i64,
    pub emitted_count: u64,
    pub unaccounted_count: u64,
    pub unknown_bitmap_slots: u64,
    pub incomplete: bool,
    pub started_at: SystemTime,
}

impl MftCheckpointState {
    fn has_progress(&self) -> bool {
        self.phase != MftScanPhase::ScanningRecords || self.next_record > 0
    }
}

/// One base MFT record prepared for chunked persistence.
#[derive(Debug, Clone)]
pub(crate) struct StagedBaseRecord {
    pub number: u64,
    pub reference: u64,
    pub directory: bool,
    pub reparse: bool,
    pub has_unnamed_data: bool,
    pub names_complete: bool,
    pub observation: Observation,
    /// Non-DOS `(parent_reference, utf16_name)` links owned by this base record.
    pub links: Vec<(u64, Vec<u16>)>,
}

/// One extension MFT record persisted for Phase 2 sequence-verified stitching.
#[derive(Debug, Clone)]
pub(crate) struct StagedExtensionRecord {
    pub ext_record: u64,
    pub base_reference: u64,
    /// Non-DOS `(parent_reference, utf16_name)` links owned by this extension record.
    pub links: Vec<(u64, Vec<u16>)>,
}

/// One bounded Phase 1 chunk committed atomically into `MftCheckpoint`.
#[derive(Debug, Clone)]
pub(crate) struct RecordChunk {
    pub bases: Vec<StagedBaseRecord>,
    pub extensions: Vec<StagedExtensionRecord>,
    pub next_record: u64,
    pub unaccounted_delta: u64,
    pub unknown_bitmap_delta: u64,
    pub incomplete_flag: bool,
}

/// One resolved entry ready for incremental commit to `index.sqlite3`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MftEmittedEntry {
    pub observation: Observation,
    pub coverage: Coverage,
}

/// Durable, per-root SQLite checkpoint for chunked resumable NTFS MFT scans.
///
/// Stored inside the service's durable checkpoint directory (outside `staging/`),
/// never removed on `Drop`, and removed only on explicit `cleanup()`.
pub(crate) struct MftCheckpoint {
    connection: Connection,
    file: PathBuf,
    canonical_directory: Option<PathBuf>,
    identity: MftCheckpointIdentity,
    state: MftCheckpointState,
    resumed: bool,
}

fn normalize_checkpoint_root(root: &Path) -> PathBuf {
    root.components().collect()
}

fn encode_utf16_le(units: &[u16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(units.len() * 2);
    for unit in units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn decode_utf16_le_name(bytes: &[u8]) -> io::Result<std::ffi::OsString> {
    let (chunks, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(io::Error::other("corrupt UTF-16 MFT link name"));
    }
    let units: Vec<u16> = chunks
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        Ok(std::ffi::OsString::from_wide(&units))
    }
    #[cfg(not(windows))]
    {
        Ok(std::ffi::OsString::from(
            String::from_utf16(&units).map_err(io::Error::other)?,
        ))
    }
}

fn sqlite_sidecar_paths(path: &Path) -> [PathBuf; 4] {
    let sidecar = |suffix: &str| {
        let mut os = path.as_os_str().to_os_string();
        os.push(suffix);
        PathBuf::from(os)
    };
    [
        path.to_path_buf(),
        sidecar("-wal"),
        sidecar("-shm"),
        sidecar("-journal"),
    ]
}

fn remove_sqlite_files(path: &Path) -> io::Result<()> {
    for candidate in sqlite_sidecar_paths(path) {
        match std::fs::remove_file(&candidate) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn checkpoint_owns_path(
    checkpoint_file: &Path,
    canonical_dir: Option<&Path>,
    candidate: &Path,
) -> bool {
    if crate::scan::internal_paths::contains(candidate) {
        return true;
    }
    let Some(dir) = checkpoint_file.parent() else {
        return false;
    };
    let Some(base) = checkpoint_file.file_name() else {
        return false;
    };
    let matching_name = candidate.file_name().is_some_and(|name| {
        if name == base {
            return true;
        }
        ["-journal", "-wal", "-shm"].iter().any(|suffix| {
            let mut sidecar = base.to_os_string();
            sidecar.push(suffix);
            name == sidecar
        })
    });
    if !matching_name {
        return false;
    }
    let Some(parent) = candidate.parent() else {
        return false;
    };
    super::staging::is_exact_dir(parent, dir, canonical_dir)
}

impl MftCheckpoint {
    /// Deterministic per-root checkpoint path inside `checkpoint_dir`.
    pub(crate) fn checkpoint_path(checkpoint_dir: &Path, root: &Path) -> PathBuf {
        let normalized = normalize_checkpoint_root(root);
        let digest = Sha256::digest(&NativePath::new(&normalized).0);
        checkpoint_dir.join(format!("mft-{}.sqlite3", hex::encode(digest)))
    }

    /// Open an existing matching checkpoint or cleanly reset/create a new one.
    ///
    /// Resets automatically when `(root, root_object, volume_serial, total_records)`
    /// mismatches or the checkpoint database is corrupt/incompatible.
    pub(crate) fn open_or_create(
        checkpoint_dir: &Path,
        mut identity: MftCheckpointIdentity,
    ) -> io::Result<Self> {
        identity.root = normalize_checkpoint_root(&identity.root);
        std::fs::create_dir_all(checkpoint_dir)?;
        let file = Self::checkpoint_path(checkpoint_dir, &identity.root);
        let canonical_directory = dunce::canonicalize(checkpoint_dir).ok();
        if file.exists() {
            match Self::try_resume(&file, &identity) {
                Ok((connection, state)) => {
                    let resumed = state.has_progress();
                    return Ok(Self {
                        connection,
                        file,
                        canonical_directory,
                        identity,
                        state,
                        resumed,
                    });
                }
                Err(_) => {
                    remove_sqlite_files(&file)?;
                }
            }
        }
        let (connection, state) = Self::create_fresh(&file, &identity)?;
        Ok(Self {
            connection,
            file,
            canonical_directory,
            identity,
            state,
            resumed: false,
        })
    }

    fn try_resume(
        file: &Path,
        identity: &MftCheckpointIdentity,
    ) -> io::Result<(Connection, MftCheckpointState)> {
        queries::without_tracing(|| {
            let connection = Connection::open(file).map_err(io::Error::other)?;
            connection
                .execute_batch(CHECKPOINT_PRAGMAS)
                .map_err(io::Error::other)?;
            for table in CHECKPOINT_TABLES {
                let exists: i64 = connection
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                        [table],
                        |row| row.get(0),
                    )
                    .map_err(io::Error::other)?;
                if exists != 1 {
                    return Err(io::Error::other("missing MFT checkpoint table"));
                }
            }
            let row = connection
                .query_row(
                    "SELECT schema_version, root, root_object, volume_serial, total_records, \
                     phase, next_record, next_ext_record, stitched_extensions, total_extensions, \
                     next_path_position, expanded_paths, emitted_cursor, emitted_count, \
                     unaccounted_count, unknown_bitmap_slots, incomplete, started_at \
                     FROM mft_checkpoint_meta WHERE id = 1",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, Vec<u8>>(1)?,
                            row.get::<_, Vec<u8>>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, i64>(7)?,
                            row.get::<_, i64>(8)?,
                            row.get::<_, i64>(9)?,
                            row.get::<_, i64>(10)?,
                            row.get::<_, i64>(11)?,
                            row.get::<_, i64>(12)?,
                            row.get::<_, i64>(13)?,
                            row.get::<_, i64>(14)?,
                            row.get::<_, i64>(15)?,
                            row.get::<_, i64>(16)?,
                            row.get::<_, Vec<u8>>(17)?,
                        ))
                    },
                )
                .map_err(io::Error::other)?;
            let (
                schema_version,
                root_bytes,
                object_bytes,
                volume_serial,
                total_records,
                phase_raw,
                next_record,
                next_ext_record,
                stitched_extensions,
                total_extensions,
                next_path_position,
                expanded_paths,
                emitted_cursor,
                emitted_count,
                unaccounted_count,
                unknown_bitmap_slots,
                incomplete,
                started_bytes,
            ) = row;
            if schema_version != MFT_CHECKPOINT_SCHEMA_VERSION {
                return Err(io::Error::other("MFT checkpoint schema version mismatch"));
            }
            let expected_root = NativePath::new(&identity.root).0;
            let stored_object: ObjectId =
                bincode::deserialize(&object_bytes).map_err(io::Error::other)?;
            let total_records = u64::try_from(total_records).map_err(io::Error::other)?;
            if root_bytes != expected_root
                || stored_object != identity.root_object
                || (volume_serial as u64) != identity.volume_serial
                || total_records != identity.total_records
            {
                return Err(io::Error::other("MFT checkpoint identity mismatch"));
            }
            let phase = MftScanPhase::from_i64(phase_raw)
                .ok_or_else(|| io::Error::other("invalid MFT checkpoint phase"))?;
            let next_record = u64::try_from(next_record).map_err(io::Error::other)?;
            let stitched_extensions =
                u64::try_from(stitched_extensions).map_err(io::Error::other)?;
            let total_extensions = u64::try_from(total_extensions).map_err(io::Error::other)?;
            let next_path_position = u64::try_from(next_path_position).map_err(io::Error::other)?;
            let expanded_paths = u64::try_from(expanded_paths).map_err(io::Error::other)?;
            let emitted_count = u64::try_from(emitted_count).map_err(io::Error::other)?;
            let unaccounted_count = u64::try_from(unaccounted_count).map_err(io::Error::other)?;
            let unknown_bitmap_slots =
                u64::try_from(unknown_bitmap_slots).map_err(io::Error::other)?;
            if next_record > identity.total_records
                || stitched_extensions > total_extensions
                || expanded_paths > next_path_position
                || emitted_count > next_path_position
                || emitted_cursor < -1
                || (next_path_position == 0 && emitted_cursor != -1)
                || (next_path_position > 0 && emitted_cursor >= next_path_position as i64)
            {
                return Err(io::Error::other("corrupt MFT checkpoint cursors"));
            }
            let started_stamp: Stamp =
                bincode::deserialize(&started_bytes).map_err(io::Error::other)?;
            let started_at = started_stamp.decode().map_err(io::Error::other)?;
            let state = MftCheckpointState {
                phase,
                next_record,
                next_ext_record,
                stitched_extensions,
                total_extensions,
                next_path_position,
                expanded_paths,
                emitted_cursor,
                emitted_count,
                unaccounted_count,
                unknown_bitmap_slots,
                incomplete: incomplete != 0,
                started_at,
            };
            Ok((connection, state))
        })
    }

    fn create_fresh(
        file: &Path,
        identity: &MftCheckpointIdentity,
    ) -> io::Result<(Connection, MftCheckpointState)> {
        remove_sqlite_files(file)?;
        queries::without_tracing(|| {
            let mut connection = Connection::open(file).map_err(io::Error::other)?;
            connection
                .execute_batch(include_str!("../../sql/mft_checkpoint.sql"))
                .map_err(io::Error::other)?;
            let started_at = SystemTime::now();
            let root_bytes = NativePath::new(&identity.root).0;
            let object_bytes =
                bincode::serialize(&identity.root_object).map_err(io::Error::other)?;
            let total_records = i64::try_from(identity.total_records).map_err(io::Error::other)?;
            let started_bytes =
                bincode::serialize(&Stamp::from(started_at)).map_err(io::Error::other)?;
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(io::Error::other)?;
            tx.execute(
                "INSERT INTO mft_checkpoint_meta( \
                 id, schema_version, root, root_object, volume_serial, total_records, \
                 phase, next_record, next_ext_record, stitched_extensions, total_extensions, \
                 next_path_position, expanded_paths, emitted_cursor, emitted_count, \
                 unaccounted_count, unknown_bitmap_slots, incomplete, started_at \
                 ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, 0, -1, 0, 0, 0, 0, -1, 0, 0, 0, 0, ?7)",
                params![
                    MFT_CHECKPOINT_SCHEMA_VERSION,
                    root_bytes,
                    object_bytes,
                    identity.volume_serial as i64,
                    total_records,
                    MftScanPhase::ScanningRecords.as_i64(),
                    started_bytes,
                ],
            )
            .map_err(io::Error::other)?;
            tx.commit().map_err(io::Error::other)?;
            let state = MftCheckpointState {
                phase: MftScanPhase::ScanningRecords,
                next_record: 0,
                next_ext_record: -1,
                stitched_extensions: 0,
                total_extensions: 0,
                next_path_position: 0,
                expanded_paths: 0,
                emitted_cursor: -1,
                emitted_count: 0,
                unaccounted_count: 0,
                unknown_bitmap_slots: 0,
                incomplete: false,
                started_at,
            };
            Ok((connection, state))
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.file
    }

    pub(crate) fn identity(&self) -> &MftCheckpointIdentity {
        &self.identity
    }

    pub(crate) fn state(&self) -> &MftCheckpointState {
        &self.state
    }

    pub(crate) fn is_resumed(&self) -> bool {
        self.resumed
    }

    /// Persist one bounded Phase 1 record chunk and atomically advance `next_record`.
    pub(crate) fn commit_record_chunk(
        &mut self,
        chunk: &RecordChunk,
    ) -> io::Result<MftCheckpointState> {
        if self.state.phase != MftScanPhase::ScanningRecords {
            return Err(io::Error::other(
                "cannot commit MFT record chunk outside ScanningRecords phase",
            ));
        }
        if chunk.next_record < self.state.next_record
            || chunk.next_record > self.identity.total_records
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT record chunk cursor",
            ));
        }
        let new_state = queries::without_tracing(|| -> io::Result<MftCheckpointState> {
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(io::Error::other)?;
            {
                let mut insert_record = tx
                    .prepare_cached(
                        "INSERT OR REPLACE INTO mft_records( \
                         number, reference, directory, reparse, has_unnamed_data, \
                         names_complete, observation \
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )
                    .map_err(io::Error::other)?;
                let mut insert_link = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO mft_links(parent, record, name) \
                         VALUES (?1, ?2, ?3)",
                    )
                    .map_err(io::Error::other)?;
                let mut insert_ext = tx
                    .prepare_cached(
                        "INSERT OR REPLACE INTO mft_extensions(ext_record, base_reference, links) \
                         VALUES (?1, ?2, ?3)",
                    )
                    .map_err(io::Error::other)?;

                for base in &chunk.bases {
                    let number = i64::try_from(base.number).map_err(io::Error::other)?;
                    let obs_bytes =
                        bincode::serialize(&base.observation).map_err(io::Error::other)?;
                    insert_record
                        .execute(params![
                            number,
                            base.reference as i64,
                            i64::from(base.directory),
                            i64::from(base.reparse),
                            i64::from(base.has_unnamed_data),
                            i64::from(base.names_complete),
                            obs_bytes,
                        ])
                        .map_err(io::Error::other)?;
                    if base.number >= FIRST_USER_RECORD {
                        for (parent_ref, utf16_name) in &base.links {
                            let name_bytes = encode_utf16_le(utf16_name);
                            insert_link
                                .execute(params![*parent_ref as i64, number, name_bytes])
                                .map_err(io::Error::other)?;
                        }
                    }
                }

                for ext in &chunk.extensions {
                    let ext_number = i64::try_from(ext.ext_record).map_err(io::Error::other)?;
                    let links_bytes = bincode::serialize(&ext.links).map_err(io::Error::other)?;
                    insert_ext
                        .execute(params![ext_number, ext.base_reference as i64, links_bytes])
                        .map_err(io::Error::other)?;
                }
            }

            let mut next_state = self.state.clone();
            next_state.next_record = chunk.next_record;
            next_state.total_extensions = next_state
                .total_extensions
                .saturating_add(chunk.extensions.len() as u64);
            next_state.unaccounted_count = next_state
                .unaccounted_count
                .saturating_add(chunk.unaccounted_delta);
            next_state.unknown_bitmap_slots = next_state
                .unknown_bitmap_slots
                .saturating_add(chunk.unknown_bitmap_delta);
            next_state.incomplete |= chunk.incomplete_flag
                || chunk.unaccounted_delta > 0
                || chunk.unknown_bitmap_delta > 0;
            if next_state.next_record >= self.identity.total_records {
                next_state.phase = MftScanPhase::StitchingExtensions;
            }

            tx.execute(
                "UPDATE mft_checkpoint_meta SET \
                 phase = ?1, next_record = ?2, total_extensions = ?3, \
                 unaccounted_count = ?4, unknown_bitmap_slots = ?5, incomplete = ?6 \
                 WHERE id = 1",
                params![
                    next_state.phase.as_i64(),
                    i64::try_from(next_state.next_record).map_err(io::Error::other)?,
                    i64::try_from(next_state.total_extensions).map_err(io::Error::other)?,
                    i64::try_from(next_state.unaccounted_count).map_err(io::Error::other)?,
                    i64::try_from(next_state.unknown_bitmap_slots).map_err(io::Error::other)?,
                    i64::from(next_state.incomplete),
                ],
            )
            .map_err(io::Error::other)?;
            tx.commit().map_err(io::Error::other)?;
            Ok(next_state)
        })?;
        self.state = new_state.clone();
        Ok(new_state)
    }

    /// Merge up to `limit` persisted extension records onto their exact
    /// sequence-bearing base records, preserving `bulk::collect` completeness
    /// and unknown unnamed-data semantics.
    pub(crate) fn stitch_extensions_chunk(
        &mut self,
        limit: usize,
        root_number: u64,
        expected_root_reference: Option<u64>,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<MftCheckpointState> {
        if self.state.phase != MftScanPhase::StitchingExtensions {
            return Err(io::Error::other(
                "cannot stitch MFT extensions outside StitchingExtensions phase",
            ));
        }
        if limit == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "stitch chunk limit must be positive",
            ));
        }
        let root_path = self.identity.root.clone();
        let new_state = queries::without_tracing(|| -> io::Result<MftCheckpointState> {
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(io::Error::other)?;
            let rows: Vec<(i64, i64, Vec<u8>)> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT ext_record, base_reference, links FROM mft_extensions \
                         WHERE ext_record > ?1 ORDER BY ext_record LIMIT ?2",
                    )
                    .map_err(io::Error::other)?;
                let mapped = stmt
                    .query_map(params![self.state.next_ext_record, limit as i64], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })
                    .map_err(io::Error::other)?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(io::Error::other)?
            };

            let mut next_state = self.state.clone();
            {
                let mut get_base = tx
                    .prepare_cached(
                        "SELECT reference, has_unnamed_data, observation \
                         FROM mft_records WHERE number = ?1",
                    )
                    .map_err(io::Error::other)?;
                let mut insert_link = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO mft_links(parent, record, name) \
                         VALUES (?1, ?2, ?3)",
                    )
                    .map_err(io::Error::other)?;
                let mut mark_names_incomplete = tx
                    .prepare_cached("UPDATE mft_records SET names_complete = 0 WHERE number = ?1")
                    .map_err(io::Error::other)?;
                let mut update_base_obs = tx
                    .prepare_cached(
                        "UPDATE mft_records SET names_complete = 0, observation = ?1 \
                         WHERE number = ?2",
                    )
                    .map_err(io::Error::other)?;

                for (index, (ext_record, base_ref_i64, links_bytes)) in rows.iter().enumerate() {
                    if index % 256 == 0 && cancel() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "NTFS scan cancelled",
                        ));
                    }
                    let base_ref = *base_ref_i64 as u64;
                    let base_number = base_ref & RECORD_MASK;
                    let base_number_i64 = i64::try_from(base_number).map_err(io::Error::other)?;
                    let base_row: Option<(i64, i64, Vec<u8>)> = get_base
                        .query_row([base_number_i64], |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                        })
                        .optional()
                        .map_err(io::Error::other)?;
                    if let Some((stored_ref_i64, has_unnamed_data, obs_bytes)) = base_row
                        && (stored_ref_i64 as u64) == base_ref
                    {
                        let links: Vec<(u64, Vec<u16>)> =
                            bincode::deserialize(links_bytes).map_err(io::Error::other)?;
                        if base_number >= FIRST_USER_RECORD {
                            for (parent_ref, utf16_name) in &links {
                                let name_bytes = encode_utf16_le(utf16_name);
                                insert_link
                                    .execute(params![
                                        *parent_ref as i64,
                                        base_number_i64,
                                        name_bytes
                                    ])
                                    .map_err(io::Error::other)?;
                            }
                            next_state.incomplete = true;
                        }
                        if has_unnamed_data == 0 {
                            let mut obs: Observation =
                                bincode::deserialize(&obs_bytes).map_err(io::Error::other)?;
                            if obs.bytes.apparent != Bytes::Unknown
                                || obs.bytes.allocated != Bytes::Unknown
                            {
                                obs.bytes.apparent = Bytes::Unknown;
                                obs.bytes.allocated = Bytes::Unknown;
                                let updated_bytes =
                                    bincode::serialize(&obs).map_err(io::Error::other)?;
                                update_base_obs
                                    .execute(params![updated_bytes, base_number_i64])
                                    .map_err(io::Error::other)?;
                            } else {
                                mark_names_incomplete
                                    .execute([base_number_i64])
                                    .map_err(io::Error::other)?;
                            }
                        } else {
                            mark_names_incomplete
                                .execute([base_number_i64])
                                .map_err(io::Error::other)?;
                        }
                    } else {
                        next_state.unaccounted_count =
                            next_state.unaccounted_count.saturating_add(1);
                        next_state.incomplete = true;
                    }
                    next_state.next_ext_record = *ext_record;
                    next_state.stitched_extensions =
                        next_state.stitched_extensions.saturating_add(1);
                }
            }

            if rows.len() < limit {
                let root_number_i64 = i64::try_from(root_number).map_err(io::Error::other)?;
                let root_row: Option<(i64, i64)> = tx
                    .query_row(
                        "SELECT reference, directory FROM mft_records WHERE number = ?1",
                        [root_number_i64],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(io::Error::other)?;
                let (root_ref_i64, root_is_dir) = root_row
                    .ok_or_else(|| io::Error::other("scan root is missing from the NTFS MFT"))?;
                if root_is_dir == 0 {
                    return Err(io::Error::other("NTFS scan root is not a directory record"));
                }
                if expected_root_reference.is_some_and(|expected| (root_ref_i64 as u64) != expected)
                {
                    return Err(io::Error::other(
                        "NTFS scan root identity does not match the MFT",
                    ));
                }
                let root_native = NativePath::new(&root_path);
                tx.execute(
                    "INSERT OR IGNORE INTO mft_paths(position, record, path, parent, expanded) \
                     VALUES (0, ?1, ?2, NULL, 0)",
                    params![root_number_i64, root_native.0],
                )
                .map_err(io::Error::other)?;
                tx.execute(
                    "INSERT OR IGNORE INTO mft_seen_dirs(reference) VALUES (?1)",
                    [root_ref_i64],
                )
                .map_err(io::Error::other)?;
                next_state.next_path_position = next_state.next_path_position.max(1);
                next_state.phase = MftScanPhase::ResolvingPaths;
            }

            tx.execute(
                "UPDATE mft_checkpoint_meta SET \
                 phase = ?1, next_ext_record = ?2, stitched_extensions = ?3, \
                 next_path_position = ?4, unaccounted_count = ?5, incomplete = ?6 \
                 WHERE id = 1",
                params![
                    next_state.phase.as_i64(),
                    next_state.next_ext_record,
                    i64::try_from(next_state.stitched_extensions).map_err(io::Error::other)?,
                    i64::try_from(next_state.next_path_position).map_err(io::Error::other)?,
                    i64::try_from(next_state.unaccounted_count).map_err(io::Error::other)?,
                    i64::from(next_state.incomplete),
                ],
            )
            .map_err(io::Error::other)?;
            tx.commit().map_err(io::Error::other)?;
            Ok(next_state)
        })?;
        self.state = new_state.clone();
        Ok(new_state)
    }

    /// Expand pending `mft_paths` entries in BFS order in bounded chunks.
    pub(crate) fn expand_paths_chunk(
        &mut self,
        limit: usize,
        root_number: u64,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<MftCheckpointState> {
        if self.state.phase != MftScanPhase::ResolvingPaths {
            return Err(io::Error::other(
                "cannot expand MFT paths outside ResolvingPaths phase",
            ));
        }
        if limit == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path expansion limit must be positive",
            ));
        }
        let root_number_i64 = i64::try_from(root_number).map_err(io::Error::other)?;
        let checkpoint_file = &self.file;
        let canonical_dir = self.canonical_directory.as_deref();
        let current_state = self.state.clone();
        let new_state = queries::without_tracing(|| -> io::Result<MftCheckpointState> {
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(io::Error::other)?;
            let mut next_state = current_state;
            let mut expanded_this_step = 0usize;
            let mut appended_this_step = 0usize;
            {
                let mut next_pending = tx
                    .prepare_cached(
                        "SELECT position, record, path FROM mft_paths \
                         WHERE expanded = 0 ORDER BY position LIMIT 1",
                    )
                    .map_err(io::Error::other)?;
                let mut get_record = tx
                    .prepare_cached(
                        "SELECT reference, directory, reparse FROM mft_records WHERE number = ?1",
                    )
                    .map_err(io::Error::other)?;
                let mut page_links = tx
                    .prepare_cached(
                        "SELECT record, name FROM mft_links \
                         WHERE parent = ?1 AND (record > ?2 OR (record = ?2 AND name > ?3)) \
                         ORDER BY record, name LIMIT ?4",
                    )
                    .map_err(io::Error::other)?;
                let mut has_path = tx
                    .prepare_cached("SELECT 1 FROM mft_paths WHERE path = ?1")
                    .map_err(io::Error::other)?;
                let mut visit_dir = tx
                    .prepare_cached("INSERT INTO mft_seen_dirs(reference) VALUES (?1)")
                    .map_err(io::Error::other)?;
                let mut insert_path = tx
                    .prepare_cached(
                        "INSERT INTO mft_paths(position, record, path, parent, expanded) \
                         VALUES (?1, ?2, ?3, ?4, 0)",
                    )
                    .map_err(io::Error::other)?;
                let mut finish_path = tx
                    .prepare_cached("UPDATE mft_paths SET expanded = 1 WHERE position = ?1")
                    .map_err(io::Error::other)?;

                while expanded_this_step < limit && appended_this_step < limit {
                    if cancel() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "NTFS scan cancelled",
                        ));
                    }
                    let next_row: Option<(i64, i64, Vec<u8>)> = next_pending
                        .query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                        .optional()
                        .map_err(io::Error::other)?;
                    let Some((parent_pos, parent_record_num, parent_path_bytes)) = next_row else {
                        next_state.phase = MftScanPhase::EmittingBatches;
                        break;
                    };
                    let parent_path = NativePath(parent_path_bytes)
                        .decode()
                        .map_err(io::Error::other)?;
                    let (parent_ref_i64, parent_is_dir, parent_is_reparse): (i64, i64, i64) =
                        get_record
                            .query_row([parent_record_num], |row| {
                                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                            })
                            .optional()
                            .map_err(io::Error::other)?
                            .ok_or_else(|| io::Error::other("missing staged MFT record"))?;
                    if parent_is_dir != 0 && parent_is_reparse == 0 {
                        let mut after_record = -1_i64;
                        let mut after_name = Vec::<u8>::new();
                        loop {
                            if cancel() {
                                return Err(io::Error::new(
                                    io::ErrorKind::Interrupted,
                                    "NTFS scan cancelled",
                                ));
                            }
                            let links: Vec<(i64, Vec<u8>)> = page_links
                                .query_map(
                                    params![parent_ref_i64, after_record, &after_name, PAGE],
                                    |row| Ok((row.get(0)?, row.get(1)?)),
                                )
                                .map_err(io::Error::other)?
                                .collect::<Result<Vec<_>, _>>()
                                .map_err(io::Error::other)?;
                            if links.is_empty() {
                                break;
                            }
                            for (child_number, name_bytes) in links {
                                after_record = child_number;
                                after_name = name_bytes;
                                if child_number == root_number_i64 {
                                    continue;
                                }
                                let name = decode_utf16_le_name(&after_name)?;
                                let mut parts = Path::new(&name).components();
                                if !matches!(parts.next(), Some(Component::Normal(_)))
                                    || parts.next().is_some()
                                {
                                    return Err(io::Error::other("invalid NTFS path component"));
                                }
                                let child_path = parent_path.join(name);
                                if checkpoint_owns_path(checkpoint_file, canonical_dir, &child_path)
                                {
                                    continue;
                                }
                                let child_native = NativePath::new(&child_path);
                                let already_exists = has_path
                                    .query_row([&child_native.0], |row| row.get::<_, i64>(0))
                                    .optional()
                                    .map_err(io::Error::other)?
                                    .is_some();
                                if already_exists {
                                    continue;
                                }
                                let (child_ref_i64, child_is_dir, child_is_reparse): (
                                    i64,
                                    i64,
                                    i64,
                                ) = get_record
                                    .query_row([child_number], |row| {
                                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                                    })
                                    .optional()
                                    .map_err(io::Error::other)?
                                    .ok_or_else(|| io::Error::other("missing staged MFT child"))?;
                                if child_is_dir != 0 && child_is_reparse == 0 {
                                    visit_dir.execute([child_ref_i64]).map_err(|_| {
                                        io::Error::other("NTFS directory cycle or alias")
                                    })?;
                                }
                                let pos = i64::try_from(next_state.next_path_position)
                                    .map_err(io::Error::other)?;
                                insert_path
                                    .execute(params![
                                        pos,
                                        child_number,
                                        &child_native.0,
                                        parent_pos
                                    ])
                                    .map_err(io::Error::other)?;
                                next_state.next_path_position = next_state
                                    .next_path_position
                                    .checked_add(1)
                                    .ok_or_else(|| io::Error::other("too many MFT paths"))?;
                                appended_this_step += 1;
                            }
                        }
                    }
                    finish_path
                        .execute([parent_pos])
                        .map_err(io::Error::other)?;
                    next_state.expanded_paths = next_state.expanded_paths.saturating_add(1);
                    expanded_this_step += 1;
                }
            }

            tx.execute(
                "UPDATE mft_checkpoint_meta SET \
                 phase = ?1, next_path_position = ?2, expanded_paths = ?3 \
                 WHERE id = 1",
                params![
                    next_state.phase.as_i64(),
                    i64::try_from(next_state.next_path_position).map_err(io::Error::other)?,
                    i64::try_from(next_state.expanded_paths).map_err(io::Error::other)?,
                ],
            )
            .map_err(io::Error::other)?;
            tx.commit().map_err(io::Error::other)?;
            Ok(next_state)
        })?;
        self.state = new_state.clone();
        Ok(new_state)
    }

    /// Read the next parent-before-child batch of observations after `emitted_cursor`.
    ///
    /// Does NOT advance `emitted_cursor`; callers MUST invoke `ack_emitted(cursor)`
    /// after committing the batch so an interruption before commit replays safely.
    pub(crate) fn read_emit_batch(
        &self,
        limit: usize,
        root_observation: &Observation,
    ) -> io::Result<Option<(Vec<MftEmittedEntry>, i64)>> {
        if self.state.phase != MftScanPhase::EmittingBatches {
            return Err(io::Error::other(
                "cannot read emit batch outside EmittingBatches phase",
            ));
        }
        if limit == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "emit batch limit must be positive",
            ));
        }
        queries::without_tracing(|| {
            let mut stmt = self
                .connection
                .prepare_cached(
                    "SELECT p.position, p.path, p.parent, r.observation \
                     FROM mft_paths p \
                     JOIN mft_records r ON r.number = p.record \
                     WHERE p.position > ?1 \
                     ORDER BY p.position \
                     LIMIT ?2",
                )
                .map_err(io::Error::other)?;
            let rows = stmt
                .query_map(params![self.state.emitted_cursor, limit as i64], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Vec<u8>>(3)?,
                    ))
                })
                .map_err(io::Error::other)?;
            let mut entries = Vec::new();
            let mut last_cursor = self.state.emitted_cursor;
            for row in rows {
                let (position, path_bytes, parent, obs_bytes) = row.map_err(io::Error::other)?;
                let path = NativePath(path_bytes).decode().map_err(io::Error::other)?;
                let mut observation = if parent.is_none() {
                    root_observation.clone()
                } else {
                    bincode::deserialize(&obs_bytes).map_err(io::Error::other)?
                };
                observation.path = path;
                // Live MFT enumeration is not journal-fenced; directory coverage
                // stays Partial so absent names are never committed as deletions.
                let coverage = if observation.kind == EntryKind::Directory {
                    Coverage::Partial
                } else {
                    Coverage::Complete
                };
                entries.push(MftEmittedEntry {
                    observation,
                    coverage,
                });
                last_cursor = position;
            }
            if entries.is_empty() {
                Ok(None)
            } else {
                Ok(Some((entries, last_cursor)))
            }
        })
    }

    /// Durably advance `emitted_cursor` after a batch has been committed to `index.sqlite3`.
    pub(crate) fn ack_emitted(&mut self, cursor: i64) -> io::Result<MftCheckpointState> {
        if self.state.phase != MftScanPhase::EmittingBatches {
            return Err(io::Error::other(
                "cannot acknowledge emitted batch outside EmittingBatches phase",
            ));
        }
        let max_cursor =
            i64::try_from(self.state.next_path_position).map_err(io::Error::other)? - 1;
        if cursor < self.state.emitted_cursor || cursor > max_cursor {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT emit cursor",
            ));
        }
        let emitted_count = u64::try_from(cursor + 1).map_err(io::Error::other)?;
        let mut next_state = self.state.clone();
        next_state.emitted_cursor = cursor;
        next_state.emitted_count = emitted_count;
        queries::without_tracing(|| -> io::Result<()> {
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(io::Error::other)?;
            tx.execute(
                "UPDATE mft_checkpoint_meta SET emitted_cursor = ?1, emitted_count = ?2 WHERE id = 1",
                params![
                    cursor,
                    i64::try_from(emitted_count).map_err(io::Error::other)?,
                ],
            )
            .map_err(io::Error::other)?;
            tx.commit().map_err(io::Error::other)?;
            Ok(())
        })?;
        self.state = next_state.clone();
        Ok(next_state)
    }

    /// Mark the checkpoint complete after all paths have been emitted and root
    /// identity re-verified. Leaves the checkpoint file intact until `cleanup()`.
    pub(crate) fn mark_complete(&mut self) -> io::Result<MftCheckpointState> {
        if self.state.phase == MftScanPhase::Complete {
            return Ok(self.state.clone());
        }
        if self.state.phase != MftScanPhase::EmittingBatches {
            return Err(io::Error::other(
                "cannot mark MFT checkpoint complete before EmittingBatches",
            ));
        }
        if self.state.emitted_count < self.state.next_path_position {
            return Err(io::Error::other(
                "cannot mark MFT checkpoint complete with unacknowledged batches",
            ));
        }
        let mut next_state = self.state.clone();
        next_state.phase = MftScanPhase::Complete;
        queries::without_tracing(|| -> io::Result<()> {
            let tx = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(io::Error::other)?;
            tx.execute(
                "UPDATE mft_checkpoint_meta SET phase = ?1 WHERE id = 1",
                [MftScanPhase::Complete.as_i64()],
            )
            .map_err(io::Error::other)?;
            tx.commit().map_err(io::Error::other)?;
            Ok(())
        })?;
        self.state = next_state.clone();
        Ok(next_state)
    }

    /// Close the SQLite connection and delete the checkpoint file + sidecars.
    /// Call ONLY after the root scan has been finalized in `index.sqlite3`.
    pub(crate) fn cleanup(self) -> io::Result<()> {
        let path = self.file;
        drop(self.connection);
        remove_sqlite_files(&path)
    }

    /// Remove a completed checkpoint owned by `(root, root_object)` inside `checkpoint_dir`.
    ///
    /// Returns `Ok(true)` if the checkpoint and its SQLite sidecars were removed.
    /// Returns `Ok(false)` and leaves files intact if no checkpoint exists, the file
    /// is not a regular file, the checkpoint belongs to a different root/object or
    /// schema, or it has not reached `MftScanPhase::Complete`.
    pub(crate) fn cleanup_completed(
        checkpoint_dir: &Path,
        root: &Path,
        root_object: ObjectId,
    ) -> io::Result<bool> {
        let normalized = normalize_checkpoint_root(root);
        let file = Self::checkpoint_path(checkpoint_dir, &normalized);
        match std::fs::symlink_metadata(&file) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
        let owned_complete = queries::without_tracing(|| -> io::Result<bool> {
            let connection = match Connection::open_with_flags(
                &file,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            ) {
                Ok(connection) => connection,
                Err(_) => return Ok(false),
            };
            let table_exists: i64 = match connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='mft_checkpoint_meta')",
                [],
                |row| row.get(0),
            ) {
                Ok(exists) => exists,
                Err(_) => return Ok(false),
            };
            if table_exists != 1 {
                return Ok(false);
            }
            let row = match connection.query_row(
                "SELECT schema_version, root, root_object, phase FROM mft_checkpoint_meta WHERE id = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            ) {
                Ok(row) => row,
                Err(_) => return Ok(false),
            };
            let (schema_version, root_bytes, object_bytes, phase_raw) = row;
            if schema_version != MFT_CHECKPOINT_SCHEMA_VERSION {
                return Ok(false);
            }
            let expected_root = NativePath::new(&normalized).0;
            let stored_object: ObjectId = match bincode::deserialize(&object_bytes) {
                Ok(object) => object,
                Err(_) => return Ok(false),
            };
            Ok(root_bytes == expected_root
                && stored_object == root_object
                && MftScanPhase::from_i64(phase_raw) == Some(MftScanPhase::Complete))
        })?;
        if !owned_complete {
            return Ok(false);
        }
        remove_sqlite_files(&file)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
    use std::time::SystemTime;

    fn sample_obs(kind: EntryKind, file: u128, apparent: Bytes, allocated: Bytes) -> Observation {
        Observation {
            path: PathBuf::new(),
            kind,
            object: Some(ObjectId { volume: 42, file }),
            links: Some(1),
            bytes: ByteSizes {
                apparent,
                allocated,
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        }
    }

    fn utf16(name: &str) -> Vec<u16> {
        name.encode_utf16().collect()
    }

    #[test]
    fn records_links_and_paths_are_paged_without_losing_native_data() {
        let temp = tempfile::tempdir().unwrap();
        let mut stage = MftStage::new(temp.path()).unwrap();
        let observation = Observation {
            path: PathBuf::new(),
            kind: EntryKind::File,
            object: Some(ObjectId { volume: 7, file: 9 }),
            links: Some(2),
            bytes: ByteSizes {
                apparent: Bytes::Known(5),
                allocated: Bytes::Unknown,
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        };
        stage
            .insert_record(42, u64::MAX, false, false, &observation)
            .unwrap();
        for n in 0..300 {
            stage.insert_link(u64::MAX, n, &[n as u16, 0xd800]).unwrap();
        }
        let first = stage.links(u64::MAX, -1, &[]).unwrap();
        assert_eq!(first.len(), 256);
        let last = first.last().unwrap();
        let second = stage.links(u64::MAX, last.0, &last.1).unwrap();
        assert_eq!(second.len(), 44);
        assert_eq!(
            bincode::deserialize::<Vec<u16>>(&first[0].1).unwrap(),
            vec![0, 0xd800]
        );
        let restored = stage.record(42).unwrap().unwrap();
        assert_eq!(restored.reference, u64::MAX);
        assert_eq!(restored.observation, observation);
        assert!(stage.record(43).unwrap().is_none());
        let root = temp.path().join("root");
        assert_eq!(stage.append_path(42, &root, None).unwrap(), 0);
        assert_eq!(stage.next_path().unwrap().unwrap().path, root);
        stage.finish_path(0).unwrap();
        assert!(stage.next_path().unwrap().is_none());
        assert_eq!(stage.paths(-1).unwrap().len(), 1);
        stage.visit_directory(u64::MAX).unwrap();
        assert!(stage.visit_directory(u64::MAX).is_err());
    }

    #[test]
    fn chunked_records_cross_chunk_extension_stitching_and_sequence_mismatch_rejection() {
        let temp = tempfile::tempdir().unwrap();
        let checkpoint_dir = temp.path().join("checkpoints");
        let root = temp.path().join("vol");
        let root_ref = (1_u64 << 48) | 5;
        let file_a_ref = (2_u64 << 48) | 30;
        let file_b_ref = (4_u64 << 48) | 60;
        let wrong_seq_ref = (3_u64 << 48) | 30;
        let missing_base_ref = (1_u64 << 48) | 99;
        let identity = MftCheckpointIdentity {
            root: root.clone(),
            root_object: ObjectId {
                volume: 42,
                file: u128::from(root_ref),
            },
            volume_serial: 42,
            total_records: 100,
        };
        let mut cp = MftCheckpoint::open_or_create(&checkpoint_dir, identity.clone()).unwrap();
        assert!(!cp.is_resumed());
        assert_eq!(cp.state().phase, MftScanPhase::ScanningRecords);

        // Chunk 1 (0..50): root, base file A (has_unnamed_data = false, initially Known(0)),
        // and an extension record whose base (file B, record 60) arrives in Chunk 2.
        let root_obs = sample_obs(
            EntryKind::Directory,
            u128::from(root_ref),
            Bytes::Unknown,
            Bytes::Unknown,
        );
        let state = cp
            .commit_record_chunk(&RecordChunk {
                bases: vec![
                    StagedBaseRecord {
                        number: 5,
                        reference: root_ref,
                        directory: true,
                        reparse: false,
                        has_unnamed_data: false,
                        names_complete: true,
                        observation: root_obs.clone(),
                        links: vec![],
                    },
                    StagedBaseRecord {
                        number: 30,
                        reference: file_a_ref,
                        directory: false,
                        reparse: false,
                        has_unnamed_data: false,
                        names_complete: true,
                        observation: sample_obs(
                            EntryKind::File,
                            u128::from(file_a_ref),
                            Bytes::Known(0),
                            Bytes::Known(0),
                        ),
                        links: vec![(root_ref, utf16("a-base.txt"))],
                    },
                ],
                extensions: vec![StagedExtensionRecord {
                    ext_record: 40,
                    base_reference: file_b_ref,
                    links: vec![(root_ref, utf16("b-ext-from-chunk1.txt"))],
                }],
                next_record: 50,
                unaccounted_delta: 0,
                unknown_bitmap_delta: 0,
                incomplete_flag: false,
            })
            .unwrap();
        assert_eq!(state.phase, MftScanPhase::ScanningRecords);
        assert_eq!(state.next_record, 50);

        // Simulate restart mid-record-scan: drop WITHOUT cleanup, reopen, resume at 50!
        let cp_path = cp.path().to_path_buf();
        drop(cp);
        assert!(cp_path.exists());

        let mut cp = MftCheckpoint::open_or_create(&checkpoint_dir, identity).unwrap();
        assert!(cp.is_resumed());
        assert_eq!(cp.state().phase, MftScanPhase::ScanningRecords);
        assert_eq!(cp.state().next_record, 50);

        // Chunk 2 (50..100): base file B (has_unnamed_data = true, keeps Known sizes),
        // matching extension for file A, wrong-sequence extension for file A, and
        // orphaned extension for missing base 99.
        let state = cp
            .commit_record_chunk(&RecordChunk {
                bases: vec![StagedBaseRecord {
                    number: 60,
                    reference: file_b_ref,
                    directory: false,
                    reparse: false,
                    has_unnamed_data: true,
                    names_complete: true,
                    observation: sample_obs(
                        EntryKind::File,
                        u128::from(file_b_ref),
                        Bytes::Known(4096),
                        Bytes::Known(4096),
                    ),
                    links: vec![(root_ref, utf16("b-base.txt"))],
                }],
                extensions: vec![
                    StagedExtensionRecord {
                        ext_record: 70,
                        base_reference: file_a_ref,
                        links: vec![(root_ref, utf16("a-ext.txt"))],
                    },
                    StagedExtensionRecord {
                        ext_record: 71,
                        base_reference: wrong_seq_ref,
                        links: vec![(root_ref, utf16("a-wrong-seq.txt"))],
                    },
                    StagedExtensionRecord {
                        ext_record: 72,
                        base_reference: missing_base_ref,
                        links: vec![(root_ref, utf16("orphan.txt"))],
                    },
                ],
                next_record: 100,
                unaccounted_delta: 0,
                unknown_bitmap_delta: 0,
                incomplete_flag: false,
            })
            .unwrap();
        assert_eq!(state.phase, MftScanPhase::StitchingExtensions);
        assert_eq!(state.total_extensions, 4);

        // Stitch in bounded chunks of 2 to exercise cross-step stitching.
        let state = cp
            .stitch_extensions_chunk(2, 5, Some(root_ref), &|| false)
            .unwrap();
        assert_eq!(state.phase, MftScanPhase::StitchingExtensions);
        assert_eq!(state.stitched_extensions, 2);

        let state = cp
            .stitch_extensions_chunk(2, 5, Some(root_ref), &|| false)
            .unwrap();
        assert_eq!(state.stitched_extensions, 4);
        // Exact multiple of limit transitions on the next empty page.
        let state = if state.phase == MftScanPhase::StitchingExtensions {
            cp.stitch_extensions_chunk(2, 5, Some(root_ref), &|| false)
                .unwrap()
        } else {
            state
        };
        assert_eq!(state.phase, MftScanPhase::ResolvingPaths);
        // 2 unmatched extensions (wrong sequence + missing base).
        assert_eq!(state.unaccounted_count, 2);
        assert!(state.incomplete);

        // Expand paths and emit everything.
        while cp.state().phase == MftScanPhase::ResolvingPaths {
            cp.expand_paths_chunk(8, 5, &|| false).unwrap();
        }
        assert_eq!(cp.state().phase, MftScanPhase::EmittingBatches);

        let (batch, cursor) = cp.read_emit_batch(32, &root_obs).unwrap().unwrap();
        cp.ack_emitted(cursor).unwrap();
        assert!(cp.read_emit_batch(32, &root_obs).unwrap().is_none());

        let paths: Vec<PathBuf> = batch.iter().map(|e| e.observation.path.clone()).collect();
        assert!(paths.contains(&root));
        assert!(paths.contains(&root.join("a-base.txt")));
        assert!(paths.contains(&root.join("a-ext.txt")));
        assert!(paths.contains(&root.join("b-base.txt")));
        assert!(paths.contains(&root.join("b-ext-from-chunk1.txt")));
        assert!(
            !paths.contains(&root.join("a-wrong-seq.txt")),
            "wrong sequence extension must be rejected"
        );
        assert!(
            !paths.contains(&root.join("orphan.txt")),
            "missing base extension must be rejected"
        );

        // File A had !has_unnamed_data and got an extension -> bytes cleared to Unknown.
        let file_a = batch
            .iter()
            .find(|e| e.observation.path == root.join("a-base.txt"))
            .unwrap();
        assert_eq!(file_a.observation.bytes.apparent, Bytes::Unknown);
        assert_eq!(file_a.observation.bytes.allocated, Bytes::Unknown);

        // File B had has_unnamed_data = true -> keeps Known sizes even with extension.
        let file_b = batch
            .iter()
            .find(|e| e.observation.path == root.join("b-base.txt"))
            .unwrap();
        assert_eq!(file_b.observation.bytes.apparent, Bytes::Known(4096));
        assert_eq!(file_b.observation.bytes.allocated, Bytes::Known(4096));
    }

    #[test]
    fn interrupt_reopen_resume_mid_path_resolution_and_mid_emit_batches() {
        let temp = tempfile::tempdir().unwrap();
        let checkpoint_dir = temp.path().join("checkpoints");
        let root = temp.path().join("vol");
        let root_ref = (1_u64 << 48) | 5;
        let dir1_ref = (1_u64 << 48) | 25;
        let dir2_ref = (1_u64 << 48) | 26;
        let file1_ref = (1_u64 << 48) | 27;
        let file2_ref = (1_u64 << 48) | 28;
        let identity = MftCheckpointIdentity {
            root: root.clone(),
            root_object: ObjectId {
                volume: 9,
                file: u128::from(root_ref),
            },
            volume_serial: 9,
            total_records: 30,
        };
        let root_obs = sample_obs(
            EntryKind::Directory,
            u128::from(root_ref),
            Bytes::Unknown,
            Bytes::Unknown,
        );

        let mut cp = MftCheckpoint::open_or_create(&checkpoint_dir, identity.clone()).unwrap();
        cp.commit_record_chunk(&RecordChunk {
            bases: vec![
                StagedBaseRecord {
                    number: 5,
                    reference: root_ref,
                    directory: true,
                    reparse: false,
                    has_unnamed_data: false,
                    names_complete: true,
                    observation: root_obs.clone(),
                    links: vec![],
                },
                StagedBaseRecord {
                    number: 25,
                    reference: dir1_ref,
                    directory: true,
                    reparse: false,
                    has_unnamed_data: false,
                    names_complete: true,
                    observation: sample_obs(
                        EntryKind::Directory,
                        u128::from(dir1_ref),
                        Bytes::Unknown,
                        Bytes::Unknown,
                    ),
                    links: vec![(root_ref, utf16("dir1"))],
                },
                StagedBaseRecord {
                    number: 26,
                    reference: dir2_ref,
                    directory: true,
                    reparse: false,
                    has_unnamed_data: false,
                    names_complete: true,
                    observation: sample_obs(
                        EntryKind::Directory,
                        u128::from(dir2_ref),
                        Bytes::Unknown,
                        Bytes::Unknown,
                    ),
                    links: vec![(root_ref, utf16("dir2"))],
                },
                StagedBaseRecord {
                    number: 27,
                    reference: file1_ref,
                    directory: false,
                    reparse: false,
                    has_unnamed_data: true,
                    names_complete: true,
                    observation: sample_obs(
                        EntryKind::File,
                        u128::from(file1_ref),
                        Bytes::Known(10),
                        Bytes::Known(10),
                    ),
                    links: vec![(dir1_ref, utf16("one.txt"))],
                },
                StagedBaseRecord {
                    number: 28,
                    reference: file2_ref,
                    directory: false,
                    reparse: false,
                    has_unnamed_data: true,
                    names_complete: true,
                    observation: sample_obs(
                        EntryKind::File,
                        u128::from(file2_ref),
                        Bytes::Known(20),
                        Bytes::Known(20),
                    ),
                    links: vec![(dir2_ref, utf16("two.txt"))],
                },
            ],
            extensions: vec![],
            next_record: 30,
            unaccounted_delta: 0,
            unknown_bitmap_delta: 0,
            incomplete_flag: false,
        })
        .unwrap();
        cp.stitch_extensions_chunk(16, 5, Some(root_ref), &|| false)
            .unwrap();
        assert_eq!(cp.state().phase, MftScanPhase::ResolvingPaths);

        // Expand ONLY root (limit = 1), then simulate crash/restart mid-path-resolution!
        cp.expand_paths_chunk(1, 5, &|| false).unwrap();
        assert_eq!(cp.state().phase, MftScanPhase::ResolvingPaths);
        assert_eq!(cp.state().expanded_paths, 1);
        assert_eq!(cp.state().next_path_position, 3); // root, dir1, dir2
        drop(cp);

        // Reopen and verify we resume right at ResolvingPaths with expanded_paths == 1.
        let mut cp = MftCheckpoint::open_or_create(&checkpoint_dir, identity.clone()).unwrap();
        assert!(cp.is_resumed());
        assert_eq!(cp.state().phase, MftScanPhase::ResolvingPaths);
        assert_eq!(cp.state().expanded_paths, 1);

        // Cancellation mid-expansion rolls back cleanly without corrupting state.
        let err = cp.expand_paths_chunk(10, 5, &|| true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(cp.state().expanded_paths, 1);

        // Finish path resolution.
        while cp.state().phase == MftScanPhase::ResolvingPaths {
            cp.expand_paths_chunk(2, 5, &|| false).unwrap();
        }
        assert_eq!(cp.state().phase, MftScanPhase::EmittingBatches);
        assert_eq!(cp.state().next_path_position, 5);

        // Emit batch 1 of size 2 and ack it.
        let (batch1, cursor1) = cp.read_emit_batch(2, &root_obs).unwrap().unwrap();
        assert_eq!(batch1.len(), 2);
        assert_eq!(batch1[0].observation.path, root);
        assert_eq!(batch1[0].coverage, Coverage::Partial);
        cp.ack_emitted(cursor1).unwrap();

        // Read batch 2 WITHOUT acking, then drop to simulate crash before index commit!
        let (batch2_unacked, _) = cp.read_emit_batch(2, &root_obs).unwrap().unwrap();
        assert_eq!(batch2_unacked.len(), 2);
        drop(cp);

        // Reopen and verify batch 2 is replayed identically from saved emitted_cursor!
        let mut cp = MftCheckpoint::open_or_create(&checkpoint_dir, identity).unwrap();
        assert!(cp.is_resumed());
        assert_eq!(cp.state().phase, MftScanPhase::EmittingBatches);
        assert_eq!(cp.state().emitted_cursor, cursor1);

        let mut emitted = batch1;
        while let Some((batch, cursor)) = cp.read_emit_batch(2, &root_obs).unwrap() {
            cp.ack_emitted(cursor).unwrap();
            emitted.extend(batch);
        }
        assert_eq!(emitted.len(), 5);
        assert_eq!(
            emitted[2].observation.path,
            batch2_unacked[0].observation.path
        );
        assert_eq!(
            emitted[3].observation.path,
            batch2_unacked[1].observation.path
        );

        // Mark complete: file STILL exists on disk until explicit cleanup()!
        let cp_path = cp.path().to_path_buf();
        cp.mark_complete().unwrap();
        assert_eq!(cp.state().phase, MftScanPhase::Complete);
        assert!(cp_path.exists());

        // Explicit cleanup removes checkpoint and sidecars.
        cp.cleanup().unwrap();
        assert!(!cp_path.exists());
    }

    #[test]
    fn identity_or_volume_or_record_count_mismatch_and_corruption_reset_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let checkpoint_dir = temp.path().join("checkpoints");
        let root = temp.path().join("vol");
        let base_identity = MftCheckpointIdentity {
            root: root.clone(),
            root_object: ObjectId { volume: 1, file: 5 },
            volume_serial: 1,
            total_records: 50,
        };

        // Create checkpoint and advance to next_record = 25.
        let mut cp = MftCheckpoint::open_or_create(&checkpoint_dir, base_identity.clone()).unwrap();
        cp.commit_record_chunk(&RecordChunk {
            bases: vec![],
            extensions: vec![],
            next_record: 25,
            unaccounted_delta: 0,
            unknown_bitmap_delta: 0,
            incomplete_flag: false,
        })
        .unwrap();
        let cp_path = cp.path().to_path_buf();
        drop(cp);

        // Volume serial mismatch -> resets cleanly to next_record = 0.
        let mut wrong_serial = base_identity.clone();
        wrong_serial.volume_serial = 2;
        let cp = MftCheckpoint::open_or_create(&checkpoint_dir, wrong_serial).unwrap();
        assert!(!cp.is_resumed());
        assert_eq!(cp.state().next_record, 0);
        drop(cp);

        // Advance again, then test root_object mismatch -> resets cleanly.
        let mut cp = MftCheckpoint::open_or_create(&checkpoint_dir, base_identity.clone()).unwrap();
        cp.commit_record_chunk(&RecordChunk {
            bases: vec![],
            extensions: vec![],
            next_record: 20,
            unaccounted_delta: 0,
            unknown_bitmap_delta: 0,
            incomplete_flag: false,
        })
        .unwrap();
        drop(cp);

        let mut wrong_object = base_identity.clone();
        wrong_object.root_object.file = 6;
        let cp = MftCheckpoint::open_or_create(&checkpoint_dir, wrong_object).unwrap();
        assert!(!cp.is_resumed());
        assert_eq!(cp.state().next_record, 0);
        drop(cp);

        // Advance again, then test total_records mismatch -> resets cleanly.
        let mut cp = MftCheckpoint::open_or_create(&checkpoint_dir, base_identity.clone()).unwrap();
        cp.commit_record_chunk(&RecordChunk {
            bases: vec![],
            extensions: vec![],
            next_record: 20,
            unaccounted_delta: 0,
            unknown_bitmap_delta: 0,
            incomplete_flag: false,
        })
        .unwrap();
        drop(cp);

        let mut wrong_total = base_identity.clone();
        wrong_total.total_records = 60;
        let cp = MftCheckpoint::open_or_create(&checkpoint_dir, wrong_total).unwrap();
        assert!(!cp.is_resumed());
        assert_eq!(cp.state().next_record, 0);
        drop(cp);

        // Corrupt the checkpoint file with garbage bytes -> resets cleanly!
        std::fs::write(&cp_path, b"not a valid sqlite database at all").unwrap();
        let cp = MftCheckpoint::open_or_create(&checkpoint_dir, base_identity).unwrap();
        assert!(!cp.is_resumed());
        assert_eq!(cp.state().phase, MftScanPhase::ScanningRecords);
        assert_eq!(cp.state().next_record, 0);

        // Verify sweep_stale on a sibling staging dir NEVER deletes our checkpoint!
        drop(cp);
        crate::index::staging::sweep_stale(temp.path());
        assert!(cp_path.exists());
    }

    #[test]
    fn cleanup_completed_is_idempotent_owner_scoped_and_preserves_unfinished() {
        let temp = tempfile::tempdir().unwrap();
        let checkpoint_dir = temp.path().join("checkpoints");
        let root = temp.path().join("root");
        let other_root = temp.path().join("other");
        let root_object = ObjectId { volume: 7, file: 5 };
        let other_object = ObjectId { volume: 7, file: 6 };

        // Missing checkpoint directory / file: idempotent no-op without creating dir.
        assert!(!MftCheckpoint::cleanup_completed(&checkpoint_dir, &root, root_object).unwrap());
        assert!(!checkpoint_dir.exists());

        // Helper that advances a checkpoint to MftScanPhase::Complete.
        let complete_checkpoint = |dir: &Path, path: &Path, object: ObjectId| {
            let identity = MftCheckpointIdentity {
                root: path.to_path_buf(),
                root_object: object,
                volume_serial: object.volume,
                total_records: 32,
            };
            let mut cp = MftCheckpoint::open_or_create(dir, identity).unwrap();
            let cp_path = cp.path().to_path_buf();
            let root_obs = sample_obs(
                EntryKind::Directory,
                object.file,
                Bytes::Unknown,
                Bytes::Unknown,
            );
            cp.commit_record_chunk(&RecordChunk {
                bases: vec![StagedBaseRecord {
                    number: 5,
                    reference: 5,
                    directory: true,
                    reparse: false,
                    has_unnamed_data: false,
                    names_complete: true,
                    observation: root_obs.clone(),
                    links: Vec::new(),
                }],
                extensions: Vec::new(),
                next_record: 32,
                unaccounted_delta: 0,
                unknown_bitmap_delta: 0,
                incomplete_flag: false,
            })
            .unwrap();
            cp.stitch_extensions_chunk(8, 5, Some(5), &|| false)
                .unwrap();
            cp.expand_paths_chunk(8, 5, &|| false).unwrap();
            while let Some((_, cursor)) = cp.read_emit_batch(8, &root_obs).unwrap() {
                cp.ack_emitted(cursor).unwrap();
            }
            cp.mark_complete().unwrap();
            let sidecars: Vec<(PathBuf, Vec<u8>)> = ["-wal", "-shm"]
                .into_iter()
                .filter_map(|suffix| {
                    let mut sidecar = cp_path.as_os_str().to_os_string();
                    sidecar.push(suffix);
                    let sidecar_path = PathBuf::from(sidecar);
                    std::fs::read(&sidecar_path)
                        .ok()
                        .map(|bytes| (sidecar_path, bytes))
                })
                .collect();
            drop(cp);
            // Restore sidecars if clean drop removed them so tests exercise
            // crash-leftover WAL/SHM cleanup.
            for (sidecar_path, bytes) in sidecars {
                if !sidecar_path.exists() {
                    std::fs::write(&sidecar_path, bytes).unwrap();
                }
            }
            cp_path
        };

        // Unfinished checkpoint is kept intact.
        let unfinished_identity = MftCheckpointIdentity {
            root: root.clone(),
            root_object,
            volume_serial: root_object.volume,
            total_records: 32,
        };
        let unfinished_cp =
            MftCheckpoint::open_or_create(&checkpoint_dir, unfinished_identity).unwrap();
        let unfinished_path = unfinished_cp.path().to_path_buf();
        drop(unfinished_cp);
        assert!(unfinished_path.exists());
        assert!(!MftCheckpoint::cleanup_completed(&checkpoint_dir, &root, root_object).unwrap());
        assert!(unfinished_path.exists());

        // Completed checkpoint owned by a different root_object is kept intact.
        let other_dir = temp.path().join("other-checkpoints");
        let wrong_object_src = complete_checkpoint(&other_dir, &root, other_object);
        std::fs::copy(&wrong_object_src, &unfinished_path).unwrap();
        assert!(!MftCheckpoint::cleanup_completed(&checkpoint_dir, &root, root_object).unwrap());
        assert!(unfinished_path.exists());

        // Completed checkpoint owned by a different root path is kept intact.
        let wrong_root_src = complete_checkpoint(&other_dir, &other_root, root_object);
        std::fs::copy(&wrong_root_src, &unfinished_path).unwrap();
        assert!(!MftCheckpoint::cleanup_completed(&checkpoint_dir, &root, root_object).unwrap());
        assert!(unfinished_path.exists());

        // Completed checkpoint owned by (root, root_object) is removed with sidecars.
        let sibling_path = {
            let sibling_identity = MftCheckpointIdentity {
                root: other_root.clone(),
                root_object: other_object,
                volume_serial: other_object.volume,
                total_records: 32,
            };
            let sibling = MftCheckpoint::open_or_create(&checkpoint_dir, sibling_identity).unwrap();
            let path = sibling.path().to_path_buf();
            drop(sibling);
            path
        };
        let completed_path = complete_checkpoint(&checkpoint_dir, &root, root_object);
        assert_eq!(completed_path, unfinished_path);
        // Also place a stale -journal sidecar to ensure it is removed too.
        let mut journal = completed_path.as_os_str().to_os_string();
        journal.push("-journal");
        std::fs::write(PathBuf::from(journal), b"").unwrap();
        assert!(MftCheckpoint::cleanup_completed(&checkpoint_dir, &root, root_object).unwrap());
        for candidate in sqlite_sidecar_paths(&completed_path) {
            assert!(!candidate.exists(), "expected removed: {candidate:?}");
        }
        // Unrelated sibling unfinished checkpoint remains intact.
        assert!(sibling_path.exists());
        // Second call is an idempotent no-op.
        assert!(!MftCheckpoint::cleanup_completed(&checkpoint_dir, &root, root_object).unwrap());
    }
}
