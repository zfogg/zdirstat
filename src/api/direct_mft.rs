//! Bounded, generation-fenced service queries over live MFT records.
//!
//! This boundary does not manufacture a revision from an unfenced MFT scan.
//! A fenced source must establish the identity of the volume and its journal
//! and detect all changes, gaps and replacement. An observed source must
//! identify its volume and remain explicitly provisional; notifications do
//! not establish completeness or a durable revision.
//! A matching USN journal head alone is not such a proof: repeated changes
//! with an already recorded reason can occur without another USN record.
//! See <https://learn.microsoft.com/en-us/windows/win32/fileio/change-journal-records>.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    io,
    ops::ControlFlow,
    path::{Path, PathBuf},
};

use crate::flow::InputFlowThrottle;
use crate::scan::direct_mft::{self, Child, Cursor, RecordSource};

const MAX_RECORDS: usize = 65_536;
const MAX_CHILDREN: usize = 1_024;
const MAX_NAME_BYTES: usize = 4_096;
const MAX_IDENTITIES: usize = 250_000;
const MAX_IDENTITY_NAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_BATCH_PATH_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_DIRECT_ROOTS: usize = 256;
pub(crate) const MAX_DIRECT_ROOT_BYTES: usize = 32 * 1024;

fn check_request_cancelled(cancelled: &mut dyn FnMut() -> ControlFlow<()>) -> io::Result<()> {
    if cancelled().is_break() {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}

fn valid_name(name: &std::ffi::OsStr) -> bool {
    let mut components = std::path::Path::new(name).components();
    name.len() <= MAX_NAME_BYTES
        && matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
}

fn internal_child(parent: &Path, name: &std::ffi::OsStr) -> bool {
    crate::scan::internal_paths::contains(&parent.join(name))
}

/// Strength of the source's change detection. Observed notifications can be
/// delayed or coalesced and do not prove a stable snapshot.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectContinuity {
    #[default]
    Unknown,
    Fenced,
    Observed,
}

/// A source-defined, process-scoped generation. All fields participate in the
/// comparison; observed generations are not durable revisions or proof that
/// no changes occurred.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Checkpoint {
    pub instance: [u8; 16],
    pub volume: [u8; 16],
    pub journal: u64,
    pub generation: u64,
    pub continuity: DirectContinuity,
}

/// A directory link has its own identity even when another name points at the
/// same MFT record. The complete reference includes the NTFS sequence number.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct LinkIdentity {
    pub parent: u64,
    pub reference: u64,
    pub name: OsString,
}

/// Verifies a native directory path against the chosen NTFS volume and full
/// reference. Reparse points and paths resolving outside the root are refused.
#[allow(
    dead_code,
    reason = "direct-MFT service wiring consumes this scope verifier"
)]
pub(crate) struct NativeScope<'a> {
    root: PathBuf,
    root_reference: u64,
    volume: u64,
    verify_reference: Box<dyn Fn(u64) -> io::Result<()> + 'a>,
}

#[allow(
    dead_code,
    reason = "direct-MFT service wiring consumes this scope verifier"
)]
impl<'a> NativeScope<'a> {
    /// Bind scope checks to a raw reader whose volume identity is verified on
    /// both sides of each sequence-bearing record lookup.
    pub(crate) fn for_mft<'volume>(
        root: &Path,
        root_reference: u64,
        volume: u64,
        mft: &'a ntfs_mft::RawMft<'volume>,
        verify_volume: impl Fn() -> io::Result<()> + 'a,
    ) -> io::Result<Self> {
        Self::new(root, root_reference, volume, move |reference| {
            verify_volume()?;
            let record = direct_mft::read_raw_reference(mft, reference)?;
            if !record.is_directory {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT scope reference is not a directory",
                ));
            }
            verify_volume()
        })
    }

    /// The verifier must read the full sequence-bearing reference from the
    /// same pinned volume; an inode or record number alone is insufficient.
    pub(crate) fn new(
        root: &Path,
        root_reference: u64,
        volume: u64,
        verify_reference: impl Fn(u64) -> io::Result<()> + 'a,
    ) -> io::Result<Self> {
        let root = dunce::canonicalize(root)?;
        let scope = Self {
            root,
            root_reference,
            volume,
            verify_reference: Box::new(verify_reference),
        };
        scope.check_directory(scope.root_reference, &scope.root)?;
        Ok(scope)
    }

    fn check_directory(&self, reference: u64, path: &Path) -> io::Result<()> {
        let canonical = dunce::canonicalize(path)?;
        if canonical != path || !canonical.starts_with(&self.root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MFT directory path escaped its configured root",
            ));
        }
        let (observation, issues) = crate::scan::observe_file(&canonical)?;
        if !issues.is_empty() || observation.kind != crate::snapshot::EntryKind::Directory {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MFT directory path is unavailable or is a reparse point",
            ));
        }
        let object = observation
            .object
            .ok_or_else(|| io::Error::other("MFT directory identity unavailable"))?;
        #[cfg(windows)]
        let matches = object.file == u128::from(reference);
        #[cfg(not(windows))]
        let matches = object.file == u128::from(reference & 0x0000_ffff_ffff_ffff);
        if object.volume != self.volume || !matches {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT directory identity changed",
            ));
        }
        (self.verify_reference)(reference)?;
        Ok(())
    }

    pub(crate) fn authorize(&self, reference: u64, path: &Path) -> io::Result<()> {
        self.check_directory(self.root_reference, &self.root)?;
        if path != self.root {
            self.check_directory(reference, path)?;
        } else if reference != self.root_reference {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT root reference changed",
            ));
        }
        Ok(())
    }
}

/// Sequence-checks a link and reuses the scanner's metadata interpretation.
/// The verifier must prove that both opened readers still identify the same
/// selected volume; the caller must also authorize the exact parent path.
#[allow(dead_code, reason = "direct-MFT service wiring consumes this adapter")]
pub(crate) struct VerifiedObservation<'a, 'volume, R, V> {
    mft: &'a ntfs_mft::RawMft<'volume>,
    inspector: RefCell<crate::scan::ntfs::MftInspector>,
    index: RefCell<crate::scan::ntfs_index::DirectoryIndex<R>>,
    volume: u64,
    verify_volume: V,
}

#[allow(dead_code, reason = "direct-MFT service wiring consumes this adapter")]
impl<'a, 'volume, R, V> VerifiedObservation<'a, 'volume, R, V>
where
    R: io::Read + io::Seek,
    V: Fn() -> io::Result<()>,
{
    pub(crate) fn new(
        mft: &'a ntfs_mft::RawMft<'volume>,
        index: crate::scan::ntfs_index::DirectoryIndex<R>,
        volume: u64,
        verify_volume: V,
    ) -> io::Result<Self> {
        verify_volume()?;
        Ok(Self {
            mft,
            inspector: RefCell::new(crate::scan::ntfs::MftInspector::new(mft)?),
            index: RefCell::new(index),
            volume,
            verify_volume,
        })
    }

    pub(crate) fn read(
        &self,
        parent_path: &Path,
        link: &LinkIdentity,
    ) -> io::Result<crate::scan::Observation> {
        if !parent_path.is_absolute() || !valid_name(&link.name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT observation path",
            ));
        }
        (self.verify_volume)()?;
        let mut inspector = self.inspector.borrow_mut();
        let record = inspector.read_reference(self.mft, link.reference)?;
        #[cfg(windows)]
        let name = {
            use std::os::windows::ffi::OsStrExt;
            link.name.encode_wide().collect()
        };
        #[cfg(not(windows))]
        let name = link
            .name
            .to_str()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "NTFS name cannot be represented on this host",
                )
            })?
            .encode_utf16()
            .collect();
        let child = crate::scan::ntfs_index::Child {
            reference: link.reference,
            name,
            namespace: crate::scan::ntfs_index::Namespace::Win32,
            directory: record.is_directory,
        };
        let (observation, evidence) = crate::scan::verified_mft_link_observation(
            parent_path.join(&link.name),
            link.parent,
            child,
            self.volume,
            self.mft,
            &mut inspector,
            &mut self.index.borrow_mut(),
        )?;
        if evidence.changed_or_unreadable {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT metadata changed during observation",
            ));
        }
        #[cfg(windows)]
        if observation.kind == crate::snapshot::EntryKind::File {
            // The parent and exact link have already been authorized and
            // verified. Raw NTFS records can still lag filesystem metadata,
            // including ordinary files, and repeated raw reads do not prove
            // freshness. Keep this check until a stronger continuity proof
            // can safely avoid the native metadata lookup.
            verify_native_observation(&observation, false)?;
        }
        (self.verify_volume)()?;
        Ok(observation)
    }
}

/// Process-local IDs for API consumers that use u64 entry IDs. The bounded
/// memory variant expires evicted IDs; production query sessions instead use
/// a private temporary store so IDs remain stable for the whole generation.
/// Neither variant recycles IDs after eviction or a checkpoint change.
pub struct IdentityCache {
    checkpoint: Checkpoint,
    next: u64,
    max_entries: usize,
    max_name_bytes: usize,
    name_bytes: usize,
    by_link: HashMap<LinkIdentity, u64>,
    by_id: HashMap<u64, LinkIdentity>,
    by_parent_name: HashMap<(u64, OsString), u64>,
    order: VecDeque<u64>,
    temporary: Option<TemporaryIdentities>,
}

/// Session-local link identities, without file metadata or durable index state.
struct TemporaryIdentities {
    connection: rusqlite::Connection,
    directory: crate::index::preview::PreviewDirectory,
    writes_since_space_check: usize,
    failed: bool,
}

impl IdentityCache {
    pub fn new(
        checkpoint: Checkpoint,
        max_entries: usize,
        max_name_bytes: usize,
    ) -> io::Result<Self> {
        if !(1..=MAX_IDENTITIES).contains(&max_entries)
            || !(1..=MAX_IDENTITY_NAME_BYTES).contains(&max_name_bytes)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid identity cache bounds",
            ));
        }
        Ok(Self {
            checkpoint,
            // ID 1 is reserved for the session's root directory.
            next: 2,
            max_entries,
            max_name_bytes,
            name_bytes: 0,
            by_link: HashMap::new(),
            by_id: HashMap::new(),
            by_parent_name: HashMap::new(),
            order: VecDeque::new(),
            temporary: None,
        })
    }

    fn temporary(checkpoint: Checkpoint) -> io::Result<Self> {
        let directory = crate::index::preview::PreviewDirectory::create(None)?;
        require_temporary_space(directory.path())?;
        let connection = rusqlite::Connection::open(directory.path().join("identities.sqlite"))
            .map_err(temporary_sqlite_error)?;
        connection.execute_batch(
            "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-2048;\
             CREATE TABLE links (id BLOB PRIMARY KEY, parent BLOB NOT NULL, name BLOB NOT NULL, reference BLOB NOT NULL, UNIQUE(parent, name)) WITHOUT ROWID;"
        ).map_err(temporary_sqlite_error)?;
        let mut cache = Self::new(checkpoint, MAX_IDENTITIES, MAX_IDENTITY_NAME_BYTES)?;
        cache.temporary = Some(TemporaryIdentities {
            connection,
            directory,
            writes_since_space_check: 0,
            failed: false,
        });
        Ok(cache)
    }

    /// Invalidates all old identities when the source revision changes.
    pub fn advance(&mut self, checkpoint: Checkpoint) {
        if self.checkpoint != checkpoint {
            self.checkpoint = checkpoint;
            self.by_link.clear();
            self.by_id.clear();
            self.by_parent_name.clear();
            self.order.clear();
            self.name_bytes = 0;
            if let Some(store) = &mut self.temporary
                && store.connection.execute("DELETE FROM links", []).is_err()
            {
                store.failed = true;
            }
        }
    }

    pub fn intern(&mut self, checkpoint: &Checkpoint, link: LinkIdentity) -> io::Result<u64> {
        if checkpoint != &self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT identity generation is stale",
            ));
        }
        // The name is retained by the link, ID and parent/name maps.
        let bytes = link.name.len().saturating_mul(3);
        if !valid_name(&link.name) || bytes > self.max_name_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MFT identity exceeds cache bounds",
            ));
        }
        if let Some(store) = &mut self.temporary {
            if store.failed {
                return Err(io::Error::other("temporary MFT identities are unavailable"));
            }
            if let Some((id, existing)) = store.known_link(link.parent, &link.name)? {
                return if existing == link {
                    Ok(id)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "MFT name resolved to a different file reference",
                    ))
                };
            }
            if store.writes_since_space_check >= 256 {
                require_temporary_space(store.directory.path())?;
                store.writes_since_space_check = 0;
            }
            let id = self.next;
            self.next = id
                .checked_add(1)
                .ok_or_else(|| io::Error::other("MFT identity space exhausted"))?;
            let name = crate::index::NativePath::new(Path::new(&link.name)).0;
            store
                .connection
                .prepare_cached(
                    "INSERT INTO links(id, parent, name, reference) VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(temporary_sqlite_error)?
                .execute(rusqlite::params![
                    id.to_be_bytes().as_slice(),
                    link.parent.to_be_bytes().as_slice(),
                    name,
                    link.reference.to_be_bytes().as_slice()
                ])
                .map_err(temporary_sqlite_error)?;
            store.writes_since_space_check += 1;
            return Ok(id);
        }
        if let Some(id) = self.by_link.get(&link) {
            return Ok(*id);
        }
        if self
            .by_parent_name
            .contains_key(&(link.parent, link.name.clone()))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT name resolved to a different file reference",
            ));
        }
        while self.by_id.len() >= self.max_entries || self.name_bytes > self.max_name_bytes - bytes
        {
            let id = self
                .order
                .pop_front()
                .ok_or_else(|| io::Error::other("MFT identity cache is inconsistent"))?;
            let removed = self
                .by_id
                .remove(&id)
                .ok_or_else(|| io::Error::other("MFT identity cache is inconsistent"))?;
            self.by_link.remove(&removed);
            self.by_parent_name
                .remove(&(removed.parent, removed.name.clone()));
            self.name_bytes -= removed.name.len().saturating_mul(3);
        }
        let id = self.next;
        self.next = id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("MFT identity space exhausted"))?;
        self.name_bytes += bytes;
        self.by_id.insert(id, link.clone());
        self.by_parent_name
            .insert((link.parent, link.name.clone()), id);
        self.by_link.insert(link, id);
        self.order.push_back(id);
        Ok(id)
    }

    pub fn resolve(&self, checkpoint: &Checkpoint, id: u64) -> io::Result<&LinkIdentity> {
        if checkpoint != &self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT identity generation is stale",
            ));
        }
        self.by_id.get(&id).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "MFT identity expired; reload the directory",
            )
        })
    }

    fn resolve_owned(&self, checkpoint: &Checkpoint, id: u64) -> io::Result<LinkIdentity> {
        if checkpoint != &self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT identity generation is stale",
            ));
        }
        if let Some(store) = &self.temporary {
            return store.resolve(id);
        }
        self.resolve(checkpoint, id).cloned()
    }

    fn known_link_owned(
        &self,
        checkpoint: &Checkpoint,
        parent: u64,
        name: &std::ffi::OsStr,
    ) -> io::Result<Option<(u64, LinkIdentity)>> {
        if checkpoint != &self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT identity generation is stale",
            ));
        }
        if !valid_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT link name",
            ));
        }
        if let Some(store) = &self.temporary {
            return store.known_link(parent, name);
        }
        Ok(self
            .known_link(checkpoint, parent, name)?
            .map(|(id, link)| (id, link.clone())))
    }

    /// Look up an already observed exact link. Absence (including eviction)
    /// requires a fresh traversal; a returned identity still needs scope and
    /// full-reference verification before use.
    fn known_link(
        &self,
        checkpoint: &Checkpoint,
        parent: u64,
        name: &std::ffi::OsStr,
    ) -> io::Result<Option<(u64, &LinkIdentity)>> {
        if checkpoint != &self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT identity generation is stale",
            ));
        }
        if !valid_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT link name",
            ));
        }
        let Some(&id) = self.by_parent_name.get(&(parent, name.to_owned())) else {
            return Ok(None);
        };
        let link = self
            .by_id
            .get(&id)
            .ok_or_else(|| io::Error::other("MFT identity cache is inconsistent"))?;
        if link.parent != parent || link.name != name {
            return Err(io::Error::other("MFT identity cache is inconsistent"));
        }
        Ok(Some((id, link)))
    }
}

impl TemporaryIdentities {
    fn word(bytes: Vec<u8>) -> io::Result<u64> {
        let bytes: [u8; 8] = bytes.try_into().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid temporary MFT identity")
        })?;
        Ok(u64::from_be_bytes(bytes))
    }

    fn known_link(
        &self,
        parent: u64,
        name: &std::ffi::OsStr,
    ) -> io::Result<Option<(u64, LinkIdentity)>> {
        use rusqlite::OptionalExtension;
        if self.failed {
            return Err(io::Error::other("temporary MFT identities are unavailable"));
        }
        let encoded = crate::index::NativePath::new(Path::new(name)).0;
        let row: Option<(Vec<u8>, Vec<u8>)> = self
            .connection
            .prepare_cached("SELECT id, reference FROM links WHERE parent=?1 AND name=?2")
            .map_err(temporary_sqlite_error)?
            .query_row(
                rusqlite::params![parent.to_be_bytes().as_slice(), encoded],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(temporary_sqlite_error)?;
        row.map(|(id, reference)| {
            Ok((
                Self::word(id)?,
                LinkIdentity {
                    parent,
                    reference: Self::word(reference)?,
                    name: name.to_owned(),
                },
            ))
        })
        .transpose()
    }

    fn resolve(&self, id: u64) -> io::Result<LinkIdentity> {
        use rusqlite::OptionalExtension;
        if self.failed {
            return Err(io::Error::other("temporary MFT identities are unavailable"));
        }
        let row: Option<(Vec<u8>, Vec<u8>, Vec<u8>)> = self
            .connection
            .prepare_cached("SELECT parent, name, reference FROM links WHERE id=?1")
            .map_err(temporary_sqlite_error)?
            .query_row([id.to_be_bytes().as_slice()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()
            .map_err(temporary_sqlite_error)?;
        let (parent, name, reference) = row.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "MFT identity expired; reload the directory",
            )
        })?;
        let name = crate::index::NativePath(name)
            .decode()
            .map_err(io::Error::other)?
            .into_os_string();
        if !valid_name(&name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid temporary MFT link name",
            ));
        }
        Ok(LinkIdentity {
            parent: Self::word(parent)?,
            reference: Self::word(reference)?,
            name,
        })
    }
}

/// A bounded directory reader. The source-specific position may represent a
/// raw MFT slot or a seekable directory-index cursor. Implementations must
/// bound cursor memory and honor both work and result limits.
pub trait DirectorySource {
    type Position: Clone + Eq;

    /// Protect a traversal continuation from eviction by independent queries.
    /// Sources without an evictable cursor pool need no special handling.
    fn protect_position(&self, _position: &Self::Position) -> io::Result<()> {
        Ok(())
    }

    /// Release a traversal continuation when its scan fails or is cancelled.
    fn release_position(&self, _position: &Self::Position) {}

    fn page(
        &self,
        parent: u64,
        position: Option<&Self::Position>,
        max_work: usize,
        max_children: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<SourcePage<Self::Position>>;
}

pub struct SourcePage<P> {
    pub children: Vec<Child>,
    pub next: Option<P>,
}

/// A nonblocking poll of a bounded, owning-thread directory stream. Pending
/// means the reader has not produced another child yet, not end of directory.
pub enum ChildStreamPoll {
    Child(Child),
    Skipped,
    Pending,
    End,
}

/// Implementations must bound their output queue, propagate reader errors,
/// cancel their worker without blocking on drop, and stop an abandoned idle worker. Each poll
/// grants at most `work_budget` newly inspected index entries, including
/// skipped entries; an owning worker must not run ahead without that credit.
/// A zero budget drains already-granted work without granting more.
pub trait BoundedChildStream {
    fn poll(&mut self, work_budget: usize) -> io::Result<ChildStreamPoll>;
}

/// One inspected index entry consumes one credit, including keyless or
/// deliberately skipped entries. End and errors are explicit terminal items.
pub enum ChildStreamItem {
    Child(Child),
    Skipped,
    End,
    Error(io::Error),
}

/// Consumer side of a bounded, credit-controlled owning-thread stream.
pub struct ChannelChildStream {
    credits: std::sync::mpsc::SyncSender<usize>,
    items: std::sync::mpsc::Receiver<ChildStreamItem>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    outstanding: usize,
}

/// Reader-side endpoint. It must request a credit before every index entry,
/// then report one item, including `Skipped` for entries without a child.
/// An initialization error or end of enumeration must also consume a credit.
pub struct ChildStreamWorker {
    credits: std::sync::mpsc::Receiver<usize>,
    items: std::sync::mpsc::SyncSender<ChildStreamItem>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    credit_held: std::sync::atomic::AtomicBool,
    remaining: std::sync::atomic::AtomicUsize,
}

/// Construct bounded channels before starting the owning reader thread.
pub fn child_stream_channel() -> (ChannelChildStream, ChildStreamWorker) {
    let (credit_tx, credit_rx) = std::sync::mpsc::sync_channel(1);
    let (item_tx, item_rx) = std::sync::mpsc::sync_channel(MAX_CHILDREN);
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    (
        ChannelChildStream {
            credits: credit_tx,
            items: item_rx,
            cancelled: cancelled.clone(),
            outstanding: 0,
        },
        ChildStreamWorker {
            credits: credit_rx,
            items: item_tx,
            cancelled,
            credit_held: std::sync::atomic::AtomicBool::new(false),
            remaining: std::sync::atomic::AtomicUsize::new(0),
        },
    )
}

impl Drop for ChannelChildStream {
    fn drop(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

impl BoundedChildStream for ChannelChildStream {
    fn poll(&mut self, work_budget: usize) -> io::Result<ChildStreamPoll> {
        if work_budget > MAX_RECORDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MFT channel work budget is too large",
            ));
        }
        if self.outstanding == 0 && work_budget != 0 {
            self.credits
                .try_send(work_budget)
                .map_err(|error| match error {
                    std::sync::mpsc::TrySendError::Full(_) => {
                        io::Error::other("MFT credit state is inconsistent")
                    }
                    std::sync::mpsc::TrySendError::Disconnected(_) => {
                        io::Error::new(io::ErrorKind::BrokenPipe, "MFT reader stopped")
                    }
                })?;
            self.outstanding = work_budget;
        }
        match self.items.try_recv() {
            Ok(item) => {
                self.outstanding = self.outstanding.checked_sub(1).ok_or_else(|| {
                    io::Error::other("MFT reader produced an item without a credit")
                })?;
                match item {
                    ChildStreamItem::Child(child) => Ok(ChildStreamPoll::Child(child)),
                    ChildStreamItem::Skipped => Ok(ChildStreamPoll::Skipped),
                    ChildStreamItem::End => {
                        self.outstanding = 0;
                        Ok(ChildStreamPoll::End)
                    }
                    ChildStreamItem::Error(error) => {
                        self.outstanding = 0;
                        Err(error)
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(ChildStreamPoll::Pending),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "MFT reader stopped",
            )),
        }
    }
}

impl ChildStreamWorker {
    /// Wait for one inspection credit, waking for cancellation and idle expiry.
    pub fn wait_for_credit(&self) -> io::Result<()> {
        use std::sync::atomic::Ordering;
        if self.credit_held.load(Ordering::Acquire) {
            return Err(io::Error::other("MFT reader still holds a work credit"));
        }
        if self.cancelled.load(Ordering::Acquire) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        if self.remaining.load(Ordering::Acquire) != 0 {
            self.remaining.fetch_sub(1, Ordering::AcqRel);
            self.credit_held.store(true, Ordering::Release);
            return Ok(());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if self.cancelled.load(Ordering::Acquire) {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            match self
                .credits
                .recv_timeout(std::time::Duration::from_millis(100))
            {
                Ok(_) if self.cancelled.load(Ordering::Acquire) => {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                Ok(count) if (1..=MAX_RECORDS).contains(&count) => {
                    self.remaining.store(count - 1, Ordering::Release);
                    self.credit_held.store(true, Ordering::Release);
                    return Ok(());
                }
                Ok(_) => return Err(io::Error::other("invalid MFT credit batch")),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    if std::time::Instant::now() >= deadline =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "MFT directory stream was idle",
                    ));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }

    #[allow(
        dead_code,
        reason = "used by the continuity-backed native stream factory"
    )]
    fn report_failure(&self, error: io::Error) {
        if !self.credit_held.load(std::sync::atomic::Ordering::Acquire)
            && (matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::TimedOut
            ) || self.wait_for_credit().is_err())
        {
            return;
        }
        let _ = self.report(ChildStreamItem::Error(error));
    }

    /// A worker may report exactly one item for each received credit.
    pub fn report(&self, mut item: ChildStreamItem) -> io::Result<()> {
        if self.cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        if !self
            .credit_held
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return Err(io::Error::other("MFT reader has no work credit"));
        }
        if matches!(&item, ChildStreamItem::Child(child) if !valid_name(&child.name)) {
            item = ChildStreamItem::Error(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid MFT stream child name",
            ));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if self.is_cancelled() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            match self.items.try_send(item) {
                Ok(()) => return Ok(()),
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                Err(std::sync::mpsc::TrySendError::Full(returned)) => {
                    item = returned;
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "MFT directory consumer was idle",
                        ));
                    }
                    std::thread::park_timeout(std::time::Duration::from_millis(10));
                }
            }
        }
    }
}

/// Opens a stream on the same pinned volume as the query's metadata reader.
/// The stream must validate the complete parent reference before enumerating.
pub trait ChildStreamFactory {
    type Stream: BoundedChildStream;
    fn open(&self, parent: u64) -> io::Result<Self::Stream>;
}

#[allow(dead_code, reason = "used by the not-yet-wired native stream factory")]
fn special_index_name(name: &[u16]) -> bool {
    name == [u16::from(b'.')] || name == [u16::from(b'.'), u16::from(b'.')]
}

/// Opens each directory index on its owning worker thread. The opener must pin
/// and verify the same selected volume and authorized root as the MFT reader;
/// it must not return an index for a merely similar device or mount.
#[allow(
    dead_code,
    reason = "used when a continuity-backed service installs the source"
)]
pub(crate) struct NativeChildStreamFactory<F, R> {
    open: std::sync::Arc<F>,
    reader: std::marker::PhantomData<fn() -> R>,
}

#[allow(
    dead_code,
    reason = "used when a continuity-backed service installs the source"
)]
impl<F, R> NativeChildStreamFactory<F, R> {
    pub(crate) fn new(open: F) -> Self {
        Self {
            open: std::sync::Arc::new(open),
            reader: std::marker::PhantomData,
        }
    }
}

impl<F, R> ChildStreamFactory for NativeChildStreamFactory<F, R>
where
    F: Fn(&ChildStreamWorker) -> io::Result<crate::scan::ntfs_index::DirectoryIndex<R>>
        + Send
        + Sync
        + 'static,
    R: io::Read + io::Seek + 'static,
{
    type Stream = ChannelChildStream;

    fn open(&self, parent: u64) -> io::Result<Self::Stream> {
        let (stream, worker) = child_stream_channel();
        let open = self.open.clone();
        std::thread::Builder::new()
            .name("zdirstat-mft-directory".into())
            .spawn(move || {
                let mut index = match open(&worker) {
                    Ok(index) => index,
                    Err(error) => {
                        worker.report_failure(error);
                        return;
                    }
                };
                let mut failed = None;
                let mut terminal = false;
                let mut previous: Option<(Vec<u16>, u64)> = None;
                let result = index.visit_children_with_credits(
                    parent,
                    || worker.is_cancelled(),
                    || worker.wait_for_credit(),
                    || worker.report(ChildStreamItem::Skipped),
                    || worker.report(ChildStreamItem::End),
                    |child| {
                        if child.namespace == crate::scan::ntfs_index::Namespace::Dos {
                            if let Err(error) = worker.report(ChildStreamItem::Skipped) {
                                failed = Some(error);
                                return ControlFlow::Break(());
                            }
                            return ControlFlow::Continue(());
                        }
                        if special_index_name(&child.name) {
                            let _ = worker.report(ChildStreamItem::Error(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid NTFS directory child name",
                            )));
                            terminal = true;
                            return ControlFlow::Break(());
                        }
                        if child.name.len() > MAX_NAME_BYTES {
                            let _ = worker.report(ChildStreamItem::Error(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "NTFS directory name is too large",
                            )));
                            terminal = true;
                            return ControlFlow::Break(());
                        }
                        if let Some((name, reference)) = &previous
                            && *name == child.name
                        {
                            if *reference == child.reference {
                                if let Err(error) = worker.report(ChildStreamItem::Skipped) {
                                    failed = Some(error);
                                    return ControlFlow::Break(());
                                }
                                return ControlFlow::Continue(());
                            }
                            let _ = worker.report(ChildStreamItem::Error(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "NTFS directory contains an ambiguous name",
                            )));
                            terminal = true;
                            return ControlFlow::Break(());
                        }
                        previous = Some((child.name.clone(), child.reference));
                        #[cfg(windows)]
                        let name = {
                            use std::os::windows::ffi::OsStringExt;
                            OsString::from_wide(&child.name)
                        };
                        #[cfg(not(windows))]
                        let name = match String::from_utf16(&child.name) {
                            Ok(name) => OsString::from(name),
                            Err(error) => {
                                let _ = worker.report(ChildStreamItem::Error(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    error,
                                )));
                                terminal = true;
                                return ControlFlow::Break(());
                            }
                        };
                        match worker.report(ChildStreamItem::Child(Child {
                            reference: child.reference,
                            directory: child.directory,
                            name,
                        })) {
                            Ok(()) => ControlFlow::Continue(()),
                            Err(error) => {
                                failed = Some(error);
                                ControlFlow::Break(())
                            }
                        }
                    },
                );
                if let Some(error) = failed.or_else(|| result.err())
                    && !terminal
                    && !worker.is_cancelled()
                {
                    worker.report_failure(error);
                }
            })?;
        Ok(stream)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamPosition {
    token: u64,
    sequence: u64,
}

struct OpenChildStream<S> {
    parent: u64,
    sequence: u64,
    protected: bool,
    stream: S,
}

#[derive(Debug)]
struct StreamCapacity;
impl std::fmt::Display for StreamCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MFT directory stream capacity is reserved for an active scan")
    }
}
impl std::error::Error for StreamCapacity {}

fn stream_capacity_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<StreamCapacity>())
}

struct ChildStreams<S> {
    next_token: u64,
    open: HashMap<u64, OpenChildStream<S>>,
    order: VecDeque<u64>,
}

/// Adapts bounded owning-thread streams to single-use directory continuations.
/// Evicted or replayed continuations fail explicitly; they never restart at
/// the first page. A continuity and scope proof must wrap this source.
pub struct StreamDirectorySource<F: ChildStreamFactory> {
    factory: F,
    capacity: usize,
    state: RefCell<ChildStreams<F::Stream>>,
}

impl<F: ChildStreamFactory> StreamDirectorySource<F> {
    pub fn new(factory: F, capacity: usize) -> io::Result<Self> {
        if !(1..=16).contains(&capacity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT stream capacity",
            ));
        }
        Ok(Self {
            factory,
            capacity,
            state: RefCell::new(ChildStreams {
                next_token: 1,
                open: HashMap::new(),
                order: VecDeque::new(),
            }),
        })
    }
}

/// Connect bounded directory streams to the same pinned source that validated
/// the scoped root. The query session still needs a verified metadata reader
/// and a real live-continuity checkpoint before this can serve production.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
pub(crate) fn pinned_scoped_directory_source(
    source: std::sync::Arc<crate::scan::PinnedScopedIndex>,
    capacity: usize,
) -> io::Result<impl DirectorySource> {
    struct WorkerFlow<'a>(&'a ChildStreamWorker);
    impl crate::scan::RootVerificationFlow for WorkerFlow<'_> {
        fn cancelled(&self) -> bool {
            self.0.is_cancelled()
        }
        fn credit(&self) -> io::Result<()> {
            self.0.wait_for_credit()
        }
        fn inspected(&self, _child: bool) -> io::Result<()> {
            self.0.report(ChildStreamItem::Skipped)
        }
    }
    let factory = NativeChildStreamFactory::new(move |worker: &ChildStreamWorker| {
        source.open_index_with_flow(&WorkerFlow(worker))
    });
    StreamDirectorySource::new(factory, capacity)
}

impl<F: ChildStreamFactory> DirectorySource for StreamDirectorySource<F> {
    type Position = StreamPosition;

    fn protect_position(&self, position: &StreamPosition) -> io::Result<()> {
        let mut state = self
            .state
            .try_borrow_mut()
            .map_err(|_| io::ErrorKind::WouldBlock)?;
        let stream = state
            .open
            .get_mut(&position.token)
            .filter(|stream| stream.sequence == position.sequence)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "MFT scan cursor expired"))?;
        stream.protected = true;
        Ok(())
    }

    fn release_position(&self, position: &StreamPosition) {
        if let Ok(mut state) = self.state.try_borrow_mut() {
            // Tokens are never reused. The stream may already have advanced
            // beyond this continuation when observation or cancellation fails.
            state.open.remove(&position.token);
            state.order.retain(|token| *token != position.token);
        }
    }

    fn page(
        &self,
        parent: u64,
        position: Option<&Self::Position>,
        max_work: usize,
        max_children: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<SourcePage<Self::Position>> {
        if !(1..=MAX_RECORDS).contains(&max_work) || !(1..=MAX_CHILDREN).contains(&max_children) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT stream page bounds",
            ));
        }
        if position.is_none() && cancelled().is_break() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let mut state = self.state.try_borrow_mut().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "MFT stream source is already in use",
            )
        })?;
        let token = if let Some(position) = position {
            match state.open.get(&position.token) {
                Some(open) if open.parent == parent && open.sequence == position.sequence => {
                    position.token
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "MFT stream cursor expired or was replayed",
                    ));
                }
            }
        } else {
            if state.open.len() == self.capacity {
                let position = state
                    .order
                    .iter()
                    .position(|token| {
                        state
                            .open
                            .get(token)
                            .is_some_and(|stream| !stream.protected)
                    })
                    .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, StreamCapacity))?;
                let oldest = state
                    .order
                    .remove(position)
                    .ok_or_else(|| io::Error::other("MFT stream state is inconsistent"))?;
                state.open.remove(&oldest);
            }
            let token = state.next_token;
            state.next_token = token
                .checked_add(1)
                .ok_or_else(|| io::Error::other("MFT stream token exhausted"))?;
            let stream = self.factory.open(parent)?;
            state.open.insert(
                token,
                OpenChildStream {
                    parent,
                    sequence: 0,
                    protected: false,
                    stream,
                },
            );
            state.order.push_back(token);
            token
        };
        let mut children = Vec::new();
        let result = (|| {
            let open = state
                .open
                .get_mut(&token)
                .ok_or_else(|| io::Error::other("MFT stream disappeared"))?;
            for number in 0..max_work {
                if cancelled().is_break() {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                match open.stream.poll(if number == 0 { max_work } else { 0 })? {
                    ChildStreamPoll::Child(child) => {
                        children.push(child);
                        if children.len() == max_children {
                            break;
                        }
                    }
                    ChildStreamPoll::Skipped => {}
                    ChildStreamPoll::Pending => break,
                    ChildStreamPoll::End => return Ok(None),
                }
            }
            open.sequence = open
                .sequence
                .checked_add(1)
                .ok_or_else(|| io::Error::other("MFT stream cursor exhausted"))?;
            Ok(Some(StreamPosition {
                token,
                sequence: open.sequence,
            }))
        })();
        if !matches!(&result, Ok(Some(_))) {
            state.open.remove(&token);
            state.order.retain(|id| *id != token);
        }
        result.map(|next| SourcePage { children, next })
    }
}

/// A source supplies bounded directory reads and a verified scope. A fenced
/// checkpoint requires proof of continuity; an observed checkpoint is only a
/// best-effort invalidation generation and must stay explicitly provisional.
pub trait FencedMft: DirectorySource {
    fn checkpoint(&self) -> io::Result<Checkpoint>;

    /// Verify this full sequence-bearing reference remains within the root
    /// authorized for this source. Fail closed on ambiguous ancestry.
    fn authorize_directory(&self, reference: u64, path: &Path) -> io::Result<()>;
}

/// Metadata reads must verify the complete child reference and exact link,
/// including extension attributes, on the same authorized volume. Unknown
/// or changing metadata must remain unknown rather than become zero.
pub trait MetadataSource: FencedMft {
    /// Prove this exact path identifies the authorized, sequence-bearing parent.
    fn authorize_path(&self, parent: u64, path: &Path) -> io::Result<()>;
    fn observation(
        &self,
        parent_path: &Path,
        link: &LinkIdentity,
    ) -> io::Result<crate::scan::Observation>;

    /// Validate a changed file before publishing a live fast-path update.
    /// Sources without an independent live view retain provisional semantics.
    fn validate_follow_observation(
        &self,
        _observation: &crate::scan::Observation,
    ) -> io::Result<()> {
        Ok(())
    }
}

/// Add verified per-link metadata reads to an existing fenced directory source.
pub struct WithMetadata<S, M, A> {
    source: S,
    read: M,
    authorize_path: A,
    #[cfg(windows)]
    native_follow_verification: bool,
}

impl<S, M, A> WithMetadata<S, M, A> {
    pub fn new(source: S, read: M, authorize_path: A) -> Self {
        Self {
            source,
            read,
            authorize_path,
            #[cfg(windows)]
            native_follow_verification: false,
        }
    }

    #[cfg(windows)]
    fn with_native_follow_verification(mut self) -> Self {
        self.native_follow_verification = true;
        self
    }
}

impl<S: DirectorySource, M, A> DirectorySource for WithMetadata<S, M, A> {
    type Position = S::Position;
    fn protect_position(&self, position: &Self::Position) -> io::Result<()> {
        self.source.protect_position(position)
    }
    fn release_position(&self, position: &Self::Position) {
        self.source.release_position(position);
    }
    fn page(
        &self,
        parent: u64,
        position: Option<&Self::Position>,
        max_work: usize,
        max_children: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<SourcePage<Self::Position>> {
        self.source
            .page(parent, position, max_work, max_children, cancelled)
    }
}

impl<S: FencedMft, M, A> FencedMft for WithMetadata<S, M, A> {
    fn checkpoint(&self) -> io::Result<Checkpoint> {
        self.source.checkpoint()
    }
    fn authorize_directory(&self, reference: u64, path: &Path) -> io::Result<()> {
        self.source.authorize_directory(reference, path)
    }
}

impl<S, M, A> MetadataSource for WithMetadata<S, M, A>
where
    S: FencedMft,
    M: Fn(&Path, &LinkIdentity) -> io::Result<crate::scan::Observation>,
    A: Fn(u64, &Path) -> io::Result<()>,
{
    fn authorize_path(&self, parent: u64, path: &Path) -> io::Result<()> {
        (self.authorize_path)(parent, path)
    }
    fn observation(
        &self,
        parent_path: &Path,
        link: &LinkIdentity,
    ) -> io::Result<crate::scan::Observation> {
        (self.read)(parent_path, link)
    }

    fn validate_follow_observation(
        &self,
        observation: &crate::scan::Observation,
    ) -> io::Result<()> {
        #[cfg(windows)]
        if self.native_follow_verification {
            return verify_native_follow_observation(observation);
        }
        let _ = observation;
        Ok(())
    }
}

#[cfg(windows)]
fn verify_native_follow_observation(raw: &crate::scan::Observation) -> io::Result<()> {
    verify_native_observation(raw, true)
}

#[cfg(windows)]
fn verify_native_observation(
    raw: &crate::scan::Observation,
    require_single_link: bool,
) -> io::Result<()> {
    use crate::snapshot::{Bytes, EntryKind};
    let (native, issues) = crate::scan::observe_file(&raw.path)?;
    let matching_size = matches!(
        (raw.bytes.apparent, native.bytes.apparent),
        (Bytes::Known(a), Bytes::Known(b)) if a == b
    );
    let conflicting_allocation = matches!(
        (raw.bytes.allocated, native.bytes.allocated),
        (Bytes::Known(a), Bytes::Known(b)) if a != b
    );
    let conflicting_creation = matches!(
        (raw.created_at, native.created_at),
        (Some(a), Some(b)) if a != b
    );
    if !issues.is_empty()
        || raw.kind != EntryKind::File
        || native.kind != EntryKind::File
        || raw.object.is_none()
        || raw.object != native.object
        || raw.links.is_none()
        || raw.links != native.links
        || (require_single_link && raw.links != Some(1))
        || raw.modified_at.is_none()
        || raw.modified_at != native.modified_at
        || !matching_size
        || conflicting_allocation
        || conflicting_creation
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MFT live metadata does not match the filesystem; a full traversal is required",
        ));
    }
    Ok(())
}

/// Obtain one link's metadata without using a persistent per-file index.
/// Nothing is returned when the checkpoint changes or the link is stale.
pub fn observation<S: MetadataSource>(
    source: &S,
    checkpoint: &Checkpoint,
    parent_path: &Path,
    link: &LinkIdentity,
) -> io::Result<crate::scan::Observation> {
    if !valid_name(&link.name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid MFT link name",
        ));
    }
    if source.checkpoint()? != *checkpoint {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MFT metadata checkpoint is stale",
        ));
    }
    source.authorize_directory(link.parent, parent_path)?;
    if !parent_path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MFT parent path must be absolute",
        ));
    }
    source.authorize_path(link.parent, parent_path)?;
    let observation = source.observation(parent_path, link)?;
    if observation.path != parent_path.join(&link.name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MFT link and observation disagree",
        ));
    }
    if source.checkpoint()? != *checkpoint {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MFT changed during metadata query",
        ));
    }
    Ok(observation)
}

/// Bind a raw record reader to independently supplied continuity and scope
/// proofs. The closures must inspect the same pinned volume as `source`.
pub struct Guarded<S, C, A> {
    source: S,
    checkpoint: C,
    authorize: A,
}

/// Borrow an already opened MFT for the query. The owner must separately
/// prove and pin the matching volume identity for all reopened readers.
pub struct Raw<'a, 'volume>(pub &'a ntfs_mft::RawMft<'volume>);

impl RecordSource for Raw<'_, '_> {
    fn count(&self) -> u64 {
        self.0.count()
    }
    fn slot(&self, number: u64) -> io::Result<direct_mft::Slot> {
        self.0.slot(number)
    }
}

impl DirectorySource for Raw<'_, '_> {
    type Position = Cursor;

    fn page(
        &self,
        parent: u64,
        position: Option<&Cursor>,
        max_work: usize,
        max_children: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<SourcePage<Cursor>> {
        let page = direct_mft::children_page(
            self,
            parent,
            position.copied().unwrap_or_default(),
            max_work,
            max_children,
            cancelled,
        )?;
        Ok(SourcePage {
            children: page.children,
            next: page.next,
        })
    }
}

impl<S, C, A> Guarded<S, C, A> {
    pub fn new(source: S, checkpoint: C, authorize: A) -> Self {
        Self {
            source,
            checkpoint,
            authorize,
        }
    }
}

impl<S: DirectorySource, C, A> DirectorySource for Guarded<S, C, A> {
    type Position = S::Position;
    fn protect_position(&self, position: &Self::Position) -> io::Result<()> {
        self.source.protect_position(position)
    }
    fn release_position(&self, position: &Self::Position) {
        self.source.release_position(position);
    }
    fn page(
        &self,
        parent: u64,
        position: Option<&Self::Position>,
        max_work: usize,
        max_children: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<SourcePage<Self::Position>> {
        self.source
            .page(parent, position, max_work, max_children, cancelled)
    }
}

impl<S, C, A> FencedMft for Guarded<S, C, A>
where
    S: DirectorySource,
    C: Fn() -> io::Result<Checkpoint>,
    A: Fn(u64, &Path) -> io::Result<()>,
{
    fn checkpoint(&self) -> io::Result<Checkpoint> {
        (self.checkpoint)()
    }
    fn authorize_directory(&self, reference: u64, path: &Path) -> io::Result<()> {
        (self.authorize)(reference, path)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectoryCursor<P> {
    checkpoint: Checkpoint,
    parent: u64,
    path: PathBuf,
    next: P,
}

/// Process-local, bounded continuation handles suitable for client requests.
/// Handles expire on eviction or source generation changes; callers must
/// restart paging rather than treating an expired handle as the first page.
pub struct CursorStore<P> {
    checkpoint: Checkpoint,
    max_entries: usize,
    next_sequence: u64,
    path_bytes: usize,
    entries: HashMap<String, DirectoryCursor<P>>,
    order: VecDeque<String>,
}

impl<P: Clone> CursorStore<P> {
    fn discard(&mut self, token: &str) {
        if let Some(cursor) = self.entries.remove(token) {
            self.path_bytes -= cursor.path.as_os_str().len();
            self.order.retain(|entry| entry != token);
        }
    }

    pub fn new(checkpoint: Checkpoint, max_entries: usize) -> io::Result<Self> {
        if !(1..=4096).contains(&max_entries) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT cursor store bound",
            ));
        }
        Ok(Self {
            checkpoint,
            max_entries,
            next_sequence: 1,
            path_bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        })
    }

    pub fn insert(&mut self, cursor: DirectoryCursor<P>) -> io::Result<String> {
        const MAX_PATH_BYTES: usize = 16 * 1024 * 1024;
        let bytes = cursor.path.as_os_str().len();
        if cursor.checkpoint != self.checkpoint || bytes > MAX_PATH_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT cursor is stale or too large",
            ));
        }
        while self.entries.len() >= self.max_entries || self.path_bytes > MAX_PATH_BYTES - bytes {
            let oldest = self
                .order
                .pop_front()
                .ok_or_else(|| io::Error::other("MFT cursor store is inconsistent"))?;
            let removed = self
                .entries
                .remove(&oldest)
                .ok_or_else(|| io::Error::other("MFT cursor store is inconsistent"))?;
            self.path_bytes -= removed.path.as_os_str().len();
        }
        let sequence = self.next_sequence;
        self.next_sequence = sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("MFT cursor sequence exhausted"))?;
        let mut random = [0u8; 16];
        for _ in 0..8 {
            crate::api::listener::tls_provider()
                .secure_random
                .fill(&mut random)
                .map_err(|_| io::Error::other("MFT cursor randomness unavailable"))?;
            let token = format!("{}{:016x}", hex::encode(random), sequence);
            if !self.entries.contains_key(&token) {
                self.path_bytes += bytes;
                self.entries.insert(token.clone(), cursor);
                self.order.push_back(token.clone());
                return Ok(token);
            }
        }
        Err(io::Error::other("could not allocate a unique MFT cursor"))
    }

    pub fn resolve(
        &self,
        source: &impl FencedMft<Position = P>,
        token: &str,
    ) -> io::Result<DirectoryCursor<P>> {
        if token.len() != 48 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT cursor",
            ));
        }
        if source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT cursor generation is stale",
            ));
        }
        let cursor = self.entries.get(token).cloned().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "MFT cursor expired; restart paging",
            )
        })?;
        if source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT changed during cursor lookup",
            ));
        }
        Ok(cursor)
    }
}

/// The raw reader does not prove complete names or directory coverage. Results
/// are explicitly provisional even if the bounded scan reaches its end.
pub struct DirectoryPage<P> {
    pub checkpoint: Checkpoint,
    pub children: Vec<Child>,
    pub next: Option<DirectoryCursor<P>>,
}

/// Inspect at most `max_work` source records or index entries and return at most `max_children`
/// names. A changed or unavailable checkpoint rejects the entire page, so no
/// caller can mistake mixed live reads for one stable revision.
pub fn children<S: FencedMft>(
    source: &S,
    parent: u64,
    path: &Path,
    cursor: Option<&DirectoryCursor<S::Position>>,
    max_work: usize,
    max_children: usize,
    mut cancelled: impl FnMut() -> ControlFlow<()>,
) -> io::Result<DirectoryPage<S::Position>> {
    if !(1..=MAX_RECORDS).contains(&max_work) || !(1..=MAX_CHILDREN).contains(&max_children) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid MFT query bounds",
        ));
    }
    let before = source.checkpoint()?;
    if !path.is_absolute() || path.as_os_str().len() > 256 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid MFT directory path",
        ));
    }
    if cursor.is_some_and(|cursor| {
        cursor.parent != parent || cursor.path != path || cursor.checkpoint != before
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MFT query cursor is stale",
        ));
    }
    source.authorize_directory(parent, path)?;
    let page = source.page(
        parent,
        cursor.map(|cursor| &cursor.next),
        max_work,
        max_children,
        &mut cancelled,
    )?;
    let validation = (|| {
        if page.children.len() > max_children
            || cursor.is_some_and(|cursor| page.next.as_ref() == Some(&cursor.next))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT directory source violated its page bounds",
            ));
        }
        if page.children.iter().any(|child| !valid_name(&child.name)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid or oversized MFT name",
            ));
        }
        let mut names = HashSet::with_capacity(page.children.len());
        if page
            .children
            .iter()
            .any(|child| !names.insert(child.name.as_os_str()))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT directory page contains duplicate names",
            ));
        }
        if source.checkpoint()? != before {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT changed during query",
            ));
        }
        Ok(())
    })();
    if let Err(error) = validation {
        if let Some(position) = &page.next {
            source.release_position(position);
        }
        return Err(error);
    }
    let next = page.next.map(|next| DirectoryCursor {
        checkpoint: before.clone(),
        parent,
        path: path.to_owned(),
        next,
    });
    Ok(DirectoryPage {
        checkpoint: before,
        children: page.children,
        next,
    })
}

/// Directory-only traversal state. Implementations may spill directory
/// references to temporary storage; they must reject duplicate references
/// rather than silently traversing a cycle twice.
pub trait DirectoryFrontier {
    fn enqueue(&mut self, directory: DirectoryNode) -> io::Result<()>;
    fn dequeue(&mut self) -> io::Result<Option<DirectoryNode>>;
    /// Resolve a directory ID in this traversal, including already visited directories.
    fn lookup(&self, id: u64) -> io::Result<Option<DirectoryNode>>;
    fn lookup_reference(&self, reference: u64) -> io::Result<Option<DirectoryNode>>;
    /// Resolve the exact native path, including directories already visited.
    /// A backend without a path index must fail rather than guess an identity.
    fn lookup_path(&self, _path: &Path) -> io::Result<Option<DirectoryNode>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "MFT frontier path lookup unavailable",
        ))
    }
}

#[derive(Clone)]
pub struct DirectoryNode {
    pub reference: u64,
    pub id: u64,
    pub path: PathBuf,
}

/// An explicitly bounded in-memory frontier for small and medium trees.
/// A caller that needs a larger tree can supply a spillable frontier instead.
pub struct MemoryFrontier {
    max_directories: usize,
    retained_path_bytes: usize,
    seen: HashMap<u64, u64>,
    seen_ids: HashSet<u64>,
    paths: HashMap<PathBuf, u64>,
    directories: HashMap<u64, DirectoryNode>,
    pending: VecDeque<DirectoryNode>,
}

impl MemoryFrontier {
    pub fn new(max_directories: usize) -> io::Result<Self> {
        if !(1..=1_000_000).contains(&max_directories) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid directory frontier bound",
            ));
        }
        Ok(Self {
            max_directories,
            retained_path_bytes: 0,
            seen: HashMap::new(),
            seen_ids: HashSet::new(),
            paths: HashMap::new(),
            directories: HashMap::new(),
            pending: VecDeque::new(),
        })
    }
}

impl DirectoryFrontier for MemoryFrontier {
    fn enqueue(&mut self, directory: DirectoryNode) -> io::Result<()> {
        // The pending queue, directory table, and path map each retain a path.
        let path_cost = directory.path.as_os_str().len().saturating_mul(3);
        if directory.id == 0
            || !directory.path.is_absolute()
            || path_cost > MAX_IDENTITY_NAME_BYTES.saturating_sub(self.retained_path_bytes)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MFT directory frontier path is invalid or too large",
            ));
        }
        let path_key = dunce::simplified(&directory.path);
        if self.seen.contains_key(&directory.reference)
            || self.seen_ids.contains(&directory.id)
            || self.paths.contains_key(path_key)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate or cyclic MFT directory",
            ));
        }
        if self.seen.len() == self.max_directories {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "MFT directory frontier is full",
            ));
        }
        self.seen.insert(directory.reference, directory.id);
        self.seen_ids.insert(directory.id);
        self.paths.insert(path_key.to_owned(), directory.id);
        self.retained_path_bytes += path_cost;
        self.directories.insert(directory.id, directory.clone());
        self.pending.push_back(directory);
        Ok(())
    }

    fn dequeue(&mut self) -> io::Result<Option<DirectoryNode>> {
        Ok(self.pending.pop_front())
    }

    fn lookup(&self, id: u64) -> io::Result<Option<DirectoryNode>> {
        Ok(self.directories.get(&id).cloned())
    }

    fn lookup_reference(&self, reference: u64) -> io::Result<Option<DirectoryNode>> {
        Ok(self
            .seen
            .get(&reference)
            .and_then(|id| self.directories.get(id))
            .cloned())
    }

    fn lookup_path(&self, path: &Path) -> io::Result<Option<DirectoryNode>> {
        Ok(self
            .paths
            .get(dunce::simplified(path))
            .and_then(|id| self.directories.get(id))
            .cloned())
    }
}

/// A transient, disk-backed directory frontier for large trees. Its private
/// temporary directory is removed after the connection closes. It stores only
/// directory references and paths, never persistent file observations.
pub struct TemporaryFrontier {
    connection: rusqlite::Connection,
    // Keep the protected directory alive until after the database closes.
    _directory: crate::index::preview::PreviewDirectory,
    writes_since_space_check: usize,
    priorities: std::collections::HashSet<PathBuf>,
}

fn require_temporary_space(directory: &std::path::Path) -> io::Result<()> {
    crate::index::preview::require_preview_space(crate::volumes::available_space(directory)?, 0)
}

fn temporary_sqlite_error(error: rusqlite::Error) -> io::Error {
    let kind = if matches!(&error, rusqlite::Error::SqliteFailure(code, _) if code.code == rusqlite::ErrorCode::DiskFull)
    {
        io::ErrorKind::StorageFull
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, error)
}

impl TemporaryFrontier {
    pub fn new() -> io::Result<Self> {
        Self::with_hints(None)
    }

    fn with_hints(hints: Option<super::direct_changes::ChangeHints>) -> io::Result<Self> {
        let directory = crate::index::preview::PreviewDirectory::create(None)?;
        require_temporary_space(directory.path())?;
        let connection = rusqlite::Connection::open(directory.path().join("frontier.sqlite"))
            .map_err(temporary_sqlite_error)?;
        connection.execute_batch(
            "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-2048;\
             CREATE TABLE directories (sequence INTEGER PRIMARY KEY, reference BLOB NOT NULL UNIQUE, entry_id BLOB NOT NULL UNIQUE, path BLOB NOT NULL, path_key BLOB NOT NULL UNIQUE, pending INTEGER NOT NULL, priority INTEGER NOT NULL);\
             CREATE INDEX pending_directories ON directories(pending, priority, sequence);"
        ).map_err(temporary_sqlite_error)?;
        Ok(Self {
            connection,
            _directory: directory,
            writes_since_space_check: 0,
            priorities: hints
                .map_or_else(std::collections::HashSet::new, |hints| hints.directories),
        })
    }
}

impl DirectoryFrontier for TemporaryFrontier {
    fn enqueue(&mut self, directory: DirectoryNode) -> io::Result<()> {
        if self.writes_since_space_check >= 256 {
            require_temporary_space(self._directory.path())?;
            self.writes_since_space_check = 0;
        }
        if directory.id == 0
            || !directory.path.is_absolute()
            || directory.path.as_os_str().len() > 256 * 1024
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid or oversized MFT directory path",
            ));
        }
        let priority = i64::from(!self.priorities.contains(dunce::simplified(&directory.path)));
        let path_key = crate::index::NativePath::new(dunce::simplified(&directory.path)).0;
        let path = serde_json::to_vec(&crate::api::RootRequest {
            root: directory.path,
        })
        .map_err(io::Error::other)?;
        let inserted = self.connection.execute(
            "INSERT OR IGNORE INTO directories(reference, entry_id, path, path_key, pending, priority) VALUES (?1, ?2, ?3, ?4, 1, ?5)",
            rusqlite::params![directory.reference.to_be_bytes().as_slice(), directory.id.to_be_bytes().as_slice(), path, path_key, priority],
        ).map_err(temporary_sqlite_error)?;
        if inserted != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate or cyclic MFT directory",
            ));
        }
        self.writes_since_space_check += 1;
        Ok(())
    }

    fn dequeue(&mut self) -> io::Result<Option<DirectoryNode>> {
        use rusqlite::OptionalExtension;
        type FrontierRow = (i64, Vec<u8>, Vec<u8>, Vec<u8>);
        let row: Option<FrontierRow> = self.connection.query_row(
            "SELECT sequence, reference, entry_id, path FROM directories WHERE pending=1 ORDER BY priority, sequence LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional().map_err(temporary_sqlite_error)?;
        let Some((sequence, reference, id, path)) = row else {
            return Ok(None);
        };
        let reference: [u8; 8] = reference.try_into().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid temporary MFT reference",
            )
        })?;
        let id: [u8; 8] = id.try_into().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid temporary MFT entry ID")
        })?;
        let path: crate::api::RootRequest =
            serde_json::from_slice(&path).map_err(io::Error::other)?;
        if !path.root.is_absolute() || path.root.as_os_str().len() > 256 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid temporary MFT directory path",
            ));
        }
        if self
            .connection
            .execute(
                "UPDATE directories SET pending=0 WHERE sequence=?1 AND pending=1",
                [sequence],
            )
            .map_err(temporary_sqlite_error)?
            != 1
        {
            return Err(io::Error::other("temporary MFT directory frontier changed"));
        }
        Ok(Some(DirectoryNode {
            reference: u64::from_be_bytes(reference),
            id: u64::from_be_bytes(id),
            path: path.root,
        }))
    }

    fn lookup(&self, id: u64) -> io::Result<Option<DirectoryNode>> {
        use rusqlite::OptionalExtension;
        let row: Option<(Vec<u8>, Vec<u8>)> = self
            .connection
            .query_row(
                "SELECT reference, path FROM directories WHERE entry_id=?1",
                [id.to_be_bytes().as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(temporary_sqlite_error)?;
        let Some((reference, path)) = row else {
            return Ok(None);
        };
        let reference: [u8; 8] = reference.try_into().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid temporary MFT reference",
            )
        })?;
        let path: crate::api::RootRequest =
            serde_json::from_slice(&path).map_err(io::Error::other)?;
        if !path.root.is_absolute() || path.root.as_os_str().len() > 256 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid temporary MFT directory path",
            ));
        }
        Ok(Some(DirectoryNode {
            reference: u64::from_be_bytes(reference),
            id,
            path: path.root,
        }))
    }

    fn lookup_reference(&self, reference: u64) -> io::Result<Option<DirectoryNode>> {
        use rusqlite::OptionalExtension;
        let id: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT entry_id FROM directories WHERE reference=?1",
                [reference.to_be_bytes().as_slice()],
                |row| row.get(0),
            )
            .optional()
            .map_err(temporary_sqlite_error)?;
        let Some(id) = id else {
            return Ok(None);
        };
        let id: [u8; 8] = id.try_into().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid temporary MFT entry ID")
        })?;
        self.lookup(u64::from_be_bytes(id))
    }

    fn lookup_path(&self, path: &Path) -> io::Result<Option<DirectoryNode>> {
        use rusqlite::OptionalExtension;
        let key = crate::index::NativePath::new(dunce::simplified(path));
        let id: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT entry_id FROM directories WHERE path_key=?1",
                [&key.0],
                |row| row.get(0),
            )
            .optional()
            .map_err(temporary_sqlite_error)?;
        let Some(id) = id else {
            return Ok(None);
        };
        let id: [u8; 8] = id.try_into().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid temporary MFT entry ID")
        })?;
        self.lookup(u64::from_be_bytes(id))
    }
}

/// Incremental, checkpoint-fenced traversal. It retains directory references
/// and one page of observations, never a persistent per-file metadata index.
pub struct Traversal<P, Q> {
    checkpoint: Checkpoint,
    frontier: Q,
    current: Option<(DirectoryNode, Option<DirectoryCursor<P>>)>,
    failed: bool,
}

/// One path observation and its sequence-bearing native link identity.
pub struct ObservedLink {
    pub id: u64,
    pub parent_id: u64,
    pub link: LinkIdentity,
    pub observation: crate::scan::Observation,
}

impl ObservedLink {
    /// Convert an observation to the shared query representation without
    /// inventing subtree totals or choosing a hard-link owner prematurely.
    /// A later aggregate pass may replace the unknown attributed sizes.
    pub fn into_provisional_indexed(self) -> crate::index::IndexedEntry {
        use crate::snapshot::{ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind};
        let item = self.observation;
        let unknown = ByteSizes {
            apparent: Bytes::Unknown,
            allocated: Bytes::Unknown,
        };
        let partial = |bytes| match bytes {
            Bytes::Known(value) | Bytes::Partial(value) => Bytes::Partial(value),
            Bytes::Unknown => Bytes::Unknown,
        };
        let attributed = if item.kind == EntryKind::File && item.links == Some(1) {
            ByteSizes {
                apparent: partial(item.bytes.apparent),
                allocated: partial(item.bytes.allocated),
            }
        } else {
            unknown
        };
        let file_mtime = (item.kind == EntryKind::File)
            .then_some(item.modified_at)
            .flatten();
        let file_birth = (item.kind == EntryKind::File)
            .then_some(item.created_at)
            .flatten();
        crate::index::IndexedEntry {
            entry: Entry {
                id: EntryId(self.id),
                parent: Some(EntryId(self.parent_id)),
                path: item.path,
                kind: item.kind,
                object: item.object,
                observed_bytes: item.bytes,
                subtree_bytes: attributed,
                descendants: Counts::default(),
                observed_at: Some(item.observed_at),
                modified_at: item.modified_at,
                created_at: item.created_at,
                coverage: Coverage::Partial,
                stale: false,
            },
            links: item.links,
            direct_coverage: Coverage::Partial,
            newest_file_mtime: file_mtime,
            earliest_file_birth: file_birth,
        }
    }
}

/// A bounded directory page whose links have been verified and observed.
/// Coverage is provisional until the provider proves complete enumeration
/// and continuity across the whole query.
pub struct ObservedDirectoryPage<P> {
    pub entries: Vec<ObservedLink>,
    pub next: Option<DirectoryCursor<P>>,
}

/// Bounded, provisional subtree totals for a single ordered traversal. Only
/// directory state is retained. Files with unresolved hard-link attribution
/// contribute to counts but not byte lower bounds.
pub struct ProvisionalTotals {
    store: TotalsStore,
    max_directories: usize,
    directory_count: usize,
    next_sequence: u64,
    failed: bool,
    checkpoint: Checkpoint,
}

/// A partial directory summary suitable for a batched live update.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DirectoryProgress {
    pub id: crate::snapshot::EntryId,
    pub descendants: crate::snapshot::Counts,
    pub subtree_bytes: crate::snapshot::ByteSizes,
}

/// Sums for the regular files directly in one directory. No individual file
/// observations are retained; multi-link files count but do not contribute
/// bytes until their attribution is known.
#[derive(Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct DirectFileTotals {
    files: u64,
    apparent: u64,
    apparent_known: u64,
    allocated: u64,
    allocated_known: u64,
}

impl DirectFileTotals {
    fn observe(&mut self, observation: &crate::scan::Observation) -> io::Result<()> {
        use crate::snapshot::{Bytes, EntryKind};
        if observation.kind != EntryKind::File {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "direct file total requires a regular file",
            ));
        }
        let mut next = *self;
        next.files = next
            .files
            .checked_add(1)
            .ok_or_else(|| io::Error::other("MFT file count overflow"))?;
        if observation.links == Some(1) {
            for (value, sum, known) in [
                (
                    observation.bytes.apparent,
                    &mut next.apparent,
                    &mut next.apparent_known,
                ),
                (
                    observation.bytes.allocated,
                    &mut next.allocated,
                    &mut next.allocated_known,
                ),
            ] {
                if let Bytes::Known(value) | Bytes::Partial(value) = value {
                    *sum = sum
                        .checked_add(value)
                        .ok_or_else(|| io::Error::other("MFT byte total overflow"))?;
                    *known = known
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("MFT known-size count overflow"))?;
                }
            }
        }
        *self = next;
        Ok(())
    }
}

/// One resumable re-enumeration of a known directory. The temporary name set
/// catches duplicate links across pages without retaining file metadata. A
/// result is usable only after the caller has independently established that
/// this checkpoint covers all changes since the previous traversal.
#[allow(dead_code)]
struct DirectFileRefresh<S: FencedMft, R: std::ops::Deref<Target = S>> {
    source: R,
    checkpoint: Checkpoint,
    directory: DirectoryNode,
    cursor: Option<DirectoryCursor<S::Position>>,
    names: rusqlite::Connection,
    _directory: crate::index::preview::PreviewDirectory,
    entries_since_space_check: usize,
    files: DirectFileTotals,
    directories: u64,
    expected_directories: u64,
    finished: bool,
    failed: bool,
}

/// One provisional directory page. Consumers replace a directory only
/// after the final page and must discard all pages if a later step fails.
#[allow(dead_code)]
struct DirectFilePage {
    observations: Vec<DirectFileObservation>,
    totals: Option<DirectFileTotals>,
}

/// Preserve the exact parent, sequence-bearing file reference and native name
/// for each page item; a filesystem object can have more than one hard link.
#[allow(dead_code)]
struct DirectFileObservation {
    link: LinkIdentity,
    observation: crate::scan::Observation,
}

#[allow(dead_code)]
impl<S: FencedMft, R: std::ops::Deref<Target = S>> DirectFileRefresh<S, R> {
    fn new(
        source: R,
        checkpoint: Checkpoint,
        directory: DirectoryNode,
        expected_directories: u64,
    ) -> io::Result<Self> {
        Self::new_checked(source, checkpoint, directory, expected_directories, false)
    }

    fn new_checked(
        source: R,
        checkpoint: Checkpoint,
        directory: DirectoryNode,
        expected_directories: u64,
        allow_observed: bool,
    ) -> io::Result<Self> {
        if checkpoint.continuity != DirectContinuity::Fenced
            && !(allow_observed && checkpoint.continuity == DirectContinuity::Observed)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "MFT directory refresh requires fenced continuity",
            ));
        }
        let temp = crate::index::preview::PreviewDirectory::create(None)?;
        require_temporary_space(temp.path())?;
        let names = rusqlite::Connection::open(temp.path().join("refresh.sqlite"))
            .map_err(temporary_sqlite_error)?;
        names.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-512; CREATE TABLE names (name BLOB PRIMARY KEY) WITHOUT ROWID;")
            .map_err(temporary_sqlite_error)?;
        Ok(Self {
            source,
            checkpoint,
            directory,
            cursor: None,
            names,
            _directory: temp,
            entries_since_space_check: 0,
            files: DirectFileTotals::default(),
            directories: 0,
            expected_directories,
            finished: false,
            failed: false,
        })
    }

    /// Consume one bounded page. New, missing, moved, or replaced child
    /// directories require a full traversal instead of a file-only update.
    fn step<Q: DirectoryFrontier>(
        &mut self,
        frontier: &Q,
        max_work: usize,
        max_children: usize,
        cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<DirectFileTotals>>
    where
        S: MetadataSource,
    {
        self.step_page(frontier, max_work, max_children, cancelled)
            .map(|page| page.totals)
    }

    /// Return one bounded page only after its observations and checkpoint
    /// have been verified. Pages remain provisional until the final page.
    fn step_page<Q: DirectoryFrontier>(
        &mut self,
        frontier: &Q,
        max_work: usize,
        max_children: usize,
        mut cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<DirectFilePage>
    where
        S: MetadataSource,
    {
        let source = &*self.source;
        if self.finished || self.failed {
            return Err(io::Error::other(
                "MFT directory refresh is no longer active",
            ));
        }
        let mut pending_position = None;
        let result = (|| {
            if source.checkpoint()? != self.checkpoint {
                return Err(io::Error::other("MFT directory refresh checkpoint changed"));
            }
            if !(1..=MAX_CHILDREN).contains(&max_children) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid MFT query bounds",
                ));
            }
            let path_cost = self
                .directory
                .path
                .as_os_str()
                .len()
                .saturating_add(MAX_NAME_BYTES)
                .saturating_add(1)
                .saturating_mul(4);
            if path_cost > MAX_BATCH_PATH_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "MFT directory path exceeds the refresh page budget",
                ));
            }
            let page_children = max_children.min(MAX_BATCH_PATH_BYTES / path_cost);
            let page = children(
                source,
                self.directory.reference,
                &self.directory.path,
                self.cursor.as_ref(),
                max_work,
                page_children,
                &mut cancelled,
            )?;
            pending_position = page.next.as_ref().map(|next| next.next.clone());
            if page.checkpoint != self.checkpoint {
                return Err(io::Error::other("MFT directory refresh checkpoint changed"));
            }
            check_request_cancelled(&mut cancelled)?;
            self.names
                .execute_batch("BEGIN")
                .map_err(temporary_sqlite_error)?;
            let mut observations = Vec::with_capacity(page.children.len());
            for child in page.children {
                if cancelled().is_break() {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                if internal_child(&self.directory.path, &child.name) {
                    continue;
                }
                if self.entries_since_space_check >= 256 {
                    require_temporary_space(self._directory.path())?;
                    self.entries_since_space_check = 0;
                }
                let path = self.directory.path.join(&child.name);
                let key = serde_json::to_vec(&crate::api::RootRequest { root: path.clone() })
                    .map_err(io::Error::other)?;
                let inserted = self
                    .names
                    .execute("INSERT OR IGNORE INTO names(name) VALUES(?1)", [key])
                    .map_err(temporary_sqlite_error)?;
                if inserted != 1 {
                    return Err(io::Error::other(
                        "duplicate MFT directory entry across pages",
                    ));
                }
                self.entries_since_space_check += 1;
                let link = LinkIdentity {
                    parent: self.directory.reference,
                    reference: child.reference,
                    name: child.name,
                };
                let item = observation(source, &self.checkpoint, &self.directory.path, &link)?;
                if (item.kind == crate::snapshot::EntryKind::Directory) != child.directory {
                    return Err(io::Error::other("MFT directory entry type changed"));
                }
                if child.directory {
                    let existing = frontier
                        .lookup_reference(child.reference)?
                        .ok_or_else(|| io::Error::other("MFT directory topology changed"))?;
                    if existing.path != path {
                        return Err(io::Error::other("MFT directory topology changed"));
                    }
                    self.directories = self
                        .directories
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("MFT direct directory count overflow"))?;
                } else if item.kind == crate::snapshot::EntryKind::File {
                    self.files.observe(&item)?;
                }
                observations.push(DirectFileObservation {
                    link,
                    observation: item,
                });
            }
            check_request_cancelled(&mut cancelled)?;
            self.names
                .execute_batch("COMMIT")
                .map_err(temporary_sqlite_error)?;
            if source.checkpoint()? != self.checkpoint {
                return Err(io::Error::other("MFT directory refresh checkpoint changed"));
            }
            if let Some(next) = &page.next {
                source.protect_position(&next.next)?;
            }
            if source.checkpoint()? != self.checkpoint {
                return Err(io::Error::other("MFT directory refresh checkpoint changed"));
            }
            check_request_cancelled(&mut cancelled)?;
            self.cursor = page.next;
            if self.cursor.is_some() {
                return Ok(DirectFilePage {
                    observations,
                    totals: None,
                });
            }
            if self.directories != self.expected_directories {
                return Err(io::Error::other("MFT directory topology changed"));
            }
            self.finished = true;
            Ok(DirectFilePage {
                observations,
                totals: Some(self.files),
            })
        })();
        if result.is_err() {
            if let Some(position) = pending_position.as_ref() {
                source.release_position(position);
            }
            if let Some(cursor) = self.cursor.take() {
                source.release_position(&cursor.next);
            }
            let _ = self.names.execute_batch("ROLLBACK");
            self.failed = true;
        }
        result
    }
}

impl<S: FencedMft, R: std::ops::Deref<Target = S>> Drop for DirectFileRefresh<S, R> {
    fn drop(&mut self) {
        if let Some(cursor) = self.cursor.take() {
            self.source.release_position(&cursor.next);
        }
    }
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct ProvisionalDirectory {
    parent: Option<u64>,
    files: u64,
    directories: u64,
    direct_directories: u64,
    apparent: Option<u64>,
    allocated: Option<u64>,
    apparent_known: u64,
    allocated_known: u64,
    direct_files: DirectFileTotals,
}

impl ProvisionalDirectory {
    fn new(parent: Option<u64>) -> Self {
        Self {
            parent,
            files: 0,
            directories: 0,
            direct_directories: 0,
            apparent: None,
            allocated: None,
            apparent_known: 0,
            allocated_known: 0,
            direct_files: DirectFileTotals::default(),
        }
    }
}

enum TotalsStore {
    Memory {
        directories: HashMap<u64, ProvisionalDirectory>,
        dirty: HashSet<u64>,
        pending: VecDeque<u64>,
    },
    Temporary {
        connection: rusqlite::Connection,
        _directory: crate::index::preview::PreviewDirectory,
    },
}

impl TotalsStore {
    fn batch(&self, sql: &str) -> io::Result<()> {
        if let Self::Temporary {
            connection,
            _directory,
        } = self
        {
            if sql == "BEGIN" {
                require_temporary_space(_directory.path())?;
            }
            connection
                .execute_batch(sql)
                .map_err(temporary_sqlite_error)?;
        }
        Ok(())
    }

    fn get(&self, id: u64) -> io::Result<Option<ProvisionalDirectory>> {
        use rusqlite::OptionalExtension;
        match self {
            Self::Memory { directories, .. } => Ok(directories.get(&id).copied()),
            Self::Temporary { connection, .. } => {
                let bytes: Option<Vec<u8>> = connection
                    .query_row(
                        "SELECT value FROM totals WHERE id=?1",
                        [id.to_be_bytes().as_slice()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(temporary_sqlite_error)?;
                bytes
                    .map(|value| serde_json::from_slice(&value).map_err(io::Error::other))
                    .transpose()
            }
        }
    }

    fn put(&mut self, id: u64, value: ProvisionalDirectory) -> io::Result<()> {
        match self {
            Self::Memory {
                directories,
                dirty,
                pending,
            } => {
                directories.insert(id, value);
                if dirty.insert(id) {
                    pending.push_back(id);
                }
            }
            Self::Temporary { connection, .. } => {
                let value = serde_json::to_vec(&value).map_err(io::Error::other)?;
                connection.execute("INSERT INTO totals(id,value) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET value=excluded.value", rusqlite::params![id.to_be_bytes().as_slice(), value]).map_err(temporary_sqlite_error)?;
                connection
                    .execute(
                        "INSERT OR IGNORE INTO pending(id) VALUES(?1)",
                        [id.to_be_bytes().as_slice()],
                    )
                    .map_err(temporary_sqlite_error)?;
            }
        }
        Ok(())
    }

    fn pop(&mut self) -> io::Result<Option<u64>> {
        use rusqlite::OptionalExtension;
        match self {
            Self::Memory { dirty, pending, .. } => {
                let id = pending.pop_front();
                if let Some(id) = id {
                    dirty.remove(&id);
                }
                Ok(id)
            }
            Self::Temporary { connection, .. } => {
                let row: Option<(i64, Vec<u8>)> = connection
                    .query_row(
                        "SELECT sequence,id FROM pending ORDER BY sequence LIMIT 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(temporary_sqlite_error)?;
                let Some((sequence, bytes)) = row else {
                    return Ok(None);
                };
                let bytes: [u8; 8] = bytes.try_into().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid temporary aggregate ID")
                })?;
                connection
                    .execute("DELETE FROM pending WHERE sequence=?1", [sequence])
                    .map_err(temporary_sqlite_error)?;
                Ok(Some(u64::from_be_bytes(bytes)))
            }
        }
    }

    fn has_pending(&self) -> io::Result<bool> {
        match self {
            Self::Memory { pending, .. } => Ok(!pending.is_empty()),
            Self::Temporary { connection, .. } => connection
                .query_row("SELECT EXISTS(SELECT 1 FROM pending)", [], |row| row.get(0))
                .map_err(temporary_sqlite_error),
        }
    }
}

impl ProvisionalTotals {
    /// Apply a bounded set of newly settled hard-link owners to the existing
    /// directory contributions. The caller must ensure each owner is settled
    /// only once and invalidate the generation if settlement cannot commit.
    #[allow(dead_code)]
    fn settle_hardlinks(
        &mut self,
        source: &impl FencedMft,
        charges: &[super::direct_traversal_stage::LinkCharge],
        allow_observed: bool,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<()> {
        use crate::snapshot::Bytes;
        if charges.is_empty() || charges.len() > 512 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT settlement batch",
            ));
        }
        let mut replacements = std::collections::BTreeMap::new();
        let mut identities = HashSet::new();
        for charge in charges {
            check_request_cancelled(cancelled)?;
            if !identities.insert(charge.identity) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate MFT settlement identity",
                ));
            }
            if !charge.consistent {
                continue;
            }
            let id = charge.parent.0;
            if let std::collections::btree_map::Entry::Vacant(entry) = replacements.entry(id) {
                entry.insert(
                    self.store
                        .get(id)?
                        .ok_or_else(|| io::Error::other("MFT settlement parent missing"))?
                        .direct_files,
                );
            }
            let totals = replacements.get_mut(&id).expect("parent was inserted");
            for (bytes, sum, known) in [
                (
                    charge.bytes.apparent,
                    &mut totals.apparent,
                    &mut totals.apparent_known,
                ),
                (
                    charge.bytes.allocated,
                    &mut totals.allocated,
                    &mut totals.allocated_known,
                ),
            ] {
                if let Bytes::Known(value) | Bytes::Partial(value) = bytes {
                    *sum = sum
                        .checked_add(value)
                        .ok_or_else(|| io::Error::other("MFT settlement byte overflow"))?;
                    *known = known
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("MFT settlement count overflow"))?;
                }
            }
        }
        if replacements.is_empty() {
            return Ok(());
        }
        self.replace_direct_files_checked(
            source,
            &replacements.into_iter().collect::<Vec<_>>(),
            allow_observed,
            cancelled,
        )
    }

    /// Replace the direct-file contribution of a completely re-enumerated
    /// directory. The caller must verify directory identity and completeness;
    /// a matching checkpoint alone does not establish journal continuity.
    #[allow(dead_code)]
    fn replace_direct_files(
        &mut self,
        source: &impl FencedMft,
        id: u64,
        replacement: DirectFileTotals,
    ) -> io::Result<()> {
        self.replace_direct_files_batch(source, &[(id, replacement)])
    }

    /// Apply all re-enumerated directory contributions as one transaction.
    /// Callers must separately prove that the batch covers the change interval.
    #[allow(dead_code)]
    fn replace_direct_files_batch(
        &mut self,
        source: &impl FencedMft,
        replacements: &[(u64, DirectFileTotals)],
    ) -> io::Result<()> {
        self.replace_direct_files_checked(source, replacements, false, &mut || {
            ControlFlow::Continue(())
        })
    }

    fn replace_direct_files_checked(
        &mut self,
        source: &impl FencedMft,
        replacements: &[(u64, DirectFileTotals)],
        allow_observed: bool,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("MFT aggregate must be restarted"));
        }
        let result = (|| {
            check_request_cancelled(cancelled)?;
            if self.checkpoint.continuity != DirectContinuity::Fenced
                && !(allow_observed && self.checkpoint.continuity == DirectContinuity::Observed)
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "MFT aggregate replacement requires fenced continuity",
                ));
            }
            if source.checkpoint()? != self.checkpoint {
                return Err(io::Error::other("MFT aggregate checkpoint changed"));
            }
            if replacements.is_empty() || replacements.len() > MAX_CHILDREN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid MFT aggregate replacement batch",
                ));
            }
            let mut changes = HashMap::<u64, ProvisionalDirectory>::new();
            let mut replaced = HashSet::new();
            for &(id, replacement) in replacements {
                check_request_cancelled(cancelled)?;
                if !replaced.insert(id) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "duplicate MFT aggregate replacement",
                    ));
                }
                let old = self
                    .store
                    .get(id)?
                    .ok_or_else(|| io::Error::other("MFT aggregate directory missing"))?
                    .direct_files;
                for totals in [old, replacement] {
                    if totals.apparent_known > totals.files
                        || totals.allocated_known > totals.files
                        || (totals.apparent_known == 0 && totals.apparent != 0)
                        || (totals.allocated_known == 0 && totals.allocated != 0)
                    {
                        return Err(io::Error::other("invalid MFT direct-file totals"));
                    }
                }
                let mut seen = HashSet::new();
                let mut current = Some(id);
                while let Some(entry) = current {
                    check_request_cancelled(cancelled)?;
                    if seen.len() >= 4096 || !seen.insert(entry) {
                        return Err(io::Error::other("invalid MFT aggregate ancestry"));
                    }
                    if changes.len() >= MAX_RECORDS && !changes.contains_key(&entry) {
                        return Err(io::Error::other(
                            "MFT aggregate replacement exceeds its work budget",
                        ));
                    }
                    let mut directory = match changes.get(&entry) {
                        Some(directory) => *directory,
                        None => self
                            .store
                            .get(entry)?
                            .ok_or_else(|| io::Error::other("MFT aggregate parent missing"))?,
                    };
                    directory.files = directory
                        .files
                        .checked_sub(old.files)
                        .and_then(|v| v.checked_add(replacement.files))
                        .ok_or_else(|| io::Error::other("invalid MFT file total"))?;
                    for (sum, known, old_sum, old_known, new_sum, new_known) in [
                        (
                            &mut directory.apparent,
                            &mut directory.apparent_known,
                            old.apparent,
                            old.apparent_known,
                            replacement.apparent,
                            replacement.apparent_known,
                        ),
                        (
                            &mut directory.allocated,
                            &mut directory.allocated_known,
                            old.allocated,
                            old.allocated_known,
                            replacement.allocated,
                            replacement.allocated_known,
                        ),
                    ] {
                        if sum.is_some() != (*known != 0) {
                            return Err(io::Error::other("invalid MFT size evidence"));
                        }
                        let value = sum
                            .unwrap_or(0)
                            .checked_sub(old_sum)
                            .and_then(|v| v.checked_add(new_sum))
                            .ok_or_else(|| io::Error::other("invalid MFT byte total"))?;
                        *known = known
                            .checked_sub(old_known)
                            .and_then(|v| v.checked_add(new_known))
                            .ok_or_else(|| io::Error::other("invalid MFT size count"))?;
                        if *known == 0 && value != 0 {
                            return Err(io::Error::other("invalid MFT size evidence"));
                        }
                        *sum = (*known != 0).then_some(value);
                    }
                    current = directory.parent;
                    if entry == id {
                        directory.direct_files = replacement;
                    }
                    if old != replacement {
                        changes.insert(entry, directory);
                    }
                }
            }
            if changes.is_empty() {
                return Ok(());
            }
            self.store.batch("BEGIN")?;
            let write = (|| {
                for (entry, directory) in changes {
                    check_request_cancelled(cancelled)?;
                    self.store.put(entry, directory)?;
                }
                if source.checkpoint()? != self.checkpoint {
                    return Err(io::Error::other("MFT aggregate checkpoint changed"));
                }
                check_request_cancelled(cancelled)?;
                self.store.batch("COMMIT")?;
                check_request_cancelled(cancelled)?;
                if source.checkpoint()? != self.checkpoint {
                    return Err(io::Error::other("MFT aggregate checkpoint changed"));
                }
                Ok(())
            })();
            if write.is_err() {
                let _ = self.store.batch("ROLLBACK");
            }
            write
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    pub fn new(checkpoint: Checkpoint, max_directories: usize) -> io::Result<Self> {
        if !(1..=1_000_000).contains(&max_directories) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT aggregate bound",
            ));
        }
        let root = ProvisionalDirectory::new(None);
        Ok(Self {
            store: TotalsStore::Memory {
                directories: HashMap::from([(1, root)]),
                dirty: HashSet::from([1]),
                pending: VecDeque::from([1]),
            },
            max_directories,
            directory_count: 1,
            next_sequence: 1,
            failed: false,
            checkpoint,
        })
    }

    /// Keep only directory aggregates in protected temporary storage; file
    /// observations remain sourced from the MFT and are never persisted here.
    fn temporary(checkpoint: Checkpoint) -> io::Result<Self> {
        let directory = crate::index::preview::PreviewDirectory::create(None)?;
        require_temporary_space(directory.path())?;
        let connection = rusqlite::Connection::open(directory.path().join("totals.sqlite"))
            .map_err(temporary_sqlite_error)?;
        connection
            .execute_batch(
                "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-2048;\
             CREATE TABLE totals(id BLOB PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;\
             CREATE TABLE pending(sequence INTEGER PRIMARY KEY, id BLOB NOT NULL UNIQUE);",
            )
            .map_err(temporary_sqlite_error)?;
        let mut store = TotalsStore::Temporary {
            connection,
            _directory: directory,
        };
        store.put(1, ProvisionalDirectory::new(None))?;
        Ok(Self {
            store,
            max_directories: usize::MAX,
            directory_count: 1,
            next_sequence: 1,
            failed: false,
            checkpoint,
        })
    }

    /// Apply each traversal event exactly once in consecutive sequence order.
    /// Replayed, skipped or out-of-order events must restart the aggregate.
    pub fn apply(&mut self, sequence: u64, item: &ObservedLink) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("MFT aggregate must be restarted"));
        }
        let result = self.apply_checked(sequence, item);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn apply_checked(&mut self, sequence: u64, item: &ObservedLink) -> io::Result<()> {
        use crate::snapshot::{Bytes, EntryKind};
        if sequence != self.next_sequence || sequence == u64::MAX || item.id <= 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT aggregate event sequence changed",
            ));
        }
        let is_directory = item.observation.kind == EntryKind::Directory;
        let is_file = item.observation.kind == EntryKind::File;
        if is_directory && self.store.get(item.id)?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate MFT aggregate directory ID",
            ));
        }
        if is_directory && self.directory_count >= self.max_directories {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                format!(
                    "MFT aggregate directory limit ({}) reached",
                    self.max_directories
                ),
            ));
        }
        let contribution = |value| match value {
            Bytes::Known(n) | Bytes::Partial(n) => Some(n),
            Bytes::Unknown => None,
        };
        let sizes =
            (is_file && item.observation.links == Some(1)).then_some(item.observation.bytes);
        let apparent = sizes.and_then(|s| contribution(s.apparent));
        let allocated = sizes.and_then(|s| contribution(s.allocated));
        let direct_parent = self.store.get(item.parent_id)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "MFT aggregate parent missing")
        })?;
        let mut direct = direct_parent.direct_files;
        let direct_directories = direct_parent
            .direct_directories
            .checked_add(u64::from(is_directory))
            .ok_or_else(|| io::Error::other("MFT direct directory count overflow"))?;
        if is_file {
            direct.observe(&item.observation)?;
        }
        let mut chain = Vec::new();
        let mut parent = Some(item.parent_id);
        while let Some(id) = parent {
            if chain.len() >= 4096 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT aggregate ancestry exceeds its bound",
                ));
            }
            let directory = self.store.get(id)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "MFT aggregate parent missing")
            })?;
            directory
                .files
                .checked_add(u64::from(is_file))
                .ok_or_else(|| io::Error::other("MFT file count overflow"))?;
            directory
                .directories
                .checked_add(u64::from(is_directory))
                .ok_or_else(|| io::Error::other("MFT directory count overflow"))?;
            directory
                .apparent_known
                .checked_add(u64::from(apparent.is_some()))
                .ok_or_else(|| io::Error::other("MFT known-size count overflow"))?;
            directory
                .allocated_known
                .checked_add(u64::from(allocated.is_some()))
                .ok_or_else(|| io::Error::other("MFT known-size count overflow"))?;
            for (total, added) in [
                (directory.apparent, apparent),
                (directory.allocated, allocated),
            ] {
                if let (Some(total), Some(added)) = (total, added) {
                    total
                        .checked_add(added)
                        .ok_or_else(|| io::Error::other("MFT byte total overflow"))?;
                }
            }
            chain.push(id);
            parent = directory.parent;
        }
        for id in chain {
            let mut directory = self
                .store
                .get(id)?
                .ok_or_else(|| io::Error::other("MFT aggregate directory disappeared"))?;
            directory.files += u64::from(is_file);
            directory.directories += u64::from(is_directory);
            if let Some(value) = apparent {
                directory.apparent = Some(directory.apparent.unwrap_or(0) + value);
                directory.apparent_known += 1;
            }
            if let Some(value) = allocated {
                directory.allocated = Some(directory.allocated.unwrap_or(0) + value);
                directory.allocated_known += 1;
            }
            if id == item.parent_id && is_file {
                directory.direct_files = direct;
            }
            if id == item.parent_id && is_directory {
                directory.direct_directories = direct_directories;
            }
            self.store.put(id, directory)?;
        }
        if is_directory {
            self.store
                .put(item.id, ProvisionalDirectory::new(Some(item.parent_id)))?;
            self.directory_count = self
                .directory_count
                .checked_add(1)
                .ok_or_else(|| io::Error::other("MFT aggregate directory count overflow"))?;
        }
        self.next_sequence += 1;
        Ok(())
    }

    pub fn get(
        &self,
        source: &impl FencedMft,
        id: u64,
    ) -> io::Result<Option<(crate::snapshot::Counts, crate::snapshot::ByteSizes)>> {
        use crate::snapshot::{ByteSizes, Bytes, Counts};
        if self.failed || source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT aggregate is stale",
            ));
        }
        let value = |n: Option<u64>| n.map_or(Bytes::Unknown, Bytes::Partial);
        let result = self.store.get(id)?.map(|directory| {
            (
                Counts {
                    files: directory.files,
                    directories: directory.directories,
                },
                ByteSizes {
                    apparent: value(directory.apparent),
                    allocated: value(directory.allocated),
                },
            )
        });
        if source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT changed during aggregate query",
            ));
        }
        Ok(result)
    }

    /// Attach the currently observed lower bounds to a provisional directory
    /// entry before it is sent to a query or live-preview consumer.
    pub fn annotate_directory(
        &self,
        source: &impl FencedMft,
        entry: &mut crate::index::IndexedEntry,
    ) -> io::Result<()> {
        if entry.entry.kind != crate::snapshot::EntryKind::Directory {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MFT aggregate target is not a directory",
            ));
        }
        let (counts, bytes) = self.get(source, entry.entry.id.0)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "MFT aggregate directory is unavailable",
            )
        })?;
        entry.entry.descendants = counts;
        entry.entry.subtree_bytes = bytes;
        entry.entry.coverage = crate::snapshot::Coverage::Partial;
        entry.direct_coverage = crate::snapshot::Coverage::Partial;
        if source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT changed while preparing aggregate",
            ));
        }
        Ok(())
    }

    /// Drain coalesced directory changes with an explicit per-message limit.
    /// If continuity fails while preparing the batch, invalidate all totals.
    pub fn drain_updates(
        &mut self,
        source: &impl FencedMft,
        limit: usize,
    ) -> io::Result<Vec<DirectoryProgress>> {
        if !(1..=MAX_CHILDREN).contains(&limit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT aggregate update limit",
            ));
        }
        if self.failed {
            return Err(io::Error::other("MFT aggregate must be restarted"));
        }
        let result = (|| {
            let mut updates = Vec::with_capacity(limit);
            while updates.len() < limit {
                let Some(id) = self.store.pop()? else {
                    break;
                };
                let (descendants, subtree_bytes) = self
                    .get(source, id)?
                    .ok_or_else(|| io::Error::other("MFT aggregate directory disappeared"))?;
                updates.push(DirectoryProgress {
                    id: crate::snapshot::EntryId(id),
                    descendants,
                    subtree_bytes,
                });
            }
            if source.checkpoint()? != self.checkpoint {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT changed during aggregate update",
                ));
            }
            Ok(updates)
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }
}

impl<P> ObservedDirectoryPage<P> {
    /// Convert a page to shared query entries without implying complete totals.
    pub fn into_provisional_entries(
        self,
    ) -> (Vec<crate::index::IndexedEntry>, Option<DirectoryCursor<P>>) {
        (
            self.entries
                .into_iter()
                .map(ObservedLink::into_provisional_indexed)
                .collect(),
            self.next,
        )
    }
}

impl<P: Clone + Eq, Q: DirectoryFrontier> Traversal<P, Q> {
    pub fn new(checkpoint: Checkpoint, root: DirectoryNode, mut frontier: Q) -> io::Result<Self> {
        if !root.path.is_absolute() || root.id != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MFT traversal root must be absolute",
            ));
        }
        frontier.enqueue(root)?;
        Ok(Self {
            checkpoint,
            frontier,
            current: None,
            failed: false,
        })
    }

    /// Resolve a previously visited directory only while its source generation
    /// and native directory identity still match this traversal.
    pub fn lookup_directory<S: FencedMft<Position = P>>(
        &self,
        source: &S,
        id: u64,
    ) -> io::Result<Option<DirectoryNode>> {
        if self.failed || source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT traversal is stale",
            ));
        }
        let directory = self.frontier.lookup(id)?;
        if let Some(directory) = &directory {
            source.authorize_directory(directory.reference, &directory.path)?;
        }
        if source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT traversal changed during lookup",
            ));
        }
        Ok(directory)
    }

    /// Resolve a retained directory path only inside this verified generation.
    /// Missing paths are not interpreted as proof that a directory was deleted.
    pub fn lookup_directory_path<S: FencedMft<Position = P>>(
        &self,
        source: &S,
        path: &Path,
    ) -> io::Result<Option<DirectoryNode>> {
        if self.failed || source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT traversal is stale",
            ));
        }
        let directory = self.frontier.lookup_path(path)?;
        if let Some(directory) = &directory {
            if dunce::simplified(&directory.path) != dunce::simplified(path) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT frontier path mismatch",
                ));
            }
            source.authorize_directory(directory.reference, &directory.path)?;
        }
        if source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT traversal changed during path lookup",
            ));
        }
        Ok(directory)
    }

    /// Resolve watcher paths to verified directory candidates in this generation.
    /// The result is a scheduling hint, not proof that other paths are unchanged.
    /// Missing parents and ambiguous paths require a full traversal.
    pub fn changed_directories<S: FencedMft<Position = P>>(
        &self,
        source: &S,
        root: &Path,
        changed: &[PathBuf],
    ) -> io::Result<Vec<DirectoryNode>> {
        use std::collections::BTreeMap;

        if changed.len() > 8192
            || !root.is_absolute()
            || changed
                .iter()
                .try_fold(0usize, |total, path| {
                    total.checked_add(path.as_os_str().len().checked_mul(2)?)
                })
                .is_none_or(|bytes| bytes > 4 * 1024 * 1024)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT change batch",
            ));
        }
        let root = dunce::simplified(root);
        let verified_root = self.lookup_directory(source, 1)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT traversal root is unavailable",
            )
        })?;
        if dunce::simplified(&verified_root.path) != root {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MFT change root mismatch",
            ));
        }
        let mut directories = BTreeMap::new();
        for path in changed {
            let path = dunce::simplified(path);
            if !path.is_absolute()
                || !path.starts_with(root)
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "MFT change is outside the traversal root",
                ));
            }
            let parent = if path == root {
                root
            } else {
                path.parent().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "MFT change has no parent")
                })?
            };
            let parent = self.lookup_directory_path(source, parent)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "MFT changed parent was not discovered",
                )
            })?;
            directories.insert(parent.path.clone(), parent);
            // If the event identifies a known directory, inspect it too. A
            // missing path may be a deleted file or directory: its parent is
            // still necessary, but its absence proves nothing about contents.
            if let Some(directory) = self.lookup_directory_path(source, path)? {
                directories.insert(directory.path.clone(), directory);
            }
        }
        if source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT changed during change-path resolution",
            ));
        }
        Ok(directories.into_values().collect())
    }

    /// Re-observe one bounded subset of a file-only change batch. This does
    /// not establish that the batch covers the interval since a prior view;
    /// callers must separately prove continuity and update directory totals
    /// before publishing. Unknown links or ambiguous topology require a scan.
    #[allow(dead_code)]
    fn resolve_known_file_updates<S: MetadataSource<Position = P>>(
        &self,
        source: &S,
        identities: &IdentityCache,
        root: &Path,
        hints: &super::direct_changes::ChangeHints,
        paths: &[PathBuf],
        cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<Vec<ObservedLink>> {
        self.resolve_known_file_updates_checked(
            source, identities, root, hints, paths, false, cancelled,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_known_file_updates_checked<S: MetadataSource<Position = P>>(
        &self,
        source: &S,
        identities: &IdentityCache,
        root: &Path,
        hints: &super::direct_changes::ChangeHints,
        paths: &[PathBuf],
        allow_observed: bool,
        mut cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<Vec<ObservedLink>> {
        if self.failed
            || (self.checkpoint.continuity != DirectContinuity::Fenced
                && !(allow_observed && self.checkpoint.continuity == DirectContinuity::Observed))
            || source.checkpoint()? != self.checkpoint
            || !hints.file_updates_only
            || paths.is_empty()
            || paths.len() > MAX_CHILDREN
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT file update requires a current fenced file-only batch",
            ));
        }
        let root = dunce::simplified(root);
        let verified_root = self
            .lookup_directory(source, 1)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "MFT root unavailable"))?;
        if dunce::simplified(&verified_root.path) != root {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MFT update root mismatch",
            ));
        }
        let mut used_bytes = 0usize;
        let mut seen = HashSet::with_capacity(paths.len());
        let mut updates = Vec::with_capacity(paths.len());
        for path in paths {
            if cancelled().is_break() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let path = dunce::simplified(path);
            used_bytes = used_bytes
                .checked_add(path.as_os_str().len().saturating_mul(4))
                .ok_or_else(|| io::Error::other("MFT update path budget overflow"))?;
            if used_bytes > MAX_BATCH_PATH_BYTES
                || !path.is_absolute()
                || path == root
                || !path.starts_with(root)
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
                || !hints.paths.contains(path)
                || !seen.insert(path)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid MFT file update path",
                ));
            }
            let parent_path = path.parent().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "MFT update has no parent")
            })?;
            let parent = self
                .lookup_directory_path(source, parent_path)?
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "MFT update parent was not discovered",
                    )
                })?;
            let name = path.file_name().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "MFT update has no name")
            })?;
            let (id, link) = identities
                .known_link_owned(&self.checkpoint, parent.reference, name)?
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "MFT update identity expired")
                })?;
            let item = observation(source, &self.checkpoint, &parent.path, &link)?;
            if item.kind != crate::snapshot::EntryKind::File
                || item.object.is_none()
                || item.links != Some(1)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT update needs a full traversal",
                ));
            }
            source.validate_follow_observation(&item)?;
            updates.push(ObservedLink {
                id,
                parent_id: parent.id,
                link,
                observation: item,
            });
        }
        if source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT changed during file update",
            ));
        }
        Ok(updates)
    }

    /// Re-read an entry by its process-local ID. Evicted identities and stale
    /// traversal generations fail closed rather than resolving another link.
    pub fn lookup_entry<S: MetadataSource<Position = P>>(
        &self,
        source: &S,
        identities: &IdentityCache,
        id: u64,
    ) -> io::Result<crate::scan::Observation> {
        if self.failed || source.checkpoint()? != self.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT traversal is stale",
            ));
        }
        let link = identities.resolve_owned(&self.checkpoint, id)?;
        let parent = self
            .frontier
            .lookup_reference(link.parent)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "MFT parent identity expired")
            })?;
        observation(source, &self.checkpoint, &parent.path, &link)
    }

    /// Page a previously discovered directory by its traversal ID. The
    /// cursor remains bound to the exact parent, path and source checkpoint.
    pub fn directory_page<S: FencedMft<Position = P>>(
        &self,
        source: &S,
        id: u64,
        cursor: Option<&DirectoryCursor<P>>,
        max_work: usize,
        max_children: usize,
        cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<DirectoryPage<P>> {
        let directory = self.lookup_directory(source, id)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "MFT directory identity expired")
        })?;
        let page = children(
            source,
            directory.reference,
            &directory.path,
            cursor,
            max_work,
            max_children,
            cancelled,
        )?;
        if page.checkpoint != self.checkpoint {
            if let Some(next) = &page.next {
                source.release_position(&next.next);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT traversal changed during directory query",
            ));
        }
        Ok(page)
    }

    /// Read verified metadata for a directory page and register child
    /// directories so that clients can navigate to them by ID.
    #[expect(
        clippy::too_many_arguments,
        reason = "source, paging limits and cancellation are independent"
    )]
    pub fn observed_directory_page<S: MetadataSource<Position = P>>(
        &mut self,
        source: &S,
        identities: &mut IdentityCache,
        id: u64,
        cursor: Option<&DirectoryCursor<P>>,
        max_work: usize,
        max_children: usize,
        mut cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<ObservedDirectoryPage<P>> {
        let mut pending_position = None;
        let result = (|| {
            let parent = self.lookup_directory(source, id)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "MFT directory identity expired")
            })?;
            if !(1..=MAX_CHILDREN).contains(&max_children) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid MFT query bounds",
                ));
            }
            let path_cost = parent
                .path
                .as_os_str()
                .len()
                .saturating_add(MAX_NAME_BYTES)
                .saturating_add(1)
                .saturating_mul(4);
            let limit = max_children.min((MAX_BATCH_PATH_BYTES / path_cost).max(1));
            let page = self.directory_page(source, id, cursor, max_work, limit, &mut cancelled)?;
            pending_position = page.next.as_ref().map(|next| next.next.clone());
            let mut entries = Vec::with_capacity(page.children.len());
            let mut directories = Vec::new();
            for child in page.children {
                if cancelled().is_break() {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                if internal_child(&parent.path, &child.name) {
                    continue;
                }
                let link = LinkIdentity {
                    parent: parent.reference,
                    reference: child.reference,
                    name: child.name,
                };
                let item = observation(source, &self.checkpoint, &parent.path, &link)?;
                if (item.kind == crate::snapshot::EntryKind::Directory) != child.directory {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "MFT directory type changed",
                    ));
                }
                let child_id = if child.directory {
                    match self.frontier.lookup_reference(child.reference)? {
                        Some(existing) if existing.path == item.path => existing.id,
                        Some(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "MFT directory identity changed",
                            ));
                        }
                        None => {
                            let child_id = identities.intern(&self.checkpoint, link.clone())?;
                            directories.push(DirectoryNode {
                                reference: child.reference,
                                id: child_id,
                                path: item.path.clone(),
                            });
                            child_id
                        }
                    }
                } else {
                    identities.intern(&self.checkpoint, link.clone())?
                };
                entries.push(ObservedLink {
                    id: child_id,
                    parent_id: id,
                    link,
                    observation: item,
                });
            }
            if source.checkpoint()? != self.checkpoint {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT changed during directory query",
                ));
            }
            for directory in directories {
                self.frontier.enqueue(directory)?;
            }
            if source.checkpoint()? != self.checkpoint {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT changed during directory query",
                ));
            }
            Ok(ObservedDirectoryPage {
                entries,
                next: page.next,
            })
        })();
        if result.is_err()
            && let Some(position) = pending_position.as_ref()
        {
            source.release_position(position);
        }
        if result
            .as_ref()
            .is_err_and(|error| !stream_capacity_error(error))
        {
            self.failed = true;
        }
        result
    }

    /// Advance a traversal and update its provisional directory totals before
    /// returning any of the batch to a caller.
    pub fn next_batch_with_totals<S: MetadataSource<Position = P>>(
        &mut self,
        source: &S,
        identities: &mut IdentityCache,
        totals: &mut ProvisionalTotals,
        max_work: usize,
        max_children: usize,
        mut cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<ObservedLink>>> {
        if totals.failed || totals.checkpoint != self.checkpoint {
            totals.failed = true;
            self.failed = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT aggregate checkpoint changed",
            ));
        }
        let result = self.next_batch(source, identities, max_work, max_children, &mut cancelled);
        match result {
            Ok(Some(batch)) => {
                if cancelled().is_break() {
                    totals.failed = true;
                    self.failed = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if let Err(error) = totals.store.batch("BEGIN") {
                    totals.failed = true;
                    self.failed = true;
                    return Err(error);
                }
                for item in &batch {
                    if cancelled().is_break() {
                        let _ = totals.store.batch("ROLLBACK");
                        totals.failed = true;
                        self.failed = true;
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    if let Err(error) = totals.apply(totals.next_sequence, item) {
                        let _ = totals.store.batch("ROLLBACK");
                        self.failed = true;
                        return Err(error);
                    }
                }
                // Applying a large batch to the aggregate can take long enough
                // for the watched source to change after next_batch's last
                // check. Never publish those observations under the old fence.
                let checkpoint = source.checkpoint();
                if !matches!(&checkpoint, Ok(current) if *current == self.checkpoint) {
                    let _ = totals.store.batch("ROLLBACK");
                    totals.failed = true;
                    self.failed = true;
                    return Err(checkpoint.err().unwrap_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "MFT changed while applying aggregate batch",
                        )
                    }));
                }
                if cancelled().is_break() {
                    let _ = totals.store.batch("ROLLBACK");
                    totals.failed = true;
                    self.failed = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if let Err(error) = totals.store.batch("COMMIT") {
                    let _ = totals.store.batch("ROLLBACK");
                    totals.failed = true;
                    self.failed = true;
                    return Err(error);
                }
                if cancelled().is_break() {
                    totals.failed = true;
                    self.failed = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let checkpoint = source.checkpoint();
                if !matches!(&checkpoint, Ok(current) if *current == self.checkpoint) {
                    totals.failed = true;
                    self.failed = true;
                    return Err(checkpoint.err().unwrap_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "MFT changed while applying aggregate batch",
                        )
                    }));
                }
                Ok(Some(batch))
            }
            Ok(None) if cancelled().is_break() => {
                totals.failed = true;
                self.failed = true;
                Err(io::ErrorKind::Interrupted.into())
            }
            Ok(None) => Ok(None),
            Err(error) => {
                totals.failed = true;
                Err(error)
            }
        }
    }

    /// Returns the next bounded batch; `None` means the frontier is empty.
    /// The caller must still label these observations partial unless its
    /// provider establishes complete names, coverage and continuity.
    pub fn next_batch<S: MetadataSource<Position = P>>(
        &mut self,
        source: &S,
        identities: &mut IdentityCache,
        max_work: usize,
        max_children: usize,
        mut cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<ObservedLink>>> {
        if self.failed {
            return Err(io::Error::other("MFT traversal must be restarted"));
        }
        let mut pending_position = None;
        let result = (|| {
            if source.checkpoint()? != self.checkpoint {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT traversal checkpoint is stale",
                ));
            }
            if self.current.is_none() {
                self.current = self.frontier.dequeue()?.map(|directory| (directory, None));
            }
            let Some((parent, cursor)) = &self.current else {
                return Ok(None);
            };
            if !(1..=MAX_CHILDREN).contains(&max_children) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid MFT query bounds",
                ));
            }
            // Directory observations may retain several copies of their native
            // path in the result and frontier. Limit that payload independently
            // of the item count, including for unusually long parent paths.
            let path_cost = parent
                .path
                .as_os_str()
                .len()
                .saturating_add(MAX_NAME_BYTES)
                .saturating_add(1)
                .saturating_mul(4);
            let page_children = max_children.min((MAX_BATCH_PATH_BYTES / path_cost).max(1));
            let page = children(
                source,
                parent.reference,
                &parent.path,
                cursor.as_ref(),
                max_work,
                page_children,
                &mut cancelled,
            )?;
            pending_position = page.next.as_ref().map(|next| next.next.clone());
            if page.checkpoint != self.checkpoint {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT traversal checkpoint changed",
                ));
            }
            let mut observations = Vec::with_capacity(page.children.len());
            let mut directories = Vec::new();
            for child in page.children {
                if cancelled().is_break() {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                if internal_child(&parent.path, &child.name) {
                    continue;
                }
                let link = LinkIdentity {
                    parent: parent.reference,
                    reference: child.reference,
                    name: child.name,
                };
                let item = observation(source, &self.checkpoint, &parent.path, &link)?;
                if (item.kind == crate::snapshot::EntryKind::Directory) != child.directory {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "MFT directory type changed",
                    ));
                }
                let id = if child.directory {
                    match self.frontier.lookup_reference(child.reference)? {
                        Some(existing) if existing.path == item.path => existing.id,
                        Some(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "MFT directory identity changed",
                            ));
                        }
                        None => {
                            let id = identities.intern(&self.checkpoint, link.clone())?;
                            directories.push(DirectoryNode {
                                reference: child.reference,
                                id,
                                path: item.path.clone(),
                            });
                            id
                        }
                    }
                } else {
                    identities.intern(&self.checkpoint, link.clone())?
                };
                observations.push(ObservedLink {
                    id,
                    parent_id: parent.id,
                    link,
                    observation: item,
                });
            }
            if source.checkpoint()? != self.checkpoint {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT changed during traversal",
                ));
            }
            for directory in directories {
                self.frontier.enqueue(directory)?;
            }
            if source.checkpoint()? != self.checkpoint {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT changed during traversal",
                ));
            }
            if let Some(next) = page.next {
                source.protect_position(&next.next)?;
                self.current.as_mut().expect("current directory").1 = Some(next);
            } else {
                self.current = None;
            }
            Ok(Some(observations))
        })();
        if result.is_err() {
            if let Some(position) = pending_position.as_ref() {
                source.release_position(position);
            }
            if let Some((_, Some(cursor))) = &self.current {
                source.release_position(&cursor.next);
            }
            self.failed = true;
        }
        result
    }
}

/// One generation of direct-MFT queries and incremental traversal. All state is
/// process-local; no file observations are written to a persistent index.
pub struct QuerySession<S: MetadataSource, Q: DirectoryFrontier> {
    source: std::rc::Rc<S>,
    traversal: Traversal<S::Position, Q>,
    identities: IdentityCache,
    totals: ProvisionalTotals,
    hardlinks: super::direct_traversal_stage::DirectTraversalStage,
    _hardlink_directory: crate::index::preview::PreviewDirectory,
    scan_exhausted: bool,
    cursors: CursorStore<S::Position>,
    refresh: Option<DirectFileRefresh<S, std::rc::Rc<S>>>,
    file_batch: Option<StagedFileBatch>,
    ready_file_updates: VecDeque<crate::index::IndexedEntry>,
    ready_file_guard: Option<Box<dyn Fn() -> io::Result<()>>>,
    traversal_complete: bool,
    update_gate: crate::flow::TimedGate,
    storage_failure: Option<String>,
}

fn hardlink_stage_error(error: super::Error) -> io::Error {
    match error {
        super::Error::Transport(error) => error,
        other => io::Error::other(other.to_string()),
    }
}

/// A fenced source must prove the interval independently. An observed source
/// only checks for notifications during the pass and remains provisional;
/// notifications cannot prove that every change was observed. Neither mode
/// publishes staged observations before the directory pass completes.
struct StagedFileBatch {
    guard: Box<dyn Fn() -> io::Result<()>>,
    allow_observed: bool,
    expected: HashMap<LinkIdentity, ObservedLink>,
    staged: Vec<ObservedLink>,
    directories: VecDeque<u64>,
    current: Option<u64>,
    replacements: Vec<(u64, DirectFileTotals)>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct QueryPage {
    pub entries: Vec<crate::index::IndexedEntry>,
    pub next: Option<String>,
}

/// The direct-MFT API uses opaque cursors and explicitly provisional results.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectDirectoryRequest {
    #[serde(with = "crate::api::codec::path")]
    pub root: PathBuf,
    pub instance: Option<String>,
    pub directory: Option<crate::snapshot::EntryId>,
    pub cursor: Option<String>,
    pub limit: u32,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct DirectDirectoryReply {
    pub instance: String,
    pub provisional: bool,
    pub page: QueryPage,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectVerifyRequest {
    #[serde(with = "crate::api::codec::path")]
    pub root: PathBuf,
    pub instance: String,
}

/// Stream scope plus an optional single-use reservation for a fresh restart.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectStreamRequest {
    #[serde(with = "crate::api::codec::path")]
    pub root: PathBuf,
    pub instance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_ticket: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectVerifyReply {
    pub instance: String,
}

/// A restart ticket identifies a request, not an indexed revision.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectRestartTicket {
    pub id: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DirectRestartState {
    Pending,
    Ready { instance: String },
    Failed { message: String },
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DirectRestartStatus {
    #[serde(with = "crate::api::codec::path")]
    pub root: PathBuf,
    pub previous: String,
    #[serde(flatten)]
    pub state: DirectRestartState,
}

/// A configured process-local direct-MFT query scope.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct DirectRoot {
    #[serde(with = "crate::api::codec::path")]
    pub root: PathBuf,
    pub instance: String,
    pub provisional: bool,
    #[serde(default)]
    pub startup: DirectStartupStatus,
}

/// Progress counts NTFS index entries checked during root verification, not
/// files discovered. A total is unavailable until verification completes.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DirectStartupStatus {
    pub phase: DirectStartupPhase,
    pub entries_inspected: u64,
    #[serde(default)]
    pub continuity: DirectContinuity,
    /// A started source is withholding data until its change batch is due.
    #[serde(default)]
    pub waiting_for_changes: bool,
}

impl DirectStartupStatus {
    pub(super) fn restart_admissible(&self) -> bool {
        (self.phase == DirectStartupPhase::Ready && !self.waiting_for_changes)
            || (self.phase == DirectStartupPhase::Starting && self.waiting_for_changes)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectStartupPhase {
    Starting,
    #[default]
    Ready,
    Failed,
    Stopped,
}

const DIRECT_STARTING: u8 = 0;
const DIRECT_READY: u8 = 1;
const DIRECT_FAILED: u8 = 2;
const DIRECT_STOPPED: u8 = 3;
const DIRECT_WAITING: u8 = 4;
const CONTINUITY_FENCED: u8 = 1;
const CONTINUITY_OBSERVED: u8 = 2;

#[cfg(any(windows, test))]
fn estimated_direct_rate(configured: u32, enabled: bool, volume_root: bool, slots: u64) -> u32 {
    if enabled && volume_root && slots > 0 {
        crate::daemon::initial_rate_for_slots(slots).get()
    } else {
        configured
    }
}

struct DirectStartupState {
    phase: std::sync::atomic::AtomicU8,
    entries_inspected: std::sync::atomic::AtomicU64,
    continuity: std::sync::atomic::AtomicU8,
    scan_rate: std::sync::atomic::AtomicU32,
    traversal_finished: std::sync::atomic::AtomicBool,
    migration_incomplete: std::sync::atomic::AtomicBool,
    change_observed: std::sync::Arc<std::sync::atomic::AtomicU8>,
    pending_changes:
        std::sync::Mutex<Option<std::sync::Arc<super::direct_changes::PendingChanges>>>,
    priority_hints: std::sync::Mutex<Option<super::direct_changes::ChangeHints>>,
    continuous_hints:
        std::sync::Mutex<Option<std::sync::Arc<super::direct_changes::ContinuousHints>>>,
    retirement_fence:
        std::sync::Mutex<Option<(super::direct_changes::ProvisionalChangeSignal, u64)>>,
    retired_directories: std::sync::Mutex<Option<RetiredDirectories>>,
}

/// Temporary directory identities only. Entry IDs belong to the retired
/// generation and must never be published by a replacement worker.
pub(super) struct RetiredDirectories {
    checkpoint: Checkpoint,
    frontier: TemporaryFrontier,
}

fn revalidate_retired_directories<S: FencedMft>(
    retired: RetiredDirectories,
    source: &S,
    root: &Path,
    changed_paths: Option<&[PathBuf]>,
) -> io::Result<Vec<DirectoryNode>> {
    let checkpoint = source.checkpoint()?;
    if checkpoint.volume != retired.checkpoint.volume
        || checkpoint.journal != retired.checkpoint.journal
    {
        return Err(io::Error::other("MFT volume or journal changed"));
    }
    let paths = changed_paths.ok_or_else(|| io::Error::other("MFT change hints are incomplete"))?;
    let previous = Traversal::<S::Position, _> {
        checkpoint,
        frontier: retired.frontier,
        current: None,
        failed: false,
    };
    previous.changed_directories(source, root, paths)
}

fn retain_completed_directories<S: MetadataSource>(
    query: QuerySession<S, TemporaryFrontier>,
    startup: &DirectStartupState,
) {
    if startup
        .traversal_finished
        .load(std::sync::atomic::Ordering::Acquire)
        && query.traversal.checkpoint.continuity == DirectContinuity::Observed
    {
        let Traversal {
            checkpoint,
            frontier,
            ..
        } = query.traversal;
        if let Ok(mut retired) = startup.retired_directories.lock() {
            *retired = Some(RetiredDirectories {
                checkpoint,
                frontier,
            });
        }
    }
}

struct DirectStartupCompletion {
    startup: std::sync::Arc<DirectStartupState>,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    succeeded: bool,
}

impl Drop for DirectStartupCompletion {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        let terminal = if self.succeeded {
            DIRECT_STOPPED
        } else {
            DIRECT_FAILED
        };
        let _ = self
            .startup
            .phase
            .try_update(Ordering::AcqRel, Ordering::Acquire, |phase| {
                (phase != DIRECT_STOPPED).then_some(terminal)
            });
    }
}

/// A direct query source may live on its own worker thread; raw volume handles
/// need not be shared across async request handlers. Implementations must keep
/// returned pages bounded and invalidate them on generation changes.
pub trait DirectQuery {
    /// Check that the established scope and continuity evidence still hold.
    /// Unimplemented backends fail closed rather than claiming freshness.
    fn verify(&self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "direct MFT verification unavailable",
        ))
    }
    fn page(
        &mut self,
        directory_id: u64,
        continuation: Option<&str>,
        max_work: usize,
        max_children: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<QueryPage>;
    fn scan_next(
        &mut self,
        max_work: usize,
        max_children: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>>;
    /// Poll a completed discovery for later provisional observations.
    /// Sources without a follow feed remain idle and retain normal verification.
    fn follow_next(
        &mut self,
        _limit: usize,
        _cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        Ok(None)
    }
    fn lookup(&self, id: u64) -> io::Result<crate::scan::Observation>;
    fn take_directory_updates(&mut self, limit: usize) -> io::Result<Vec<DirectoryProgress>>;
}

impl<S: MetadataSource, Q: DirectoryFrontier> QuerySession<S, Q> {
    fn ensure_active(&self) -> io::Result<()> {
        if let Some(message) = &self.storage_failure {
            return Err(io::Error::new(io::ErrorKind::StorageFull, message.clone()));
        }
        if self.totals.failed || self.traversal.failed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT query generation must be restarted",
            ));
        }
        if let Some(proof) = &self.ready_file_guard {
            proof()?;
        }
        Ok(())
    }

    fn ensure_consistent(&self) -> io::Result<()> {
        self.ensure_active()?;
        if self.file_batch.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "MFT change batch is in progress",
            ));
        }
        Ok(())
    }

    pub fn new(
        source: S,
        root: DirectoryNode,
        frontier: Q,
        _max_directories: usize,
    ) -> io::Result<Self> {
        let checkpoint = source.checkpoint()?;
        if checkpoint.continuity == DirectContinuity::Unknown {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "direct MFT continuity is unknown",
            ));
        }
        source.authorize_directory(root.reference, &root.path)?;
        if source.checkpoint()? != checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT changed while opening query session",
            ));
        }
        let mut update_gate = crate::flow::TimedGate::new(
            std::time::Duration::from_millis(500),
            std::time::Instant::now(),
        );
        update_gate.changed();
        let hardlink_directory = crate::index::preview::PreviewDirectory::create(None)?;
        let hardlinks = super::direct_traversal_stage::DirectTraversalStage::new(
            crate::snapshot::EntryId(root.id),
            &root.path,
            hardlink_directory.path(),
        )
        .map_err(hardlink_stage_error)?;
        Ok(Self {
            traversal: Traversal::new(checkpoint.clone(), root, frontier)?,
            identities: IdentityCache::temporary(checkpoint.clone())?,
            totals: ProvisionalTotals::temporary(checkpoint.clone())?,
            hardlinks,
            _hardlink_directory: hardlink_directory,
            scan_exhausted: false,
            cursors: CursorStore::new(checkpoint, 1024)?,
            refresh: None,
            file_batch: None,
            ready_file_updates: VecDeque::new(),
            ready_file_guard: None,
            traversal_complete: false,
            update_gate,
            storage_failure: None,
            source: std::rc::Rc::new(source),
        })
    }

    /// Advance the scan by one bounded batch and update provisional totals.
    pub fn scan_next(
        &mut self,
        max_work: usize,
        max_children: usize,
        mut cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        self.ensure_consistent()?;
        if self.scan_exhausted {
            let result = (|| {
                check_request_cancelled(&mut cancelled)?;
                if self.source.checkpoint()? != self.traversal.checkpoint {
                    return Err(io::Error::other("MFT changed during hard-link settlement"));
                }
                let charges = self
                    .hardlinks
                    .pending_hardlinks(512)
                    .map_err(hardlink_stage_error)?;
                if charges.is_empty() {
                    check_request_cancelled(&mut cancelled)?;
                    if self.source.checkpoint()? != self.traversal.checkpoint {
                        return Err(io::Error::other(
                            "MFT changed while finishing hard-link settlement",
                        ));
                    }
                    self.traversal_complete = true;
                    return Ok(None);
                }
                self.totals
                    .settle_hardlinks(&*self.source, &charges, true, &mut cancelled)?;
                self.hardlinks
                    .mark_hardlinks_settled(&charges)
                    .map_err(hardlink_stage_error)?;
                check_request_cancelled(&mut cancelled)?;
                if self.source.checkpoint()? != self.traversal.checkpoint {
                    return Err(io::Error::other("MFT changed during hard-link settlement"));
                }
                self.update_gate.changed();
                Ok(Some(Vec::new()))
            })();
            if let Err(error) = &result {
                if error.kind() == io::ErrorKind::StorageFull {
                    self.storage_failure = Some(error.to_string());
                }
                self.totals.failed = true;
                self.traversal.failed = true;
            }
            return result;
        }
        let result = self.traversal.next_batch_with_totals(
            &*self.source,
            &mut self.identities,
            &mut self.totals,
            max_work,
            max_children,
            &mut cancelled,
        );
        if let Err(error) = &result
            && error.kind() == io::ErrorKind::StorageFull
        {
            self.storage_failure = Some(error.to_string());
        }
        let batch = result?;
        if batch.is_none() {
            self.scan_exhausted = true;
            return self.scan_next(max_work, max_children, cancelled);
        }
        if batch.as_ref().is_some_and(|entries| !entries.is_empty()) {
            self.update_gate.changed();
        }
        let batch = batch.map(|entries| {
            entries
                .into_iter()
                .map(ObservedLink::into_provisional_indexed)
                .collect::<Vec<_>>()
        });
        if let Some(entries) = &batch {
            for chunk in entries.chunks(super::MAX_QUERY_PAGE as usize) {
                if cancelled().is_break() {
                    self.totals.failed = true;
                    self.traversal.failed = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if let Some(first) = chunk.first()
                    && let Err(error) = self.hardlinks.append(
                        first.entry.parent.expect("scan entries have a parent"),
                        chunk,
                        0,
                    )
                {
                    self.totals.failed = true;
                    self.traversal.failed = true;
                    let error = hardlink_stage_error(error);
                    if error.kind() == io::ErrorKind::StorageFull {
                        self.storage_failure = Some(error.to_string());
                    }
                    return Err(error);
                }
            }
            if !matches!(self.source.checkpoint(), Ok(checkpoint) if checkpoint == self.traversal.checkpoint)
            {
                self.totals.failed = true;
                self.traversal.failed = true;
                return Err(io::Error::other("MFT changed while staging hard links"));
            }
        }
        Ok(batch)
    }

    /// Read one page for a discovered directory using an opaque continuation.
    pub fn page(
        &mut self,
        directory_id: u64,
        continuation: Option<&str>,
        max_work: usize,
        max_children: usize,
        cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<QueryPage> {
        self.ensure_consistent()?;
        let mut pending_position = None;
        let mut pending_token = None;
        let mut hardlink_mismatch = false;
        let result = (|| {
            let cursor = continuation
                .map(|token| self.cursors.resolve(&*self.source, token))
                .transpose()?;
            let page = self.traversal.observed_directory_page(
                &*self.source,
                &mut self.identities,
                directory_id,
                cursor.as_ref(),
                max_work,
                max_children,
                cancelled,
            )?;
            let (mut entries, next) = page.into_provisional_entries();
            pending_position = next.as_ref().map(|cursor| cursor.next.clone());
            for entry in &mut entries {
                if self.traversal_complete
                    && let Err(error) = self.hardlinks.verify_previous_hardlink(&entry.entry)
                {
                    hardlink_mismatch = matches!(error, super::Error::DirectResnapshot);
                    return Err(hardlink_stage_error(error));
                }
                if entry.entry.kind == crate::snapshot::EntryKind::Directory
                    && self.totals.get(&*self.source, entry.entry.id.0)?.is_some()
                {
                    self.totals.annotate_directory(&*self.source, entry)?;
                } else if self.traversal_complete
                    && entry.entry.kind == crate::snapshot::EntryKind::File
                    && let Some(object) = entry.entry.object
                    && let Some(owner) = self
                        .hardlinks
                        .hardlink_owner(object)
                        .map_err(hardlink_stage_error)?
                {
                    if let Err(error) = self.hardlinks.verify_link_entry(&entry.entry) {
                        hardlink_mismatch = matches!(error, super::Error::DirectResnapshot);
                        return Err(hardlink_stage_error(error));
                    }
                    if entry.links == Some(1)
                        || (owner.links.is_some() && owner.links != entry.links)
                        || (owner.consistent && entry.entry.observed_bytes != owner.bytes)
                    {
                        hardlink_mismatch = true;
                        return Err(io::Error::other("MFT hard-link metadata changed"));
                    }
                    if owner.consistent && entry.entry.path == owner.path {
                        let partial = |value| match value {
                            crate::snapshot::Bytes::Known(n)
                            | crate::snapshot::Bytes::Partial(n) => {
                                crate::snapshot::Bytes::Partial(n)
                            }
                            crate::snapshot::Bytes::Unknown => crate::snapshot::Bytes::Unknown,
                        };
                        entry.entry.subtree_bytes = crate::snapshot::ByteSizes {
                            apparent: partial(owner.bytes.apparent),
                            allocated: partial(owner.bytes.allocated),
                        };
                    }
                }
            }
            let next = next.map(|cursor| self.cursors.insert(cursor)).transpose()?;
            pending_token = next.clone();
            if self.source.checkpoint()? != self.traversal.checkpoint {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT changed while preparing query page",
                ));
            }
            Ok(QueryPage { entries, next })
        })();
        if result.is_err() {
            if let Some(position) = pending_position.as_ref() {
                self.source.release_position(position);
            }
            if let Some(token) = pending_token.as_deref() {
                self.cursors.discard(token);
            }
            if hardlink_mismatch {
                self.totals.failed = true;
                self.traversal.failed = true;
            }
        }
        if let Err(error) = &result
            && error.kind() == io::ErrorKind::StorageFull
        {
            self.storage_failure = Some(error.to_string());
        }
        result
    }

    pub fn lookup(&self, id: u64) -> io::Result<crate::scan::Observation> {
        self.ensure_consistent()?;
        self.traversal
            .lookup_entry(&*self.source, &self.identities, id)
    }

    /// Start re-enumerating a discovered directory without monopolizing the
    /// worker. These pages are staging data only: publication still requires
    /// an independent proof covering the entire change interval.
    #[allow(dead_code)]
    fn begin_fenced_directory_refresh(&mut self, id: u64) -> io::Result<()> {
        self.begin_directory_refresh_checked(id, false)
    }

    fn begin_directory_refresh_checked(&mut self, id: u64, allow_observed: bool) -> io::Result<()> {
        self.ensure_active()?;
        if !self.traversal_complete || self.refresh.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "MFT refresh is not available",
            ));
        }
        let directory = self
            .traversal
            .lookup_directory(&*self.source, id)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "MFT refresh directory not found")
            })?;
        let expected = self
            .totals
            .store
            .get(id)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT refresh aggregate not found",
                )
            })?
            .direct_directories;
        self.refresh = Some(DirectFileRefresh::new_checked(
            self.source.clone(),
            self.traversal.checkpoint.clone(),
            directory,
            expected,
            allow_observed,
        )?);
        Ok(())
    }

    /// Pages remain staged until the last page and the caller's continuity
    /// checks succeed. A failed pass invalidates the view.
    #[allow(dead_code)]
    fn step_fenced_directory_refresh(
        &mut self,
        max_work: usize,
        max_children: usize,
        cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<DirectFilePage> {
        self.ensure_active()?;
        let refresh = self
            .refresh
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "MFT refresh is not active"))?;
        let result = refresh.step_page(&self.traversal.frontier, max_work, max_children, cancelled);
        if matches!(
            &result,
            Err(_)
                | Ok(DirectFilePage {
                    totals: Some(_),
                    ..
                })
        ) {
            self.refresh = None;
        }
        if result.is_err() {
            self.traversal.failed = true;
            self.totals.failed = true;
        }
        result
    }

    /// The proof must remain valid through every step and cover the entire
    /// interval since this generation's previous published state. The native
    /// observed watcher cannot provide it.
    #[allow(dead_code)]
    fn begin_fenced_file_batch(
        &mut self,
        root: &Path,
        hints: &super::direct_changes::ChangeHints,
        proof: Box<dyn Fn() -> io::Result<()>>,
    ) -> io::Result<()> {
        self.begin_file_batch_checked(root, hints, proof, false)
    }

    fn begin_file_batch_checked(
        &mut self,
        root: &Path,
        hints: &super::direct_changes::ChangeHints,
        proof: Box<dyn Fn() -> io::Result<()>>,
        allow_observed: bool,
    ) -> io::Result<()> {
        self.ensure_consistent()?;
        if let Some(previous) = &self.ready_file_guard {
            previous()?;
        }
        if !self.traversal_complete || self.refresh.is_some() || !self.ready_file_updates.is_empty()
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "MFT file batch is not available",
            ));
        }
        proof()?;
        let paths: Vec<_> = hints.paths.iter().cloned().collect();
        let observations = self.traversal.resolve_known_file_updates_checked(
            &*self.source,
            &self.identities,
            root,
            hints,
            &paths,
            allow_observed,
            || ControlFlow::Continue(()),
        )?;
        proof()?;
        let mut expected = HashMap::with_capacity(observations.len());
        let mut directories = std::collections::BTreeSet::new();
        for observation in observations {
            directories.insert(observation.parent_id);
            if expected
                .insert(observation.link.clone(), observation)
                .is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate MFT file update",
                ));
            }
        }
        self.file_batch = Some(StagedFileBatch {
            guard: proof,
            allow_observed,
            expected,
            staged: Vec::new(),
            directories: directories.into_iter().collect(),
            current: None,
            replacements: Vec::new(),
        });
        Ok(())
    }

    /// Advance one bounded directory page. Only the final call returns
    /// observations, after all directory totals have committed together.
    /// Observed batches remain provisional even when their checks succeed.
    #[allow(dead_code)]
    fn step_file_batch(
        &mut self,
        max_work: usize,
        max_children: usize,
        mut cancelled: impl FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        self.ensure_active()?;
        let mut batch = self.file_batch.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "MFT file batch is not active")
        })?;
        let result = (|| {
            check_request_cancelled(&mut cancelled)?;
            (batch.guard)()?;
            if batch.current.is_none() {
                let id = batch
                    .directories
                    .pop_front()
                    .ok_or_else(|| io::Error::other("MFT file batch has no directory"))?;
                self.begin_directory_refresh_checked(id, batch.allow_observed)?;
                batch.current = Some(id);
            }
            let page =
                self.step_fenced_directory_refresh(max_work, max_children, &mut cancelled)?;
            for item in page.observations {
                check_request_cancelled(&mut cancelled)?;
                if item.observation.kind == crate::snapshot::EntryKind::File
                    && item.observation.links != Some(1)
                {
                    return Err(io::Error::other(
                        "MFT hard-link directory needs a full traversal",
                    ));
                }
                if let Some(mut expected) = batch.expected.remove(&item.link) {
                    let old = &expected.observation;
                    let new = &item.observation;
                    if old.path != new.path
                        || old.kind != new.kind
                        || old.object != new.object
                        || old.links != new.links
                        || old.bytes != new.bytes
                        || old.modified_at != new.modified_at
                        || old.created_at != new.created_at
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "MFT file changed during refresh",
                        ));
                    }
                    expected.observation = item.observation;
                    batch.staged.push(expected);
                }
            }
            (batch.guard)()?;
            if let Some(totals) = page.totals {
                batch
                    .replacements
                    .push((batch.current.take().expect("active directory"), totals));
            }
            if batch.current.is_some() || !batch.directories.is_empty() {
                return Ok(None);
            }
            if !batch.expected.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT changed file disappeared",
                ));
            }
            self.totals.replace_direct_files_checked(
                &*self.source,
                &batch.replacements,
                batch.allow_observed,
                &mut cancelled,
            )?;
            check_request_cancelled(&mut cancelled)?;
            (batch.guard)()?;
            if self.source.checkpoint()? != self.traversal.checkpoint {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MFT changed during file batch",
                ));
            }
            self.update_gate.changed();
            Ok(Some(
                batch
                    .staged
                    .drain(..)
                    .map(ObservedLink::into_provisional_indexed)
                    .collect(),
            ))
        })();
        if let Err(error) = &result
            && error.kind() == io::ErrorKind::StorageFull
        {
            self.storage_failure = Some(error.to_string());
        }
        match &result {
            Ok(None) => self.file_batch = Some(batch),
            Ok(Some(_)) => self.ready_file_guard = Some(batch.guard),
            Err(_) => {
                self.refresh = None;
                self.traversal.failed = true;
                self.totals.failed = true;
            }
        }
        result
    }

    pub fn take_directory_updates(&mut self, limit: usize) -> io::Result<Vec<DirectoryProgress>> {
        self.take_directory_updates_at(limit, std::time::Instant::now())
    }

    fn take_directory_updates_at(
        &mut self,
        limit: usize,
        now: std::time::Instant,
    ) -> io::Result<Vec<DirectoryProgress>> {
        self.ensure_consistent()?;
        if !(1..=MAX_CHILDREN).contains(&limit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT aggregate update limit",
            ));
        }
        if self.totals.failed || self.source.checkpoint()? != self.traversal.checkpoint {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT aggregate is stale",
            ));
        }
        if !self.update_gate.take_ready(now) {
            if self.update_gate.delay(now).is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "MFT directory updates are throttled",
                ));
            }
            return Ok(Vec::new());
        }
        let result = self.totals.drain_updates(&*self.source, limit);
        if let Err(error) = &result
            && error.kind() == io::ErrorKind::StorageFull
        {
            self.storage_failure = Some(error.to_string());
        }
        let updates = result?;
        let pending = self.totals.store.has_pending();
        if let Err(error) = &pending
            && error.kind() == io::ErrorKind::StorageFull
        {
            self.storage_failure = Some(error.to_string());
        }
        if pending? {
            self.update_gate.changed();
        }
        Ok(updates)
    }
}

impl<S: MetadataSource, Q: DirectoryFrontier> DirectQuery for QuerySession<S, Q> {
    fn verify(&self) -> io::Result<()> {
        self.ensure_active()?;
        if let Some(batch) = &self.file_batch {
            (batch.guard)()?;
        }
        self.traversal
            .lookup_directory(&*self.source, 1)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "direct MFT root unavailable")
            })?;
        Ok(())
    }
    fn page(
        &mut self,
        directory_id: u64,
        continuation: Option<&str>,
        max_work: usize,
        max_children: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<QueryPage> {
        QuerySession::page(
            self,
            directory_id,
            continuation,
            max_work,
            max_children,
            cancelled,
        )
    }
    fn scan_next(
        &mut self,
        max_work: usize,
        max_children: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        QuerySession::scan_next(self, max_work, max_children, cancelled)
    }
    fn follow_next(
        &mut self,
        limit: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        if !(1..=MAX_CHILDREN).contains(&limit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid MFT follow limit",
            ));
        }
        self.ensure_active()?;
        if !self.ready_file_updates.is_empty() {
            DirectQuery::verify(self)?;
            return Ok(Some(
                self.ready_file_updates
                    .drain(..limit.min(self.ready_file_updates.len()))
                    .collect(),
            ));
        }
        if self.file_batch.is_none() {
            return Ok(None);
        }
        match self.step_file_batch(256, limit, cancelled)? {
            Some(entries) => {
                self.ready_file_updates.extend(entries);
                Ok(Some(
                    self.ready_file_updates
                        .drain(..limit.min(self.ready_file_updates.len()))
                        .collect(),
                ))
            }
            None => Err(io::ErrorKind::WouldBlock.into()),
        }
    }
    fn lookup(&self, id: u64) -> io::Result<crate::scan::Observation> {
        QuerySession::lookup(self, id)
    }
    fn take_directory_updates(&mut self, limit: usize) -> io::Result<Vec<DirectoryProgress>> {
        QuerySession::take_directory_updates(self, limit)
    }
}

/// Best-effort native watcher updates remain provisional. A changed or lost
/// watcher during a pass, an ambiguous event, or an unknown identity forces
/// the existing replacement traversal. Periodic reconciliation is still
/// required because notifications do not establish journal continuity.
struct ObservedFollow<S: MetadataSource, Q: DirectoryFrontier> {
    query: QuerySession<S, Q>,
    watch: std::sync::Arc<super::direct_changes::ContinuousHints>,
    signal: super::direct_changes::ProvisionalChangeSignal,
    baseline: std::rc::Rc<Cell<u64>>,
    changed: std::sync::Arc<std::sync::atomic::AtomicU8>,
    root: PathBuf,
}

impl<S: MetadataSource, Q: DirectoryFrontier> ObservedFollow<S, Q> {
    fn change_pending(&self) -> io::Result<bool> {
        Ok(self.signal.generation()? != self.baseline.get())
    }

    fn admit_change(&mut self) -> io::Result<()> {
        if !self.query.traversal_complete
            || self.query.file_batch.is_some()
            || !self.query.ready_file_updates.is_empty()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT changed during an active view",
            ));
        }
        let (signal, generation, hints) = self.watch.begin_batch()?;
        if generation <= self.baseline.get() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT watcher generation did not advance",
            ));
        }
        let hints = hints.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "MFT watcher batch was lost")
        })?;
        if !hints.file_updates_only || hints.paths.is_empty() || hints.paths.len() > MAX_CHILDREN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT watcher batch needs a full traversal",
            ));
        }
        signal.ensure_unchanged(generation)?;
        self.baseline.set(generation);
        // The previous observed baseline is expected to have changed. The
        // newly captured signal governs this still-provisional batch.
        self.query.ready_file_guard = None;
        self.query.begin_file_batch_checked(
            &self.root,
            &hints,
            Box::new(move || signal.ensure_unchanged(generation)),
            true,
        )
    }
}

impl<S: MetadataSource, Q: DirectoryFrontier> DirectQuery for ObservedFollow<S, Q> {
    fn verify(&self) -> io::Result<()> {
        if let Some(message) = &self.query.storage_failure {
            return Err(io::Error::new(io::ErrorKind::StorageFull, message.clone()));
        }
        if self.query.traversal.failed || self.query.totals.failed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT observed batch must be restarted",
            ));
        }
        let pending = match self.change_pending() {
            Ok(pending) => pending,
            Err(error) => {
                self.changed.store(2, std::sync::atomic::Ordering::Release);
                return Err(error);
            }
        };
        if pending {
            if self.query.traversal_complete
                && self.query.file_batch.is_none()
                && self.query.ready_file_updates.is_empty()
            {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let _ = self.changed.compare_exchange(
                0,
                1,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            );
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MFT changed during an active view",
            ));
        }
        DirectQuery::verify(&self.query)
    }
    fn page(
        &mut self,
        id: u64,
        cursor: Option<&str>,
        work: usize,
        limit: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<QueryPage> {
        self.verify()?;
        self.query.page(id, cursor, work, limit, cancelled)
    }
    fn scan_next(
        &mut self,
        work: usize,
        limit: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        self.query.scan_next(work, limit, cancelled)
    }
    fn follow_next(
        &mut self,
        limit: usize,
        cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        let pending = match self.change_pending() {
            Ok(pending) => pending,
            Err(error) => {
                self.changed.store(2, std::sync::atomic::Ordering::Release);
                self.query.traversal.failed = true;
                self.query.totals.failed = true;
                return Err(error);
            }
        };
        if pending && let Err(error) = self.admit_change() {
            let _ = self.changed.compare_exchange(
                0,
                1,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            );
            self.query.traversal.failed = true;
            self.query.totals.failed = true;
            if error.kind() == io::ErrorKind::StorageFull {
                self.query.storage_failure = Some(error.to_string());
            }
            return Err(if error.kind() == io::ErrorKind::WouldBlock {
                io::Error::new(io::ErrorKind::InvalidData, error)
            } else {
                error
            });
        }
        DirectQuery::follow_next(&mut self.query, limit, cancelled)
    }
    fn lookup(&self, id: u64) -> io::Result<crate::scan::Observation> {
        self.verify()?;
        self.query.lookup(id)
    }
    fn take_directory_updates(&mut self, limit: usize) -> io::Result<Vec<DirectoryProgress>> {
        self.verify()?;
        self.query.take_directory_updates(limit)
    }
}

/// Bounded requests sent to a worker that owns its raw MFT readers.
pub enum DirectRequest {
    Verify {
        reply: DirectReplySender<()>,
    },
    Page {
        directory_id: u64,
        continuation: Option<String>,
        max_work: usize,
        max_children: usize,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        reply: DirectReplySender<QueryPage>,
    },
    Scan {
        max_work: usize,
        max_children: usize,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        reply: DirectReplySender<Option<Vec<crate::index::IndexedEntry>>>,
    },
    Follow {
        limit: usize,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        reply: DirectReplySender<Option<Vec<crate::index::IndexedEntry>>>,
    },
    Updates {
        limit: usize,
        reply: DirectReplySender<Vec<DirectoryProgress>>,
    },
    Lookup {
        id: u64,
        reply: DirectReplySender<crate::scan::Observation>,
    },
}

/// Construct a bounded channel for one direct-query worker. Queue saturation
/// is reported to callers by `try_send` rather than accumulating requests.
#[derive(Clone)]
pub struct DirectRequestSender {
    sender: std::sync::mpsc::SyncSender<DirectRequest>,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    startup: std::sync::Arc<DirectStartupState>,
}

pub struct DirectRequests {
    receiver: std::sync::mpsc::Receiver<DirectRequest>,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    startup: std::sync::Arc<DirectStartupState>,
}

impl DirectRequests {
    pub fn try_recv(&self) -> Result<DirectRequest, std::sync::mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    fn mark_ready(&self) {
        use std::sync::atomic::Ordering;
        let _ = self.startup.phase.compare_exchange(
            DIRECT_STARTING,
            DIRECT_READY,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

impl DirectRequestSender {
    /// True only if the observed traversal did not encounter incomplete file
    /// metadata. This is not a continuity or complete-name guarantee.
    #[doc(hidden)]
    pub fn migration_metadata_complete(&self) -> bool {
        !self
            .startup
            .migration_incomplete
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn mark_migration_incomplete(&self) {
        self.startup
            .migration_incomplete
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Best-effort synchronous invalidation check for a retirement transaction.
    /// This detects observed changes only; it is not journal continuity proof.
    #[doc(hidden)]
    pub fn retirement_guard(&self) -> io::Result<std::sync::Arc<dyn Fn() -> bool + Send + Sync>> {
        let fence = self
            .startup
            .retirement_fence
            .lock()
            .map_err(|_| io::Error::other("direct MFT retirement fence unavailable"))?
            .clone();
        if self
            .startup
            .continuity
            .load(std::sync::atomic::Ordering::Acquire)
            == CONTINUITY_OBSERVED
            && fence.is_none()
        {
            return Err(io::Error::other("direct MFT retirement fence unavailable"));
        }
        let stopped = self.stopped.clone();
        let startup = self.startup.clone();
        Ok(std::sync::Arc::new(move || {
            use std::sync::atomic::Ordering;
            stopped.load(Ordering::Acquire)
                || startup.phase.load(Ordering::Acquire) != DIRECT_READY
                || startup.migration_incomplete.load(Ordering::Acquire)
                || fence
                    .as_ref()
                    .is_some_and(|(signal, baseline)| signal.ensure_unchanged(*baseline).is_err())
        }))
    }

    pub(super) fn continuous_hints(
        &self,
    ) -> io::Result<Option<std::sync::Arc<super::direct_changes::ContinuousHints>>> {
        self.startup
            .continuous_hints
            .lock()
            .map(|watch| watch.clone())
            .map_err(|_| io::Error::other("continuous MFT watch unavailable"))
    }

    #[cfg(test)]
    pub(super) fn set_test_continuous_hints(
        &self,
        watch: std::sync::Arc<super::direct_changes::ContinuousHints>,
    ) {
        *self.startup.continuous_hints.lock().unwrap() = Some(watch);
    }

    pub(super) fn mark_traversal_finished(&self) {
        self.startup
            .traversal_finished
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn traversal_finished(&self) -> bool {
        self.startup
            .traversal_finished
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn change_observed(&self) -> bool {
        self.startup
            .change_observed
            .load(std::sync::atomic::Ordering::Acquire)
            == 1
    }

    pub(super) fn change_watcher_failed(&self) -> bool {
        self.startup
            .change_observed
            .load(std::sync::atomic::Ordering::Acquire)
            == 2
            || self.startup.continuous_hints.lock().map_or(true, |watch| {
                watch
                    .as_ref()
                    .is_some_and(|watch| watch.signal().generation().is_err())
            })
    }

    pub(super) fn take_change_hints(&self) -> Option<super::direct_changes::ChangeHints> {
        self.startup.pending_changes.lock().ok()?.take()?.take()
    }

    pub(super) fn take_retired_directories(&self) -> Option<RetiredDirectories> {
        self.startup.retired_directories.lock().ok()?.take()
    }

    pub(super) fn mark_waiting_for_changes(&self) {
        self.startup
            .phase
            .store(DIRECT_WAITING, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(super) fn mark_test_change(&self) {
        self.startup
            .change_observed
            .store(1, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(super) fn mark_test_watcher_failure(&self) {
        self.startup
            .change_observed
            .store(2, std::sync::atomic::Ordering::Release);
    }

    /// A verified bridge source is provisional even if its remote endpoint
    /// advertises stronger continuity; transport alone does not prove it.
    pub(super) fn mark_proxy_observed(&self) {
        self.startup
            .continuity
            .store(CONTINUITY_OBSERVED, std::sync::atomic::Ordering::Release);
    }
    pub(super) fn same_worker(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.stopped, &other.stopped)
    }
    #[cfg(test)]
    pub(crate) fn mark_test_observed(&self) {
        self.startup
            .continuity
            .store(CONTINUITY_OBSERVED, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn mark_test_fenced(&self) {
        self.startup
            .continuity
            .store(CONTINUITY_FENCED, std::sync::atomic::Ordering::Release);
    }

    pub fn startup_status(&self) -> DirectStartupStatus {
        use std::sync::atomic::Ordering;
        let raw_phase = self.startup.phase.load(Ordering::Acquire);
        let phase = match raw_phase {
            DIRECT_STARTING => DirectStartupPhase::Starting,
            DIRECT_WAITING => DirectStartupPhase::Starting,
            DIRECT_READY => DirectStartupPhase::Ready,
            DIRECT_FAILED => DirectStartupPhase::Failed,
            _ => DirectStartupPhase::Stopped,
        };
        DirectStartupStatus {
            phase,
            entries_inspected: self.startup.entries_inspected.load(Ordering::Relaxed),
            waiting_for_changes: raw_phase == DIRECT_WAITING,
            continuity: match self.startup.continuity.load(Ordering::Acquire) {
                CONTINUITY_FENCED => DirectContinuity::Fenced,
                CONTINUITY_OBSERVED => DirectContinuity::Observed,
                _ => DirectContinuity::Unknown,
            },
        }
    }
    pub fn try_send(&self, request: DirectRequest) -> io::Result<()> {
        if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "direct MFT worker stopped",
            ));
        }
        let valid = match &request {
            DirectRequest::Verify { .. } => true,
            DirectRequest::Page {
                directory_id,
                continuation,
                max_work,
                max_children,
                ..
            } => {
                *directory_id != 0
                    && continuation.as_ref().is_none_or(|token| {
                        token.len() == 48 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                    && (1..=MAX_RECORDS).contains(max_work)
                    && (1..=MAX_CHILDREN).contains(max_children)
            }
            DirectRequest::Scan {
                max_work,
                max_children,
                ..
            } => (1..=MAX_RECORDS).contains(max_work) && (1..=MAX_CHILDREN).contains(max_children),
            DirectRequest::Updates { limit, .. } => (1..=MAX_CHILDREN).contains(limit),
            DirectRequest::Follow { limit, .. } => (1..=MAX_CHILDREN).contains(limit),
            DirectRequest::Lookup { id, .. } => *id != 0,
        };
        if !valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid direct MFT request",
            ));
        }
        match self
            .startup
            .phase
            .load(std::sync::atomic::Ordering::Acquire)
        {
            DIRECT_STARTING => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "direct MFT root is starting",
                ));
            }
            DIRECT_WAITING => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "direct MFT view changed; the next change batch is pending",
                ));
            }
            DIRECT_FAILED | DIRECT_STOPPED => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "direct MFT worker stopped",
                ));
            }
            _ => {}
        }
        self.sender.try_send(request).map_err(|error| match error {
            std::sync::mpsc::TrySendError::Full(_) => io::Error::new(
                io::ErrorKind::WouldBlock,
                "direct MFT request queue is full",
            ),
            std::sync::mpsc::TrySendError::Disconnected(_) => {
                io::Error::new(io::ErrorKind::BrokenPipe, "direct MFT worker stopped")
            }
        })
    }

    pub fn shutdown(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        self.startup
            .phase
            .store(DIRECT_STOPPED, std::sync::atomic::Ordering::Release);
    }

    pub async fn page(
        &self,
        directory_id: u64,
        continuation: Option<String>,
        max_work: usize,
        max_children: usize,
    ) -> io::Result<QueryPage> {
        let cancellation = DirectCancellation::new();
        let (reply, receiver) = direct_reply_channel();
        self.try_send(DirectRequest::Page {
            directory_id,
            continuation,
            max_work,
            max_children,
            cancelled: cancellation.0.clone(),
            reply,
        })?;
        wait_direct_reply(receiver).await
    }

    pub async fn verify(&self) -> io::Result<()> {
        let (reply, receiver) = direct_reply_channel();
        self.try_send(DirectRequest::Verify { reply })?;
        wait_direct_reply(receiver).await
    }

    pub async fn scan_next(
        &self,
        max_work: usize,
        max_children: usize,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        let cancellation = DirectCancellation::new();
        let (reply, receiver) = direct_reply_channel();
        self.try_send(DirectRequest::Scan {
            max_work,
            max_children,
            cancelled: cancellation.0.clone(),
            reply,
        })?;
        wait_direct_reply(receiver).await
    }

    pub async fn directory_updates(&self, limit: usize) -> io::Result<Vec<DirectoryProgress>> {
        let (reply, receiver) = direct_reply_channel();
        self.try_send(DirectRequest::Updates { limit, reply })?;
        wait_direct_reply(receiver).await
    }

    pub async fn follow_next(
        &self,
        limit: usize,
    ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
        let cancellation = DirectCancellation::new();
        let (reply, receiver) = direct_reply_channel();
        self.try_send(DirectRequest::Follow {
            limit,
            cancelled: cancellation.0.clone(),
            reply,
        })?;
        wait_direct_reply(receiver).await
    }

    pub async fn lookup(&self, id: u64) -> io::Result<crate::scan::Observation> {
        let (reply, receiver) = direct_reply_channel();
        self.try_send(DirectRequest::Lookup { id, reply })?;
        wait_direct_reply(receiver).await
    }
}

struct DirectCancellation(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl DirectCancellation {
    fn new() -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            false,
        )))
    }
}

impl Drop for DirectCancellation {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

async fn wait_direct_reply<T>(receiver: DirectReplyReceiver<T>) -> io::Result<T> {
    tokio::time::timeout(std::time::Duration::from_secs(30), receiver)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "direct MFT worker timed out"))?
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "direct MFT worker stopped"))?
}

pub fn direct_request_channel(
    capacity: usize,
) -> io::Result<(DirectRequestSender, DirectRequests)> {
    if !(1..=64).contains(&capacity) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid direct MFT request capacity",
        ));
    }
    let (sender, receiver) = std::sync::mpsc::sync_channel(capacity);
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let startup = std::sync::Arc::new(DirectStartupState {
        phase: std::sync::atomic::AtomicU8::new(DIRECT_READY),
        entries_inspected: std::sync::atomic::AtomicU64::new(0),
        continuity: std::sync::atomic::AtomicU8::new(0),
        scan_rate: std::sync::atomic::AtomicU32::new(0),
        traversal_finished: std::sync::atomic::AtomicBool::new(false),
        migration_incomplete: std::sync::atomic::AtomicBool::new(false),
        change_observed: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
        pending_changes: std::sync::Mutex::new(None),
        priority_hints: std::sync::Mutex::new(None),
        continuous_hints: std::sync::Mutex::new(None),
        retirement_fence: std::sync::Mutex::new(None),
        retired_directories: std::sync::Mutex::new(None),
    });
    Ok((
        DirectRequestSender {
            sender,
            stopped: stopped.clone(),
            startup: startup.clone(),
        },
        DirectRequests {
            receiver,
            stopped,
            startup,
        },
    ))
}

/// Start the worker factory on its owning thread. The factory opens the
/// volume and calls `serve_direct_requests` while its borrowed readers live.
pub fn spawn_direct_worker<F>(
    capacity: usize,
    factory: F,
) -> io::Result<(DirectRequestSender, std::thread::JoinHandle<io::Result<()>>)>
where
    F: FnOnce(DirectRequests) -> io::Result<()> + Send + 'static,
{
    let (sender, requests) = direct_request_channel(capacity)?;
    let thread = std::thread::Builder::new()
        .name("zdirstat-direct-mft".into())
        .spawn(move || {
            let mut completion = DirectStartupCompletion {
                startup: requests.startup.clone(),
                stopped: requests.stopped.clone(),
                succeeded: false,
            };
            let result = factory(requests);
            completion.succeeded = result.is_ok();
            result
        })?;
    Ok((sender, thread))
}

/// A cancellable entry-rate limit for opening a pinned scope before a client
/// can request pages. Device-open and native metadata syscalls are not charged.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
struct StartupRootFlow<'a> {
    stopped: &'a std::sync::atomic::AtomicBool,
    progress: Option<&'a std::sync::atomic::AtomicU64>,
    per_window: usize,
    window: std::time::Duration,
    state: std::cell::Cell<(std::time::Instant, usize)>,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl<'a> StartupRootFlow<'a> {
    fn new(
        stopped: &'a std::sync::atomic::AtomicBool,
        per_window: usize,
        window: std::time::Duration,
    ) -> io::Result<Self> {
        if per_window == 0 || window.is_zero() || window > std::time::Duration::from_secs(60) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid startup work limit",
            ));
        }
        Ok(Self {
            stopped,
            progress: None,
            per_window,
            window,
            state: std::cell::Cell::new((std::time::Instant::now(), 0)),
        })
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl crate::scan::RootVerificationFlow for StartupRootFlow<'_> {
    fn cancelled(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::Acquire)
    }

    fn credit(&self) -> io::Result<()> {
        loop {
            if self.cancelled() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let now = std::time::Instant::now();
            let (mut start, mut used) = self.state.get();
            if now.saturating_duration_since(start) >= self.window {
                start = now;
                used = 0;
            }
            if used < self.per_window {
                self.state.set((start, used + 1));
                return Ok(());
            }
            let remaining = self
                .window
                .saturating_sub(now.saturating_duration_since(start));
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
        }
    }

    fn inspected(&self, _child: bool) -> io::Result<()> {
        if let Some(progress) = self.progress {
            let _ = progress.try_update(
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
                |value| Some(value.saturating_add(1)),
            );
        }
        Ok(())
    }
}

/// Start a pinned scope on its owning thread, using the caller's entry-rate
/// limit while opening it. A caller must still provide a real continuity proof.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
pub(crate) fn spawn_pinned_scoped_mft<C>(
    root: PathBuf,
    checkpoint: C,
    max_directories: usize,
    stream_capacity: usize,
    startup_entries_per_window: usize,
    startup_window: std::time::Duration,
) -> io::Result<(DirectRequestSender, std::thread::JoinHandle<io::Result<()>>)>
where
    C: Fn() -> io::Result<Checkpoint> + Send + 'static,
{
    // Validate before creating a worker; its stopped flag is supplied below.
    StartupRootFlow::new(
        &std::sync::atomic::AtomicBool::new(false),
        startup_entries_per_window,
        startup_window,
    )?;
    let (sender, requests) = direct_request_channel(16)?;
    sender
        .startup
        .phase
        .store(DIRECT_STARTING, std::sync::atomic::Ordering::Release);
    sender
        .startup
        .continuity
        .store(CONTINUITY_FENCED, std::sync::atomic::Ordering::Release);
    let startup = sender.startup.clone();
    let thread = std::thread::Builder::new()
        .name("zdirstat-direct-mft".into())
        .spawn(move || {
            let stopped = requests.stopped.clone();
            let mut completion = DirectStartupCompletion {
                startup: startup.clone(),
                stopped: stopped.clone(),
                succeeded: false,
            };
            let result = (|| {
                let mut flow =
                    StartupRootFlow::new(&stopped, startup_entries_per_window, startup_window)?;
                flow.progress = Some(&startup.entries_inspected);
                let source = std::sync::Arc::new(crate::scan::PinnedScopedIndex::open_with_flow(
                    &root, &flow,
                )?);
                serve_pinned_scoped_mft(
                    source,
                    checkpoint,
                    &flow,
                    max_directories,
                    stream_capacity,
                    requests,
                )
            })();
            completion.succeeded = result.is_ok();
            result
        })?;
    Ok((sender, thread))
}

/// Start an explicitly best-effort live scope. Native identities and the
/// pinned volume are checked, and observed notifications revoke the worker,
/// but coalesced or delayed notifications cannot prove an atomic snapshot.
/// All resulting data must remain provisional and advertise `Observed`.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn spawn_observed_scoped_mft(
    root: PathBuf,
    max_directories: usize,
    stream_capacity: usize,
    startup_entries_per_window: usize,
    startup_window: std::time::Duration,
) -> io::Result<(DirectRequestSender, std::thread::JoinHandle<io::Result<()>>)> {
    #[cfg(windows)]
    let selection = std::sync::Arc::new(crate::scan::DirectRootSelection::capture(&root)?);
    spawn_observed_scoped_mft_with_policy(
        root,
        max_directories,
        stream_capacity,
        startup_entries_per_window,
        startup_window,
        false,
        None,
        None,
        None,
        #[cfg(windows)]
        Some(selection),
    )
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[expect(
    clippy::too_many_arguments,
    reason = "worker policy and continuous observation are independent"
)]
pub(super) fn spawn_observed_scoped_mft_with_policy(
    root: PathBuf,
    max_directories: usize,
    stream_capacity: usize,
    startup_entries_per_window: usize,
    startup_window: std::time::Duration,
    estimate_initial_rate: bool,
    priority_hints: Option<super::direct_changes::ChangeHints>,
    continuous_hints: Option<std::sync::Arc<super::direct_changes::ContinuousHints>>,
    retired_directories: Option<RetiredDirectories>,
    #[cfg(windows)] selection: Option<std::sync::Arc<crate::scan::DirectRootSelection>>,
) -> io::Result<(DirectRequestSender, std::thread::JoinHandle<io::Result<()>>)> {
    StartupRootFlow::new(
        &std::sync::atomic::AtomicBool::new(false),
        startup_entries_per_window,
        startup_window,
    )?;
    let mut instance = [0u8; 16];
    crate::api::listener::tls_provider()
        .secure_random
        .fill(&mut instance)
        .map_err(|_| io::Error::other("could not initialize observed MFT generation"))?;
    let (sender, requests) = direct_request_channel(16)?;
    *sender
        .startup
        .continuous_hints
        .lock()
        .map_err(|_| io::Error::other("continuous MFT watch unavailable"))? = continuous_hints;
    *sender
        .startup
        .priority_hints
        .lock()
        .map_err(|_| io::Error::other("direct MFT priority hints unavailable"))? = priority_hints;
    *sender
        .startup
        .retired_directories
        .lock()
        .map_err(|_| io::Error::other("retired MFT directories unavailable"))? =
        retired_directories;
    let per_second = (startup_entries_per_window as u128)
        .saturating_mul(1_000_000_000)
        .div_ceil(startup_window.as_nanos())
        .clamp(1, u128::from(u32::MAX)) as u32;
    sender
        .startup
        .scan_rate
        .store(per_second, std::sync::atomic::Ordering::Release);
    sender
        .startup
        .phase
        .store(DIRECT_STARTING, std::sync::atomic::Ordering::Release);
    sender
        .startup
        .continuity
        .store(CONTINUITY_OBSERVED, std::sync::atomic::Ordering::Release);
    let startup = sender.startup.clone();
    let thread = std::thread::Builder::new()
        .name("zdirstat-observed-mft".into())
        .spawn(move || {
            let stopped = requests.stopped.clone();
            let mut completion = DirectStartupCompletion {
                startup: startup.clone(),
                stopped: stopped.clone(),
                succeeded: false,
            };
            let result = (|| {
                let mut flow =
                    StartupRootFlow::new(&stopped, startup_entries_per_window, startup_window)?;
                flow.progress = Some(&startup.entries_inspected);
                let source = crate::scan::PinnedScopedIndex::open_with_flow(&root, &flow)?;
                #[cfg(windows)]
                let source = {
                    let mut source = source;
                    if let Some(selection) = &selection {
                        source.bind_selection(selection.clone())?;
                    }
                    source
                };
                let source = std::sync::Arc::new(source);
                if stopped.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                // Only register a recursive watch after the NTFS probe succeeds.
                // Unsupported roots fall back without watching the entire tree.
                let mut continuous = startup.continuous_hints.lock()
                    .map_err(|_| io::Error::other("continuous MFT watch unavailable"))?;
                if continuous.is_none() {
                    match super::direct_changes::ContinuousHints::open(source.root_path()) {
                        Ok(watch) => *continuous = Some(std::sync::Arc::new(watch)),
                        Err(error) => eprintln!("zdirstat: continuous MFT change hints unavailable: {error}; replacement scans remain full"),
                    }
                }
                drop(continuous);
                #[cfg(windows)]
                if estimate_initial_rate && source.root_path().parent().is_none() && source.record_capacity() > 0 {
                    let rate = estimated_direct_rate(per_second, estimate_initial_rate, true, source.record_capacity());
                    startup.scan_rate.store(rate, std::sync::atomic::Ordering::Release);
                    eprintln!("zdirstat: initial direct MFT pacing estimates {} record slots at {rate} work units/second for a 90-minute target; actual time depends on the filesystem and CPU limit", source.record_capacity());
                }
                #[cfg(not(windows))]
                let _ = estimate_initial_rate;
                let mut volume = [0u8; 16];
                volume[..8].copy_from_slice(&source.native_volume().to_be_bytes());
                let generation = Checkpoint {
                    instance,
                    volume,
                    journal: 0,
                    generation: 0,
                    continuity: DirectContinuity::Observed,
                };
                serve_pinned_scoped_mft(
                    source,
                    || Ok(generation.clone()),
                    &flow,
                    max_directories,
                    stream_capacity,
                    requests,
                )
            })();
            completion.succeeded = result.is_ok();
            result
        })?;
    Ok((sender, thread))
}

fn checked_observed_checkpoint(
    worker: &super::direct_changes::ProvisionalChangeSignal,
    worker_baseline: u64,
    continuous: Option<(&super::direct_changes::ProvisionalChangeSignal, u64)>,
    changed: &std::sync::atomic::AtomicU8,
    proof: &impl Fn() -> io::Result<Checkpoint>,
) -> io::Result<Checkpoint> {
    use std::sync::atomic::Ordering;
    if let Some((continuous, baseline)) = continuous {
        let result = continuous.check_with(baseline, || worker.check_with(worker_baseline, proof));
        match continuous.generation() {
            Ok(current) if current != baseline => {
                let _ = changed.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "direct MFT scope changed",
                ))
            }
            Err(error) => {
                changed.store(2, Ordering::Release);
                Err(error)
            }
            _ => result,
        }
    } else {
        worker.check_with(worker_baseline, proof)
    }
}

/// Assemble one native query session on the thread that owns its MFT readers.
/// A fenced checkpoint must prove continuity for the same pinned volume. An
/// observed checkpoint records only best-effort invalidation, not continuity.
/// The supplied directory source must read the same verified volume. Results
/// remain provisional until it proves complete names, coverage and continuity.
#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn serve_native_mft<R, C, V, D>(
    root: &Path,
    root_reference: u64,
    volume: u64,
    mft: &ntfs_mft::RawMft<'_>,
    index: crate::scan::ntfs_index::DirectoryIndex<R>,
    directory_source: D,
    checkpoint: C,
    verify_volume: V,
    max_directories: usize,
    requests: DirectRequests,
) -> io::Result<()>
where
    R: io::Read + io::Seek,
    C: Fn() -> io::Result<Checkpoint>,
    V: Fn() -> io::Result<()>,
    D: DirectorySource,
{
    let scope = NativeScope::for_mft(root, root_reference, volume, mft, &verify_volume)?;
    let root_path = scope.root.clone();
    let metadata = VerifiedObservation::new(mft, index, volume, &verify_volume)?;
    // Create our private frontier before starting the watcher, so its own
    // temporary files cannot race registration and invalidate the scan.
    let hints = requests
        .startup
        .priority_hints
        .lock()
        .map_err(|_| io::Error::other("direct MFT priority hints unavailable"))?
        .take();
    let continuous_owner = requests
        .startup
        .continuous_hints
        .lock()
        .map_err(|_| io::Error::other("continuous MFT watch unavailable"))?
        .clone();
    // Include notifications seen while the volume was reopening. If that
    // interval lost coverage, discard ordering hints and scan normally.
    let (continuous, hints) = match &continuous_owner {
        Some(watch) => {
            let (signal, baseline, later) = watch.begin_batch()?;
            (
                Some((signal, baseline)),
                super::direct_changes::merge_complete_batches(hints, later),
            )
        }
        None => (None, hints),
    };
    let changed_paths = hints
        .as_ref()
        .map(|hints| hints.paths.iter().cloned().collect::<Vec<_>>());
    let mut frontier = TemporaryFrontier::with_hints(hints)?;
    let pending = std::sync::Arc::new(super::direct_changes::PendingChanges::new(root));
    *requests
        .startup
        .pending_changes
        .lock()
        .map_err(|_| io::Error::other("direct MFT change collection unavailable"))? =
        Some(pending.clone());
    // Reuse the supervisor-owned watch rather than opening a second recursive
    // watcher. Standalone sources still own their watch for the worker lifetime.
    let local_watch = if continuous_owner.is_none() {
        Some(
            super::direct_changes::ProvisionalChangeWatch::open_with_change_flag(
                root,
                Some(requests.startup.change_observed.clone()),
                Some(pending),
            )?,
        )
    } else {
        None
    };
    let signal = match (&continuous, &local_watch) {
        (Some((signal, _)), _) => signal.clone(),
        (None, Some(watch)) => watch.signal(),
        (None, None) => return Err(io::Error::other("direct MFT watcher unavailable")),
    };
    let baseline_for_worker = match &continuous {
        Some((_, baseline)) => *baseline,
        None => signal.generation()?,
    };
    *requests
        .startup
        .retirement_fence
        .lock()
        .map_err(|_| io::Error::other("direct MFT retirement fence unavailable"))? =
        Some((signal.clone(), baseline_for_worker));
    let change_observed = requests.startup.change_observed.clone();
    let active_baseline = std::rc::Rc::new(Cell::new(baseline_for_worker));
    let checked_checkpoint = || {
        let baseline = active_baseline.get();
        checked_observed_checkpoint(
            &signal,
            baseline,
            continuous.as_ref().map(|(signal, _)| (signal, baseline)),
            &change_observed,
            &checkpoint,
        )
    };
    let guarded = Guarded::new(
        directory_source,
        checked_checkpoint,
        |reference, path: &Path| scope.authorize(reference, path),
    );
    let source = WithMetadata::new(
        guarded,
        |parent: &Path, link: &LinkIdentity| metadata.read(parent, link),
        |reference, path: &Path| scope.authorize(reference, path),
    );
    #[cfg(windows)]
    let source = source.with_native_follow_verification();
    let retired = requests
        .startup
        .retired_directories
        .lock()
        .map_err(|_| io::Error::other("retired MFT directories unavailable"))?
        .take();
    if let Some(retired) = retired {
        // The old IDs are private lookup keys only. Reauthorize all selected
        // paths and full references using the replacement source and generation.
        let verified =
            revalidate_retired_directories(retired, &source, &root_path, changed_paths.as_deref());
        frontier.priorities.clear();
        if let Ok(directories) = verified {
            for directory in directories {
                for path in directory
                    .path
                    .ancestors()
                    .take_while(|path| path.starts_with(&root_path))
                {
                    frontier
                        .priorities
                        .insert(dunce::simplified(path).to_owned());
                }
            }
        }
    }
    let mut query = QuerySession::new(
        source,
        DirectoryNode {
            reference: root_reference,
            id: 1,
            path: root_path.clone(),
        },
        frontier,
        max_directories,
    )?;
    let advertised = match requests
        .startup
        .continuity
        .load(std::sync::atomic::Ordering::Acquire)
    {
        CONTINUITY_FENCED => DirectContinuity::Fenced,
        CONTINUITY_OBSERVED => DirectContinuity::Observed,
        _ => DirectContinuity::Unknown,
    };
    if query.traversal.checkpoint.continuity != advertised {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "direct MFT continuity does not match advertisement",
        ));
    }
    requests.mark_ready();
    let startup = requests.startup.clone();
    if advertised == DirectContinuity::Observed {
        if let Some(watch) = continuous_owner {
            let mut observed = ObservedFollow {
                query,
                watch,
                signal: signal.clone(),
                baseline: active_baseline.clone(),
                changed: change_observed.clone(),
                root: root_path,
            };
            serve_direct_requests(&mut observed, requests);
            retain_completed_directories(observed.query, &startup);
        } else {
            serve_direct_requests(&mut query, requests);
            retain_completed_directories(query, &startup);
        }
    } else {
        serve_direct_requests(&mut query, requests);
        retain_completed_directories(query, &startup);
    }
    Ok(())
}

/// Join the pinned volume, scoped directory stream, and metadata reader
/// on the MFT-owning thread. Fenced checkpoints require an independent proof
/// for this exact volume; observed checkpoints are explicitly provisional.
/// Startup root verification is charged to the supplied cancellable flow.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
pub(crate) fn serve_pinned_scoped_mft<C, F>(
    source: std::sync::Arc<crate::scan::PinnedScopedIndex>,
    checkpoint: C,
    startup_flow: &F,
    max_directories: usize,
    stream_capacity: usize,
    requests: DirectRequests,
) -> io::Result<()>
where
    C: Fn() -> io::Result<Checkpoint>,
    F: crate::scan::RootVerificationFlow,
{
    let volume = source.open_verified_volume()?;
    let mft = volume.raw_mft().map_err(io::Error::other)?;
    let index = source.open_index_with_flow(startup_flow)?;
    let directories = pinned_scoped_directory_source(source.clone(), stream_capacity)?;
    serve_native_mft(
        source.root_path(),
        source.root_reference(),
        source.native_volume(),
        &mft,
        index,
        directories,
        checkpoint,
        || source.verify_pinned_root(&mft),
        max_directories,
        requests,
    )
}

pub type DirectReplySender<T> = tokio::sync::oneshot::Sender<io::Result<T>>;
pub type DirectReplyReceiver<T> = tokio::sync::oneshot::Receiver<io::Result<T>>;

/// Create a single-result reply channel. The worker never waits for callers
/// that have timed out or dropped their receiver.
pub fn direct_reply_channel<T>() -> (DirectReplySender<T>, DirectReplyReceiver<T>) {
    tokio::sync::oneshot::channel()
}

struct DirectScanPacer {
    next: std::time::Instant,
}

impl DirectScanPacer {
    fn new() -> Self {
        Self {
            next: std::time::Instant::now(),
        }
    }

    fn reserve(
        &mut self,
        work: usize,
        children: usize,
        rate: u32,
        now: std::time::Instant,
    ) -> (std::time::Instant, usize) {
        if rate == 0 || work == 0 || children == 0 {
            return (now, work);
        }
        let work = work.min(children).min(rate as usize);
        let deadline = self.next.max(now);
        let nanos = (work as u64 * 1_000_000_000).div_ceil(u64::from(rate));
        self.next = deadline + std::time::Duration::from_nanos(nanos);
        (deadline, work)
    }
}

/// Run on the thread that opened the MFT handles. Dropped callers cannot
/// block this loop, and scans observe the request's cancellation flag.
pub fn serve_direct_requests(query: &mut dyn DirectQuery, requests: DirectRequests) {
    use std::sync::atomic::Ordering;
    let mut scan_pacer = DirectScanPacer::new();
    while !requests.stopped.load(Ordering::Acquire) {
        let request = match requests
            .receiver
            .recv_timeout(std::time::Duration::from_millis(100))
        {
            Ok(request) => request,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if requests.stopped.load(Ordering::Acquire) {
            break;
        }
        match request {
            DirectRequest::Verify { reply } => {
                if !reply.is_closed() {
                    let _ = reply.send(query.verify());
                }
            }
            DirectRequest::Page {
                directory_id,
                continuation,
                max_work,
                max_children,
                cancelled,
                reply,
            } => {
                let result = if cancelled.load(Ordering::Acquire) || reply.is_closed() {
                    Err(io::Error::from(io::ErrorKind::Interrupted))
                } else {
                    query.page(
                        directory_id,
                        continuation.as_deref(),
                        max_work,
                        max_children,
                        &mut || {
                            if cancelled.load(Ordering::Acquire)
                                || requests.stopped.load(Ordering::Acquire)
                            {
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        },
                    )
                };
                let _ = reply.send(result);
            }
            DirectRequest::Scan {
                max_work,
                max_children,
                cancelled,
                reply,
            } => {
                let rate = requests.startup.scan_rate.load(Ordering::Acquire);
                let (deadline, max_work) =
                    scan_pacer.reserve(max_work, max_children, rate, std::time::Instant::now());
                while let Some(remaining) =
                    deadline.checked_duration_since(std::time::Instant::now())
                {
                    if cancelled.load(Ordering::Acquire)
                        || requests.stopped.load(Ordering::Acquire)
                        || reply.is_closed()
                    {
                        break;
                    }
                    std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
                }
                let mut result = if cancelled.load(Ordering::Acquire)
                    || reply.is_closed()
                    || requests.stopped.load(Ordering::Acquire)
                {
                    Err(io::Error::from(io::ErrorKind::Interrupted))
                } else {
                    query.scan_next(max_work, max_children, &mut || {
                        if cancelled.load(Ordering::Acquire)
                            || requests.stopped.load(Ordering::Acquire)
                        {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    })
                };
                if result.as_ref().is_ok_and(Option::is_none)
                    && !cancelled.load(Ordering::Acquire)
                    && !requests.stopped.load(Ordering::Acquire)
                    && !reply.is_closed()
                {
                    match query.verify() {
                        Ok(()) => requests
                            .startup
                            .traversal_finished
                            .store(true, Ordering::Release),
                        Err(error) => result = Err(error),
                    }
                }
                let _ = reply.send(result);
            }
            DirectRequest::Updates { limit, reply } => {
                if !reply.is_closed() {
                    let _ = reply.send(query.take_directory_updates(limit));
                }
            }
            DirectRequest::Follow {
                limit,
                cancelled,
                reply,
            } => {
                if !reply.is_closed() {
                    let result = query.follow_next(limit, &mut || {
                        if cancelled.load(Ordering::Acquire)
                            || requests.stopped.load(Ordering::Acquire)
                        {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    });
                    let _ = reply.send(result);
                }
            }
            DirectRequest::Lookup { id, reply } => {
                if !reply.is_closed() {
                    let _ = reply.send(query.lookup(id));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::direct_mft::{Link, Record, Slot};
    use std::cell::Cell;

    #[cfg(windows)]
    #[test]
    fn live_follow_rejects_metadata_that_disagrees_with_filesystem() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        std::fs::write(&path, b"fresh contents").unwrap();
        let (observation, issues) = crate::scan::observe_file(&path).unwrap();
        assert!(issues.is_empty());
        verify_native_follow_observation(&observation).unwrap();
        let mut stale = observation.clone();
        stale.bytes.apparent = crate::snapshot::Bytes::Known(0);
        assert_eq!(
            verify_native_follow_observation(&stale).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        if let crate::snapshot::Bytes::Known(allocation) = observation.bytes.allocated {
            let mut stale = observation.clone();
            stale.bytes.allocated = crate::snapshot::Bytes::Known(allocation ^ 1);
            assert_eq!(
                verify_native_follow_observation(&stale).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        if let Some(created) = observation.created_at {
            let mut stale = observation;
            stale.created_at = Some(created + std::time::Duration::from_secs(1));
            assert_eq!(
                verify_native_follow_observation(&stale).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn native_metadata_comparison_preserves_verified_hard_links() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let alias = temp.path().join("alias");
        std::fs::write(&first, b"contents").unwrap();
        std::fs::hard_link(&first, &alias).unwrap();
        let (mut observation, issues) = crate::scan::observe_file(&first).unwrap();
        assert!(issues.is_empty());
        assert_eq!(observation.links, Some(2));
        verify_native_observation(&observation, false).unwrap();
        assert!(verify_native_follow_observation(&observation).is_err());
        observation.bytes.apparent = crate::snapshot::Bytes::Known(0);
        assert_eq!(
            verify_native_observation(&observation, false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(windows)]
    #[test]
    fn native_metadata_comparison_rejects_changed_ordinary_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("ordinary");
        std::fs::write(&path, b"before").unwrap();
        let (old, issues) = crate::scan::observe_file(&path).unwrap();
        assert!(issues.is_empty());
        verify_native_observation(&old, false).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(4097).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(
            verify_native_observation(&old, false).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let (current, issues) = crate::scan::observe_file(&path).unwrap();
        assert!(issues.is_empty());
        verify_native_observation(&current, false).unwrap();
    }

    #[test]
    fn retirement_guard_detects_observed_changes_and_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let watch = super::super::direct_changes::ProvisionalChangeWatch::open(&root).unwrap();
        let signal = watch.signal();
        let baseline = signal.generation().unwrap();
        let (sender, requests) = direct_request_channel(1).unwrap();
        sender.mark_test_observed();
        assert!(sender.retirement_guard().is_err());
        *requests.startup.retirement_fence.lock().unwrap() = Some((signal, baseline));
        let guard = sender.retirement_guard().unwrap();
        assert!(!guard());
        std::fs::write(root.join("changed"), b"test").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !guard() {
            assert!(
                std::time::Instant::now() < deadline,
                "watcher did not report the change"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (sender, _requests) = direct_request_channel(1).unwrap();
        let stopped_guard = sender.retirement_guard().unwrap();
        assert!(!stopped_guard());
        sender.shutdown();
        assert!(stopped_guard());
    }

    #[test]
    fn direct_scan_pacer_limits_work_and_preserves_the_rate_budget() {
        let now = std::time::Instant::now();
        let mut pacer = DirectScanPacer { next: now };
        let (first, work) = pacer.reserve(256, 64, 100, now);
        assert_eq!((first, work), (now, 64));
        let (second, work) = pacer.reserve(256, 64, 100, now);
        assert_eq!(work, 64);
        assert_eq!(
            second.duration_since(now),
            std::time::Duration::from_millis(640)
        );
        let later = now + std::time::Duration::from_secs(5);
        let (third, work) = pacer.reserve(256, 64, 2, later);
        assert_eq!((third, work), (later, 2));
        let (unlimited, work) = pacer.reserve(256, 64, 0, later);
        assert_eq!((unlimited, work), (later, 256));
    }

    #[test]
    fn direct_estimate_preserves_explicit_and_nonvolume_rates() {
        assert_eq!(estimated_direct_rate(1000, true, true, 540_000), 100);
        assert_eq!(estimated_direct_rate(321, false, true, 540_000), 321);
        assert_eq!(estimated_direct_rate(321, true, false, 540_000), 321);
        assert_eq!(estimated_direct_rate(321, true, true, 0), 321);
    }

    #[test]
    fn ntfs_special_index_names_do_not_become_children() {
        assert!(special_index_name(&[u16::from(b'.')]));
        assert!(special_index_name(&[u16::from(b'.'), u16::from(b'.')]));
        assert!(!special_index_name(&[
            u16::from(b'.'),
            u16::from(b'.'),
            u16::from(b'.')
        ]));
        assert!(!special_index_name(&[
            u16::from(b'a'),
            u16::from(b'/'),
            u16::from(b'b')
        ]));
    }

    #[test]
    fn child_stream_credit_bounds_output_and_cancels_worker() {
        let (mut stream, worker) = child_stream_channel();
        assert!(matches!(stream.poll(3).unwrap(), ChildStreamPoll::Pending));
        worker.wait_for_credit().unwrap();
        assert!(worker.wait_for_credit().is_err());
        worker.report(ChildStreamItem::Skipped).unwrap();
        assert!(worker.report(ChildStreamItem::Skipped).is_err());
        worker.wait_for_credit().unwrap();
        worker
            .report(ChildStreamItem::Child(Child {
                reference: 42,
                directory: false,
                name: "file".into(),
            }))
            .unwrap();
        worker.wait_for_credit().unwrap();
        worker.report(ChildStreamItem::End).unwrap();
        assert!(matches!(stream.poll(0).unwrap(), ChildStreamPoll::Skipped));
        assert!(
            matches!(stream.poll(0).unwrap(), ChildStreamPoll::Child(child) if child.reference == 42)
        );
        assert!(matches!(stream.poll(0).unwrap(), ChildStreamPoll::End));
        drop(stream);
        assert!(worker.is_cancelled());
        assert!(
            matches!(worker.wait_for_credit(), Err(error) if error.kind() == io::ErrorKind::Interrupted)
        );
    }

    #[test]
    fn child_stream_prefetches_a_bounded_batch() {
        let (mut stream, worker) = child_stream_channel();
        assert!(matches!(stream.poll(64).unwrap(), ChildStreamPoll::Pending));
        for number in 0..64 {
            worker.wait_for_credit().unwrap();
            worker
                .report(ChildStreamItem::Child(Child {
                    reference: number,
                    directory: false,
                    name: format!("file-{number}").into(),
                }))
                .unwrap();
        }
        for number in 0..64 {
            assert!(
                matches!(stream.poll(0).unwrap(), ChildStreamPoll::Child(child) if child.reference == number)
            );
        }
        assert!(matches!(stream.poll(0).unwrap(), ChildStreamPoll::Pending));
        assert!(matches!(stream.poll(1).unwrap(), ChildStreamPoll::Pending));
        worker.wait_for_credit().unwrap();
        worker
            .report(ChildStreamItem::Child(Child {
                reference: 65,
                directory: false,
                name: "../escape".into(),
            }))
            .unwrap();
        assert!(matches!(stream.poll(0), Err(error) if error.kind() == io::ErrorKind::InvalidData));
    }

    #[test]
    fn full_child_stream_queue_unblocks_when_consumer_drops() {
        let (mut stream, worker) = child_stream_channel();
        assert!(matches!(
            stream.poll(MAX_CHILDREN + 1).unwrap(),
            ChildStreamPoll::Pending
        ));
        let (blocked_tx, blocked_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            for number in 0..=MAX_CHILDREN {
                worker.wait_for_credit().unwrap();
                if number == MAX_CHILDREN {
                    blocked_tx.send(()).unwrap();
                }
                let result = worker.report(ChildStreamItem::Skipped);
                if number == MAX_CHILDREN {
                    done_tx.send(result.map_err(|error| error.kind())).unwrap();
                    return;
                }
                result.unwrap();
            }
        });
        blocked_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        assert!(matches!(
            done_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        drop(stream);
        assert!(matches!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap(),
            Err(io::ErrorKind::Interrupted)
        ));
        thread.join().unwrap();
    }

    #[test]
    fn channel_stream_pages_all_children_and_rejects_replayed_cursors() {
        struct Factory;
        impl ChildStreamFactory for Factory {
            type Stream = ChannelChildStream;
            fn open(&self, parent: u64) -> io::Result<Self::Stream> {
                let (stream, worker) = child_stream_channel();
                std::thread::spawn(move || {
                    for number in 0..100 {
                        if worker.wait_for_credit().is_err() {
                            return;
                        }
                        if worker
                            .report(ChildStreamItem::Child(Child {
                                reference: parent + number,
                                directory: false,
                                name: format!("file-{number}").into(),
                            }))
                            .is_err()
                        {
                            return;
                        }
                    }
                    if worker.wait_for_credit().is_ok() {
                        let _ = worker.report(ChildStreamItem::End);
                    }
                });
                Ok(stream)
            }
        }
        let source = StreamDirectorySource::new(Factory, 1).unwrap();
        let mut position = None;
        let mut prior = None;
        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "stream did not finish"
            );
            let page = source
                .page(10, position.as_ref(), 32, 10, &mut || {
                    ControlFlow::Continue(())
                })
                .unwrap();
            if let Some(old) = prior.take() {
                assert!(
                    matches!(source.page(10, Some(&old), 32, 10, &mut || ControlFlow::Continue(())), Err(error) if error.kind() == io::ErrorKind::NotFound)
                );
            }
            seen.extend(page.children.into_iter().map(|child| child.reference));
            prior = position;
            position = page.next;
            if position.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(seen, (10..110).collect::<Vec<_>>());
    }

    #[test]
    fn native_child_stream_reports_opener_failure_after_credit() {
        let factory = NativeChildStreamFactory::new(|_: &ChildStreamWorker| {
            crate::scan::ntfs_index::DirectoryIndex::new(io::Cursor::new(vec![0; 4096]))
        });
        let mut stream = factory.open(1).unwrap();
        match stream.poll(1) {
            Err(_) => return,
            Ok(ChildStreamPoll::Pending) => {}
            _ => panic!("invalid volume unexpectedly returned a child or end"),
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "reader error was not reported"
            );
            match stream.poll(0) {
                Ok(ChildStreamPoll::Pending) => {
                    std::thread::sleep(std::time::Duration::from_millis(1))
                }
                Err(_) => break,
                _ => panic!("invalid volume unexpectedly returned a child or end"),
            }
        }
    }

    #[test]
    fn cancelling_stream_interrupts_root_verification_waiting_for_credit() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Completion(std::sync::Arc<AtomicBool>);
        impl Drop for Completion {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let finished = std::sync::Arc::new(AtomicBool::new(false));
        let completed = finished.clone();
        let factory = NativeChildStreamFactory::new(move |worker: &ChildStreamWorker| {
            let _completion = Completion(completed.clone());
            worker.wait_for_credit()?;
            worker.report(ChildStreamItem::Skipped)?;
            worker.wait_for_credit()?;
            crate::scan::ntfs_index::DirectoryIndex::new(io::Cursor::new(vec![0; 4096]))
        });
        let mut stream = factory.open(1).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut first = true;
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "verification never began"
            );
            match stream
                .poll(usize::from(std::mem::replace(&mut first, false)))
                .unwrap()
            {
                ChildStreamPoll::Skipped => break,
                ChildStreamPoll::Pending => std::thread::sleep(std::time::Duration::from_millis(1)),
                _ => panic!("unexpected verification output"),
            }
        }
        drop(stream);
        while !finished.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "verification did not cancel"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn startup_flow_limits_entries_and_honors_shutdown() {
        use crate::scan::RootVerificationFlow;
        use std::sync::atomic::{AtomicBool, Ordering};
        let stopped = AtomicBool::new(false);
        assert!(StartupRootFlow::new(&stopped, 0, std::time::Duration::from_millis(1)).is_err());
        assert!(StartupRootFlow::new(&stopped, 1, std::time::Duration::ZERO).is_err());
        let window = std::time::Duration::from_millis(20);
        let start = std::time::Instant::now();
        let flow = StartupRootFlow::new(&stopped, 1, window).unwrap();
        flow.credit().unwrap();
        flow.credit().unwrap();
        assert!(start.elapsed() >= window);
        stopped.store(true, Ordering::Release);
        assert_eq!(
            flow.credit().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with the sample fixture"]
    fn credited_native_stream_matches_ntfs_image_links() {
        use crate::scan::ntfs_index::{DirectoryIndex, Namespace};
        use std::{fs::File, path::PathBuf};

        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let mut index = DirectoryIndex::new(File::open(&image).unwrap()).unwrap();
        let root = index.root_reference().unwrap();
        let mut sample = None;
        let mut root_expected = Vec::new();
        index
            .visit_children(
                root,
                || false,
                |child| {
                    assert!(!special_index_name(&child.name), "root self-link leaked");
                    if child.namespace != Namespace::Dos && !special_index_name(&child.name) {
                        root_expected
                            .push((child.reference, String::from_utf16(&child.name).unwrap()));
                    }
                    if child.directory
                        && String::from_utf16(&child.name).ok().as_deref() == Some("sample")
                    {
                        sample = Some(child.reference);
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        let sample = sample.expect("sample directory missing");
        let mut hello = None;
        let mut sub = None;
        index
            .visit_children(
                sample,
                || false,
                |child| {
                    match String::from_utf16(&child.name).ok().as_deref() {
                        Some("hello.txt") => hello = Some(child.reference),
                        Some("sub") if child.directory => sub = Some(child.reference),
                        _ => {}
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        let hello = hello.expect("fixture file missing");
        let sub = sub.expect("fixture subdirectory missing");
        let mut expected = Vec::new();
        index
            .visit_children(
                sub,
                || false,
                |child| {
                    if child.namespace != Namespace::Dos && !special_index_name(&child.name) {
                        expected.push((child.reference, String::from_utf16(&child.name).unwrap()));
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        expected.sort();
        expected.dedup();
        let factory = NativeChildStreamFactory::new(move |_: &ChildStreamWorker| {
            DirectoryIndex::new(File::open(&image)?)
        });
        let source = StreamDirectorySource::new(factory, 1).unwrap();
        let mut position = None;
        let mut actual = Vec::new();
        let mut reserved = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "NTFS stream did not finish"
            );
            let page = source
                .page(sub, position.as_ref(), 128, 64, &mut || {
                    ControlFlow::Continue(())
                })
                .unwrap();
            actual.extend(
                page.children
                    .into_iter()
                    .map(|child| (child.reference, child.name.into_string().unwrap())),
            );
            position = page.next;
            if let Some(cursor) = &position
                && !reserved
            {
                source.protect_position(cursor).unwrap();
                assert!(
                    matches!(source.page(root, None, 1, 1, &mut || ControlFlow::Continue(())), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
                );
                reserved = true;
            }
            if position.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        actual.sort();
        assert!(reserved, "fixture did not exercise a live continuation");
        assert_eq!(actual, expected);
        assert!(
            actual
                .iter()
                .any(|(reference, name)| *reference == hello && name == "hardlink.txt")
        );
        root_expected.sort();
        root_expected.dedup();
        let mut root_actual = Vec::new();
        let mut position = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "single-credit NTFS stream did not finish"
            );
            let page = source
                .page(root, position.as_ref(), 1, 1, &mut || {
                    ControlFlow::Continue(())
                })
                .unwrap();
            root_actual.extend(
                page.children
                    .into_iter()
                    .map(|child| (child.reference, child.name.into_string().unwrap())),
            );
            position = page.next;
            if position.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        root_actual.sort();
        assert_eq!(root_actual, root_expected);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with the sample fixture"]
    fn temporary_query_identities_round_trip_real_mft_links() {
        use crate::scan::ntfs_index::DirectoryIndex;
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let volume = ntfs_mft::Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let mut index = DirectoryIndex::new(std::fs::File::open(&image).unwrap()).unwrap();
        let volume_root = index.root_reference().unwrap();
        let mut sample = None;
        index
            .visit_children(
                volume_root,
                || false,
                |child| {
                    if child.directory
                        && String::from_utf16(&child.name).ok().as_deref() == Some("sample")
                    {
                        sample = Some(child.reference);
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        let reference = sample.expect("sample directory missing");
        let root = PathBuf::from("/sample");
        let metadata = VerifiedObservation::new(&mft, index, 0, || Ok(())).unwrap();
        // The image is unmounted and unchanged. This synthetic checkpoint does
        // not claim continuity on a live volume.
        let checkpoint = Checkpoint {
            instance: [1; 16],
            volume: [2; 16],
            journal: 1,
            generation: 1,
            continuity: DirectContinuity::Fenced,
        };
        let guarded = Guarded::new(
            Raw(&mft),
            || Ok(checkpoint.clone()),
            |id, path: &Path| {
                if id == reference && path == root {
                    Ok(())
                } else {
                    Err(io::ErrorKind::PermissionDenied.into())
                }
            },
        );
        let source = WithMetadata::new(
            guarded,
            |parent: &Path, link: &LinkIdentity| metadata.read(parent, link),
            |_, _: &Path| Ok(()),
        );
        let mut query = QuerySession::new(
            source,
            DirectoryNode {
                reference,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(128).unwrap(),
            128,
        )
        .unwrap();
        query.identities.max_entries = 1;
        let page = query
            .page(1, None, 65536, 128, || ControlFlow::Continue(()))
            .unwrap();
        assert!(page.entries.len() > 1);
        for entry in &page.entries {
            let reread = query.lookup(entry.entry.id.0).unwrap();
            assert_eq!(reread.path, entry.entry.path);
            assert_eq!(reread.object, entry.entry.object);
        }
        let repeated = query
            .page(1, None, 65536, 128, || ControlFlow::Continue(()))
            .unwrap();
        assert_eq!(
            page.entries
                .iter()
                .map(|entry| (entry.entry.path.clone(), entry.entry.id))
                .collect::<Vec<_>>(),
            repeated
                .entries
                .iter()
                .map(|entry| (entry.entry.path.clone(), entry.entry.id))
                .collect::<Vec<_>>()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with the sample fixture"]
    fn direct_file_refresh_reads_ntfs_image() {
        use crate::scan::ntfs_index::{DirectoryIndex, Namespace};
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let volume = ntfs_mft::Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let mut index = DirectoryIndex::new(std::fs::File::open(&image).unwrap()).unwrap();
        let volume_root = index.root_reference().unwrap();
        let mut sample = None;
        index
            .visit_children(
                volume_root,
                || false,
                |child| {
                    if child.directory
                        && String::from_utf16(&child.name).ok().as_deref() == Some("sample")
                    {
                        sample = Some(child.reference);
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        let reference = sample.expect("sample directory missing");
        let mut expected_files = std::collections::HashMap::new();
        let mut expected_directories = std::collections::HashMap::new();
        index
            .visit_children(
                reference,
                || false,
                |child| {
                    if child.namespace != Namespace::Dos && !special_index_name(&child.name) {
                        let name = String::from_utf16(&child.name).unwrap();
                        if child.directory {
                            expected_directories.insert(name, child.reference);
                        } else {
                            expected_files.insert(name, child.reference);
                        }
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        assert!(!expected_files.is_empty() && !expected_directories.is_empty());
        let root = PathBuf::from("/sample");
        let metadata = VerifiedObservation::new(&mft, index, 0, || Ok(())).unwrap();
        let checkpoint = Checkpoint {
            instance: [1; 16],
            volume: [2; 16],
            journal: 1,
            generation: 1,
            continuity: DirectContinuity::Fenced,
        };
        // This synthetic fence is valid only for the unmounted, unchanged test
        // image; it does not establish live-volume identity or continuity.
        let guarded = Guarded::new(
            Raw(&mft),
            || Ok(checkpoint.clone()),
            |id, path: &Path| {
                if id == reference && path == root {
                    Ok(())
                } else {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                }
            },
        );
        let source = WithMetadata::new(
            guarded,
            |parent: &Path, link: &LinkIdentity| metadata.read(parent, link),
            |id, path: &Path| {
                if id == reference && path == root {
                    Ok(())
                } else {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                }
            },
        );
        let mut frontier = MemoryFrontier::new(128).unwrap();
        for (number, (name, child_reference)) in expected_directories.iter().enumerate() {
            frontier
                .enqueue(DirectoryNode {
                    reference: *child_reference,
                    id: number as u64 + 2,
                    path: root.join(name),
                })
                .unwrap();
        }
        let mut refresh = DirectFileRefresh::new(
            &source,
            checkpoint.clone(),
            DirectoryNode {
                reference,
                id: 1,
                path: root.clone(),
            },
            expected_directories.len() as u64,
        )
        .unwrap();
        let mut emitted_files = std::collections::HashMap::new();
        let totals = loop {
            let page = refresh
                .step_page(&frontier, 128, 32, || ControlFlow::Continue(()))
                .unwrap();
            for item in page.observations {
                assert_eq!(item.link.parent, reference);
                assert_eq!(item.observation.path, root.join(&item.link.name));
                let observation = item.observation;
                if observation.kind == crate::snapshot::EntryKind::File {
                    if observation
                        .path
                        .file_name()
                        .is_some_and(|name| name == "hello.txt")
                    {
                        assert_eq!(observation.bytes.apparent, crate::snapshot::Bytes::Known(5));
                    }
                    emitted_files.insert(
                        observation
                            .path
                            .file_name()
                            .unwrap()
                            .to_str()
                            .unwrap()
                            .to_owned(),
                        item.link.reference,
                    );
                }
            }
            if let Some(totals) = page.totals {
                break totals;
            }
        };
        assert_eq!(totals.files, expected_files.len() as u64);
        assert_eq!(emitted_files, expected_files);

        // The synthetic checkpoint is valid only while this image is not
        // mounted or modified; it is not a live-volume continuity proof.
        let file_name = if expected_files.contains_key("single.txt") {
            "single.txt"
        } else {
            assert!(
                std::env::var_os("ZDIRSTAT_NTFS_REQUIRE_SINGLE").is_none(),
                "single-link fixture missing"
            );
            "hello.txt"
        };
        let file_reference = *expected_files.get(file_name).expect("fixture file missing");
        let traversal = Traversal::<Cursor, _>::new(
            checkpoint.clone(),
            DirectoryNode {
                reference,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(4).unwrap(),
        )
        .unwrap();
        let hard_reference = *expected_files.get("hello.txt").expect("hello.txt missing");
        let hard_link = LinkIdentity {
            parent: reference,
            reference: hard_reference,
            name: "hello.txt".into(),
        };
        if metadata.read(&root, &hard_link).unwrap().links != Some(1) {
            let mut hard_ids = IdentityCache::new(checkpoint.clone(), 4, 1024).unwrap();
            hard_ids.intern(&checkpoint, hard_link).unwrap();
            let hard_path = root.join("hello.txt");
            let hard_hints = super::super::direct_changes::ChangeHints {
                directories: HashSet::new(),
                paths: HashSet::from([hard_path.clone()]),
                file_updates_only: true,
            };
            assert!(
                traversal
                    .resolve_known_file_updates(
                        &source,
                        &hard_ids,
                        &root,
                        &hard_hints,
                        &[hard_path],
                        || ControlFlow::Continue(())
                    )
                    .is_err()
            );
        }
        let mut identities = IdentityCache::new(checkpoint.clone(), 4, 1024).unwrap();
        let id = identities
            .intern(
                &checkpoint,
                LinkIdentity {
                    parent: reference,
                    reference: file_reference,
                    name: file_name.into(),
                },
            )
            .unwrap();
        let path = root.join(file_name);
        let hints = super::super::direct_changes::ChangeHints {
            directories: HashSet::new(),
            paths: HashSet::from([path.clone()]),
            file_updates_only: true,
        };
        let updates = traversal.resolve_known_file_updates(
            &source,
            &identities,
            &root,
            &hints,
            std::slice::from_ref(&path),
            || ControlFlow::Continue(()),
        );
        let observed = metadata
            .read(
                &root,
                &LinkIdentity {
                    parent: reference,
                    reference: file_reference,
                    name: file_name.into(),
                },
            )
            .unwrap();
        if observed.links == Some(1) {
            let updates = updates.unwrap();
            assert_eq!(updates.len(), 1);
            assert_eq!(
                (updates[0].id, updates[0].link.reference),
                (id, file_reference)
            );
            assert_eq!(
                updates[0].observation.bytes.apparent,
                crate::snapshot::Bytes::Known(5)
            );
        } else {
            assert!(
                std::env::var_os("ZDIRSTAT_NTFS_REQUIRE_SINGLE").is_none(),
                "fixture must be single-link"
            );
            assert!(updates.is_err());
        }

        let mut stale = IdentityCache::new(checkpoint.clone(), 4, 1024).unwrap();
        stale
            .intern(
                &checkpoint,
                LinkIdentity {
                    parent: reference,
                    reference: file_reference ^ (1_u64 << 48),
                    name: file_name.into(),
                },
            )
            .unwrap();
        assert!(
            traversal
                .resolve_known_file_updates(&source, &stale, &root, &hints, &[path], || {
                    ControlFlow::Continue(())
                })
                .is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with the sample fixture and ntfscp"]
    fn observed_file_updates_read_changed_ntfs_image() {
        use crate::scan::ntfs_index::DirectoryIndex;
        use crate::snapshot::Bytes;
        use std::os::unix::fs::PermissionsExt;
        let template = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let fixture = tempfile::tempdir().unwrap();
        let image = fixture.path().join("volume.img");
        std::fs::copy(template, &image).unwrap();
        std::fs::set_permissions(&image, std::fs::Permissions::from_mode(0o600)).unwrap();
        let initial_file = fixture.path().join("initial");
        std::fs::write(&initial_file, b"a").unwrap();
        assert!(
            std::process::Command::new("ntfscp")
                .arg(&image)
                .arg(&initial_file)
                .arg("/sample/single.txt")
                .status()
                .unwrap()
                .success()
        );
        let volume = ntfs_mft::Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let mut index = DirectoryIndex::new(std::fs::File::open(&image).unwrap()).unwrap();
        let volume_root = index.root_reference().unwrap();
        let mut sample = None;
        index
            .visit_children(
                volume_root,
                || false,
                |child| {
                    if child.directory
                        && String::from_utf16(&child.name).ok().as_deref() == Some("sample")
                    {
                        sample = Some(child.reference);
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        let reference = sample.expect("sample directory missing");
        let metadata = VerifiedObservation::new(&mft, index, 0, || Ok(())).unwrap();
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().to_path_buf();
        std::fs::write(root.join("single.txt"), b"a").unwrap();
        let watch = std::sync::Arc::new(
            super::super::direct_changes::ContinuousHints::open(&root).unwrap(),
        );
        let (signal, initial, _) = watch.begin_batch().unwrap();
        let baseline = std::rc::Rc::new(Cell::new(initial));
        let source_signal = signal.clone();
        let source_baseline = baseline.clone();
        let guarded = Guarded::new(
            Raw(&mft),
            move || {
                source_signal.ensure_unchanged(source_baseline.get())?;
                Ok(Checkpoint {
                    instance: [1; 16],
                    volume: [2; 16],
                    journal: 0,
                    generation: 0,
                    continuity: DirectContinuity::Observed,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let source = WithMetadata::new(
            guarded,
            |parent: &Path, link: &LinkIdentity| metadata.read(parent, link),
            |_, _: &Path| Ok(()),
        );
        let query = QuerySession::new(
            source,
            DirectoryNode {
                reference,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(128).unwrap(),
            128,
        )
        .unwrap();
        let mut observed = ObservedFollow {
            query,
            watch,
            signal,
            baseline,
            changed: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            root: root.clone(),
        };
        let mut old = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while let Some(entries) = observed
            .scan_next(65536, 1024, &mut || ControlFlow::Continue(()))
            .unwrap()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "initial image traversal timed out"
            );
            for entry in entries {
                if entry.entry.path == root.join("single.txt") {
                    old = Some(entry.entry.observed_bytes.apparent);
                }
            }
        }
        assert_eq!(old, Some(Bytes::Known(1)));
        let before = observed
            .query
            .totals
            .get(&*observed.query.source, 1)
            .unwrap()
            .unwrap()
            .1
            .apparent;
        let source_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(source_file.path(), b"changed").unwrap();
        let status = std::process::Command::new("ntfscp")
            .arg(&image)
            .arg(source_file.path())
            .arg("/sample/single.txt")
            .status()
            .unwrap();
        assert!(status.success());
        // The watched directory is separate from the unmounted image. This
        // exercises real notification delivery but is not a mounted-volume test.
        std::fs::write(root.join("single.txt"), b"changed").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut last = initial;
        let mut stable_since = std::time::Instant::now();
        loop {
            let generation = observed.signal.generation().unwrap();
            if generation != last {
                last = generation;
                stable_since = std::time::Instant::now();
            }
            if generation > initial
                && stable_since.elapsed() >= std::time::Duration::from_millis(150)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "watcher did not settle"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let entries = loop {
            assert!(
                std::time::Instant::now() < deadline,
                "image refresh timed out"
            );
            match observed.follow_next(1024, &mut || ControlFlow::Continue(())) {
                Ok(Some(entries)) => break entries,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(1))
                }
                Err(error) => panic!("image refresh failed: {error}"),
                Ok(None) => panic!("image refresh returned no update"),
            }
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entry.observed_bytes.apparent, Bytes::Known(7));
        let after = observed
            .query
            .totals
            .get(&*observed.query.source, 1)
            .unwrap()
            .unwrap()
            .1
            .apparent;
        assert!(matches!((before, after), (Bytes::Partial(a), Bytes::Partial(b)) if b == a + 6));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn pinned_scoped_source_streams_from_verified_mount() {
        let mount = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let pinned = std::sync::Arc::new(
            crate::scan::PinnedScopedIndex::open(&mount.join("sample")).unwrap(),
        );
        let root = pinned.root_reference();
        let source = pinned_scoped_directory_source(pinned, 1).unwrap();
        let mut position = None;
        let mut names = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "pinned stream did not finish"
            );
            let page = source
                .page(root, position.as_ref(), 1, 1, &mut || {
                    ControlFlow::Continue(())
                })
                .unwrap();
            names.extend(page.children.into_iter().map(|child| child.name));
            position = page.next;
            if position.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(names.iter().any(|name| name == "hello.txt"));
        assert!(names.iter().any(|name| name == "sub"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn pinned_service_rejects_missing_continuity_proof() {
        let mount = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let source = std::sync::Arc::new(
            crate::scan::PinnedScopedIndex::open(&mount.join("sample")).unwrap(),
        );
        let (_sender, requests) = direct_request_channel(1).unwrap();
        let error = serve_pinned_scoped_mft(
            source,
            || {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no continuity proof",
                ))
            },
            &(),
            128,
            1,
            requests,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn pinned_service_shutdown_interrupts_throttled_startup() {
        let mount = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let (sender, thread) = spawn_pinned_scoped_mft(
            mount.join("sample"),
            || Err(io::Error::other("checkpoint must not be needed")),
            128,
            1,
            1,
            std::time::Duration::from_secs(60),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sender.startup_status().entries_inspected == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "startup did not report progress"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(sender.startup_status().phase, DirectStartupPhase::Starting);
        let (reply, _) = direct_reply_channel();
        assert_eq!(
            sender
                .try_send(DirectRequest::Updates { limit: 1, reply })
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let start = std::time::Instant::now();
        sender.shutdown();
        let error = thread.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(sender.startup_status().phase, DirectStartupPhase::Stopped);
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    async fn pinned_service_queries_fixture_metadata_with_test_checkpoint() {
        let mount = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        // This synthetic checkpoint is for the disposable fixture only; it is
        // not evidence of continuity on a live NTFS volume.
        let checkpoint = Checkpoint {
            instance: [1; 16],
            volume: [2; 16],
            journal: 1,
            generation: 1,
            continuity: DirectContinuity::Fenced,
        };
        let (sender, thread) = spawn_pinned_scoped_mft(
            mount.join("sample"),
            move || Ok(checkpoint.clone()),
            128,
            1,
            1024,
            std::time::Duration::from_millis(1),
        )
        .unwrap();
        let mut cursor = None;
        let mut entries = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while sender.startup_status().phase == DirectStartupPhase::Starting {
            assert!(
                std::time::Instant::now() < deadline,
                "pinned startup did not finish"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(sender.startup_status().phase, DirectStartupPhase::Ready);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "pinned query did not finish"
            );
            let page = sender.page(1, cursor, 16, 16).await.unwrap();
            entries.extend(page.entries);
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert!(entries.iter().any(|entry| {
            entry
                .entry
                .path
                .file_name()
                .is_some_and(|name| name == "hello.txt")
        }));
        assert!(entries.iter().any(|entry| {
            entry
                .entry
                .path
                .file_name()
                .is_some_and(|name| name == "sub")
        }));
        sender.shutdown();
        thread.join().unwrap().unwrap();
    }

    #[test]
    fn streamed_directory_pages_are_bounded_single_use_and_cancellable() {
        struct Factory(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        struct Stream {
            parent: u64,
            step: u8,
            drops: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }
        impl Drop for Stream {
            fn drop(&mut self) {
                self.drops
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        impl BoundedChildStream for Stream {
            fn poll(&mut self, budget: usize) -> io::Result<ChildStreamPoll> {
                assert_eq!(budget, 1);
                let step = self.step;
                self.step += 1;
                Ok(match step {
                    0 | 2 => ChildStreamPoll::Child(Child {
                        reference: self.parent + u64::from(step) + 1,
                        directory: false,
                        name: format!("item-{step}").into(),
                    }),
                    1 => ChildStreamPoll::Pending,
                    _ => ChildStreamPoll::End,
                })
            }
        }
        impl ChildStreamFactory for Factory {
            type Stream = Stream;
            fn open(&self, parent: u64) -> io::Result<Stream> {
                Ok(Stream {
                    parent,
                    step: 0,
                    drops: self.0.clone(),
                })
            }
        }
        let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source = StreamDirectorySource::new(Factory(drops.clone()), 1).unwrap();
        let mut ready = || ControlFlow::Continue(());
        let first = source.page(10, None, 1, 1, &mut ready).unwrap();
        assert_eq!(first.children.len(), 1);
        let cursor = first.next.unwrap();
        let pending = source.page(10, Some(&cursor), 1, 1, &mut ready).unwrap();
        assert!(pending.children.is_empty());
        let next = pending.next.unwrap();
        assert!(
            matches!(source.page(10, Some(&cursor), 1, 1, &mut ready), Err(error) if error.kind() == io::ErrorKind::NotFound)
        );
        let second = source.page(10, Some(&next), 1, 1, &mut ready).unwrap();
        assert_eq!(second.children.len(), 1);
        let end = source
            .page(10, second.next.as_ref(), 1, 1, &mut ready)
            .unwrap();
        assert!(end.children.is_empty() && end.next.is_none());
        assert_eq!(drops.load(std::sync::atomic::Ordering::Relaxed), 1);

        let old = source
            .page(20, None, 1, 1, &mut ready)
            .unwrap()
            .next
            .unwrap();
        let new = source
            .page(30, None, 1, 1, &mut ready)
            .unwrap()
            .next
            .unwrap();
        assert!(
            matches!(source.page(20, Some(&old), 1, 1, &mut ready), Err(error) if error.kind() == io::ErrorKind::NotFound)
        );
        let mut cancel = || ControlFlow::Break(());
        assert!(
            matches!(source.page(30, Some(&new), 1, 1, &mut cancel), Err(error) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert_eq!(drops.load(std::sync::atomic::Ordering::Relaxed), 3);

        let source = StreamDirectorySource::new(Factory(drops), 2).unwrap();
        let scan = source
            .page(40, None, 1, 1, &mut ready)
            .unwrap()
            .next
            .unwrap();
        source.protect_position(&scan).unwrap();
        let old_query = source
            .page(50, None, 1, 1, &mut ready)
            .unwrap()
            .next
            .unwrap();
        let new_query = source
            .page(60, None, 1, 1, &mut ready)
            .unwrap()
            .next
            .unwrap();
        assert!(
            matches!(source.page(50, Some(&old_query), 1, 1, &mut ready), Err(error) if error.kind() == io::ErrorKind::NotFound)
        );
        assert!(source.page(40, Some(&scan), 1, 1, &mut ready).is_ok());
        assert!(source.page(60, Some(&new_query), 1, 1, &mut ready).is_ok());
    }

    #[test]
    fn client_page_cannot_evict_active_scan_cursor() {
        struct Factory;
        struct Stream(bool);
        impl ChildStreamFactory for Factory {
            type Stream = Stream;
            fn open(&self, _: u64) -> io::Result<Stream> {
                Ok(Stream(false))
            }
        }
        impl BoundedChildStream for Stream {
            fn poll(&mut self, _: usize) -> io::Result<ChildStreamPoll> {
                if std::mem::replace(&mut self.0, true) {
                    Ok(ChildStreamPoll::End)
                } else {
                    Ok(ChildStreamPoll::Pending)
                }
            }
        }
        let checkpoint = Checkpoint {
            instance: [1; 16],
            volume: [2; 16],
            journal: 1,
            generation: 1,
            continuity: DirectContinuity::Observed,
        };
        let raw = StreamDirectorySource::new(Factory, 1).unwrap();
        let guarded = Guarded::new(raw, move || Ok(checkpoint.clone()), |_, _: &Path| Ok(()));
        let source = WithMetadata::new(
            guarded,
            |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> { unreachable!() },
            |_, _: &Path| Ok(()),
        );
        let root = std::env::temp_dir().join("zdirstat-reserved-scan");
        let mut query = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: root,
            },
            MemoryFrontier::new(2).unwrap(),
            2,
        )
        .unwrap();
        assert!(
            query
                .scan_next(1, 1, || ControlFlow::Continue(()))
                .unwrap()
                .is_some()
        );
        let error = match query.page(1, None, 1, 1, || ControlFlow::Continue(())) {
            Ok(_) => panic!("client unexpectedly displaced the scan"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(!query.traversal.failed);
        assert!(
            query
                .scan_next(1, 1, || ControlFlow::Continue(()))
                .unwrap()
                .is_some()
        );
        assert!(
            query
                .scan_next(1, 1, || ControlFlow::Continue(()))
                .unwrap()
                .is_none()
        );
        assert!(
            query
                .page(1, None, 1, 1, || ControlFlow::Continue(()))
                .is_ok()
        );
    }

    #[test]
    fn cancelled_scan_releases_reserved_stream_after_page_advances() {
        struct Factory(std::rc::Rc<Cell<bool>>);
        struct Stream {
            cancel: std::rc::Rc<Cell<bool>>,
            first: bool,
        }
        impl ChildStreamFactory for Factory {
            type Stream = Stream;
            fn open(&self, _: u64) -> io::Result<Stream> {
                Ok(Stream {
                    cancel: self.0.clone(),
                    first: true,
                })
            }
        }
        impl BoundedChildStream for Stream {
            fn poll(&mut self, _: usize) -> io::Result<ChildStreamPoll> {
                if std::mem::replace(&mut self.first, false) {
                    Ok(ChildStreamPoll::Pending)
                } else {
                    self.cancel.set(true);
                    Ok(ChildStreamPoll::Child(Child {
                        reference: (1_u64 << 48) + 1,
                        directory: false,
                        name: "file".into(),
                    }))
                }
            }
        }
        let cancelled = std::rc::Rc::new(Cell::new(false));
        let checkpoint = Checkpoint {
            instance: [1; 16],
            volume: [2; 16],
            journal: 1,
            generation: 1,
            continuity: DirectContinuity::Observed,
        };
        let raw = StreamDirectorySource::new(Factory(cancelled.clone()), 1).unwrap();
        let guarded = Guarded::new(raw, move || Ok(checkpoint.clone()), |_, _: &Path| Ok(()));
        let source = WithMetadata::new(
            guarded,
            |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> { unreachable!() },
            |_, _: &Path| Ok(()),
        );
        let mut query = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: std::env::temp_dir(),
            },
            MemoryFrontier::new(2).unwrap(),
            2,
        )
        .unwrap();
        query.scan_next(1, 1, || ControlFlow::Continue(())).unwrap();
        let result = query.scan_next(1, 1, || {
            if cancelled.get() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Interrupted));
        cancelled.set(false);
        let raw = &query.source.source.source;
        assert!(
            raw.page(2, None, 1, 1, &mut || ControlFlow::Continue(()))
                .is_ok()
        );
    }

    #[test]
    fn rejected_first_page_releases_its_stream() {
        struct Factory(std::rc::Rc<Cell<usize>>);
        struct Stream(std::rc::Rc<Cell<usize>>);
        impl Drop for Stream {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        impl ChildStreamFactory for Factory {
            type Stream = Stream;
            fn open(&self, _: u64) -> io::Result<Stream> {
                Ok(Stream(self.0.clone()))
            }
        }
        impl BoundedChildStream for Stream {
            fn poll(&mut self, _: usize) -> io::Result<ChildStreamPoll> {
                Ok(ChildStreamPoll::Child(Child {
                    reference: 1,
                    directory: false,
                    name: "..".into(),
                }))
            }
        }
        let dropped = std::rc::Rc::new(Cell::new(0));
        let checkpoint = Checkpoint {
            instance: [1; 16],
            volume: [2; 16],
            journal: 1,
            generation: 1,
            continuity: DirectContinuity::Observed,
        };
        let raw = StreamDirectorySource::new(Factory(dropped.clone()), 1).unwrap();
        let source = Guarded::new(raw, move || Ok(checkpoint.clone()), |_, _: &Path| Ok(()));
        let result = children(&source, 1, &std::env::temp_dir(), None, 1, 1, || {
            ControlFlow::Continue(())
        });
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidData));
        assert_eq!(dropped.get(), 1);
    }

    #[test]
    fn native_scope_requires_full_reference_verification() {
        let temporary = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temporary.path()).unwrap();
        let (observed, issues) = crate::scan::observe_file(&root).unwrap();
        assert!(issues.is_empty());
        let object = observed.object.unwrap();
        let reference = u64::try_from(object.file).unwrap();
        let calls = Cell::new(0);
        let result = NativeScope::new(&root, reference, object.volume, |_| {
            calls.set(calls.get() + 1);
            Err(io::Error::new(io::ErrorKind::InvalidData, "stale sequence"))
        });
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidData));
        assert_eq!(calls.get(), 1);

        let scope = NativeScope::new(&root, reference, object.volume, |_| {
            calls.set(calls.get() + 1);
            Ok(())
        })
        .unwrap();
        scope.authorize(reference, &root).unwrap();
        assert_eq!(calls.get(), 3);
    }

    struct Source {
        generation: Cell<u64>,
        change_during_read: Cell<bool>,
        allowed: Cell<bool>,
        continuity: Cell<bool>,
        evidence: Cell<DirectContinuity>,
    }

    impl RecordSource for Source {
        fn count(&self) -> u64 {
            3
        }

        fn slot(&self, number: u64) -> io::Result<Slot> {
            if self.change_during_read.replace(false) {
                self.generation.set(self.generation.get() + 1);
            }
            Ok(match number {
                0 => Slot::Record(Record {
                    reference: 1_u64 << 48,
                    directory: true,
                    links: vec![],
                }),
                1 | 2 => Slot::Record(Record {
                    reference: (1_u64 << 48) | number,
                    directory: false,
                    links: vec![Link {
                        parent: 1_u64 << 48,
                        name: format!("file-{number}").into(),
                    }],
                }),
                _ => Slot::Unused,
            })
        }
    }

    impl DirectorySource for Source {
        type Position = Cursor;

        fn page(
            &self,
            parent: u64,
            position: Option<&Cursor>,
            max_work: usize,
            max_children: usize,
            cancelled: &mut dyn FnMut() -> ControlFlow<()>,
        ) -> io::Result<SourcePage<Cursor>> {
            let page = direct_mft::children_page(
                self,
                parent,
                position.copied().unwrap_or_default(),
                max_work,
                max_children,
                cancelled,
            )?;
            Ok(SourcePage {
                children: page.children,
                next: page.next,
            })
        }
    }

    impl FencedMft for Source {
        fn checkpoint(&self) -> io::Result<Checkpoint> {
            if !self.continuity.get() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "journal continuity unavailable",
                ));
            }
            Ok(Checkpoint {
                instance: [1; 16],
                volume: [2; 16],
                journal: 3,
                generation: self.generation.get(),
                continuity: self.evidence.get(),
            })
        }
        fn authorize_directory(&self, _: u64, _: &Path) -> io::Result<()> {
            if self.allowed.get() {
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            }
        }
    }

    fn source() -> Source {
        Source {
            generation: Cell::new(1),
            change_during_read: Cell::new(false),
            allowed: Cell::new(true),
            continuity: Cell::new(true),
            evidence: Cell::new(DirectContinuity::Fenced),
        }
    }

    #[cfg(windows)]
    #[test]
    fn stale_live_metadata_rejects_file_batch_before_publication() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        for name in ["file-1", "file-2"] {
            std::fs::write(root.join(name), b"actual content").unwrap();
        }
        let stale = std::rc::Rc::new(Cell::new(false));
        let stale_read = stale.clone();
        let source = WithMetadata::new(
            source(),
            move |parent: &Path, link: &LinkIdentity| {
                let (mut observation, issues) =
                    crate::scan::observe_file(&parent.join(&link.name))?;
                assert!(issues.is_empty());
                if stale_read.get() {
                    observation.bytes.apparent = crate::snapshot::Bytes::Known(0);
                }
                Ok(observation)
            },
            |_, _: &Path| Ok(()),
        )
        .with_native_follow_verification();
        let mut session = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(4).unwrap(),
            4,
        )
        .unwrap();
        while session
            .scan_next(3, 1, || ControlFlow::Continue(()))
            .unwrap()
            .is_some()
        {}
        stale.set(true);
        let hints = super::super::direct_changes::ChangeHints {
            directories: HashSet::new(),
            paths: [root.join("file-1")].into_iter().collect(),
            file_updates_only: true,
        };
        let error = session
            .begin_fenced_file_batch(&root, &hints, Box::new(|| Ok(())))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("full traversal"));
        assert!(session.file_batch.is_none());
        assert!(session.ready_file_updates.is_empty());
    }

    #[test]
    fn cancellation_before_empty_settlement_completion_invalidates_session() {
        let source = WithMetadata::new(
            source(),
            |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> { unreachable!() },
            |_, _: &Path| Ok(()),
        );
        let mut session = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: std::env::temp_dir(),
            },
            MemoryFrontier::new(4).unwrap(),
            4,
        )
        .unwrap();
        session.scan_exhausted = true;
        let calls = Cell::new(0);
        let result = session.scan_next(3, 1, || {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Interrupted));
        assert!(!session.traversal_complete);
        assert!(DirectQuery::verify(&session).is_err());
    }

    #[test]
    fn settled_hardlink_page_rejects_changed_links_and_metadata() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
        for change in [1, 2, 3] {
            let changed = std::rc::Rc::new(Cell::new(0_u8));
            let read_changed = changed.clone();
            let source = WithMetadata::new(
                source(),
                move |parent: &Path, link: &LinkIdentity| {
                    Ok(crate::scan::Observation {
                        path: parent.join(&link.name),
                        kind: EntryKind::File,
                        object: Some(ObjectId {
                            volume: 1,
                            file: if read_changed.get() == 3 { 43 } else { 42 },
                        }),
                        links: Some(if read_changed.get() == 1 || read_changed.get() == 3 {
                            1
                        } else {
                            2
                        }),
                        bytes: ByteSizes {
                            apparent: Bytes::Known(100),
                            allocated: Bytes::Known(64),
                        },
                        observed_at: std::time::SystemTime::UNIX_EPOCH,
                        modified_at: (read_changed.get() == 2)
                            .then_some(std::time::SystemTime::UNIX_EPOCH),
                        created_at: None,
                    })
                },
                |_, _: &Path| Ok(()),
            );
            let mut query = QuerySession::new(
                source,
                DirectoryNode {
                    reference: 1_u64 << 48,
                    id: 1,
                    path: std::env::temp_dir().join("direct-changed-links"),
                },
                MemoryFrontier::new(4).unwrap(),
                4,
            )
            .unwrap();
            while query
                .scan_next(3, 2, || ControlFlow::Continue(()))
                .unwrap()
                .is_some()
            {}
            assert!(
                query
                    .page(1, None, 3, 2, || ControlFlow::Continue(()))
                    .is_ok()
            );
            changed.set(change);
            assert!(
                query
                    .page(1, None, 3, 2, || ControlFlow::Continue(()))
                    .is_err()
            );
            assert!(DirectQuery::verify(&query).is_err());
            changed.set(0);
            assert!(
                query
                    .page(1, None, 3, 2, || ControlFlow::Continue(()))
                    .is_err()
            );
        }
    }

    #[test]
    fn query_session_settles_hardlinks_before_completion() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
        let root = std::env::temp_dir().join("direct-settled-links");
        let source = WithMetadata::new(
            source(),
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: Some(ObjectId {
                        volume: 1,
                        file: 42,
                    }),
                    links: Some(2),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(100),
                        allocated: Bytes::Known(64),
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let mut query = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: root,
            },
            MemoryFrontier::new(4).unwrap(),
            4,
        )
        .unwrap();
        let mut empty_batches = 0;
        for _ in 0..16 {
            match query.scan_next(3, 2, || ControlFlow::Continue(())).unwrap() {
                None => break,
                Some(entries) if entries.is_empty() => empty_batches += 1,
                Some(_) => {}
            }
        }
        assert!(query.traversal_complete);
        assert!(empty_batches > 0);
        let (_, bytes) = query.totals.get(&*query.source, 1).unwrap().unwrap();
        assert_eq!(bytes.apparent, Bytes::Partial(100));
        let page = query
            .page(1, None, 3, 2, || ControlFlow::Continue(()))
            .unwrap();
        assert_eq!(page.entries.len(), 2);
        assert_eq!(
            page.entries[0].entry.subtree_bytes.apparent,
            Bytes::Partial(100)
        );
        assert_eq!(page.entries[1].entry.subtree_bytes.apparent, Bytes::Unknown);
    }

    #[tokio::test]
    async fn live_query_publishes_settled_hardlink_total_before_finished() {
        use crate::api::direct_live::{DirectLiveEvent, DirectLiveHub};
        use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
        let (sender, worker) = spawn_direct_worker(4, move |requests| {
            let source = WithMetadata::new(
                source(),
                |parent: &Path, link: &LinkIdentity| {
                    Ok(crate::scan::Observation {
                        path: parent.join(&link.name),
                        kind: EntryKind::File,
                        object: Some(ObjectId {
                            volume: 1,
                            file: 42,
                        }),
                        links: Some(2),
                        bytes: ByteSizes {
                            apparent: Bytes::Known(100),
                            allocated: Bytes::Known(64),
                        },
                        observed_at: std::time::SystemTime::UNIX_EPOCH,
                        modified_at: None,
                        created_at: None,
                    })
                },
                |_, _: &Path| Ok(()),
            );
            let mut query = QuerySession::new(
                source,
                DirectoryNode {
                    reference: 1_u64 << 48,
                    id: 1,
                    path: std::env::temp_dir().join("direct-live-links"),
                },
                MemoryFrontier::new(4)?,
                4,
            )?;
            serve_direct_requests(&mut query, requests);
            Ok(())
        })
        .unwrap();
        let (_hub, mut events) = DirectLiveHub::start(sender.clone());
        let mut entries = 0;
        let mut final_total = None;
        let mut sequence = 0;
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            match event.as_ref() {
                DirectLiveEvent::Batch {
                    sequence: next,
                    entries: found,
                    directories,
                } => {
                    assert_eq!(*next, sequence + 1);
                    sequence = *next;
                    entries += found.len();
                    for directory in directories {
                        if directory.id.0 == 1 {
                            final_total = Some(directory.subtree_bytes.apparent);
                        }
                    }
                }
                DirectLiveEvent::Finished { sequence: last } => {
                    assert_eq!(*last, sequence);
                    break;
                }
                DirectLiveEvent::Invalidated { .. } => panic!("MFT query was invalidated"),
            }
        }
        assert_eq!(entries, 2);
        assert_eq!(final_total, Some(Bytes::Partial(100)));
        assert!(!sender.migration_metadata_complete());
        sender.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn query_session_rejects_unknown_continuity() {
        let base = source();
        base.evidence.set(DirectContinuity::Unknown);
        let source = WithMetadata::new(
            base,
            |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> { unreachable!() },
            |_, _: &Path| Ok(()),
        );
        let result = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: std::env::temp_dir().join("direct-unknown"),
            },
            MemoryFrontier::new(4).unwrap(),
            4,
        );
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Unsupported));
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn observed_worker_advertises_weak_evidence_and_fails_missing_root() {
        let temp = tempfile::tempdir().unwrap();
        let result = spawn_observed_scoped_mft(
            temp.path().join("missing"),
            64,
            1,
            100,
            std::time::Duration::from_millis(10),
        );
        // Windows captures the root identity before admitting a worker. Other
        // platforms can discover the missing root in the worker itself.
        #[cfg(windows)]
        {
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::NotFound));
        }
        #[cfg(not(windows))]
        {
            let (sender, worker) = result.unwrap();
            assert_eq!(
                sender.startup_status().continuity,
                DirectContinuity::Observed
            );
            assert!(worker.join().unwrap().is_err());
            assert_eq!(sender.startup_status().phase, DirectStartupPhase::Failed);
            assert_eq!(
                sender.startup_status().continuity,
                DirectContinuity::Observed
            );
        }
    }

    #[test]
    fn observed_generation_only_produces_partial_entries() {
        let base = source();
        base.evidence.set(DirectContinuity::Observed);
        let root = std::env::temp_dir().join("direct-observed");
        let source = WithMetadata::new(
            base,
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: crate::snapshot::EntryKind::File,
                    object: None,
                    links: Some(1),
                    bytes: crate::snapshot::ByteSizes {
                        apparent: crate::snapshot::Bytes::Known(3),
                        allocated: crate::snapshot::Bytes::Known(4),
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let mut query = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: root,
            },
            MemoryFrontier::new(4).unwrap(),
            4,
        )
        .unwrap();
        query.identities.max_entries = 1;
        let entries = query
            .scan_next(3, 2, || ControlFlow::Continue(()))
            .unwrap()
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            query.lookup(entries[0].entry.id.0).unwrap().path,
            entries[0].entry.path
        );
        assert_eq!(
            query.lookup(entries[1].entry.id.0).unwrap().path,
            entries[1].entry.path
        );
        assert!(entries.iter().all(|entry| entry.entry.coverage
            == crate::snapshot::Coverage::Partial
            && entry.direct_coverage == crate::snapshot::Coverage::Partial));
        assert_eq!(
            query.traversal.checkpoint.continuity,
            DirectContinuity::Observed
        );
    }

    #[test]
    fn direct_pages_and_traversal_exclude_only_registered_internal_directories() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let internal = root.join("file-1");
        std::fs::create_dir(&internal).unwrap();
        let _registration =
            crate::scan::internal_paths::InternalDirectory::register(&internal).unwrap();
        let source = WithMetadata::new(
            source(),
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: None,
                    links: None,
                    bytes: ByteSizes {
                        apparent: Bytes::Known(1),
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let checkpoint = source.checkpoint().unwrap();
        let make_traversal = || {
            Traversal::new(
                checkpoint.clone(),
                DirectoryNode {
                    reference: 1_u64 << 48,
                    id: 1,
                    path: root.clone(),
                },
                MemoryFrontier::new(4).unwrap(),
            )
            .unwrap()
        };
        let mut page_source = make_traversal();
        let mut page_ids = IdentityCache::new(checkpoint.clone(), 8, 1024).unwrap();
        let page = page_source
            .observed_directory_page(&source, &mut page_ids, 1, None, 3, 2, || {
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].observation.path, root.join("file-2"));
        let mut scan_source = make_traversal();
        let mut scan_ids = IdentityCache::new(checkpoint, 8, 1024).unwrap();
        let batch = scan_source
            .next_batch(&source, &mut scan_ids, 3, 2, || ControlFlow::Continue(()))
            .unwrap()
            .unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].observation.path, root.join("file-2"));
    }

    #[test]
    fn pages_are_bounded_and_cursor_rejects_a_changed_generation() {
        let source = source();
        let parent = 1_u64 << 48;
        let first = children(&source, parent, &std::env::temp_dir(), None, 3, 1, || {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(first.children.len(), 1);
        let cursor = first.next.unwrap();
        let mut handles = CursorStore::new(source.checkpoint().unwrap(), 1).unwrap();
        let first_handle = handles.insert(cursor.clone()).unwrap();
        assert_eq!(handles.resolve(&source, &first_handle).unwrap(), cursor);
        let second_handle = handles.insert(cursor.clone()).unwrap();
        assert!(handles.resolve(&source, &first_handle).is_err());
        assert_eq!(handles.resolve(&source, &second_handle).unwrap(), cursor);
        let second = children(
            &source,
            parent,
            &std::env::temp_dir(),
            Some(&cursor),
            3,
            1,
            || ControlFlow::Continue(()),
        )
        .unwrap();
        assert_eq!(second.children.len(), 1);
        assert_ne!(first.children[0].name, second.children[0].name);
        source.generation.set(2);
        assert!(handles.resolve(&source, &second_handle).is_err());
        assert!(
            children(
                &source,
                parent,
                &std::env::temp_dir(),
                Some(&cursor),
                3,
                1,
                || { ControlFlow::Continue(()) }
            )
            .is_err()
        );
        source.generation.set(1);
        assert!(
            children(
                &source,
                parent + 1,
                &std::env::temp_dir(),
                Some(&cursor),
                3,
                1,
                || { ControlFlow::Continue(()) }
            )
            .is_err()
        );
    }

    #[test]
    fn change_during_read_and_unauthorized_scope_never_return_a_page() {
        let source = source();
        let parent = 1_u64 << 48;
        source.change_during_read.set(true);
        assert!(
            children(&source, parent, &std::env::temp_dir(), None, 3, 2, || {
                ControlFlow::Continue(())
            })
            .is_err()
        );
        source.allowed.set(false);
        assert_eq!(
            children(&source, parent, &std::env::temp_dir(), None, 3, 2, || {
                ControlFlow::Continue(())
            })
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        source.allowed.set(true);
        source.continuity.set(false);
        assert_eq!(
            children(&source, parent, &std::env::temp_dir(), None, 3, 2, || {
                ControlFlow::Continue(())
            })
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn cancellation_and_unbounded_requests_are_rejected() {
        let source = source();
        let parent = 1_u64 << 48;
        assert_eq!(
            children(&source, parent, &std::env::temp_dir(), None, 3, 2, || {
                ControlFlow::Break(())
            })
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(
            children(
                &source,
                parent,
                &std::env::temp_dir(),
                None,
                MAX_RECORDS + 1,
                2,
                || { ControlFlow::Continue(()) }
            )
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn rejects_a_directory_provider_that_exceeds_its_result_limit() {
        struct Overproducing;
        impl DirectorySource for Overproducing {
            type Position = u64;
            fn page(
                &self,
                _: u64,
                _: Option<&u64>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<SourcePage<u64>> {
                Ok(SourcePage {
                    children: vec![
                        Child {
                            reference: 1,
                            directory: false,
                            name: "a".into(),
                        },
                        Child {
                            reference: 2,
                            directory: false,
                            name: "a".into(),
                        },
                    ],
                    next: None,
                })
            }
        }
        let source = Guarded::new(
            Overproducing,
            || {
                Ok(Checkpoint {
                    instance: [1; 16],
                    volume: [2; 16],
                    journal: 3,
                    generation: 4,
                    continuity: DirectContinuity::Fenced,
                })
            },
            |_: u64, _: &Path| Ok(()),
        );
        assert_eq!(
            children(&source, 1, &std::env::temp_dir(), None, 1, 1, || {
                ControlFlow::Continue(())
            })
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            children(&source, 1, &std::env::temp_dir(), None, 2, 2, || {
                ControlFlow::Continue(())
            })
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn temporary_link_identities_survive_cache_sized_scans_and_expire_by_generation() {
        let checkpoint = source().checkpoint().unwrap();
        let mut cache = IdentityCache::temporary(checkpoint.clone()).unwrap();
        // The temporary store must preserve identities even past the in-memory
        // cache's configured capacity, while retaining no file metadata.
        cache.max_entries = 2;
        let first = LinkIdentity {
            parent: 10,
            reference: 20,
            name: "first".into(),
        };
        let first_id = cache.intern(&checkpoint, first.clone()).unwrap();
        let alias = LinkIdentity {
            parent: 10,
            reference: 20,
            name: "alias".into(),
        };
        let alias_id = cache.intern(&checkpoint, alias.clone()).unwrap();
        assert_ne!(first_id, alias_id);
        #[cfg(unix)]
        let native_name = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(vec![b'f', 0xff])
        };
        #[cfg(windows)]
        let native_name = {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[u16::from(b'f'), 0xd800])
        };
        #[cfg(any(unix, windows))]
        {
            let native = LinkIdentity {
                parent: 10,
                reference: 21,
                name: native_name,
            };
            let id = cache.intern(&checkpoint, native.clone()).unwrap();
            assert_eq!(cache.resolve_owned(&checkpoint, id).unwrap(), native);
            assert_eq!(
                cache
                    .known_link_owned(&checkpoint, 10, &native.name)
                    .unwrap(),
                Some((id, native))
            );
        }
        for number in 0..300 {
            cache
                .intern(
                    &checkpoint,
                    LinkIdentity {
                        parent: 10,
                        reference: 100 + number,
                        name: format!("file-{number}").into(),
                    },
                )
                .unwrap();
        }
        assert_eq!(cache.resolve_owned(&checkpoint, first_id).unwrap(), first);
        assert_eq!(
            cache
                .known_link_owned(&checkpoint, 10, std::ffi::OsStr::new("alias"))
                .unwrap(),
            Some((alias_id, alias))
        );
        assert_eq!(cache.intern(&checkpoint, first.clone()).unwrap(), first_id);
        let mut replacement = first.clone();
        replacement.reference += 1 << 48;
        assert_eq!(
            cache.intern(&checkpoint, replacement).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        cache.temporary.as_ref().unwrap().connection.execute_batch(
            "CREATE TRIGGER reject_link BEFORE INSERT ON links BEGIN SELECT RAISE(FAIL, 'injected failure'); END;"
        ).unwrap();
        assert!(
            cache
                .intern(
                    &checkpoint,
                    LinkIdentity {
                        parent: 10,
                        reference: 30,
                        name: "failed".into()
                    }
                )
                .is_err()
        );
        assert_eq!(cache.resolve_owned(&checkpoint, first_id).unwrap(), first);
        cache
            .temporary
            .as_ref()
            .unwrap()
            .connection
            .execute_batch("DROP TRIGGER reject_link")
            .unwrap();
        let directory = cache
            .temporary
            .as_ref()
            .unwrap()
            .directory
            .path()
            .to_owned();
        let mut next = checkpoint.clone();
        next.instance[0] ^= 1;
        cache.advance(next.clone());
        assert!(cache.resolve_owned(&checkpoint, first_id).is_err());
        assert_eq!(
            cache.resolve_owned(&next, first_id).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(cache.intern(&next, first.clone()).unwrap() > alias_id);
        cache.temporary.as_ref().unwrap().connection.execute_batch(
            "CREATE TRIGGER reject_reset BEFORE DELETE ON links BEGIN SELECT RAISE(FAIL, 'injected reset failure'); END;"
        ).unwrap();
        let mut failed_generation = next.clone();
        failed_generation.instance[0] ^= 2;
        cache.advance(failed_generation.clone());
        assert!(cache.intern(&failed_generation, first).is_err());
        assert!(cache.resolve_owned(&failed_generation, first_id).is_err());
        drop(cache);
        assert!(!directory.exists());
    }

    #[test]
    fn link_ids_distinguish_hard_links_and_never_alias_after_eviction_or_restart() {
        let checkpoint = source().checkpoint().unwrap();
        let mut cache = IdentityCache::new(checkpoint.clone(), 2, 64).unwrap();
        let a = LinkIdentity {
            parent: 10,
            reference: 20,
            name: "first".into(),
        };
        let b = LinkIdentity {
            parent: 10,
            reference: 20,
            name: "second".into(),
        };
        let a_id = cache.intern(&checkpoint, a.clone()).unwrap();
        let b_id = cache.intern(&checkpoint, b.clone()).unwrap();
        assert_ne!(a_id, b_id);
        let mut separate = IdentityCache::new(checkpoint.clone(), 2, 64).unwrap();
        let left_id = separate.intern(&checkpoint, a.clone()).unwrap();
        let mut other_parent = a.clone();
        other_parent.parent += 1;
        let right_id = separate.intern(&checkpoint, other_parent.clone()).unwrap();
        assert_ne!(left_id, right_id);
        assert_eq!(
            separate
                .known_link(
                    &checkpoint,
                    other_parent.parent,
                    std::ffi::OsStr::new("first")
                )
                .unwrap(),
            Some((right_id, &other_parent))
        );
        assert_eq!(
            cache
                .known_link(&checkpoint, 10, std::ffi::OsStr::new("first"))
                .unwrap(),
            Some((a_id, &a))
        );
        assert_eq!(
            cache
                .known_link(&checkpoint, 10, std::ffi::OsStr::new("second"))
                .unwrap(),
            Some((b_id, &b))
        );
        let mut replaced = a.clone();
        replaced.reference = (1_u64 << 48) | a.reference;
        assert_eq!(
            cache.intern(&checkpoint, replaced).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(cache.resolve(&checkpoint, a_id).unwrap(), &a);
        let mut weaker = checkpoint.clone();
        weaker.continuity = DirectContinuity::Observed;
        assert!(cache.resolve(&weaker, a_id).is_err());
        assert_eq!(cache.resolve(&checkpoint, a_id).unwrap(), &a);
        assert_eq!(cache.intern(&checkpoint, a.clone()).unwrap(), a_id);
        let c_id = cache
            .intern(
                &checkpoint,
                LinkIdentity {
                    parent: 10,
                    reference: 21,
                    name: "third".into(),
                },
            )
            .unwrap();
        assert_eq!(
            cache.resolve(&checkpoint, a_id).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_ne!(c_id, a_id);
        assert!(
            cache
                .known_link(&checkpoint, 10, std::ffi::OsStr::new("first"))
                .unwrap()
                .is_none()
        );
        let mut restarted = checkpoint.clone();
        restarted.instance[0] += 1;
        cache.advance(restarted.clone());
        assert!(cache.resolve(&checkpoint, b_id).is_err());
        assert!(
            cache
                .known_link(&checkpoint, 10, std::ffi::OsStr::new("second"))
                .is_err()
        );
        assert!(
            cache
                .known_link(&restarted, 10, std::ffi::OsStr::new("second"))
                .unwrap()
                .is_none()
        );
        let new_id = cache.intern(&restarted, b).unwrap();
        assert!(new_id > c_id);
        assert!(cache.resolve(&restarted, b_id).is_err());
    }

    #[test]
    fn changed_branch_is_prioritized_without_skipping_other_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let target = root.join("changed");
        let hints = super::super::direct_changes::ChangeHints {
            directories: std::collections::HashSet::from([root.clone(), target.clone()]),
            paths: std::collections::HashSet::from([target.clone()]),
            file_updates_only: false,
        };
        let mut queue = TemporaryFrontier::with_hints(Some(hints)).unwrap();
        queue
            .enqueue(DirectoryNode {
                reference: 1,
                id: 1,
                path: root.clone(),
            })
            .unwrap();
        assert_eq!(queue.dequeue().unwrap().unwrap().path, root);
        queue
            .enqueue(DirectoryNode {
                reference: 2,
                id: 2,
                path: root.join("other"),
            })
            .unwrap();
        queue
            .enqueue(DirectoryNode {
                reference: 3,
                id: 3,
                path: target.clone(),
            })
            .unwrap();
        queue
            .enqueue(DirectoryNode {
                reference: 4,
                id: 4,
                path: root.join("later"),
            })
            .unwrap();
        assert_eq!(queue.dequeue().unwrap().unwrap().path, target);
        assert_eq!(queue.dequeue().unwrap().unwrap().path, root.join("other"));
        assert_eq!(queue.dequeue().unwrap().unwrap().path, root.join("later"));
        assert!(queue.dequeue().unwrap().is_none());
    }

    #[test]
    fn watcher_change_hints_prioritize_the_changed_branch() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let target = root.join("changed");
        std::fs::create_dir(&target).unwrap();
        let pending = std::sync::Arc::new(super::super::direct_changes::PendingChanges::new(&root));
        let (sender, _requests) = direct_request_channel(1).unwrap();
        *sender.startup.pending_changes.lock().unwrap() = Some(pending.clone());
        let watch = super::super::direct_changes::ProvisionalChangeWatch::open_with_change_flag(
            &root,
            None,
            Some(pending.clone()),
        )
        .unwrap();
        std::fs::write(target.join("item"), b"data").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while watch.generation().unwrap() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "watch did not report the change"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        drop(watch);
        let mut queue = TemporaryFrontier::with_hints(sender.take_change_hints()).unwrap();
        assert!(sender.take_change_hints().is_none());
        queue
            .enqueue(DirectoryNode {
                reference: 1,
                id: 1,
                path: root.join("other"),
            })
            .unwrap();
        queue
            .enqueue(DirectoryNode {
                reference: 2,
                id: 2,
                path: target.clone(),
            })
            .unwrap();
        assert_eq!(queue.dequeue().unwrap().unwrap().path, target);
        assert_eq!(queue.dequeue().unwrap().unwrap().path, root.join("other"));
    }

    #[test]
    fn file_change_candidates_require_known_verified_single_link_files() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
        let root = std::env::temp_dir().join("zdirstat-known-file-update");
        let path = root.join("file");
        let reference = (3_u64 << 48) | 42;
        let current_reference = Cell::new(reference);
        let links = Cell::new(1_u64);
        let source = WithMetadata::new(
            source(),
            |parent: &Path, link: &LinkIdentity| {
                if link.reference != current_reference.get() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "replaced reference",
                    ));
                }
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: Some(ObjectId {
                        volume: 2,
                        file: u128::from(link.reference),
                    }),
                    links: Some(links.get()),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(7),
                        allocated: Bytes::Known(8),
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let checkpoint = source.checkpoint().unwrap();
        let parent = 1_u64 << 48;
        let traversal = Traversal::<Cursor, _>::new(
            checkpoint.clone(),
            DirectoryNode {
                reference: parent,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(2).unwrap(),
        )
        .unwrap();
        let mut identities = IdentityCache::new(checkpoint.clone(), 2, 128).unwrap();
        let id = identities
            .intern(
                &checkpoint,
                LinkIdentity {
                    parent,
                    reference,
                    name: "file".into(),
                },
            )
            .unwrap();
        let mut hints = super::super::direct_changes::ChangeHints {
            directories: HashSet::new(),
            paths: HashSet::from([path.clone()]),
            file_updates_only: true,
        };
        let resolve = |hints: &super::super::direct_changes::ChangeHints, paths: &[PathBuf]| {
            traversal.resolve_known_file_updates(&source, &identities, &root, hints, paths, || {
                ControlFlow::Continue(())
            })
        };
        let result = resolve(&hints, std::slice::from_ref(&path)).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(
            (result[0].id, result[0].parent_id, result[0].link.reference),
            (id, 1, reference)
        );
        hints.file_updates_only = false;
        assert!(resolve(&hints, std::slice::from_ref(&path)).is_err());
        hints.file_updates_only = true;
        let unknown = root.join("unknown");
        hints.paths.insert(unknown.clone());
        assert_eq!(
            resolve(&hints, &[unknown]).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        current_reference.set(reference + (1_u64 << 48));
        assert!(resolve(&hints, std::slice::from_ref(&path)).is_err());
        current_reference.set(reference);
        links.set(2);
        assert!(resolve(&hints, std::slice::from_ref(&path)).is_err());
        links.set(1);
        source.source.allowed.set(false);
        assert!(resolve(&hints, std::slice::from_ref(&path)).is_err());
        source.source.allowed.set(true);
        assert_eq!(
            traversal
                .resolve_known_file_updates(
                    &source,
                    &identities,
                    &root,
                    &hints,
                    std::slice::from_ref(&path),
                    || ControlFlow::Break(())
                )
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(resolve(&hints, &[path.clone(), path.clone()]).is_err());
        source.source.generation.set(checkpoint.generation + 1);
        assert!(resolve(&hints, std::slice::from_ref(&path)).is_err());
        source.source.generation.set(checkpoint.generation);
        source.source.evidence.set(DirectContinuity::Observed);
        let observed = source.checkpoint().unwrap();
        let observed_traversal = Traversal::<Cursor, _>::new(
            observed.clone(),
            DirectoryNode {
                reference: parent,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(2).unwrap(),
        )
        .unwrap();
        let mut observed_ids = IdentityCache::new(observed.clone(), 2, 128).unwrap();
        observed_ids
            .intern(
                &observed,
                LinkIdentity {
                    parent,
                    reference,
                    name: "file".into(),
                },
            )
            .unwrap();
        assert!(
            observed_traversal
                .resolve_known_file_updates(
                    &source,
                    &observed_ids,
                    &root,
                    &hints,
                    std::slice::from_ref(&path),
                    || ControlFlow::Continue(())
                )
                .is_err()
        );
    }

    #[test]
    fn path_lookup_rechecks_scope_and_source_generation() {
        let source = source();
        let checkpoint = source.checkpoint().unwrap();
        let root = std::env::temp_dir().join("zdirstat-path-lookup");
        let traversal = Traversal::<Cursor, _>::new(
            checkpoint,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(4).unwrap(),
        )
        .unwrap();
        assert_eq!(
            traversal
                .lookup_directory_path(&source, &root)
                .unwrap()
                .unwrap()
                .id,
            1
        );
        source.allowed.set(false);
        assert!(traversal.lookup_directory_path(&source, &root).is_err());
        source.allowed.set(true);
        source.generation.set(source.generation.get() + 1);
        assert!(traversal.lookup_directory_path(&source, &root).is_err());
        assert!(
            traversal
                .lookup_directory_path(&source, &root.join("missing"))
                .is_err()
        );
    }

    #[test]
    fn changed_directories_require_known_authorized_parents_and_current_generation() {
        let source = source();
        let root = std::env::temp_dir().join("zdirstat-changed-paths");
        let mut traversal = Traversal::<Cursor, _>::new(
            source.checkpoint().unwrap(),
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(4).unwrap(),
        )
        .unwrap();
        let child = root.join("child");
        traversal
            .frontier
            .enqueue(DirectoryNode {
                reference: 2_u64 << 48,
                id: 2,
                path: child.clone(),
            })
            .unwrap();
        let result = traversal
            .changed_directories(
                &source,
                &root,
                &[
                    child.join("new-file"),
                    child.clone(),
                    child.join("removed-file"),
                ],
            )
            .unwrap();
        assert_eq!(
            result.iter().map(|node| &node.path).collect::<Vec<_>>(),
            vec![&root, &child]
        );
        assert!(
            traversal
                .changed_directories(&source, &root, &[root.join("unknown").join("file")])
                .is_err()
        );
        assert!(
            traversal
                .changed_directories(&source, &root, &vec![child.clone(); 8193])
                .is_err()
        );
        assert!(
            traversal
                .changed_directories(&source, &root, &[root.join("..").join("outside")])
                .is_err()
        );
        source.allowed.set(false);
        assert!(
            traversal
                .changed_directories(&source, &root, std::slice::from_ref(&child))
                .is_err()
        );
        source.allowed.set(true);
        source.generation.set(source.generation.get() + 1);
        assert!(
            traversal
                .changed_directories(&source, &root, &[child])
                .is_err()
        );
    }

    #[test]
    fn retired_frontier_rechecks_identity_on_replacement_generation() {
        let source = source();
        let root = std::env::temp_dir().join("zdirstat-retired-frontier");
        let child = root.join("child");
        let make_retired = |volume: [u8; 16]| {
            let mut checkpoint = source.checkpoint().unwrap();
            checkpoint.instance = [9; 16];
            checkpoint.volume = volume;
            let mut frontier = TemporaryFrontier::new().unwrap();
            frontier
                .enqueue(DirectoryNode {
                    reference: 1_u64 << 48,
                    id: 1,
                    path: root.clone(),
                })
                .unwrap();
            frontier
                .enqueue(DirectoryNode {
                    reference: 2_u64 << 48,
                    id: 2,
                    path: child.clone(),
                })
                .unwrap();
            RetiredDirectories {
                checkpoint,
                frontier,
            }
        };
        let paths = [child.join("changed")];
        let candidates =
            revalidate_retired_directories(make_retired([2; 16]), &source, &root, Some(&paths))
                .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].path, child);
        assert!(
            revalidate_retired_directories(make_retired([3; 16]), &source, &root, Some(&paths))
                .is_err()
        );
        assert!(
            revalidate_retired_directories(make_retired([2; 16]), &source, &root, None).is_err()
        );
        source.allowed.set(false);
        assert!(
            revalidate_retired_directories(make_retired([2; 16]), &source, &root, Some(&paths))
                .is_err()
        );
    }

    #[test]
    fn frontiers_resolve_exact_paths_and_reject_conflicting_directory_identities() {
        fn exercise(frontier: &mut impl DirectoryFrontier, root: &Path) {
            let directory = root.join("child");
            frontier
                .enqueue(DirectoryNode {
                    reference: 11,
                    id: 1,
                    path: root.to_owned(),
                })
                .unwrap();
            frontier
                .enqueue(DirectoryNode {
                    reference: 22,
                    id: 2,
                    path: directory.clone(),
                })
                .unwrap();
            assert_eq!(
                frontier.lookup_path(&directory).unwrap().unwrap().reference,
                22
            );
            assert!(
                frontier
                    .lookup_path(&root.join("missing"))
                    .unwrap()
                    .is_none()
            );
            assert!(
                frontier
                    .enqueue(DirectoryNode {
                        reference: 33,
                        id: 3,
                        path: directory.clone()
                    })
                    .is_err()
            );
            assert_eq!(frontier.dequeue().unwrap().unwrap().id, 1);
            assert_eq!(frontier.dequeue().unwrap().unwrap().id, 2);
            assert_eq!(frontier.lookup_path(&directory).unwrap().unwrap().id, 2);
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        exercise(&mut MemoryFrontier::new(4).unwrap(), &root);
        exercise(&mut TemporaryFrontier::new().unwrap(), &root);
        #[cfg(windows)]
        {
            let verbatim = std::fs::canonicalize(temp.path()).unwrap();
            let plain = dunce::simplified(&verbatim).to_owned();
            let mut memory = MemoryFrontier::new(2).unwrap();
            let mut temporary = TemporaryFrontier::new().unwrap();
            for frontier in [
                &mut memory as &mut dyn DirectoryFrontier,
                &mut temporary as &mut dyn DirectoryFrontier,
            ] {
                frontier
                    .enqueue(DirectoryNode {
                        reference: 1,
                        id: 1,
                        path: verbatim.clone(),
                    })
                    .unwrap();
                assert_eq!(frontier.lookup_path(&plain).unwrap().unwrap().id, 1);
                assert!(
                    frontier
                        .enqueue(DirectoryNode {
                            reference: 2,
                            id: 2,
                            path: plain.clone()
                        })
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn temporary_frontier_keeps_only_directory_paths_and_rejects_cycles() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("root");
        let child = root.join("child");
        let mut queue = TemporaryFrontier::new().unwrap();
        let private_path = queue._directory.path().to_owned();
        assert!(private_path.join("frontier.sqlite").is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&private_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
        queue
            .enqueue(DirectoryNode {
                reference: u64::MAX,
                id: 1,
                path: root.clone(),
            })
            .unwrap();
        queue
            .enqueue(DirectoryNode {
                reference: 7,
                id: 2,
                path: child.clone(),
            })
            .unwrap();
        let first = queue.dequeue().unwrap().unwrap();
        assert_eq!(
            (first.reference, first.id, first.path),
            (u64::MAX, 1, root.clone())
        );
        let second = queue.dequeue().unwrap().unwrap();
        assert_eq!((second.reference, second.id, second.path), (7, 2, child));
        assert!(queue.dequeue().unwrap().is_none());
        let retained = queue.lookup(1).unwrap().unwrap();
        assert_eq!(
            (retained.reference, retained.path),
            (u64::MAX, root.clone())
        );
        assert!(queue.lookup(999).unwrap().is_none());
        assert_eq!(
            queue
                .enqueue(DirectoryNode {
                    reference: 8,
                    id: 2,
                    path: root.clone()
                })
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            queue
                .enqueue(DirectoryNode {
                    reference: 8,
                    id: 0,
                    path: root.clone()
                })
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            queue
                .enqueue(DirectoryNode {
                    reference: u64::MAX,
                    id: 3,
                    path: root
                })
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        drop(queue);
        assert!(!private_path.exists());
    }

    #[test]
    fn memory_frontier_retains_directory_identity_after_dequeue() {
        let root = std::env::temp_dir().join("zdirstat-frontier-root");
        let mut queue = MemoryFrontier::new(2).unwrap();
        queue
            .enqueue(DirectoryNode {
                reference: 42,
                id: 1,
                path: root.clone(),
            })
            .unwrap();
        assert_eq!(queue.dequeue().unwrap().unwrap().reference, 42);
        assert_eq!(queue.lookup(1).unwrap().unwrap().path, root.clone());
        assert!(queue.lookup(2).unwrap().is_none());
        assert_eq!(
            queue
                .enqueue(DirectoryNode {
                    reference: 43,
                    id: 1,
                    path: root
                })
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn continuous_watcher_invalidates_worker_even_if_its_own_watch_misses_change() {
        use std::sync::atomic::{AtomicU8, Ordering};
        let continuous_root = tempfile::tempdir().unwrap();
        let worker_root = tempfile::tempdir().unwrap();
        let watch =
            super::super::direct_changes::ContinuousHints::open(continuous_root.path()).unwrap();
        let worker =
            super::super::direct_changes::ProvisionalChangeWatch::open(worker_root.path()).unwrap();
        let signal = watch.signal();
        let worker_signal = worker.signal();
        let baseline = signal.generation().unwrap();
        let worker_baseline = worker_signal.generation().unwrap();
        let changed = AtomicU8::new(0);
        let checkpoint = source().checkpoint().unwrap();
        let proof = || Ok(checkpoint.clone());
        assert!(
            checked_observed_checkpoint(
                &worker_signal,
                worker_baseline,
                Some((&signal, baseline)),
                &changed,
                &proof
            )
            .is_ok()
        );
        std::fs::write(continuous_root.path().join("changed"), b"x").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while signal.generation().unwrap() == baseline {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(worker_signal.generation().unwrap(), worker_baseline);
        assert!(
            checked_observed_checkpoint(
                &worker_signal,
                worker_baseline,
                Some((&signal, baseline)),
                &changed,
                &proof
            )
            .is_err()
        );
        assert_eq!(changed.load(Ordering::Acquire), 1);
    }

    #[test]
    fn traversal_rejects_a_directory_path_reused_by_another_reference() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        struct ReplacedDirectory;
        impl DirectorySource for ReplacedDirectory {
            type Position = u8;
            fn page(
                &self,
                _: u64,
                position: Option<&u8>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<SourcePage<u8>> {
                Ok(SourcePage {
                    children: vec![Child {
                        reference: if position.is_none() { 42 } else { 43 },
                        directory: true,
                        name: "same".into(),
                    }],
                    next: position.is_none().then_some(1),
                })
            }
        }
        let checkpoint = source().checkpoint().unwrap();
        let guarded = Guarded::new(
            ReplacedDirectory,
            || Ok(checkpoint.clone()),
            |_, _: &Path| Ok(()),
        );
        let source = WithMetadata::new(
            guarded,
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::Directory,
                    object: None,
                    links: None,
                    bytes: ByteSizes {
                        apparent: Bytes::Unknown,
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let root = std::env::temp_dir().join("zdirstat-replaced-directory");
        let mut traversal = Traversal::new(
            checkpoint.clone(),
            DirectoryNode {
                reference: 1,
                id: 1,
                path: root.clone(),
            },
            TemporaryFrontier::new().unwrap(),
        )
        .unwrap();
        let mut ids = IdentityCache::new(checkpoint.clone(), 8, 1024).unwrap();
        let first = traversal
            .next_batch(&source, &mut ids, 1, 1, || ControlFlow::Continue(()))
            .unwrap()
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(
            traversal
                .lookup_directory_path(&source, &root.join("same"))
                .unwrap()
                .unwrap()
                .reference,
            42
        );
        assert!(
            traversal
                .next_batch(&source, &mut ids, 1, 1, || ControlFlow::Continue(()))
                .is_err()
        );
        assert!(traversal.failed);
    }

    #[test]
    fn cancellation_after_discovery_invalidates_provisional_totals() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};

        // Cancel before starting the aggregate transaction and after its first
        // item. Both cases must discard the whole provisional generation.
        for cancel_at in [1, 3] {
            let root = std::env::temp_dir().join("zdirstat-direct-root");
            let observed = Cell::new(0);
            let checks = Cell::new(0);
            let source = WithMetadata::new(
                source(),
                |parent: &Path, link: &LinkIdentity| {
                    observed.set(observed.get() + 1);
                    Ok(crate::scan::Observation {
                        path: parent.join(&link.name),
                        kind: EntryKind::File,
                        object: None,
                        links: Some(1),
                        bytes: ByteSizes {
                            apparent: Bytes::Known(1),
                            allocated: Bytes::Unknown,
                        },
                        observed_at: std::time::SystemTime::UNIX_EPOCH,
                        modified_at: None,
                        created_at: None,
                    })
                },
                |_, _: &Path| Ok(()),
            );
            let checkpoint = source.checkpoint().unwrap();
            let mut ids = IdentityCache::new(checkpoint.clone(), 4, 1024).unwrap();
            let mut totals = ProvisionalTotals::temporary(checkpoint.clone()).unwrap();
            let mut traversal = Traversal::new(
                checkpoint,
                DirectoryNode {
                    reference: 1_u64 << 48,
                    id: 1,
                    path: root,
                },
                MemoryFrontier::new(4).unwrap(),
            )
            .unwrap();
            let error = traversal
                .next_batch_with_totals(&source, &mut ids, &mut totals, 3, 2, || {
                    if observed.get() == 2 {
                        checks.set(checks.get() + 1);
                    }
                    if checks.get() == cancel_at {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                })
                .err()
                .expect("cancelled aggregate must fail");
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert_eq!(observed.get(), 2);
            assert_eq!(checks.get(), cancel_at);
            assert!(totals.failed && traversal.failed);
            assert!(totals.get(&source, 1).is_err());
        }
    }

    #[test]
    fn cancellation_on_exhausted_frontier_does_not_report_completion() {
        let source = WithMetadata::new(
            source(),
            |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> { unreachable!() },
            |_, _: &Path| Ok(()),
        );
        let checkpoint = source.checkpoint().unwrap();
        let mut ids = IdentityCache::new(checkpoint.clone(), 4, 1024).unwrap();
        let mut totals = ProvisionalTotals::temporary(checkpoint.clone()).unwrap();
        let mut traversal = Traversal::new(
            checkpoint,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: std::env::temp_dir().join("zdirstat-direct-root"),
            },
            MemoryFrontier::new(4).unwrap(),
        )
        .unwrap();
        assert!(traversal.frontier.dequeue().unwrap().is_some());
        let error = traversal
            .next_batch_with_totals(&source, &mut ids, &mut totals, 3, 1, || {
                ControlFlow::Break(())
            })
            .err()
            .expect("cancellation must not report a completed traversal");
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(totals.failed && traversal.failed);
    }

    #[test]
    fn traversal_rejects_change_during_aggregate_write() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        for change_at in [4, 5] {
            let reference = 1_u64 << 48;
            let root = std::env::temp_dir().join("zdirstat-direct-root");
            let checkpoint = source().checkpoint().unwrap();
            let after_read = Cell::new(None::<usize>);
            let guarded = Guarded::new(
                source(),
                || {
                    let mut current = checkpoint.clone();
                    if let Some(count) = after_read.get() {
                        let count = count + 1;
                        after_read.set(Some(count));
                        if count >= change_at {
                            current.generation += 1;
                        }
                    }
                    Ok(current)
                },
                |_, _: &Path| Ok(()),
            );
            let source = WithMetadata::new(
                guarded,
                |parent: &Path, link: &LinkIdentity| {
                    after_read.set(Some(0));
                    Ok(crate::scan::Observation {
                        path: parent.join(&link.name),
                        kind: EntryKind::File,
                        object: None,
                        links: Some(1),
                        bytes: ByteSizes {
                            apparent: Bytes::Known(1),
                            allocated: Bytes::Unknown,
                        },
                        observed_at: std::time::SystemTime::UNIX_EPOCH,
                        modified_at: None,
                        created_at: None,
                    })
                },
                |_, _: &Path| Ok(()),
            );
            let mut ids = IdentityCache::new(checkpoint.clone(), 4, 1024).unwrap();
            let mut totals = ProvisionalTotals::temporary(checkpoint.clone()).unwrap();
            let mut traversal = Traversal::new(
                checkpoint.clone(),
                DirectoryNode {
                    reference,
                    id: 1,
                    path: root,
                },
                MemoryFrontier::new(4).unwrap(),
            )
            .unwrap();
            let error = traversal
                .next_batch_with_totals(&source, &mut ids, &mut totals, 3, 1, || {
                    ControlFlow::Continue(())
                })
                .err()
                .expect("aggregate write must reject the changed source");
            assert!(error.to_string().contains("applying aggregate batch"));
            assert!(totals.failed);
            assert!(traversal.failed);
            assert!(totals.get(&source, 1).is_err());
        }
    }

    #[test]
    fn traversal_returns_bounded_observations_and_rejects_stale_lookups() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        let root = std::env::temp_dir().join("zdirstat-direct-root");
        let source = WithMetadata::new(
            source(),
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: None,
                    links: None,
                    bytes: ByteSizes {
                        apparent: Bytes::Known(1),
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let checkpoint = source.checkpoint().unwrap();
        let mut ids = IdentityCache::new(checkpoint.clone(), 4, 1024).unwrap();
        let mut traversal = Traversal::new(
            checkpoint.clone(),
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(4).unwrap(),
        )
        .unwrap();
        let first = traversal
            .next_batch(&source, &mut ids, 3, 1, || ControlFlow::Continue(()))
            .unwrap()
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].parent_id, 1);
        assert_eq!(first[0].observation.path, root.join(&first[0].link.name));
        let mut totals = ProvisionalTotals::new(checkpoint.clone(), 4).unwrap();
        totals.apply(1, &first[0]).unwrap();
        let (counts, bytes) = totals.get(&source, 1).unwrap().unwrap();
        assert_eq!(counts.files, 1);
        assert_eq!(bytes.apparent, Bytes::Unknown);
        assert!(totals.apply(1, &first[0]).is_err());
        assert!(totals.get(&source, 1).is_err());
        let mut live_totals = ProvisionalTotals::new(checkpoint.clone(), 4).unwrap();
        live_totals.apply(1, &first[0]).unwrap();
        let next = traversal
            .next_batch_with_totals(&source, &mut ids, &mut live_totals, 3, 1, || {
                ControlFlow::Continue(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(live_totals.get(&source, 1).unwrap().unwrap().0.files, 2);
        assert_eq!(
            traversal
                .lookup_entry(&source, &ids, first[0].id)
                .unwrap()
                .path,
            first[0].observation.path
        );
        assert_eq!(
            traversal
                .lookup_directory(&source, 1)
                .unwrap()
                .unwrap()
                .path,
            root
        );
        let page = traversal
            .directory_page(&source, 1, None, 3, 1, || ControlFlow::Continue(()))
            .unwrap();
        let observed = traversal
            .observed_directory_page(&source, &mut ids, 1, None, 3, 1, || {
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(observed.entries.len(), 1);
        assert_eq!(observed.entries[0].id, first[0].id);
        assert!(observed.next.is_some());
        let provisional = observed
            .entries
            .into_iter()
            .next()
            .unwrap()
            .into_provisional_indexed();
        assert_eq!(
            provisional.entry.coverage,
            crate::snapshot::Coverage::Partial
        );
        assert_eq!(provisional.entry.observed_bytes.apparent, Bytes::Known(1));
        assert_eq!(provisional.entry.subtree_bytes.apparent, Bytes::Unknown);
        let cursor = page.next.unwrap();
        assert_eq!(page.children.len(), 1);
        assert_eq!(
            traversal
                .directory_page(
                    &source,
                    1,
                    Some(&cursor),
                    3,
                    1,
                    || ControlFlow::Continue(())
                )
                .unwrap()
                .children
                .len(),
            1
        );
        assert!(
            traversal
                .directory_page(&source, 999, None, 3, 1, || ControlFlow::Continue(()))
                .is_err()
        );
        source.source.generation.set(2);
        assert!(live_totals.get(&source, 1).is_err());
        assert!(
            traversal
                .directory_page(
                    &source,
                    1,
                    Some(&cursor),
                    3,
                    1,
                    || ControlFlow::Continue(())
                )
                .is_err()
        );
        assert!(traversal.lookup_directory(&source, 1).is_err());
        assert!(traversal.lookup_entry(&source, &ids, first[0].id).is_err());
        assert!(
            traversal
                .next_batch(&source, &mut ids, 3, 1, || ControlFlow::Continue(()))
                .is_err()
        );
    }

    #[test]
    fn traversal_rejects_a_file_that_became_a_directory() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        let source = WithMetadata::new(
            source(),
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::Directory,
                    object: None,
                    links: None,
                    bytes: ByteSizes {
                        apparent: Bytes::Unknown,
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let checkpoint = source.checkpoint().unwrap();
        let mut identities = IdentityCache::new(checkpoint.clone(), 4, 1024).unwrap();
        let mut traversal = Traversal::new(
            checkpoint,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: std::env::temp_dir(),
            },
            MemoryFrontier::new(4).unwrap(),
        )
        .unwrap();
        assert!(
            traversal
                .next_batch(&source, &mut identities, 3, 1, || ControlFlow::Continue(()))
                .is_err()
        );
        assert!(traversal.lookup_directory(&source, 1).is_err());
    }

    #[test]
    fn provisional_single_link_size_remains_partial() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        let link = LinkIdentity {
            parent: 1,
            reference: 2,
            name: "file".into(),
        };
        let item = ObservedLink {
            id: 2,
            parent_id: 1,
            observation: crate::scan::Observation {
                path: std::env::temp_dir().join("file"),
                kind: EntryKind::File,
                object: None,
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(7),
                    allocated: Bytes::Unknown,
                },
                observed_at: std::time::SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
            link,
        }
        .into_provisional_indexed();
        assert_eq!(item.entry.observed_bytes.apparent, Bytes::Known(7));
        assert_eq!(item.entry.subtree_bytes.apparent, Bytes::Partial(7));
        assert_eq!(item.entry.subtree_bytes.allocated, Bytes::Unknown);
    }

    #[test]
    fn directory_identity_survives_file_identity_cache_eviction() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        struct Pages;
        impl DirectorySource for Pages {
            type Position = u64;
            fn page(
                &self,
                _: u64,
                position: Option<&u64>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<SourcePage<u64>> {
                if position.is_none() {
                    Ok(SourcePage {
                        children: vec![Child {
                            reference: 2,
                            directory: true,
                            name: "dir".into(),
                        }],
                        next: Some(1),
                    })
                } else {
                    Ok(SourcePage {
                        children: vec![Child {
                            reference: 3,
                            directory: false,
                            name: "file".into(),
                        }],
                        next: None,
                    })
                }
            }
        }
        let checkpoint = source().checkpoint().unwrap();
        let pinned = checkpoint.clone();
        let source = WithMetadata::new(
            Guarded::new(Pages, move || Ok(pinned.clone()), |_: u64, _: &Path| Ok(())),
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: if link.reference == 2 {
                        EntryKind::Directory
                    } else {
                        EntryKind::File
                    },
                    object: None,
                    links: Some(1),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(1),
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let mut identities = IdentityCache::new(checkpoint.clone(), 1, 64).unwrap();
        let mut traversal = Traversal::new(
            checkpoint,
            DirectoryNode {
                reference: 1,
                id: 1,
                path: std::env::temp_dir(),
            },
            MemoryFrontier::new(4).unwrap(),
        )
        .unwrap();
        let first = traversal
            .observed_directory_page(&source, &mut identities, 1, None, 1, 1, || {
                ControlFlow::Continue(())
            })
            .unwrap();
        let directory_id = first.entries[0].id;
        traversal
            .observed_directory_page(
                &source,
                &mut identities,
                1,
                first.next.as_ref(),
                1,
                1,
                || ControlFlow::Continue(()),
            )
            .unwrap();
        let again = traversal
            .observed_directory_page(&source, &mut identities, 1, None, 1, 1, || {
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(again.entries[0].id, directory_id);
    }

    #[test]
    fn direct_file_refresh_rejects_cross_page_duplicates() {
        struct DuplicateSource;
        impl DirectorySource for DuplicateSource {
            type Position = u8;
            fn page(
                &self,
                _: u64,
                position: Option<&u8>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<SourcePage<u8>> {
                Ok(SourcePage {
                    children: vec![Child {
                        reference: 42,
                        directory: false,
                        name: "same".into(),
                    }],
                    next: position.is_none().then_some(1),
                })
            }
        }
        let checkpoint = source().checkpoint().unwrap();
        let guarded = Guarded::new(
            DuplicateSource,
            || Ok(checkpoint.clone()),
            |_, _: &Path| Ok(()),
        );
        let source = WithMetadata::new(
            guarded,
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: crate::snapshot::EntryKind::File,
                    object: None,
                    links: Some(1),
                    bytes: crate::snapshot::ByteSizes {
                        apparent: crate::snapshot::Bytes::Known(1),
                        allocated: crate::snapshot::Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let node = DirectoryNode {
            reference: 1,
            id: 1,
            path: std::env::temp_dir().join("duplicate-refresh"),
        };
        let mut refresh = DirectFileRefresh::new(&source, checkpoint.clone(), node, 0).unwrap();
        let frontier = MemoryFrontier::new(1).unwrap();
        assert!(
            refresh
                .step(&frontier, 1, 1, || ControlFlow::Continue(()))
                .unwrap()
                .is_none()
        );
        let error = refresh
            .step(&frontier, 1, 1, || ControlFlow::Continue(()))
            .err()
            .expect("duplicate must fail");
        assert!(error.to_string().contains("duplicate"));
    }

    #[test]
    fn direct_file_refresh_keeps_distinct_hard_link_names_without_double_charging() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        struct Links;
        impl DirectorySource for Links {
            type Position = u8;

            fn page(
                &self,
                _: u64,
                _: Option<&u8>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<SourcePage<u8>> {
                Ok(SourcePage {
                    children: ["first", "second"]
                        .into_iter()
                        .map(|name| Child {
                            reference: (2_u64 << 48) | 42,
                            directory: false,
                            name: name.into(),
                        })
                        .collect(),
                    next: None,
                })
            }
        }
        let checkpoint = source().checkpoint().unwrap();
        let guarded = Guarded::new(Links, || Ok(checkpoint.clone()), |_, _: &Path| Ok(()));
        let source = WithMetadata::new(
            guarded,
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: None,
                    links: Some(2),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(7),
                        allocated: Bytes::Known(8),
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let parent = 1_u64 << 48;
        let mut refresh = DirectFileRefresh::new(
            &source,
            checkpoint.clone(),
            DirectoryNode {
                reference: parent,
                id: 1,
                path: std::env::temp_dir().join("hard-link-refresh"),
            },
            0,
        )
        .unwrap();
        let page = refresh
            .step_page(&MemoryFrontier::new(1).unwrap(), 2, 2, || {
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(page.observations.len(), 2);
        assert_ne!(
            page.observations[0].link.name,
            page.observations[1].link.name
        );
        assert!(page.observations.iter().all(|item| {
            item.link.parent == parent && item.link.reference == ((2_u64 << 48) | 42)
        }));
        let totals = page.totals.unwrap();
        assert_eq!(
            (totals.files, totals.apparent_known, totals.allocated_known),
            (2, 0, 0)
        );
    }

    #[test]
    fn direct_file_refresh_rejects_path_exceeding_page_budget() {
        let source = WithMetadata::new(
            source(),
            |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> { unreachable!() },
            |_, _: &Path| Ok(()),
        );
        let checkpoint = source.checkpoint().unwrap();
        let node = DirectoryNode {
            reference: 1_u64 << 48,
            id: 1,
            path: std::env::temp_dir().join("x".repeat(MAX_BATCH_PATH_BYTES / 4)),
        };
        let frontier = MemoryFrontier::new(4).unwrap();
        let mut refresh = DirectFileRefresh::new(&source, checkpoint, node, 0).unwrap();
        let result = refresh.step_page(&frontier, 1, 1, || ControlFlow::Continue(()));
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidInput));
        assert!(refresh.failed);
    }

    #[test]
    fn direct_file_refresh_rejects_unfenced_continuity() {
        for continuity in [DirectContinuity::Unknown, DirectContinuity::Observed] {
            let source = source();
            source.evidence.set(continuity);
            let checkpoint = source.checkpoint().unwrap();
            let node = DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: std::env::temp_dir().join("unfenced-refresh"),
            };
            let result = DirectFileRefresh::new(&source, checkpoint.clone(), node, 0);
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Unsupported));

            let mut totals = ProvisionalTotals::new(checkpoint, 4).unwrap();
            let result = totals.replace_direct_files(&source, 1, DirectFileTotals::default());
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Unsupported));
            assert!(totals.failed);
        }
    }

    #[test]
    fn direct_file_refresh_pages_and_rejects_topology_or_checkpoint_changes() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        let root = std::env::temp_dir().join("zdirstat-direct-refresh");
        let source = WithMetadata::new(
            source(),
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: None,
                    links: Some(1),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(7),
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let checkpoint = source.checkpoint().unwrap();
        let node = DirectoryNode {
            reference: 1_u64 << 48,
            id: 1,
            path: root,
        };
        let frontier = MemoryFrontier::new(4).unwrap();
        let mut refresh =
            DirectFileRefresh::new(&source, checkpoint.clone(), node.clone(), 0).unwrap();
        let first = refresh
            .step_page(&frontier, 3, 1, || ControlFlow::Continue(()))
            .unwrap();
        assert!(first.totals.is_none());
        assert!(first.observations.len() <= 1);
        let mut observations = first.observations;
        let result = loop {
            let page = refresh
                .step_page(&frontier, 3, 1, || ControlFlow::Continue(()))
                .unwrap();
            assert!(page.observations.len() <= 1);
            observations.extend(page.observations);
            if let Some(result) = page.totals {
                break result;
            }
        };
        assert_eq!(observations.len(), 2);
        assert!(
            observations
                .iter()
                .all(|item| item.observation.bytes.apparent == Bytes::Known(7)
                    && item.link.parent == (1_u64 << 48)
                    && item.observation.path.file_name() == Some(item.link.name.as_os_str()))
        );
        assert_eq!(
            (result.files, result.apparent, result.apparent_known),
            (2, 14, 2)
        );
        assert_eq!(result.allocated_known, 0);
        let mut totals = ProvisionalTotals::temporary(checkpoint.clone()).unwrap();
        totals.replace_direct_files(&source, 1, result).unwrap();
        let (counts, bytes) = totals.get(&source, 1).unwrap().unwrap();
        assert_eq!(counts.files, 2);
        assert_eq!(bytes.apparent, Bytes::Partial(14));
        assert!(
            refresh
                .step(&frontier, 3, 1, || ControlFlow::Continue(()))
                .is_err()
        );

        let mut topology =
            DirectFileRefresh::new(&source, checkpoint.clone(), node.clone(), 1).unwrap();
        assert!(
            topology
                .step(&frontier, 3, 1, || ControlFlow::Continue(()))
                .unwrap()
                .is_none()
        );
        loop {
            match topology.step(&frontier, 3, 1, || ControlFlow::Continue(())) {
                Ok(None) => continue,
                Err(_) => break,
                Ok(Some(_)) => panic!("changed topology must be rejected"),
            }
        }
        let mut stale = DirectFileRefresh::new(&source, checkpoint, node, 0).unwrap();
        assert!(
            stale
                .step(&frontier, 3, 1, || ControlFlow::Continue(()))
                .unwrap()
                .is_none()
        );
        source
            .source
            .generation
            .set(source.source.generation.get() + 1);
        assert!(
            stale
                .step_page(&frontier, 3, 1, || ControlFlow::Continue(()))
                .is_err()
        );
        assert!(stale.failed);
    }

    #[test]
    fn direct_file_refresh_reserves_and_releases_its_cursor() {
        struct Factory(std::rc::Rc<Cell<bool>>);
        struct Stream(std::rc::Rc<Cell<bool>>, bool);
        impl ChildStreamFactory for Factory {
            type Stream = Stream;
            fn open(&self, _: u64) -> io::Result<Stream> {
                Ok(Stream(self.0.clone(), false))
            }
        }
        impl BoundedChildStream for Stream {
            fn poll(&mut self, _: usize) -> io::Result<ChildStreamPoll> {
                if !std::mem::replace(&mut self.1, true) {
                    Ok(ChildStreamPoll::Pending)
                } else {
                    self.0.set(true);
                    Ok(ChildStreamPoll::Child(Child {
                        reference: 2,
                        directory: false,
                        name: "file".into(),
                    }))
                }
            }
        }
        let cancelled = std::rc::Rc::new(Cell::new(false));
        let checkpoint = Checkpoint {
            instance: [1; 16],
            volume: [2; 16],
            journal: 1,
            generation: 1,
            continuity: DirectContinuity::Fenced,
        };
        let raw = StreamDirectorySource::new(Factory(cancelled.clone()), 1).unwrap();
        let guarded = Guarded::new(
            raw,
            {
                let checkpoint = checkpoint.clone();
                move || Ok(checkpoint.clone())
            },
            |_, _: &Path| Ok(()),
        );
        let source = std::rc::Rc::new(WithMetadata::new(
            guarded,
            |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> { unreachable!() },
            |_, _: &Path| Ok(()),
        ));
        let mut refresh = DirectFileRefresh::new(
            &*source,
            checkpoint,
            DirectoryNode {
                reference: 1,
                id: 1,
                path: std::env::temp_dir(),
            },
            0,
        )
        .unwrap();
        let frontier = MemoryFrontier::new(1).unwrap();
        assert!(
            refresh
                .step(&frontier, 1, 1, || ControlFlow::Continue(()))
                .unwrap()
                .is_none()
        );
        let raw = &source.source.source;
        assert!(
            matches!(raw.page(2, None, 1, 1, &mut || ControlFlow::Continue(())), Err(error) if stream_capacity_error(&error))
        );
        let result = refresh.step(&frontier, 1, 1, || {
            if cancelled.get() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Interrupted));
        cancelled.set(false);
        let page = raw
            .page(2, None, 1, 1, &mut || ControlFlow::Continue(()))
            .unwrap();
        raw.release_position(&page.next.unwrap());
        let mut abandoned = DirectFileRefresh::new(
            source.clone(),
            source.checkpoint().unwrap(),
            DirectoryNode {
                reference: 1,
                id: 1,
                path: std::env::temp_dir(),
            },
            0,
        )
        .unwrap();
        assert!(
            abandoned
                .step(&frontier, 1, 1, || ControlFlow::Continue(()))
                .unwrap()
                .is_none()
        );
        assert!(
            matches!(raw.page(2, None, 1, 1, &mut || ControlFlow::Continue(())), Err(error) if stream_capacity_error(&error))
        );
        drop(abandoned);
        assert!(
            raw.page(2, None, 1, 1, &mut || ControlFlow::Continue(()))
                .is_ok()
        );
    }

    #[test]
    fn hardlink_settlement_updates_owner_ancestors_once() {
        use super::super::direct_traversal_stage::LinkCharge;
        use crate::snapshot::{ByteSizes, Bytes, EntryId, EntryKind};
        let source = source();
        for temporary in [false, true] {
            let checkpoint = source.checkpoint().unwrap();
            let mut totals = if temporary {
                ProvisionalTotals::temporary(checkpoint).unwrap()
            } else {
                ProvisionalTotals::new(checkpoint, 4).unwrap()
            };
            let make = |id, parent, kind, links| ObservedLink {
                id,
                parent_id: parent,
                link: LinkIdentity {
                    parent,
                    reference: id,
                    name: format!("entry-{id}").into(),
                },
                observation: crate::scan::Observation {
                    path: std::env::temp_dir().join(format!("entry-{id}")),
                    kind,
                    object: None,
                    links,
                    bytes: ByteSizes {
                        apparent: Bytes::Known(100),
                        allocated: Bytes::Known(64),
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                },
            };
            for (sequence, item) in [
                make(2, 1, EntryKind::Directory, None),
                make(3, 1, EntryKind::Directory, None),
                make(4, 2, EntryKind::File, Some(2)),
                make(5, 3, EntryKind::File, Some(2)),
            ]
            .iter()
            .enumerate()
            {
                totals.apply(sequence as u64 + 1, item).unwrap();
            }
            let charge = LinkCharge {
                identity: [1; 24],
                parent: EntryId(2),
                bytes: ByteSizes {
                    apparent: Bytes::Known(100),
                    allocated: Bytes::Known(64),
                },
                consistent: true,
            };
            totals
                .settle_hardlinks(&source, &[charge], false, &mut || ControlFlow::Continue(()))
                .unwrap();
            assert_eq!(
                totals.get(&source, 1).unwrap().unwrap().1.apparent,
                Bytes::Partial(100)
            );
            assert_eq!(
                totals.get(&source, 2).unwrap().unwrap().1.allocated,
                Bytes::Partial(64)
            );
            assert_eq!(
                totals.get(&source, 3).unwrap().unwrap().1.apparent,
                Bytes::Unknown
            );
        }
    }

    #[test]
    fn provisional_totals_propagate_nested_single_link_bytes() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        let source = source();
        let mut totals = ProvisionalTotals::new(source.checkpoint().unwrap(), 4).unwrap();
        let make = |id, parent, kind, links, value| ObservedLink {
            id,
            parent_id: parent,
            link: LinkIdentity {
                parent,
                reference: id,
                name: format!("entry-{id}").into(),
            },
            observation: crate::scan::Observation {
                path: std::env::temp_dir().join(format!("entry-{id}")),
                kind,
                object: None,
                links,
                bytes: ByteSizes {
                    apparent: value,
                    allocated: Bytes::Unknown,
                },
                observed_at: std::time::SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        };
        totals
            .apply(1, &make(2, 1, EntryKind::Directory, None, Bytes::Unknown))
            .unwrap();
        totals
            .apply(2, &make(3, 2, EntryKind::File, Some(1), Bytes::Known(7)))
            .unwrap();
        totals
            .apply(3, &make(4, 2, EntryKind::File, Some(2), Bytes::Known(100)))
            .unwrap();
        let (root_counts, root_bytes) = totals.get(&source, 1).unwrap().unwrap();
        assert_eq!((root_counts.files, root_counts.directories), (2, 1));
        assert_eq!(totals.store.get(1).unwrap().unwrap().direct_directories, 1);
        assert_eq!(totals.store.get(2).unwrap().unwrap().direct_directories, 0);
        assert_eq!(root_bytes.apparent, Bytes::Partial(7));
        let (child_counts, child_bytes) = totals.get(&source, 2).unwrap().unwrap();
        assert_eq!((child_counts.files, child_counts.directories), (2, 0));
        assert_eq!(child_bytes.apparent, Bytes::Partial(7));

        let mut temporary = ProvisionalTotals::temporary(source.checkpoint().unwrap()).unwrap();
        for (sequence, item) in [
            make(2, 1, EntryKind::Directory, None, Bytes::Unknown),
            make(3, 2, EntryKind::File, Some(1), Bytes::Known(7)),
            make(4, 2, EntryKind::File, Some(2), Bytes::Known(100)),
        ]
        .iter()
        .enumerate()
        {
            temporary.apply(sequence as u64 + 1, item).unwrap();
        }
        assert_eq!(
            temporary.get(&source, 1).unwrap(),
            totals.get(&source, 1).unwrap()
        );
        assert_eq!(
            temporary.get(&source, 2).unwrap(),
            totals.get(&source, 2).unwrap()
        );
        assert_eq!(
            temporary.drain_updates(&source, 1).unwrap(),
            totals.drain_updates(&source, 1).unwrap()
        );
        assert_eq!(
            temporary.drain_updates(&source, 4).unwrap(),
            totals.drain_updates(&source, 4).unwrap()
        );
        assert!(!temporary.store.has_pending().unwrap());
        let mut replacement = DirectFileTotals::default();
        replacement
            .observe(&make(9, 2, EntryKind::File, Some(1), Bytes::Known(0)).observation)
            .unwrap();
        for aggregate in [&mut totals, &mut temporary] {
            aggregate
                .replace_direct_files(&source, 2, replacement)
                .unwrap();
            let (counts, bytes) = aggregate.get(&source, 1).unwrap().unwrap();
            assert_eq!((counts.files, counts.directories), (1, 1));
            assert_eq!(bytes.apparent, Bytes::Partial(0));
            aggregate
                .replace_direct_files(&source, 2, DirectFileTotals::default())
                .unwrap();
            let (counts, bytes) = aggregate.get(&source, 2).unwrap().unwrap();
            assert_eq!(counts.files, 0);
            assert_eq!(bytes.apparent, Bytes::Unknown);
        }
        temporary
            .apply(4, &make(5, 2, EntryKind::File, Some(1), Bytes::Known(3)))
            .unwrap();
        assert_eq!(temporary.drain_updates(&source, 4).unwrap().len(), 2);

        let temporary_path = match &temporary.store {
            TotalsStore::Temporary {
                connection,
                _directory,
            } => {
                connection.execute_batch("DROP TABLE pending").unwrap();
                _directory.path().to_owned()
            }
            TotalsStore::Memory { .. } => panic!("expected temporary aggregate store"),
        };
        assert!(
            temporary
                .apply(5, &make(6, 2, EntryKind::File, Some(1), Bytes::Known(1)))
                .is_err()
        );
        assert!(temporary.get(&source, 1).is_err());
        drop(temporary);
        assert!(!temporary_path.exists());

        let mut bounded = ProvisionalTotals::new(source.checkpoint().unwrap(), 1).unwrap();
        let error = bounded
            .apply(1, &make(2, 1, EntryKind::Directory, None, Bytes::Unknown))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        assert!(error.to_string().contains("directory limit (1)"));
        assert!(bounded.get(&source, 1).is_err());
    }

    #[test]
    fn replacement_batch_updates_shared_ancestors_and_rejects_duplicates_atomically() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        let source = source();
        for temporary in [false, true] {
            let checkpoint = source.checkpoint().unwrap();
            let mut totals = if temporary {
                ProvisionalTotals::temporary(checkpoint).unwrap()
            } else {
                ProvisionalTotals::new(checkpoint, 8).unwrap()
            };
            let item = |id, parent, kind, size| ObservedLink {
                id,
                parent_id: parent,
                link: LinkIdentity {
                    parent,
                    reference: id,
                    name: format!("item-{id}").into(),
                },
                observation: crate::scan::Observation {
                    path: std::env::temp_dir().join(format!("item-{id}")),
                    kind,
                    object: None,
                    links: (kind == EntryKind::File).then_some(1),
                    bytes: ByteSizes {
                        apparent: size,
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                },
            };
            for (sequence, entry) in [
                item(2, 1, EntryKind::Directory, Bytes::Unknown),
                item(3, 2, EntryKind::Directory, Bytes::Unknown),
                item(4, 2, EntryKind::File, Bytes::Known(7)),
                item(5, 3, EntryKind::File, Bytes::Known(11)),
            ]
            .iter()
            .enumerate()
            {
                totals.apply(sequence as u64 + 1, entry).unwrap();
            }
            let mut a = DirectFileTotals::default();
            a.observe(&item(4, 2, EntryKind::File, Bytes::Known(4)).observation)
                .unwrap();
            let mut b = DirectFileTotals::default();
            b.observe(&item(5, 3, EntryKind::File, Bytes::Known(30)).observation)
                .unwrap();
            totals
                .replace_direct_files_batch(&source, &[(2, a), (3, b)])
                .unwrap();
            assert_eq!(
                totals.get(&source, 1).unwrap().unwrap().1.apparent,
                Bytes::Partial(34)
            );
            assert_eq!(
                totals.get(&source, 2).unwrap().unwrap().1.apparent,
                Bytes::Partial(34)
            );
            assert_eq!(
                totals.get(&source, 3).unwrap().unwrap().1.apparent,
                Bytes::Partial(30)
            );
            let before = totals.store.get(1).unwrap().unwrap().apparent;
            assert!(
                totals
                    .replace_direct_files_batch(&source, &[(2, b), (2, a)])
                    .is_err()
            );
            assert_eq!(totals.store.get(1).unwrap().unwrap().apparent, before);
            assert!(totals.get(&source, 1).is_err());
        }
    }

    #[test]
    fn replacement_rejects_a_changed_checkpoint_and_poisoned_aggregate() {
        let source = source();
        let mut totals = ProvisionalTotals::new(source.checkpoint().unwrap(), 4).unwrap();
        source.generation.set(source.generation.get() + 1);
        assert!(
            totals
                .replace_direct_files(&source, 1, DirectFileTotals::default())
                .is_err()
        );
        assert!(totals.get(&source, 1).is_err());
    }

    #[test]
    fn cancellation_during_replacement_invalidates_aggregate() {
        let source = source();
        for temporary in [false, true] {
            let checkpoint = source.checkpoint().unwrap();
            let mut totals = if temporary {
                ProvisionalTotals::temporary(checkpoint).unwrap()
            } else {
                ProvisionalTotals::new(checkpoint, 4).unwrap()
            };
            let replacement = DirectFileTotals {
                files: 1,
                ..Default::default()
            };
            let checks = Cell::new(0);
            let error = totals
                .replace_direct_files_checked(&source, &[(1, replacement)], false, &mut || {
                    checks.set(checks.get() + 1);
                    if checks.get() == 5 {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                })
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert_eq!(checks.get(), 5);
            assert!(totals.failed);
            assert!(totals.get(&source, 1).is_err());
        }
    }

    #[test]
    fn temporary_aggregate_preserves_sqlite_full_error() {
        let source = source();
        let mut totals = ProvisionalTotals::temporary(source.checkpoint().unwrap()).unwrap();
        let TotalsStore::Temporary { connection, .. } = &totals.store else {
            panic!("expected temporary aggregate store");
        };
        let pages: u32 = connection
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        connection
            .pragma_update(None, "max_page_count", pages)
            .unwrap();
        let value = ProvisionalDirectory {
            parent: Some(1),
            ..ProvisionalDirectory::new(None)
        };
        let error = (2..10_000)
            .find_map(|id| totals.store.put(id, value).err())
            .expect("bounded SQLite database should fill");
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    }

    #[test]
    fn query_session_reports_storage_exhaustion_to_its_supervisor() {
        struct FullFrontier(MemoryFrontier);
        impl DirectoryFrontier for FullFrontier {
            fn enqueue(&mut self, directory: DirectoryNode) -> io::Result<()> {
                self.0.enqueue(directory)
            }
            fn dequeue(&mut self) -> io::Result<Option<DirectoryNode>> {
                Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "injected temporary storage exhaustion",
                ))
            }
            fn lookup(&self, id: u64) -> io::Result<Option<DirectoryNode>> {
                self.0.lookup(id)
            }
            fn lookup_reference(&self, reference: u64) -> io::Result<Option<DirectoryNode>> {
                self.0.lookup_reference(reference)
            }
        }
        let source = WithMetadata::new(
            source(),
            |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> { unreachable!() },
            |_, _: &Path| Ok(()),
        );
        let mut session = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: std::env::temp_dir(),
            },
            FullFrontier(MemoryFrontier::new(4).unwrap()),
            4,
        )
        .unwrap();
        assert!(DirectQuery::verify(&session).is_ok());
        assert_eq!(
            session
                .scan_next(3, 1, || ControlFlow::Continue(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::StorageFull
        );
        let error = DirectQuery::verify(&session).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(error.to_string().contains("temporary storage exhaustion"));
    }

    #[test]
    fn failed_query_generation_rejects_every_read_path() {
        for fail_totals in [false, true] {
            let source = WithMetadata::new(
                source(),
                |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> {
                    unreachable!()
                },
                |_, _: &Path| Ok(()),
            );
            let mut session = QuerySession::new(
                source,
                DirectoryNode {
                    reference: 1_u64 << 48,
                    id: 1,
                    path: std::env::temp_dir(),
                },
                MemoryFrontier::new(4).unwrap(),
                4,
            )
            .unwrap();
            assert!(DirectQuery::verify(&session).is_ok());
            if fail_totals {
                session.totals.failed = true;
            } else {
                session.traversal.failed = true;
            }
            assert!(DirectQuery::verify(&session).is_err());
            assert!(
                session
                    .page(1, None, 3, 1, || ControlFlow::Continue(()))
                    .is_err()
            );
            assert!(session.lookup(1).is_err());
            assert!(
                session
                    .scan_next(3, 1, || ControlFlow::Continue(()))
                    .is_err()
            );
            assert!(session.take_directory_updates(1).is_err());
        }
    }

    #[test]
    fn directory_page_storage_exhaustion_is_visible_to_supervisor() {
        struct FullLookup(MemoryFrontier);
        impl DirectoryFrontier for FullLookup {
            fn enqueue(&mut self, directory: DirectoryNode) -> io::Result<()> {
                self.0.enqueue(directory)
            }
            fn dequeue(&mut self) -> io::Result<Option<DirectoryNode>> {
                self.0.dequeue()
            }
            fn lookup(&self, _: u64) -> io::Result<Option<DirectoryNode>> {
                Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "injected page storage exhaustion",
                ))
            }
            fn lookup_reference(&self, reference: u64) -> io::Result<Option<DirectoryNode>> {
                self.0.lookup_reference(reference)
            }
        }
        let source = WithMetadata::new(
            source(),
            |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> { unreachable!() },
            |_, _: &Path| Ok(()),
        );
        let mut session = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: std::env::temp_dir(),
            },
            FullLookup(MemoryFrontier::new(4).unwrap()),
            4,
        )
        .unwrap();
        let error = match session.page(1, None, 3, 1, || ControlFlow::Continue(())) {
            Ok(_) => panic!("page should fail when its temporary store is full"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        let error = DirectQuery::verify(&session).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(error.to_string().contains("page storage exhaustion"));
    }

    #[test]
    fn query_session_pages_scans_and_rejects_a_stale_cursor() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        let source = WithMetadata::new(
            source(),
            |parent: &Path, link: &LinkIdentity| {
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: None,
                    links: Some(1),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(7),
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let mut session = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: std::env::temp_dir(),
            },
            MemoryFrontier::new(4).unwrap(),
            4,
        )
        .unwrap();
        assert!(DirectQuery::verify(&session).is_ok());
        let first = session
            .page(1, None, 3, 1, || ControlFlow::Continue(()))
            .unwrap();
        assert_eq!(first.entries.len(), 1);
        let token = first.next.unwrap();
        let batch = session
            .scan_next(3, 1, || ControlFlow::Continue(()))
            .unwrap()
            .unwrap();
        assert_eq!(batch[0].entry.id, first.entries[0].entry.id);
        let start = std::time::Instant::now();
        session.update_gate =
            crate::flow::TimedGate::new(std::time::Duration::from_millis(500), start);
        session.update_gate.changed();
        let updates = session.take_directory_updates_at(1, start).unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].id.0, 1);
        assert_eq!(updates[0].descendants.files, 1);
        assert_eq!(updates[0].subtree_bytes.apparent, Bytes::Partial(7));
        assert!(session.take_directory_updates(1).unwrap().is_empty());
        session
            .scan_next(3, 1, || ControlFlow::Continue(()))
            .unwrap()
            .unwrap();
        assert_eq!(
            session
                .take_directory_updates_at(1, start + std::time::Duration::from_millis(499))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let updates = session
            .take_directory_updates_at(1, start + std::time::Duration::from_millis(500))
            .unwrap();
        assert_eq!(updates[0].descendants.files, 2);
        assert_eq!(updates[0].subtree_bytes.apparent, Bytes::Partial(14));
        assert_eq!(
            session.lookup(batch[0].entry.id.0).unwrap().bytes.apparent,
            Bytes::Known(7)
        );
        assert_eq!(
            session
                .page(1, Some(&token), 3, 1, || ControlFlow::Continue(()))
                .unwrap()
                .entries
                .len(),
            1
        );
        session.source.source.generation.set(2);
        assert!(DirectQuery::verify(&session).is_err());
        assert!(session.take_directory_updates(1).is_err());
        assert!(
            session
                .page(1, Some(&token), 3, 1, || ControlFlow::Continue(()))
                .is_err()
        );
        assert!(session.lookup(batch[0].entry.id.0).is_err());
    }

    #[test]
    fn session_refresh_is_bounded_resumable_and_invalidates_on_cancellation() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        let observed = std::rc::Rc::new(Cell::new(false));
        let mark_observed = observed.clone();
        let source = WithMetadata::new(
            source(),
            move |parent: &Path, link: &LinkIdentity| {
                mark_observed.set(true);
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: None,
                    links: Some(1),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(7),
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let mut session = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: std::env::temp_dir(),
            },
            MemoryFrontier::new(4).unwrap(),
            4,
        )
        .unwrap();
        assert!(session.begin_fenced_directory_refresh(1).is_err());
        while session
            .scan_next(3, 1, || ControlFlow::Continue(()))
            .unwrap()
            .is_some()
        {}
        session.begin_fenced_directory_refresh(1).unwrap();
        assert!(session.begin_fenced_directory_refresh(1).is_err());
        let first = session
            .step_fenced_directory_refresh(3, 1, || ControlFlow::Continue(()))
            .unwrap();
        assert_eq!(first.observations.len(), 1);
        assert!(first.totals.is_none());
        assert!(DirectQuery::verify(&session).is_ok());
        let mut count = first.observations.len();
        loop {
            let page = session
                .step_fenced_directory_refresh(3, 1, || ControlFlow::Continue(()))
                .unwrap();
            count += page.observations.len();
            if let Some(totals) = page.totals {
                assert_eq!((totals.files, totals.apparent), (2, 14));
                break;
            }
        }
        assert_eq!(count, 2);
        session.begin_fenced_directory_refresh(1).unwrap();
        observed.set(false);
        let error = session
            .step_fenced_directory_refresh(3, 1, || {
                if observed.get() {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .err()
            .expect("cancellation after metadata observation must reject the page");
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(observed.get());
        assert!(DirectQuery::verify(&session).is_err());
    }

    #[test]
    fn file_update_in_hardlink_directory_invalidates_settled_totals() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
        let changed = std::rc::Rc::new(Cell::new(false));
        let read_changed = changed.clone();
        let source = WithMetadata::new(
            source(),
            move |parent: &Path, link: &LinkIdentity| {
                let number = link.reference & 0xffff;
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: Some(ObjectId {
                        volume: 1,
                        file: number as u128,
                    }),
                    links: Some(if number == 1 { 1 } else { 2 }),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(if number == 1 && read_changed.get() {
                            9
                        } else {
                            1
                        }),
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let root = std::env::temp_dir().join("direct-hardlink-refresh");
        let mut session = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(4).unwrap(),
            4,
        )
        .unwrap();
        while session
            .scan_next(3, 1, || ControlFlow::Continue(()))
            .unwrap()
            .is_some()
        {}
        assert_eq!(
            session
                .totals
                .get(&*session.source, 1)
                .unwrap()
                .unwrap()
                .1
                .apparent,
            Bytes::Partial(2)
        );
        changed.set(true);
        let hints = super::super::direct_changes::ChangeHints {
            directories: HashSet::new(),
            paths: [root.join("file-1")].into_iter().collect(),
            file_updates_only: true,
        };
        session
            .begin_fenced_file_batch(&root, &hints, Box::new(|| Ok(())))
            .unwrap();
        let error = loop {
            match session.step_file_batch(3, 1, || ControlFlow::Continue(())) {
                Ok(None) => continue,
                Err(error) => break error,
                Ok(Some(_)) => panic!("hard-link directory must not publish a partial update"),
            }
        };
        assert!(error.to_string().contains("full traversal"));
        assert!(DirectQuery::verify(&session).is_err());
        assert!(session.totals.get(&*session.source, 1).is_err());
    }

    #[test]
    fn fenced_file_batch_publishes_only_after_all_pages_and_totals() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
        let sizes = std::rc::Rc::new(Cell::new(false));
        let read_sizes = sizes.clone();
        let source = WithMetadata::new(
            source(),
            move |parent: &Path, link: &LinkIdentity| {
                let number = link.reference & 0xffff;
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: Some(ObjectId {
                        volume: 1,
                        file: number as u128,
                    }),
                    links: Some(1),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(if read_sizes.get() { number * 10 } else { 1 }),
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let root = std::env::temp_dir();
        let mut session = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(4).unwrap(),
            4,
        )
        .unwrap();
        while session
            .scan_next(3, 1, || ControlFlow::Continue(()))
            .unwrap()
            .is_some()
        {}
        sizes.set(true);
        let hints = super::super::direct_changes::ChangeHints {
            directories: HashSet::new(),
            paths: [root.join("file-1"), root.join("file-2")]
                .into_iter()
                .collect(),
            file_updates_only: true,
        };
        let valid = std::rc::Rc::new(Cell::new(true));
        let proof = valid.clone();
        session
            .begin_fenced_file_batch(
                &root,
                &hints,
                Box::new(move || {
                    if proof.get() {
                        Ok(())
                    } else {
                        Err(io::Error::other("interval lost"))
                    }
                }),
            )
            .unwrap();
        assert!(DirectQuery::verify(&session).is_ok());
        assert_eq!(
            session
                .page(1, None, 3, 1, || ControlFlow::Continue(()))
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            DirectQuery::follow_next(&mut session, 1, &mut || ControlFlow::Continue(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let mut entries = loop {
            match DirectQuery::follow_next(&mut session, 1, &mut || ControlFlow::Continue(())) {
                Ok(Some(entries)) => break entries,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                _ => panic!("unexpected file batch result"),
            }
        };
        assert_eq!(entries.len(), 1);
        entries.extend(
            DirectQuery::follow_next(&mut session, 1, &mut || ControlFlow::Continue(()))
                .unwrap()
                .unwrap(),
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(
            session
                .totals
                .get(&*session.source, 1)
                .unwrap()
                .unwrap()
                .1
                .apparent,
            Bytes::Partial(30)
        );
        assert!(DirectQuery::verify(&session).is_ok());
        let proof = valid.clone();
        session
            .begin_fenced_file_batch(
                &root,
                &hints,
                Box::new(move || {
                    if proof.get() {
                        Ok(())
                    } else {
                        Err(io::Error::other("interval lost"))
                    }
                }),
            )
            .unwrap();
        assert!(
            session
                .step_file_batch(3, 1, || ControlFlow::Continue(()))
                .unwrap()
                .is_none()
        );
        valid.set(false);
        assert!(
            session
                .step_file_batch(3, 1, || ControlFlow::Continue(()))
                .is_err()
        );
        assert!(DirectQuery::verify(&session).is_err());
    }

    #[tokio::test]
    async fn fenced_session_updates_reach_live_clients_and_loss_invalidates() {
        use crate::api::direct_live::{DirectLiveEvent, DirectLiveHub};
        use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Scheduled<S: MetadataSource, Q: DirectoryFrontier> {
            inner: QuerySession<S, Q>,
            sizes: std::rc::Rc<Cell<bool>>,
            valid: std::sync::Arc<AtomicBool>,
            root: PathBuf,
            started: bool,
        }
        impl<S: MetadataSource, Q: DirectoryFrontier> DirectQuery for Scheduled<S, Q> {
            fn verify(&self) -> io::Result<()> {
                DirectQuery::verify(&self.inner)
            }
            fn page(
                &mut self,
                id: u64,
                cursor: Option<&str>,
                work: usize,
                limit: usize,
                cancel: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                self.inner.page(id, cursor, work, limit, cancel)
            }
            fn scan_next(
                &mut self,
                work: usize,
                limit: usize,
                cancel: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                self.inner.scan_next(work, limit, cancel)
            }
            fn follow_next(
                &mut self,
                _: usize,
                cancel: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                if !self.started {
                    self.started = true;
                    self.sizes.set(true);
                    let hints = super::super::direct_changes::ChangeHints {
                        directories: HashSet::new(),
                        paths: [self.root.join("file-1"), self.root.join("file-2")]
                            .into_iter()
                            .collect(),
                        file_updates_only: true,
                    };
                    let proof = self.valid.clone();
                    self.inner.begin_fenced_file_batch(
                        &self.root,
                        &hints,
                        Box::new(move || {
                            if proof.load(Ordering::SeqCst) {
                                Ok(())
                            } else {
                                Err(io::Error::other("interval lost"))
                            }
                        }),
                    )?;
                }
                DirectQuery::follow_next(&mut self.inner, 1, cancel)
            }
            fn lookup(&self, id: u64) -> io::Result<crate::scan::Observation> {
                self.inner.lookup(id)
            }
            fn take_directory_updates(
                &mut self,
                limit: usize,
            ) -> io::Result<Vec<DirectoryProgress>> {
                self.inner.take_directory_updates(limit)
            }
        }

        let valid = std::sync::Arc::new(AtomicBool::new(true));
        let worker_valid = valid.clone();
        let (sender, worker) = spawn_direct_worker(4, move |requests| {
            let sizes = std::rc::Rc::new(Cell::new(false));
            let read_sizes = sizes.clone();
            let metadata = WithMetadata::new(
                source(),
                move |parent: &Path, link: &LinkIdentity| {
                    let number = link.reference & 0xffff;
                    Ok(crate::scan::Observation {
                        path: parent.join(&link.name),
                        kind: EntryKind::File,
                        object: Some(ObjectId {
                            volume: 1,
                            file: number as u128,
                        }),
                        links: Some(1),
                        bytes: ByteSizes {
                            apparent: Bytes::Known(if read_sizes.get() { number * 10 } else { 1 }),
                            allocated: Bytes::Unknown,
                        },
                        observed_at: std::time::SystemTime::UNIX_EPOCH,
                        modified_at: None,
                        created_at: None,
                    })
                },
                |_, _: &Path| Ok(()),
            );
            let root = std::env::temp_dir();
            let inner = QuerySession::new(
                metadata,
                DirectoryNode {
                    reference: 1_u64 << 48,
                    id: 1,
                    path: root.clone(),
                },
                MemoryFrontier::new(4)?,
                4,
            )?;
            serve_direct_requests(
                &mut Scheduled {
                    inner,
                    sizes,
                    valid: worker_valid,
                    root,
                    started: false,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let (_hub, mut events) = DirectLiveHub::start(sender.clone());
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            if matches!(event.as_ref(), DirectLiveEvent::Finished { .. }) {
                break;
            }
            assert!(!matches!(
                event.as_ref(),
                DirectLiveEvent::Invalidated { .. }
            ));
        }
        let mut updated = Vec::new();
        let mut saw_totals = false;
        while updated.len() < 2 || !saw_totals {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            match event.as_ref() {
                DirectLiveEvent::Batch {
                    entries,
                    directories,
                    ..
                } => {
                    updated.extend(
                        entries
                            .iter()
                            .map(|entry| entry.entry.observed_bytes.apparent),
                    );
                    saw_totals |= directories.iter().any(|directory| {
                        directory.id.0 == 1
                            && directory.subtree_bytes.apparent == Bytes::Partial(30)
                    });
                }
                DirectLiveEvent::Invalidated { .. } => panic!("live batch invalidated"),
                _ => {}
            }
        }
        updated.sort_by_key(|size| match size {
            Bytes::Known(n) => *n,
            _ => 0,
        });
        assert_eq!(updated, vec![Bytes::Known(10), Bytes::Known(20)]);
        valid.store(false, Ordering::SeqCst);
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            event.as_ref(),
            DirectLiveEvent::Invalidated { .. }
        ));
        sender.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn observed_watcher_updates_known_file_and_rejects_ambiguous_change() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
        use notify::{
            Event, EventKind,
            event::{ModifyKind, RenameMode},
        };

        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().to_path_buf();
        #[cfg(windows)]
        std::fs::write(root.join("file-1"), b"before").unwrap();
        #[cfg(windows)]
        let watch = std::sync::Arc::new(
            super::super::direct_changes::ContinuousHints::open_notification_test(&root).unwrap(),
        );
        #[cfg(not(windows))]
        let watch = std::sync::Arc::new(
            super::super::direct_changes::ContinuousHints::open(&root).unwrap(),
        );
        let (signal, initial, _) = watch.begin_batch().unwrap();
        let baseline = std::rc::Rc::new(Cell::new(initial));
        let source_signal = signal.clone();
        let source_baseline = baseline.clone();
        let guarded = Guarded::new(
            source(),
            move || {
                source_signal.ensure_unchanged(source_baseline.get())?;
                Ok(Checkpoint {
                    instance: [1; 16],
                    volume: [2; 16],
                    journal: 0,
                    generation: 0,
                    continuity: DirectContinuity::Observed,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let changed = std::rc::Rc::new(Cell::new(false));
        let read_changed = changed.clone();
        let source = WithMetadata::new(
            guarded,
            move |parent: &Path, link: &LinkIdentity| {
                let number = link.reference & 0xffff;
                Ok(crate::scan::Observation {
                    path: parent.join(&link.name),
                    kind: EntryKind::File,
                    object: Some(ObjectId {
                        volume: 1,
                        file: number as u128,
                    }),
                    links: Some(1),
                    bytes: ByteSizes {
                        apparent: Bytes::Known(if number == 1 && read_changed.get() {
                            7
                        } else {
                            1
                        }),
                        allocated: Bytes::Unknown,
                    },
                    observed_at: std::time::SystemTime::UNIX_EPOCH,
                    modified_at: None,
                    created_at: None,
                })
            },
            |_, _: &Path| Ok(()),
        );
        let query = QuerySession::new(
            source,
            DirectoryNode {
                reference: 1_u64 << 48,
                id: 1,
                path: root.clone(),
            },
            MemoryFrontier::new(4).unwrap(),
            4,
        )
        .unwrap();
        let mut observed = ObservedFollow {
            query,
            watch: watch.clone(),
            signal,
            baseline,
            changed: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            root: root.clone(),
        };
        while observed
            .scan_next(3, 1, &mut || ControlFlow::Continue(()))
            .unwrap()
            .is_some()
        {}
        changed.set(true);
        #[cfg(windows)]
        {
            std::fs::write(root.join("file-1"), b"after").unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let mut last = initial;
            let mut stable_since = std::time::Instant::now();
            loop {
                let generation = observed.signal.generation().unwrap();
                if generation != last {
                    last = generation;
                    stable_since = std::time::Instant::now();
                }
                if generation > initial
                    && stable_since.elapsed() >= std::time::Duration::from_millis(150)
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "watcher did not settle"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        #[cfg(not(windows))]
        watch.inject_test_event(
            Event::new(EventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Content,
            )))
            .add_path(root.join("file-1")),
        );
        assert_eq!(
            observed.verify().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let entries = loop {
            match observed.follow_next(1, &mut || ControlFlow::Continue(())) {
                Ok(Some(entries)) => break entries,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                _ => panic!("observed batch failed"),
            }
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entry.observed_bytes.apparent, Bytes::Known(7));
        assert_eq!(
            entries[0].entry.coverage,
            crate::snapshot::Coverage::Partial
        );
        assert_eq!(
            observed
                .query
                .totals
                .get(&*observed.query.source, 1)
                .unwrap()
                .unwrap()
                .1
                .apparent,
            Bytes::Partial(8)
        );
        assert!(observed.verify().is_ok());
        changed.set(false);
        watch.inject_test_event(
            Event::new(EventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Content,
            )))
            .add_path(root.join("file-1")),
        );
        let second = loop {
            match observed.follow_next(1, &mut || ControlFlow::Continue(())) {
                Ok(Some(entries)) => break entries,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                _ => panic!("second observed batch failed"),
            }
        };
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].entry.observed_bytes.apparent, Bytes::Known(1));
        assert_eq!(
            observed
                .query
                .totals
                .get(&*observed.query.source, 1)
                .unwrap()
                .unwrap()
                .1
                .apparent,
            Bytes::Partial(2)
        );
        watch.inject_test_event(
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(root.join("file-1"))
                .add_path(root.join("renamed")),
        );
        assert!(
            observed
                .follow_next(1, &mut || ControlFlow::Continue(()))
                .is_err()
        );
        assert_eq!(
            observed.verify().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            observed.changed.load(std::sync::atomic::Ordering::Acquire),
            1
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_watcher_changes_flow_through_worker_to_live_hub() {
        use crate::api::direct_live::{DirectLiveEvent, DirectLiveHub};
        use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};
        use std::sync::atomic::{AtomicBool, Ordering};

        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().to_path_buf();
        std::fs::write(root.join("file-1"), b"a").unwrap();
        let changed = std::sync::Arc::new(AtomicBool::new(false));
        let worker_changed = changed.clone();
        let worker_root = root.clone();
        let (sender, worker) = spawn_direct_worker(4, move |requests| {
            let watch = std::sync::Arc::new(
                super::super::direct_changes::ContinuousHints::open_notification_test(
                    &worker_root,
                )?,
            );
            let (signal, initial, _) = watch.begin_batch()?;
            let baseline = std::rc::Rc::new(Cell::new(initial));
            let source_signal = signal.clone();
            let source_baseline = baseline.clone();
            let guarded = Guarded::new(
                source(),
                move || {
                    source_signal.ensure_unchanged(source_baseline.get())?;
                    Ok(Checkpoint {
                        instance: [1; 16],
                        volume: [2; 16],
                        journal: 0,
                        generation: 0,
                        continuity: DirectContinuity::Observed,
                    })
                },
                |_, _: &Path| Ok(()),
            );
            let source = WithMetadata::new(
                guarded,
                move |parent: &Path, link: &LinkIdentity| {
                    let number = link.reference & 0xffff;
                    Ok(crate::scan::Observation {
                        path: parent.join(&link.name),
                        kind: EntryKind::File,
                        object: Some(ObjectId {
                            volume: 1,
                            file: number as u128,
                        }),
                        links: Some(1),
                        bytes: ByteSizes {
                            apparent: Bytes::Known(
                                if number == 1 && worker_changed.load(Ordering::SeqCst) {
                                    7
                                } else {
                                    1
                                },
                            ),
                            allocated: Bytes::Unknown,
                        },
                        observed_at: std::time::SystemTime::UNIX_EPOCH,
                        modified_at: None,
                        created_at: None,
                    })
                },
                |_, _: &Path| Ok(()),
            );
            let query = QuerySession::new(
                source,
                DirectoryNode {
                    reference: 1_u64 << 48,
                    id: 1,
                    path: worker_root.clone(),
                },
                MemoryFrontier::new(4)?,
                4,
            )?;
            let mut observed = ObservedFollow {
                query,
                watch,
                signal,
                baseline,
                changed: requests.startup.change_observed.clone(),
                root: worker_root,
            };
            serve_direct_requests(&mut observed, requests);
            Ok(())
        })
        .unwrap();
        let (_hub, mut events) = DirectLiveHub::start(sender.clone());
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            if matches!(event.as_ref(), DirectLiveEvent::Finished { .. }) {
                break;
            }
            assert!(!matches!(
                event.as_ref(),
                DirectLiveEvent::Invalidated { .. }
            ));
        }
        changed.store(true, Ordering::SeqCst);
        std::fs::write(root.join("file-1"), b"changed").unwrap();
        let mut found = false;
        let mut totals = false;
        while !found || !totals {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            match event.as_ref() {
                DirectLiveEvent::Batch {
                    entries,
                    directories,
                    ..
                } => {
                    found |= entries.iter().any(|entry| {
                        entry.entry.path == root.join("file-1")
                            && entry.entry.observed_bytes.apparent == Bytes::Known(7)
                            && entry.entry.coverage == crate::snapshot::Coverage::Partial
                    });
                    totals |= directories.iter().any(|directory| {
                        directory.id.0 == 1 && directory.subtree_bytes.apparent == Bytes::Partial(8)
                    });
                }
                DirectLiveEvent::Invalidated { .. } => {
                    panic!("existing file write required a full scan")
                }
                _ => {}
            }
        }
        std::fs::rename(root.join("file-1"), root.join("renamed")).unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            event.as_ref(),
            DirectLiveEvent::Invalidated { .. }
        ));
        sender.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn direct_worker_queue_enforces_capacity_and_request_bounds() {
        let (sender, receiver) = direct_request_channel(1).unwrap();
        let request = |limit| {
            let (reply, _) = direct_reply_channel();
            DirectRequest::Updates { limit, reply }
        };
        sender.try_send(request(1)).unwrap();
        assert_eq!(
            sender.try_send(request(1)).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            sender.try_send(request(0)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        drop(receiver);
        assert_eq!(
            sender.try_send(request(1)).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn direct_startup_rejects_work_until_ready_and_does_not_revive_after_shutdown() {
        use std::sync::atomic::Ordering;
        let (sender, requests) = direct_request_channel(1).unwrap();
        sender
            .startup
            .phase
            .store(DIRECT_STARTING, Ordering::Release);
        sender.startup.entries_inspected.store(7, Ordering::Release);
        let (reply, _) = direct_reply_channel();
        assert_eq!(
            sender
                .try_send(DirectRequest::Updates { limit: 1, reply })
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            sender.startup_status(),
            DirectStartupStatus {
                phase: DirectStartupPhase::Starting,
                entries_inspected: 7,
                continuity: DirectContinuity::Unknown,
                waiting_for_changes: false,
            }
        );
        requests.mark_ready();
        assert_eq!(sender.startup_status().phase, DirectStartupPhase::Ready);
        sender.shutdown();
        requests.mark_ready();
        assert_eq!(sender.startup_status().phase, DirectStartupPhase::Stopped);
    }

    #[test]
    fn older_direct_root_advertisements_default_to_ready() {
        let root = DirectRoot {
            root: tempfile::tempdir().unwrap().path().to_path_buf(),
            instance: "a".repeat(32),
            provisional: true,
            startup: DirectStartupStatus {
                phase: DirectStartupPhase::Starting,
                entries_inspected: 7,
                continuity: DirectContinuity::Fenced,
                waiting_for_changes: false,
            },
        };
        let mut json = serde_json::to_value(root).unwrap();
        json["startup"]
            .as_object_mut()
            .unwrap()
            .remove("waiting_for_changes");
        let older: DirectRoot = serde_json::from_value(json.clone()).unwrap();
        assert!(!older.startup.waiting_for_changes);
        json.as_object_mut().unwrap().remove("startup");
        let decoded: DirectRoot = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.startup, DirectStartupStatus::default());
    }

    #[test]
    fn waiting_source_uses_a_legacy_starting_phase() {
        #[derive(serde::Deserialize)]
        struct LegacyStatus {
            phase: DirectStartupPhase,
        }
        let (sender, _requests) = direct_request_channel(1).unwrap();
        sender.mark_waiting_for_changes();
        let status = sender.startup_status();
        assert!(status.waiting_for_changes);
        let (reply, _) = direct_reply_channel();
        assert_eq!(
            sender
                .try_send(DirectRequest::Updates { limit: 1, reply })
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let legacy: LegacyStatus =
            serde_json::from_value(serde_json::to_value(status).unwrap()).unwrap();
        assert_eq!(legacy.phase, DirectStartupPhase::Starting);
    }

    #[test]
    fn panicking_startup_is_marked_failed_without_overwriting_shutdown() {
        use std::sync::atomic::Ordering;
        let (sender, _) = direct_request_channel(1).unwrap();
        sender
            .startup
            .phase
            .store(DIRECT_STARTING, Ordering::Release);
        let completion = DirectStartupCompletion {
            startup: sender.startup.clone(),
            stopped: sender.stopped.clone(),
            succeeded: false,
        };
        assert!(
            std::panic::catch_unwind(|| {
                let _completion = completion;
                panic!("injected startup panic");
            })
            .is_err()
        );
        assert_eq!(sender.startup_status().phase, DirectStartupPhase::Failed);
        sender.shutdown();
        drop(DirectStartupCompletion {
            startup: sender.startup.clone(),
            stopped: sender.stopped.clone(),
            succeeded: false,
        });
        assert_eq!(sender.startup_status().phase, DirectStartupPhase::Stopped);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn pinned_startup_failure_is_reported_without_pending_requests() {
        let root = tempfile::tempdir().unwrap().path().join("missing");
        let (sender, thread) = spawn_pinned_scoped_mft(
            root,
            || Err(io::Error::other("unavailable")),
            8,
            1,
            1,
            std::time::Duration::from_millis(1),
        )
        .unwrap();
        assert!(thread.join().unwrap().is_err());
        assert_eq!(sender.startup_status().phase, DirectStartupPhase::Failed);
        let (reply, _) = direct_reply_channel();
        assert_eq!(
            sender
                .try_send(DirectRequest::Updates { limit: 1, reply })
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[tokio::test]
    async fn dropping_an_async_direct_request_cancels_queued_work() {
        let (sender, receiver) = direct_request_channel(1).unwrap();
        let timeout = tokio::time::timeout(
            std::time::Duration::from_millis(5),
            sender.page(1, None, 1, 1),
        )
        .await;
        assert!(timeout.is_err());
        let DirectRequest::Page { cancelled, .. } = receiver.try_recv().unwrap() else {
            panic!("expected page request")
        };
        assert!(cancelled.load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test]
    async fn completed_worker_hands_off_directory_frontier_but_incomplete_worker_does_not() {
        struct Empty;
        impl DirectorySource for Empty {
            type Position = Cursor;
            fn page(
                &self,
                _: u64,
                _: Option<&Cursor>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<SourcePage<Cursor>> {
                Ok(SourcePage {
                    children: Vec::new(),
                    next: None,
                })
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        for complete in [true, false] {
            let (sender, requests) = direct_request_channel(2).unwrap();
            let worker_root = root.clone();
            let worker = std::thread::spawn(move || {
                let checkpoint = Checkpoint {
                    instance: [1; 16],
                    volume: [2; 16],
                    journal: 0,
                    generation: 1,
                    continuity: DirectContinuity::Observed,
                };
                let guarded =
                    Guarded::new(Empty, move || Ok(checkpoint.clone()), |_, _: &Path| Ok(()));
                let source = WithMetadata::new(
                    guarded,
                    |_: &Path, _: &LinkIdentity| -> io::Result<crate::scan::Observation> {
                        unreachable!()
                    },
                    |_, _: &Path| Ok(()),
                );
                let mut query = QuerySession::new(
                    source,
                    DirectoryNode {
                        reference: 1_u64 << 48,
                        id: 1,
                        path: worker_root,
                    },
                    TemporaryFrontier::new().unwrap(),
                    10,
                )
                .unwrap();
                let startup = requests.startup.clone();
                serve_direct_requests(&mut query, requests);
                retain_completed_directories(query, &startup);
            });
            if complete {
                while sender.scan_next(8, 8).await.unwrap().is_some() {}
                assert!(sender.traversal_finished());
            }
            sender.shutdown();
            worker.join().unwrap();
            let retired = sender.take_retired_directories();
            assert_eq!(retired.is_some(), complete);
            if let Some(retired) = retired {
                assert_eq!(retired.frontier.lookup_path(&root).unwrap().unwrap().id, 1);
            }
            assert!(sender.take_retired_directories().is_none());
        }
    }

    #[tokio::test]
    async fn direct_worker_serves_async_pages_and_stops_with_live_handles() {
        struct Stub(bool);
        impl DirectQuery for Stub {
            fn verify(&self) -> io::Result<()> {
                if self.0 {
                    Ok(())
                } else {
                    Err(io::Error::other("stale generation"))
                }
            }
            fn page(
                &mut self,
                directory_id: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                assert_eq!(directory_id, 1);
                Ok(QueryPage {
                    entries: Vec::new(),
                    next: None,
                })
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                Ok(None)
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let (sender, receiver) = direct_request_channel(1).unwrap();
        let worker = std::thread::spawn(move || serve_direct_requests(&mut Stub(true), receiver));
        let page = sender.page(1, None, 1, 1).await.unwrap();
        assert!(page.entries.is_empty());
        sender
            .startup
            .scan_rate
            .store(2, std::sync::atomic::Ordering::Release);
        assert!(sender.scan_next(1, 1).await.unwrap().is_none());
        assert!(sender.traversal_finished());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), sender.scan_next(1, 1))
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(300),
                sender.page(1, None, 1, 1)
            )
            .await
            .unwrap()
            .is_ok()
        );
        assert!(sender.directory_updates(1).await.unwrap().is_empty());
        assert_eq!(
            sender.lookup(1).await.unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let retained = sender.clone();
        sender.shutdown();
        assert_eq!(
            retained.page(1, None, 1, 1).await.err().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
        worker.join().unwrap();
        let (unverified, receiver) = direct_request_channel(1).unwrap();
        let worker = std::thread::spawn(move || serve_direct_requests(&mut Stub(false), receiver));
        assert!(unverified.scan_next(1, 1).await.is_err());
        assert!(!unverified.traversal_finished());
        unverified.shutdown();
        worker.join().unwrap();
    }
}
