//! Disposable uniqueness and directory queue for a direct-MFT read.
//!
//! This stage stores identities, observation digests and temporary metadata
//! for unresolved hard-link groups. It is protected and removed on drop.
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    index::{IndexedEntry, NativePath, preview::require_preview_space},
    snapshot::{ByteSizes, Bytes, Entry, EntryId, EntryKind, ObjectId, Snapshot},
};

use crate::api::Error;

const SPACE_CHECK_INTERVAL: usize = 256;
const MAX_DIRECTORY_PASSES: usize = 8;

struct StoredIdentity {
    parent: Vec<u8>,
    name: Vec<u8>,
    kind: i64,
    digest: Option<Vec<u8>>,
}

struct StoredEvidence {
    links: Option<Vec<u8>>,
    nonfile_digest: Option<Vec<u8>>,
}

fn validate_seen_identity(stored: StoredIdentity, entry: &Entry) -> Result<(), Error> {
    let expected_parent = entry.parent.ok_or(Error::DirectResnapshot)?.0.to_be_bytes();
    let expected_name = NativePath::new(Path::new(
        entry.path.file_name().ok_or(Error::DirectResnapshot)?,
    ));
    let expected_digest = (entry.kind == EntryKind::File)
        .then(|| observation_digest(entry))
        .transpose()?;
    if stored.parent != expected_parent
        || stored.name != expected_name.0
        || stored.kind != entry_kind(entry.kind)
        || stored.digest.as_deref() != expected_digest.as_ref().map(|value| value.as_slice())
    {
        return Err(Error::DirectResnapshot);
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct LinkMetadata {
    bytes: ByteSizes,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
}

struct StoredLink {
    owner: Vec<u8>,
    parent: Vec<u8>,
    metadata: Vec<u8>,
    consistent: bool,
}

struct StoredOwner {
    owner: Vec<u8>,
    metadata: Vec<u8>,
    consistent: bool,
    links: Option<Vec<u8>>,
}

pub(crate) struct LinkCharge {
    pub identity: [u8; 24],
    pub parent: EntryId,
    pub bytes: ByteSizes,
    pub consistent: bool,
}

pub(crate) struct LinkOwner {
    pub path: PathBuf,
    pub bytes: ByteSizes,
    pub consistent: bool,
    pub links: Option<u64>,
}

pub(crate) struct DirectTraversalStage {
    // The connection must close before the temporary file is removed on Windows.
    connection: Connection,
    _file: Option<tempfile::TempPath>,
    directory: Option<PathBuf>,
    since_space_check: usize,
    next_pass: i64,
    active_passes: usize,
    root: EntryId,
    root_path: PathBuf,
}

/// Disk-backed membership proof for one replay of an already observed directory.
/// Dropping an incomplete pass discards its marks; it never proves continuity
/// against changes on the live volume.
pub(crate) struct DirectoryPass {
    stage: Arc<Mutex<DirectTraversalStage>>,
    directory: EntryId,
    path: PathBuf,
    token: i64,
    expected: i64,
    visited: i64,
    failed: bool,
}

impl DirectoryPass {
    pub fn begin(
        stage: Arc<Mutex<DirectTraversalStage>>,
        directory: EntryId,
        path: PathBuf,
    ) -> Result<Self, Error> {
        let mut locked = stage.lock().map_err(|_| Error::DirectResnapshot)?;
        if locked.active_passes >= MAX_DIRECTORY_PASSES {
            return Err(Error::Protocol(
                "too many direct MFT directory passes".into(),
            ));
        }
        locked.verify_directory_path(directory, &path)?;
        let expected = locked.child_count(directory)?;
        let token = locked
            .next_pass
            .checked_add(1)
            .ok_or(Error::DirectResnapshot)?;
        locked.next_pass = token;
        locked.active_passes += 1;
        drop(locked);
        Ok(Self {
            stage,
            directory,
            path,
            token,
            expected,
            visited: 0,
            failed: false,
        })
    }

    pub fn record(&mut self, entry: &Entry, cancelled: &dyn Fn() -> bool) -> Result<(), Error> {
        if self.failed {
            return Err(Error::DirectResnapshot);
        }
        let result = self.record_inner(entry, cancelled);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn record_inner(&mut self, entry: &Entry, cancelled: &dyn Fn() -> bool) -> Result<(), Error> {
        if cancelled() {
            return Err(Error::Cancelled);
        }
        if entry.parent != Some(self.directory)
            || entry.id == self.directory
            || entry.path.parent() != Some(self.path.as_path())
        {
            return Err(Error::DirectResnapshot);
        }
        let mut stage = self.stage.lock().map_err(|_| Error::DirectResnapshot)?;
        stage.verify_observed_entry(entry)?;
        stage.check_space_if_needed()?;
        let id = entry.id.0.to_be_bytes();
        match stage.connection.execute(
            "INSERT INTO directory_pass(pass, id) VALUES (?1, ?2)",
            params![self.token, id.as_slice()],
        ) {
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                return Err(Error::DirectResnapshot);
            }
            Err(error) => return Err(storage(error)),
        }
        stage.since_space_check = stage.since_space_check.saturating_add(1);
        self.visited = self.visited.checked_add(1).ok_or(Error::DirectResnapshot)?;
        Ok(())
    }

    pub fn finish(self, cancelled: &dyn Fn() -> bool) -> Result<(), Error> {
        if cancelled() {
            return Err(Error::Cancelled);
        }
        let stage = self.stage.lock().map_err(|_| Error::DirectResnapshot)?;
        if self.failed
            || self.visited != self.expected
            || stage.child_count(self.directory)? != self.expected
        {
            return Err(Error::DirectResnapshot);
        }
        Ok(())
    }
}

impl Drop for DirectoryPass {
    fn drop(&mut self) {
        if let Ok(mut stage) = self.stage.lock() {
            let _ = stage.connection.execute(
                "DELETE FROM directory_pass WHERE pass = ?1",
                params![self.token],
            );
            stage.active_passes = stage.active_passes.saturating_sub(1);
        }
    }
}

fn storage(error: impl std::fmt::Display + 'static) -> Error {
    let source = &error as &dyn std::any::Any;
    let kind = if let Some(error) = source.downcast_ref::<io::Error>() {
        error.kind()
    } else if matches!(source.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(code, _)) if code.code == rusqlite::ErrorCode::DiskFull)
    {
        io::ErrorKind::StorageFull
    } else {
        io::ErrorKind::Other
    };
    Error::Transport(io::Error::new(
        kind,
        format!("temporary direct MFT traversal: {error}"),
    ))
}

fn check_space(directory: &Path) -> Result<(), Error> {
    let contextual = |error: io::Error| {
        Error::Transport(io::Error::new(
            error.kind(),
            format!("temporary direct MFT traversal: {error}"),
        ))
    };
    let available = crate::volumes::available_space(directory).map_err(contextual)?;
    require_preview_space(available, 0).map_err(contextual)
}

fn object_key(object: ObjectId) -> [u8; 24] {
    let mut identity = [0_u8; 24];
    identity[..8].copy_from_slice(&object.volume.to_be_bytes());
    identity[8..].copy_from_slice(&object.file.to_be_bytes());
    identity
}

fn record_hardlink(
    transaction: &rusqlite::Transaction<'_>,
    identity: &[u8],
    entry: &Entry,
    parent: EntryId,
) -> Result<(), Error> {
    let existing: Option<StoredLink> = transaction
        .prepare_cached(
            "SELECT owner, parent, metadata, consistent FROM hardlinks WHERE identity = ?1",
        )
        .map_err(storage)?
        .query_row(params![identity], |row| {
            Ok(StoredLink {
                owner: row.get(0)?,
                parent: row.get(1)?,
                metadata: row.get(2)?,
                consistent: row.get(3)?,
            })
        })
        .optional()
        .map_err(storage)?;
    let current = LinkMetadata {
        bytes: entry.observed_bytes,
        modified: entry.modified_at,
        created: entry.created_at,
    };
    let (owner, owner_parent, metadata, consistent) = if let Some(existing) = existing {
        let mut previous: LinkMetadata =
            bincode::deserialize(&existing.metadata).map_err(storage)?;
        let known = |value| match value {
            Bytes::Known(n) | Bytes::Partial(n) => Some(n),
            Bytes::Unknown => None,
        };
        if matches!((known(previous.bytes.apparent), known(current.bytes.apparent)), (Some(a), Some(b)) if a != b)
            || matches!((known(previous.bytes.allocated), known(current.bytes.allocated)), (Some(a), Some(b)) if a != b)
            || matches!((previous.modified, current.modified), (Some(a), Some(b)) if a != b)
            || matches!((previous.created, current.created), (Some(a), Some(b)) if a != b)
        {
            return Err(Error::DirectResnapshot);
        }
        let consistent = existing.consistent && previous.bytes == current.bytes;
        previous.modified = previous.modified.or(current.modified);
        previous.created = previous.created.or(current.created);
        let previous_path = NativePath(existing.owner.clone())
            .decode()
            .map_err(storage)?;
        let (owner, owner_parent) = if entry.path < previous_path {
            (
                NativePath::new(&entry.path).0,
                parent.0.to_be_bytes().to_vec(),
            )
        } else {
            (existing.owner, existing.parent)
        };
        (owner, owner_parent, previous, consistent)
    } else {
        (
            NativePath::new(&entry.path).0,
            parent.0.to_be_bytes().to_vec(),
            current,
            true,
        )
    };
    let metadata = bincode::serialize(&metadata).map_err(storage)?;
    transaction.prepare_cached(
        "INSERT INTO hardlinks(identity, owner, parent, metadata, consistent, settled) VALUES (?1, ?2, ?3, ?4, ?5, 0) ON CONFLICT(identity) DO UPDATE SET owner=excluded.owner, parent=excluded.parent, metadata=excluded.metadata, consistent=excluded.consistent"
    ).map_err(storage)?.execute(params![identity, owner, owner_parent, metadata, consistent]).map_err(storage)?;
    Ok(())
}

impl DirectTraversalStage {
    pub(crate) fn verify_directory_path(
        &self,
        mut id: EntryId,
        mut path: &Path,
    ) -> Result<(), Error> {
        let mut query = self
            .connection
            .prepare_cached("SELECT parent, name, kind FROM seen WHERE id = ?1")
            .map_err(storage)?;
        for _ in 0..4096 {
            if id == self.root {
                return if path == self.root_path {
                    Ok(())
                } else {
                    Err(Error::DirectResnapshot)
                };
            }
            let bytes = id.0.to_be_bytes();
            let row: Option<(Vec<u8>, Vec<u8>, i64)> = query
                .query_row(params![bytes.as_slice()], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()
                .map_err(storage)?;
            let (parent, name, kind) = row.ok_or(Error::DirectResnapshot)?;
            let actual_name = path.file_name().ok_or(Error::DirectResnapshot)?;
            if kind != entry_kind(EntryKind::Directory)
                || name != NativePath::new(Path::new(actual_name)).0
            {
                return Err(Error::DirectResnapshot);
            }
            let parent: [u8; 8] = parent.try_into().map_err(|_| Error::DirectResnapshot)?;
            id = EntryId(u64::from_be_bytes(parent));
            path = path.parent().ok_or(Error::DirectResnapshot)?;
        }
        Err(Error::DirectResnapshot)
    }

    fn child_count(&self, parent: EntryId) -> Result<i64, Error> {
        let id = parent.0.to_be_bytes();
        self.connection
            .query_row(
                "SELECT COUNT(*) FROM seen WHERE parent = ?1 AND id != ?1",
                params![id.as_slice()],
                |row| row.get(0),
            )
            .map_err(storage)
    }

    pub fn new(root: EntryId, path: &Path, directory: &Path) -> Result<Self, Error> {
        if !crate::scan::internal_paths::contains(directory) {
            return Err(Error::Protocol(
                "local MFT staging directory is not registered".into(),
            ));
        }
        check_space(directory)?;
        let file = tempfile::Builder::new()
            .prefix("traversal-")
            .suffix(".sqlite")
            .tempfile_in(directory)
            .map_err(storage)?
            .into_temp_path();
        let connection = Connection::open(&file).map_err(storage)?;
        Self::initialize(
            root,
            path,
            connection,
            Some(file),
            Some(directory.to_owned()),
        )
    }

    /// Remote reads must not create client-side files visible to an indexer on
    /// the same host. Bound SQLite's main database and keep temporary SQL
    /// structures in memory; page and network batches have separate limits.
    pub fn new_memory(root: EntryId, path: &Path, max_bytes: u64) -> Result<Self, Error> {
        const PAGE_BYTES: u64 = 4096;
        let pages = max_bytes
            .checked_div(PAGE_BYTES)
            .filter(|pages| *pages >= 32)
            .ok_or_else(|| {
                Error::Protocol("direct MFT memory staging limit is too small".into())
            })?;
        let pages = i64::try_from(pages)
            .map_err(|_| Error::Protocol("direct MFT memory staging limit is too large".into()))?;
        let connection = Connection::open_in_memory().map_err(storage)?;
        connection
            .pragma_update(None, "page_size", 4096_i64)
            .map_err(storage)?;
        connection
            .pragma_update(None, "temp_store", "MEMORY")
            .map_err(storage)?;
        connection
            .pragma_update(None, "max_page_count", pages)
            .map_err(storage)?;
        Self::initialize(root, path, connection, None, None)
    }

    fn initialize(
        root: EntryId,
        path: &Path,
        connection: Connection,
        file: Option<tempfile::TempPath>,
        directory: Option<PathBuf>,
    ) -> Result<Self, Error> {
        connection.execute_batch(
            "PRAGMA journal_mode=MEMORY; PRAGMA synchronous=OFF; PRAGMA cache_size=-2048;\
             CREATE TABLE seen (id BLOB PRIMARY KEY, parent BLOB NOT NULL, name BLOB NOT NULL, kind INTEGER NOT NULL, digest BLOB, object BLOB, links BLOB, nonfile_digest BLOB, UNIQUE(parent, name)) WITHOUT ROWID;\
             CREATE TABLE directory_pass (pass INTEGER NOT NULL, id BLOB NOT NULL, PRIMARY KEY(pass, id)) WITHOUT ROWID;\
             CREATE TABLE objects (identity BLOB PRIMARY KEY, singleton INTEGER NOT NULL, links BLOB, observed INTEGER NOT NULL) WITHOUT ROWID;\
             CREATE TABLE hardlinks (identity BLOB PRIMARY KEY, owner BLOB NOT NULL, parent BLOB NOT NULL, metadata BLOB NOT NULL, consistent INTEGER NOT NULL, settled INTEGER NOT NULL) WITHOUT ROWID;\
             CREATE INDEX pending_hardlinks ON hardlinks(identity) WHERE settled = 0;\
             CREATE TABLE directory_totals (id BLOB PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;\
             CREATE TABLE queue (sequence INTEGER PRIMARY KEY AUTOINCREMENT, id BLOB NOT NULL UNIQUE, path BLOB NOT NULL, position INTEGER NOT NULL);",
        ).map_err(storage)?;
        let mut stage = Self {
            connection,
            _file: file,
            directory,
            since_space_check: 0,
            next_pass: 0,
            active_passes: 0,
            root,
            root_path: path.to_owned(),
        };
        stage
            .connection
            .execute(
                "INSERT INTO seen(id, parent, name, kind, digest) VALUES (?1, ?1, X'', 1, NULL)",
                params![root.0.to_be_bytes().as_slice()],
            )
            .map_err(storage)?;
        stage
            .connection
            .execute(
                "INSERT INTO queue(id, path, position) VALUES (?1, ?2, 0)",
                params![root.0.to_be_bytes().as_slice(), NativePath::new(path).0],
            )
            .map_err(storage)?;
        stage.since_space_check = 2;
        Ok(stage)
    }

    fn check_space_if_needed(&mut self) -> Result<(), Error> {
        if self.since_space_check >= SPACE_CHECK_INTERVAL {
            if let Some(directory) = &self.directory {
                check_space(directory)?;
            }
            self.since_space_check = 0;
        }
        Ok(())
    }

    /// Atomically validate a bounded page and enqueue its child directories.
    pub fn append(
        &mut self,
        parent: EntryId,
        entries: &[IndexedEntry],
        start: usize,
    ) -> Result<(), Error> {
        if entries.len() > crate::api::MAX_QUERY_PAGE as usize {
            return Err(Error::Protocol(
                "direct MFT traversal page limit exceeded".into(),
            ));
        }
        self.check_space_if_needed()?;
        let transaction = self.connection.transaction().map_err(storage)?;
        {
            let mut insert_seen = transaction
                .prepare_cached(
                    "INSERT INTO seen(id, parent, name, kind, digest, object, links, nonfile_digest) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(storage)?;
            let mut insert_object = transaction.prepare_cached(
            "INSERT INTO objects(identity, singleton, links, observed) VALUES (?1, ?2, ?3, 1) ON CONFLICT(identity) DO UPDATE SET links = COALESCE(objects.links, excluded.links), observed = objects.observed + 1 WHERE objects.singleton = 0 AND excluded.singleton = 0 AND (objects.links IS NULL OR excluded.links IS NULL OR objects.links = excluded.links) RETURNING links, observed"
        ).map_err(storage)?;
            let mut insert_queue = transaction
                .prepare_cached("INSERT INTO queue(id, path, position) VALUES (?1, ?2, ?3)")
                .map_err(storage)?;
            for (offset, indexed) in entries.iter().enumerate() {
                let entry = &indexed.entry;
                if entry.parent != Some(parent) {
                    return Err(Error::DirectResnapshot);
                }
                let name = entry.path.file_name().ok_or(Error::DirectResnapshot)?;
                let id = entry.id.0.to_be_bytes();
                let parent_bytes = parent.0.to_be_bytes();
                let name = NativePath::new(Path::new(name));
                let digest = (entry.kind == EntryKind::File)
                    .then(|| observation_digest(entry))
                    .transpose()?;
                let nonfile_digest = (entry.kind != EntryKind::File)
                    .then(|| observation_digest(entry))
                    .transpose()?;
                let object = (entry.kind == EntryKind::File)
                    .then_some(entry.object)
                    .flatten()
                    .map(object_key);
                let links = indexed.links.map(u64::to_be_bytes);
                match insert_seen.execute(params![
                    id.as_slice(),
                    parent_bytes.as_slice(),
                    name.0,
                    entry_kind(entry.kind),
                    digest.as_ref().map(|value| value.as_slice()),
                    object.as_ref().map(|value| value.as_slice()),
                    links.as_ref().map(|value| value.as_slice()),
                    nonfile_digest.as_ref().map(|value| value.as_slice())
                ]) {
                    Ok(_) => {}
                    Err(rusqlite::Error::SqliteFailure(error, _))
                        if error.code == rusqlite::ErrorCode::ConstraintViolation =>
                    {
                        return Err(Error::DirectResnapshot);
                    }
                    Err(error) => return Err(storage(error)),
                }
                if entry.kind == EntryKind::File
                    && let Some(object) = entry.object
                {
                    let identity = object_key(object);
                    let singleton = indexed.links == Some(1);
                    let links = indexed.links.map(u64::to_be_bytes);
                    let (reported, observed): (Option<Vec<u8>>, i64) = insert_object
                        .query_row(
                            params![
                                identity.as_slice(),
                                singleton,
                                links.as_ref().map(|value| value.as_slice())
                            ],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()
                        .map_err(storage)?
                        .ok_or(Error::DirectResnapshot)?;
                    if let Some(reported) = reported {
                        let reported: [u8; 8] =
                            reported.try_into().map_err(|_| Error::DirectResnapshot)?;
                        if u64::try_from(observed).map_err(|_| Error::DirectResnapshot)?
                            > u64::from_be_bytes(reported)
                        {
                            return Err(Error::DirectResnapshot);
                        }
                    }
                    if !singleton {
                        record_hardlink(&transaction, &identity, entry, parent)?;
                    }
                }
                if entry.kind == EntryKind::Directory {
                    let position = start
                        .checked_add(offset)
                        .and_then(|value| i64::try_from(value).ok())
                        .ok_or_else(|| {
                            Error::Protocol("temporary MFT traversal position overflow".into())
                        })?;
                    insert_queue
                        .execute(params![
                            id.as_slice(),
                            NativePath::new(&entry.path).0,
                            position
                        ])
                        .map_err(storage)?;
                }
            }
        }
        transaction.commit().map_err(storage)?;
        self.since_space_check = self.since_space_check.saturating_add(entries.len());
        Ok(())
    }

    /// Validate visible identities and file observations without storing raw metadata.
    #[cfg(test)]
    pub fn verify_entries(&self, page: &Snapshot) -> Result<(), Error> {
        self.verify_entries_cancellable(page, &|| false)
    }

    pub fn verify_entries_cancellable(
        &self,
        page: &Snapshot,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), Error> {
        let mut query = self
            .connection
            .prepare_cached("SELECT parent, name, kind, digest FROM seen WHERE id = ?1")
            .map_err(storage)?;
        for (index, entry) in page
            .entries()
            .filter(|entry| entry.id != page.root().id)
            .enumerate()
        {
            if index % 256 == 0 && cancelled() {
                return Err(Error::Cancelled);
            }
            let id = entry.id.0.to_be_bytes();
            let row: Option<StoredIdentity> = query
                .query_row(params![id.as_slice()], |row| {
                    Ok(StoredIdentity {
                        parent: row.get(0)?,
                        name: row.get(1)?,
                        kind: row.get(2)?,
                        digest: row.get(3)?,
                    })
                })
                .optional()
                .map_err(storage)?;
            let Some(stored) = row else {
                return Err(Error::DirectResnapshot);
            };
            validate_seen_identity(stored, entry)?;
        }
        Ok(())
    }

    /// Verify a single non-root observation against the settled traversal.
    pub fn verify_observed_entry(&self, entry: &Entry) -> Result<(), Error> {
        let id = entry.id.0.to_be_bytes();
        let stored = self
            .connection
            .prepare_cached("SELECT parent, name, kind, digest FROM seen WHERE id = ?1")
            .map_err(storage)?
            .query_row(params![id.as_slice()], |row| {
                Ok(StoredIdentity {
                    parent: row.get(0)?,
                    name: row.get(1)?,
                    kind: row.get(2)?,
                    digest: row.get(3)?,
                })
            })
            .optional()
            .map_err(storage)?
            .ok_or(Error::DirectResnapshot)?;
        validate_seen_identity(stored, entry)
    }

    pub fn verify_observed_indexed(&self, indexed: &IndexedEntry) -> Result<(), Error> {
        self.verify_observed_entry(&indexed.entry)?;
        let id = indexed.entry.id.0.to_be_bytes();
        let stored = self
            .connection
            .query_row(
                "SELECT links, nonfile_digest FROM seen WHERE id = ?1",
                params![id.as_slice()],
                |row| {
                    Ok(StoredEvidence {
                        links: row.get(0)?,
                        nonfile_digest: row.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(storage)?;
        let stored = stored.ok_or(Error::DirectResnapshot)?;
        let links = indexed.links.map(u64::to_be_bytes);
        let nonfile = (indexed.entry.kind != EntryKind::File)
            .then(|| observation_digest(&indexed.entry))
            .transpose()?;
        if stored.links.as_deref() != links.as_ref().map(|value| value.as_slice())
            || stored.nonfile_digest.as_deref() != nonfile.as_ref().map(|value| value.as_slice())
        {
            return Err(Error::DirectResnapshot);
        }
        Ok(())
    }

    pub fn directory_total(&self, id: EntryId) -> Result<Option<Vec<u8>>, Error> {
        self.connection
            .prepare_cached("SELECT value FROM directory_totals WHERE id = ?1")
            .map_err(storage)?
            .query_row(params![id.0.to_be_bytes().as_slice()], |row| row.get(0))
            .optional()
            .map_err(storage)
    }

    pub fn store_directory_total(&mut self, id: EntryId, value: &[u8]) -> Result<(), Error> {
        self.check_space_if_needed()?;
        self.connection.prepare_cached("INSERT INTO directory_totals(id, value) VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET value=excluded.value")
            .map_err(storage)?.execute(params![id.0.to_be_bytes().as_slice(), value]).map_err(storage)?;
        self.since_space_check = self.since_space_check.saturating_add(1);
        Ok(())
    }

    pub fn pending_hardlinks(&self, limit: usize) -> Result<Vec<LinkCharge>, Error> {
        if !(1..=512).contains(&limit) {
            return Err(Error::Protocol("invalid MFT hard-link batch size".into()));
        }
        let mut query = self.connection.prepare_cached(
            "SELECT identity, parent, metadata, consistent FROM hardlinks WHERE settled = 0 ORDER BY identity LIMIT ?1"
        ).map_err(storage)?;
        let mut rows = query.query([limit as i64]).map_err(storage)?;
        let mut result = Vec::with_capacity(limit);
        while let Some(row) = rows.next().map_err(storage)? {
            let identity: Vec<u8> = row.get(0).map_err(storage)?;
            let parent: Vec<u8> = row.get(1).map_err(storage)?;
            let metadata: Vec<u8> = row.get(2).map_err(storage)?;
            let metadata: LinkMetadata = bincode::deserialize(&metadata).map_err(storage)?;
            let identity = identity
                .try_into()
                .map_err(|_| Error::Protocol("invalid MFT object identity".into()))?;
            let parent: [u8; 8] = parent
                .try_into()
                .map_err(|_| Error::Protocol("invalid MFT parent identity".into()))?;
            result.push(LinkCharge {
                identity,
                parent: EntryId(u64::from_be_bytes(parent)),
                bytes: metadata.bytes,
                consistent: row.get(3).map_err(storage)?,
            });
        }
        Ok(result)
    }

    pub fn mark_hardlinks_settled(&mut self, charges: &[LinkCharge]) -> Result<(), Error> {
        let transaction = self.connection.transaction().map_err(storage)?;
        {
            let mut update = transaction
                .prepare_cached(
                    "UPDATE hardlinks SET settled = 1 WHERE identity = ?1 AND settled = 0",
                )
                .map_err(storage)?;
            for charge in charges {
                if update
                    .execute(params![charge.identity.as_slice()])
                    .map_err(storage)?
                    != 1
                {
                    return Err(Error::DirectResnapshot);
                }
            }
        }
        transaction.commit().map_err(storage)?;
        Ok(())
    }

    pub fn hardlink_owner(&self, object: ObjectId) -> Result<Option<LinkOwner>, Error> {
        let identity = object_key(object);
        let row: Option<StoredOwner> = self.connection.prepare_cached(
            "SELECT hardlinks.owner, hardlinks.metadata, hardlinks.consistent, objects.links FROM hardlinks JOIN objects USING(identity) WHERE hardlinks.identity = ?1 AND hardlinks.settled = 1"
        ).map_err(storage)?.query_row(params![identity.as_slice()], |row| Ok(StoredOwner { owner: row.get(0)?, metadata: row.get(1)?, consistent: row.get(2)?, links: row.get(3)? })).optional().map_err(storage)?;
        row.map(|stored| {
            let metadata: LinkMetadata = bincode::deserialize(&stored.metadata).map_err(storage)?;
            Ok(LinkOwner {
                path: NativePath(stored.owner).decode().map_err(storage)?,
                bytes: metadata.bytes,
                consistent: stored.consistent,
                links: stored
                    .links
                    .map(|bytes| {
                        <[u8; 8]>::try_from(bytes)
                            .map(u64::from_be_bytes)
                            .map_err(|_| Error::DirectResnapshot)
                    })
                    .transpose()?,
            })
        })
        .transpose()
    }

    /// Recheck that a queried link was part of the settled traversal.
    pub fn verify_link_entry(&self, entry: &Entry) -> Result<(), Error> {
        let id = entry.id.0.to_be_bytes();
        let stored: Option<StoredIdentity> = self
            .connection
            .query_row(
                "SELECT parent, name, kind, digest FROM seen WHERE id = ?1",
                params![id.as_slice()],
                |row| {
                    Ok(StoredIdentity {
                        parent: row.get(0)?,
                        name: row.get(1)?,
                        kind: row.get(2)?,
                        digest: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(storage)?;
        let stored = stored.ok_or(Error::DirectResnapshot)?;
        let parent = entry.parent.ok_or(Error::DirectResnapshot)?.0.to_be_bytes();
        let name = NativePath::new(Path::new(
            entry.path.file_name().ok_or(Error::DirectResnapshot)?,
        ));
        let digest = observation_digest(entry)?;
        if stored.parent != parent
            || stored.name != name.0
            || stored.kind != entry_kind(entry.kind)
            || stored.digest.as_deref() != Some(digest.as_slice())
        {
            return Err(Error::DirectResnapshot);
        }
        Ok(())
    }

    /// Reject replacement of a path previously charged as a hard link.
    pub fn verify_previous_hardlink(&self, entry: &Entry) -> Result<(), Error> {
        let parent = entry.parent.ok_or(Error::DirectResnapshot)?.0.to_be_bytes();
        let name = NativePath::new(Path::new(
            entry.path.file_name().ok_or(Error::DirectResnapshot)?,
        ));
        let prior: Option<Vec<u8>> = self.connection.query_row(
            "SELECT seen.id FROM seen JOIN hardlinks ON seen.object = hardlinks.identity WHERE seen.parent = ?1 AND seen.name = ?2 AND hardlinks.settled = 1",
            params![parent.as_slice(), name.0], |row| row.get(0),
        ).optional().map_err(storage)?;
        if let Some(prior) = prior {
            if prior != entry.id.0.to_be_bytes() {
                return Err(Error::DirectResnapshot);
            }
            self.verify_link_entry(entry)?;
        }
        Ok(())
    }

    pub fn next(&mut self) -> Result<Option<(EntryId, PathBuf, usize)>, Error> {
        let transaction = self.connection.transaction().map_err(storage)?;
        let row: Option<(i64, Vec<u8>, Vec<u8>, i64)> = transaction
            .query_row(
                "SELECT sequence, id, path, position FROM queue ORDER BY sequence LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(storage)?;
        let Some((sequence, bytes, path, position)) = row else {
            return Ok(None);
        };
        let id: [u8; 8] = bytes
            .try_into()
            .map_err(|_| Error::Protocol("invalid temporary MFT identity".into()))?;
        let path = NativePath(path).decode().map_err(storage)?;
        transaction
            .execute("DELETE FROM queue WHERE sequence = ?1", [sequence])
            .map_err(storage)?;
        transaction.commit().map_err(storage)?;
        let position = usize::try_from(position).map_err(storage)?;
        Ok(Some((EntryId(u64::from_be_bytes(id)), path, position)))
    }
}

fn entry_kind(kind: EntryKind) -> i64 {
    match kind {
        EntryKind::File => 0,
        EntryKind::Directory => 1,
        EntryKind::Symlink => 2,
        EntryKind::Other => 3,
    }
}

fn observation_digest(entry: &Entry) -> Result<[u8; 32], Error> {
    let data = bincode::serialize(&(
        entry.object,
        entry.observed_bytes,
        entry.modified_at,
        entry.created_at,
    ))
    .map_err(|error| Error::Protocol(format!("cannot encode MFT observation: {error}")))?;
    Ok(Sha256::digest(data).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::direct::mft::{LinkIdentity, ObservedLink};
    use crate::snapshot::{ByteSizes, Bytes};
    use std::time::SystemTime;

    fn entry(id: u64, parent: u64, path: PathBuf, kind: EntryKind) -> IndexedEntry {
        ObservedLink {
            id,
            parent_id: parent,
            link: LinkIdentity {
                parent,
                reference: id,
                name: path.file_name().unwrap().to_owned(),
            },
            observation: crate::scan::Observation {
                path,
                kind,
                object: None,
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(7),
                    allocated: Bytes::Known(8),
                },
                observed_at: SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed()
    }

    #[test]
    fn directory_pass_rejects_duplicates_omissions_and_changed_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let mut stage = DirectTraversalStage::new(EntryId(1), &root, protected.path()).unwrap();
        let first = entry(2, 1, root.join("first"), EntryKind::File);
        let second = entry(3, 1, root.join("second"), EntryKind::File);
        let nested = entry(4, 1, root.join("dir"), EntryKind::Directory);
        stage
            .append(
                EntryId(1),
                &[first.clone(), second.clone(), nested.clone()],
                0,
            )
            .unwrap();
        let stage = Arc::new(Mutex::new(stage));

        assert!(matches!(
            DirectoryPass::begin(stage.clone(), EntryId(4), root.join("wrong").join("dir")),
            Err(Error::DirectResnapshot)
        ));
        DirectoryPass::begin(stage.clone(), EntryId(4), root.join("dir"))
            .unwrap()
            .finish(&|| false)
            .unwrap();

        let mut pass = DirectoryPass::begin(stage.clone(), EntryId(1), root.clone()).unwrap();
        pass.record(&second.entry, &|| false).unwrap();
        pass.record(&first.entry, &|| false).unwrap();
        pass.record(&nested.entry, &|| false).unwrap();
        pass.finish(&|| false).unwrap();

        let mut pass = DirectoryPass::begin(stage.clone(), EntryId(1), root.clone()).unwrap();
        pass.record(&first.entry, &|| false).unwrap();
        assert!(matches!(
            pass.record(&first.entry, &|| false),
            Err(Error::DirectResnapshot)
        ));
        assert!(matches!(
            pass.record(&second.entry, &|| false),
            Err(Error::DirectResnapshot)
        ));
        assert!(matches!(
            pass.finish(&|| false),
            Err(Error::DirectResnapshot)
        ));

        let mut pass = DirectoryPass::begin(stage.clone(), EntryId(1), root.clone()).unwrap();
        let mut changed = first.entry.clone();
        changed.observed_bytes.apparent = Bytes::Partial(99);
        assert!(matches!(
            pass.record(&changed, &|| false),
            Err(Error::DirectResnapshot)
        ));
        drop(pass);
        let mut pass = DirectoryPass::begin(stage.clone(), EntryId(1), root.clone()).unwrap();
        let mut wrong_path = first.entry.clone();
        wrong_path.path = root.join("elsewhere").join("first");
        assert!(matches!(
            pass.record(&wrong_path, &|| false),
            Err(Error::DirectResnapshot)
        ));
        drop(pass);
        let mut pass = DirectoryPass::begin(stage.clone(), EntryId(1), root.clone()).unwrap();
        assert!(matches!(
            pass.record(&first.entry, &|| true),
            Err(Error::Cancelled)
        ));
        drop(pass);
        let locked = stage.lock().unwrap();
        assert_eq!(locked.active_passes, 0);
        let count: i64 = locked
            .connection
            .query_row("SELECT COUNT(*) FROM directory_pass", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn sqlite_full_reports_storage_exhaustion() {
        let temp = tempfile::tempdir().unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let mut stage =
            DirectTraversalStage::new(EntryId(1), temp.path(), protected.path()).unwrap();
        let pages: u32 = stage
            .connection
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        stage
            .connection
            .pragma_update(None, "max_page_count", pages)
            .unwrap();
        let error = (2..10_000)
            .find_map(|id| {
                let file = entry(
                    id,
                    1,
                    temp.path().join(format!("file-{id}")),
                    EntryKind::File,
                );
                stage.append(EntryId(1), &[file], 0).err()
            })
            .expect("the bounded staging database must fill");
        assert!(
            matches!(error, Error::Transport(error) if error.kind() == io::ErrorKind::StorageFull)
        );
    }

    #[test]
    fn anonymous_stage_is_file_free_and_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let mut stage =
            DirectTraversalStage::new_memory(EntryId(1), temp.path(), 128 * 1024).unwrap();
        assert!(stage._file.is_none());
        assert!(stage.directory.is_none());
        let filename: String = stage
            .connection
            .query_row(
                "SELECT file FROM pragma_database_list WHERE name = 'main'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(filename.is_empty());
        let max: i64 = stage
            .connection
            .query_row("PRAGMA max_page_count", [], |row| row.get(0))
            .unwrap();
        assert_eq!(max, 32);
        let error = (2..10_000)
            .find_map(|id| {
                let file = entry(
                    id,
                    1,
                    temp.path().join(format!("file-{id}")),
                    EntryKind::File,
                );
                stage.append(EntryId(1), &[file], 0).err()
            })
            .expect("anonymous staging must enforce its page limit");
        assert!(
            matches!(error, Error::Transport(error) if error.kind() == io::ErrorKind::StorageFull)
        );
        assert!(std::fs::read_dir(temp.path()).unwrap().next().is_none());
    }

    #[test]
    fn rejects_zero_link_count_and_late_contradictory_count() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let mut stage = DirectTraversalStage::new(EntryId(1), root, protected.path()).unwrap();
        let object = ObjectId {
            volume: 1,
            file: 42,
        };
        let make = |id, name: &str, links| {
            let mut item = entry(id, 1, root.join(name), EntryKind::File);
            item.entry.object = Some(object);
            item.links = links;
            item
        };
        assert!(matches!(
            stage.append(EntryId(1), &[make(2, "a", Some(0))], 0),
            Err(Error::DirectResnapshot)
        ));
        stage
            .append(EntryId(1), &[make(2, "a", None), make(3, "b", None)], 0)
            .unwrap();
        assert!(matches!(
            stage.append(EntryId(1), &[make(4, "c", Some(2))], 2),
            Err(Error::DirectResnapshot)
        ));
        stage
            .append(EntryId(1), &[make(4, "c", Some(3))], 2)
            .unwrap();
    }

    #[test]
    fn rejects_more_observed_links_than_reported_and_rolls_back_page() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let mut stage = DirectTraversalStage::new(EntryId(1), root, protected.path()).unwrap();
        let object = ObjectId {
            volume: 1,
            file: 42,
        };
        let make = |id, name: &str, links| {
            let mut item = entry(id, 1, root.join(name), EntryKind::File);
            item.entry.object = Some(object);
            item.links = links;
            item
        };
        stage.append(EntryId(1), &[make(2, "a", None)], 0).unwrap();
        stage
            .append(EntryId(1), &[make(3, "b", Some(2))], 1)
            .unwrap();
        assert!(matches!(
            stage.append(EntryId(1), &[make(4, "c", Some(2))], 2),
            Err(Error::DirectResnapshot)
        ));
        let charges = stage.pending_hardlinks(10).unwrap();
        assert_eq!(charges.len(), 1);
        assert!(charges[0].consistent);
        stage.mark_hardlinks_settled(&charges).unwrap();
        assert_eq!(
            stage.hardlink_owner(object).unwrap().unwrap().path,
            root.join("a")
        );
        assert!(matches!(
            stage.append(EntryId(1), &[make(4, "c", Some(2))], 2),
            Err(Error::DirectResnapshot)
        ));
    }

    #[test]
    fn incomplete_hardlink_metadata_is_not_marked_consistent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let mut stage = DirectTraversalStage::new(EntryId(1), root, protected.path()).unwrap();
        let object = ObjectId {
            volume: 1,
            file: 42,
        };
        let mut first = entry(2, 1, root.join("a"), EntryKind::File);
        first.entry.object = Some(object);
        first.links = None;
        let mut incomplete = entry(3, 1, root.join("b"), EntryKind::File);
        incomplete.entry.object = Some(object);
        incomplete.links = Some(2);
        incomplete.entry.observed_bytes.apparent = Bytes::Unknown;
        stage.append(EntryId(1), &[first, incomplete], 0).unwrap();

        let charges = stage.pending_hardlinks(512).unwrap();
        assert_eq!(charges.len(), 1);
        assert!(!charges[0].consistent);
        stage.mark_hardlinks_settled(&charges).unwrap();
        let owner = stage.hardlink_owner(object).unwrap().unwrap();
        assert_eq!(owner.path, root.join("a"));
        assert!(!owner.consistent);
    }

    #[test]
    fn hardlink_settlement_drains_multiple_bounded_batches() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let mut stage = DirectTraversalStage::new(EntryId(1), root, protected.path()).unwrap();
        let entries: Vec<_> = (0..17)
            .rev()
            .map(|n| {
                let mut item = entry(n + 2, 1, root.join(format!("file-{n}")), EntryKind::File);
                item.entry.object = Some(ObjectId {
                    volume: 1,
                    file: u128::from(n + 100),
                });
                item.links = Some(2);
                item
            })
            .collect();
        stage.append(EntryId(1), &entries, 0).unwrap();
        let mut seen = Vec::new();
        loop {
            let charges = stage.pending_hardlinks(3).unwrap();
            if charges.is_empty() {
                break;
            }
            assert!(charges.len() <= 3);
            seen.extend(charges.iter().map(|charge| charge.identity));
            stage.mark_hardlinks_settled(&charges).unwrap();
        }
        assert_eq!(seen.len(), entries.len());
        assert!(seen.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn pages_are_atomic_and_directory_queue_preserves_order_and_native_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(DirectTraversalStage::new(EntryId(1), root, root).is_err());
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let mut stage = DirectTraversalStage::new(EntryId(1), root, protected.path()).unwrap();
        let stage_path = stage._file.as_ref().unwrap().to_path_buf();
        assert!(crate::scan::internal_paths::contains(&stage_path));
        assert_eq!(
            stage.next().unwrap(),
            Some((EntryId(1), root.to_owned(), 0))
        );
        #[cfg(unix)]
        let first = {
            use std::os::unix::ffi::OsStringExt;
            root.join(std::ffi::OsString::from_vec(vec![b'd', 0xff]))
        };
        #[cfg(not(unix))]
        let first = root.join("directory");
        let directory = entry(2, 1, first.clone(), EntryKind::Directory);
        let directory_entry = directory.entry.clone();
        let file = entry(3, 1, root.join("file"), EntryKind::File);
        let oversized = vec![file.clone(); crate::api::MAX_QUERY_PAGE as usize + 1];
        assert!(matches!(
            stage.append(EntryId(1), &oversized, 1),
            Err(Error::Protocol(_))
        ));
        assert!(matches!(
            stage.append(EntryId(1), &[directory.clone(), directory.clone()], 1),
            Err(Error::DirectResnapshot)
        ));
        stage
            .append(EntryId(1), &[directory, file.clone()], 1)
            .unwrap();
        let mut root_entry = entry(1, 1, root.join("root"), EntryKind::Directory).entry;
        root_entry.parent = None;
        root_entry.path = root.to_owned();
        let page = |file: Entry| {
            Snapshot::new(
                EntryId(1),
                [root_entry.clone(), directory_entry.clone(), file],
                crate::snapshot::SnapshotTimes {
                    started_at: SystemTime::UNIX_EPOCH,
                    finished_at: SystemTime::UNIX_EPOCH,
                    reference_at: SystemTime::UNIX_EPOCH,
                },
                crate::snapshot::ByteAttribution::OncePerObject,
                Vec::new(),
            )
            .unwrap()
        };
        stage.verify_entries(&page(file.entry.clone())).unwrap();
        assert!(matches!(
            stage.verify_entries_cancellable(&page(file.entry.clone()), &|| true),
            Err(Error::Cancelled)
        ));
        let mut changed = file.entry.clone();
        changed.observed_bytes.apparent = Bytes::Known(9);
        assert!(matches!(
            stage.verify_entries(&page(changed)),
            Err(Error::DirectResnapshot)
        ));
        let mut changed_directory = directory_entry.clone();
        changed_directory.path = root.join("renamed");
        let changed_page = Snapshot::new(
            EntryId(1),
            [root_entry.clone(), changed_directory, file.entry.clone()],
            crate::snapshot::SnapshotTimes {
                started_at: SystemTime::UNIX_EPOCH,
                finished_at: SystemTime::UNIX_EPOCH,
                reference_at: SystemTime::UNIX_EPOCH,
            },
            crate::snapshot::ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();
        assert!(matches!(
            stage.verify_entries(&changed_page),
            Err(Error::DirectResnapshot)
        ));
        assert_eq!(stage.next().unwrap(), Some((EntryId(2), first, 1)));
        assert_eq!(stage.next().unwrap(), None);
        assert!(matches!(
            stage.append(EntryId(1), &[file], 3),
            Err(Error::DirectResnapshot)
        ));
        let duplicate_name = entry(4, 1, root.join("file"), EntryKind::File);
        assert!(matches!(
            stage.append(EntryId(1), &[duplicate_name], 3),
            Err(Error::DirectResnapshot)
        ));
        let object = crate::snapshot::ObjectId {
            volume: 1,
            file: 50,
        };
        let mut one = entry(5, 1, root.join("one"), EntryKind::File);
        one.entry.object = Some(object);
        let mut conflicting = entry(6, 1, root.join("alias"), EntryKind::File);
        conflicting.entry.object = Some(object);
        conflicting.links = Some(2);
        assert!(matches!(
            stage.append(EntryId(1), &[one.clone(), conflicting], 3),
            Err(Error::DirectResnapshot)
        ));
        stage.append(EntryId(1), &[one], 3).unwrap();
        let mut multi = entry(7, 1, root.join("multi-a"), EntryKind::File);
        multi.entry.object = Some(crate::snapshot::ObjectId {
            volume: 1,
            file: 70,
        });
        multi.links = Some(2);
        let mut alias = entry(8, 1, root.join("multi-b"), EntryKind::File);
        alias.entry.object = multi.entry.object;
        alias.links = Some(2);
        stage.append(EntryId(1), &[multi, alias], 4).unwrap();
        let mut changed_links = entry(9, 1, root.join("multi-c"), EntryKind::File);
        changed_links.entry.object = Some(crate::snapshot::ObjectId {
            volume: 1,
            file: 70,
        });
        changed_links.links = Some(3);
        assert!(matches!(
            stage.append(EntryId(1), &[changed_links], 6),
            Err(Error::DirectResnapshot)
        ));
        let object = ObjectId {
            volume: 1,
            file: 70,
        };
        assert!(stage.hardlink_owner(object).unwrap().is_none());
        let charges = stage.pending_hardlinks(1).unwrap();
        assert_eq!(charges.len(), 1);
        assert_eq!(charges[0].parent, EntryId(1));
        assert!(charges[0].consistent);
        stage.mark_hardlinks_settled(&charges).unwrap();
        assert_eq!(
            stage.hardlink_owner(object).unwrap().unwrap().path,
            root.join("multi-a")
        );
        assert!(stage.pending_hardlinks(1).unwrap().is_empty());
        assert!(stage.mark_hardlinks_settled(&charges).is_err());
        assert!(stage.pending_hardlinks(0).is_err());
        let mut first = entry(11, 1, root.join("conflict-a"), EntryKind::File);
        first.entry.object = Some(ObjectId {
            volume: 1,
            file: 80,
        });
        first.links = Some(2);
        let mut second = entry(12, 1, root.join("conflict-b"), EntryKind::File);
        second.entry.object = first.entry.object;
        second.links = Some(2);
        second.entry.observed_bytes.apparent = Bytes::Known(999);
        assert!(matches!(
            stage.append(EntryId(1), &[first.clone(), second], 6),
            Err(Error::DirectResnapshot)
        ));
        stage.append(EntryId(1), &[first], 6).unwrap();
        let later = entry(10, 1, root.join("later"), EntryKind::Directory);
        stage.append(EntryId(1), &[later], 1_000_001).unwrap();
        assert_eq!(
            stage.next().unwrap(),
            Some((EntryId(10), root.join("later"), 1_000_001))
        );
        drop(stage);
        assert!(!stage_path.exists());
        assert!(crate::scan::internal_paths::contains(&stage_path));
    }
}
