//! Disk-backed, non-authoritative observations from one scan generation.
//!
//! This index is separate from the committed index: a refresh must never show
//! an old row as if it had been observed by the new scan.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use crate::{
    index::{Change, Index, IndexedEntry, Revision, Update},
    scan::{Observation, ScanEvent},
    snapshot::{Coverage, EntryId, EntryKind},
};

const BATCH: usize = 256;
// Preview storage is disposable; leave room for the authoritative writer.
const PREVIEW_RESERVE_BYTES: u64 = 256 * 1024 * 1024;
const PREVIEW_WRITE_HEADROOM: u64 = 16 * 1024 * 1024;

pub(crate) fn require_preview_space(available: u64, remaining: u64) -> io::Result<()> {
    let required = remaining
        .checked_add(PREVIEW_RESERVE_BYTES)
        .and_then(|size| size.checked_add(PREVIEW_WRITE_HEADROOM))
        .ok_or_else(|| io::Error::other("preview space estimate overflow"))?;
    if available < required {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "scan preview needs {required} available bytes including reserve; {available} available"
            ),
        ));
    }
    Ok(())
}
#[cfg(unix)]
mod private_unix;
#[cfg(windows)]
mod private_windows;
static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);

pub(crate) struct PreviewIndex {
    epoch: u64,
    // Drop the database before the directory on Windows.
    index: Index,
    directory: Arc<PreviewDirectory>,
    root: PathBuf,
    pending: Vec<Change>,
    revision: Revision,
    root_revision: Revision,
    last_parent: Option<(PathBuf, bool)>,
    failed_directory: bool,
    files_found: u64,
    files_sized: u64,
    discovery_complete: bool,
    published: Option<(u64, Revision)>,
}

pub(crate) struct PreviewDirectory {
    directory: tempfile::TempDir,
    _registration: crate::scan::internal_paths::InternalDirectory,
    installed: AtomicBool,
    #[cfg(windows)]
    _private_parent: private_windows::PrivateDirectory,
}

/// A generation-fenced reader for a temporary, non-authoritative scan view.
/// The pinned index keeps the temporary directory alive while requests finish.
#[derive(Clone)]
pub struct PreviewHandle {
    pub(crate) generation: u64,
    pub(crate) epoch: u64,
    pub(crate) base: Revision,
    pub(crate) root: PathBuf,
    pub(crate) revision: Revision,
    pub(crate) files_found: u64,
    pub(crate) files_sized: u64,
    pub(crate) discovery_complete: bool,
    index: Index,
    read: Arc<Mutex<crate::index::Read>>,
}

impl std::fmt::Debug for PreviewHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewHandle")
            .field("generation", &self.generation)
            .field("epoch", &self.epoch)
            .field("root", &self.root)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

pub(crate) struct PreviewPage {
    pub reference_at: SystemTime,
    pub directory: IndexedEntry,
    pub children: Vec<IndexedEntry>,
    pub next: Option<EntryId>,
    pub previous: Option<EntryId>,
    pub ancestors: Vec<IndexedEntry>,
}

// Reserve space for the bridge envelope and descriptor in addition to the
// measured page and its encoded root path.
const PAGE_ENVELOPE_RESERVE: usize = 16 * 1024;

struct JsonSize(usize);

impl io::Write for JsonSize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("preview page size overflow"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn json_size(value: &impl serde::Serialize) -> io::Result<usize> {
    let mut size = JsonSize(0);
    serde_json::to_writer(&mut size, value).map_err(io::Error::other)?;
    Ok(size.0)
}

#[derive(serde::Serialize)]
struct EncodedRoot<'a>(#[serde(with = "crate::api::codec::path")] &'a Path);

fn fit_page_to_transport(
    result: PreviewPage,
    root: &Path,
    revision: Revision,
    before: bool,
    limit: usize,
) -> io::Result<PreviewPage> {
    let mut page = crate::api::PreviewDirectoryPage {
        page: crate::api::DirectoryPage {
            watermark: revision,
            reference_at: result.reference_at,
            directory: result.directory,
            children: result.children,
            next: result.next,
            previous: result.previous,
        },
        ancestors: result.ancestors,
    };
    let children = std::mem::take(&mut page.page.children);
    let fixed = json_size(&page)?
        .checked_add(json_size(&EncodedRoot(root))?)
        .and_then(|size| size.checked_add(PAGE_ENVELOPE_RESERVE))
        .ok_or_else(|| io::Error::other("preview page size overflow"))?;
    if fixed > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "preview ancestry exceeds the transport limit",
        ));
    }
    let mut used = fixed;
    let mut retained = 0;
    let mut add = |child: &IndexedEntry| -> io::Result<bool> {
        let size = json_size(child)?
            .checked_add(1)
            .ok_or_else(|| io::Error::other("preview page size overflow"))?;
        let Some(next) = used.checked_add(size) else {
            return Ok(false);
        };
        if next > limit {
            return Ok(false);
        }
        used = next;
        retained += 1;
        Ok(true)
    };
    if before {
        for child in children.iter().rev() {
            if !add(child)? {
                break;
            }
        }
    } else {
        for child in &children {
            if !add(child)? {
                break;
            }
        }
    }
    if retained == 0 && !children.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "preview entry exceeds the transport limit",
        ));
    }
    let count = children.len();
    page.page.children = if before {
        children.into_iter().skip(count - retained).collect()
    } else {
        children.into_iter().take(retained).collect()
    };
    if retained < count && before {
        page.page.previous = page.page.children.first().map(|entry| entry.entry.id);
    } else if retained < count {
        page.page.next = page.page.children.last().map(|entry| entry.entry.id);
    }
    Ok(PreviewPage {
        reference_at: page.page.reference_at,
        directory: page.page.directory,
        children: page.page.children,
        next: page.page.next,
        previous: page.page.previous,
        ancestors: page.ancestors,
    })
}

#[derive(Debug)]
pub(crate) enum PreviewReadError {
    Changed,
    Index(crate::index::Error),
}

/// Holds the latest revision per root and a globally bounded set of previous
/// revisions. Closed generations leave tombstones that reject late messages.
#[derive(Clone, Default)]
pub(crate) struct PreviewRegistry(Arc<Mutex<std::collections::BTreeMap<PathBuf, PreviewSlot>>>);

struct PreviewSlot {
    generation: u64,
    epoch: u64,
    handle: Option<PreviewHandle>,
    previous: Option<(PreviewHandle, Instant)>,
}

impl PreviewRegistry {
    const MAX_ROOTS: usize = 256;
    const MAX_PREVIOUS: usize = 32;
    const PREVIOUS_LIFETIME: Duration = Duration::from_secs(5);

    fn expire_previous(roots: &mut std::collections::BTreeMap<PathBuf, PreviewSlot>, now: Instant) {
        for slot in roots.values_mut() {
            if slot.previous.as_ref().is_some_and(|(_, since)| {
                now.saturating_duration_since(*since) >= Self::PREVIOUS_LIFETIME
            }) {
                slot.previous = None;
            }
        }
    }

    pub fn publish(&self, handle: PreviewHandle) -> io::Result<()> {
        if !handle.root.is_absolute() || handle.root.as_os_str().len() > 32 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid preview root",
            ));
        }
        let mut roots = self
            .0
            .lock()
            .map_err(|_| io::Error::other("preview registry unavailable"))?;
        Self::expire_previous(&mut roots, Instant::now());
        if let Some(slot) = roots.get(&handle.root) {
            if (handle.generation, handle.epoch) < (slot.generation, slot.epoch)
                || ((handle.generation, handle.epoch) == (slot.generation, slot.epoch)
                    && slot.handle.is_none())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "preview generation is closed or stale",
                ));
            }
            if let Some(previous) = slot.handle.as_ref().filter(|previous| {
                (previous.generation, previous.epoch) == (handle.generation, handle.epoch)
            }) && (previous.base != handle.base
                || handle.revision < previous.revision
                || handle.files_sized < previous.files_sized
                || handle.files_found < previous.files_found
                || (previous.discovery_complete
                    && (!handle.discovery_complete || handle.files_found != previous.files_found))
                || previous.index.pinned.as_ref().map(|pinned| pinned.identity)
                    != handle.index.pinned.as_ref().map(|pinned| pinned.identity))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "preview revision is stale",
                ));
            }
        } else if roots.len() >= Self::MAX_ROOTS {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "preview root limit reached",
            ));
        }
        let previous = roots.get(&handle.root).and_then(|slot| {
            if (slot.generation, slot.epoch) != (handle.generation, handle.epoch) {
                return None;
            }
            match slot.handle.as_ref() {
                Some(current) if current.revision < handle.revision => {
                    Some((current.clone(), Instant::now()))
                }
                _ => slot.previous.clone(),
            }
        });
        if previous.is_some()
            && roots
                .get(&handle.root)
                .is_none_or(|slot| slot.previous.is_none())
            && roots
                .values()
                .filter(|slot| slot.previous.is_some())
                .count()
                >= Self::MAX_PREVIOUS
            && let Some(oldest) = roots
                .iter()
                .filter_map(|(root, slot)| slot.previous.as_ref().map(|(_, time)| (root, time)))
                .min_by(|left, right| left.1.cmp(right.1))
                .map(|(root, _)| root.clone())
            && let Some(slot) = roots.get_mut(&oldest)
        {
            slot.previous = None;
        }
        let start_reaper = previous.is_some() && roots.values().all(|slot| slot.previous.is_none());
        roots.insert(
            handle.root.clone(),
            PreviewSlot {
                generation: handle.generation,
                epoch: handle.epoch,
                handle: Some(handle),
                previous,
            },
        );
        if start_reaper {
            let weak = Arc::downgrade(&self.0);
            if std::thread::Builder::new()
                .name("zdirstat-preview-reaper".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(Self::PREVIOUS_LIFETIME);
                        let Some(registry) = weak.upgrade() else {
                            break;
                        };
                        let Ok(mut roots) = registry.lock() else {
                            break;
                        };
                        Self::expire_previous(&mut roots, Instant::now());
                        if roots.values().all(|slot| slot.previous.is_none()) {
                            break;
                        }
                    }
                })
                .is_err()
            {
                // If a cleanup thread cannot start, do not retain a pinned reader.
                for slot in roots.values_mut() {
                    slot.previous = None;
                }
            }
        }
        Ok(())
    }

    pub fn get(
        &self,
        root: &Path,
        generation: u64,
        epoch: u64,
        revision: Revision,
    ) -> io::Result<PreviewHandle> {
        let roots = self
            .0
            .lock()
            .map_err(|_| io::Error::other("preview registry unavailable"))?;
        let slot = roots
            .get(root)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "preview is unavailable"))?;
        if slot.generation != generation || slot.epoch != epoch || slot.handle.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "preview attempt changed",
            ));
        }
        slot.handle
            .iter()
            .chain(slot.previous.iter().map(|(handle, _)| handle))
            .find(|handle| handle.revision == revision)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "preview revision changed"))
    }

    fn ensure_current_attempt(&self, handle: &PreviewHandle) -> io::Result<()> {
        let roots = self
            .0
            .lock()
            .map_err(|_| io::Error::other("preview registry unavailable"))?;
        let current = roots
            .get(&handle.root)
            .and_then(|slot| slot.handle.as_ref())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "preview is unavailable"))?;
        if current.generation != handle.generation
            || current.epoch != handle.epoch
            || current.base != handle.base
            || current.revision < handle.revision
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "preview attempt changed",
            ));
        }
        Ok(())
    }

    /// Read one pinned publication, rejecting it if its scan attempt closes
    /// or is replaced. A newer publication of the same attempt is allowed:
    /// the page remains explicitly provisional and carries its own revision.
    pub fn directory(
        &self,
        request: &crate::api::PreviewDirectoryRequest,
    ) -> Result<Option<PreviewPage>, PreviewReadError> {
        let handle = self
            .get(
                &request.root,
                request.generation,
                request.epoch,
                request.revision,
            )
            .map_err(|_| PreviewReadError::Changed)?;
        let result = handle
            .directory(
                request.directory,
                request.after,
                request.before,
                request.limit,
            )
            .map_err(PreviewReadError::Index)?;
        self.ensure_current_attempt(&handle)
            .map_err(|_| PreviewReadError::Changed)?;
        Ok(result)
    }

    pub fn close(&self, root: &Path, generation: u64, epoch: u64) -> io::Result<()> {
        if !root.is_absolute() || root.as_os_str().len() > 32 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid preview root",
            ));
        }
        let mut roots = self
            .0
            .lock()
            .map_err(|_| io::Error::other("preview registry unavailable"))?;
        if let Some(slot) = roots.get_mut(root) {
            if (generation, epoch) >= (slot.generation, slot.epoch) {
                *slot = PreviewSlot {
                    generation,
                    epoch,
                    handle: None,
                    previous: None,
                };
            }
        } else {
            if roots.len() >= Self::MAX_ROOTS {
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "preview root limit reached",
                ));
            }
            roots.insert(
                root.to_owned(),
                PreviewSlot {
                    generation,
                    epoch,
                    handle: None,
                    previous: None,
                },
            );
        }
        Ok(())
    }
}

impl PreviewHandle {
    /// Run a query against this publication's pinned transaction. Keeping
    /// the lock for the whole query prevents mixing preview revisions.
    pub(crate) fn with_query_read<T>(
        &self,
        query: impl FnOnce(&crate::index::Read) -> Result<T, crate::query::Error>,
    ) -> Result<T, crate::query::Error> {
        let read = self
            .read
            .lock()
            .map_err(|_| crate::query::Error::Source("preview reader unavailable".into()))?;
        let actual = read.watermark();
        if actual != self.revision {
            return Err(crate::query::Error::Changed {
                expected: self.revision,
                actual,
            });
        }
        query(&read)
    }

    /// Resolve an identity at this pinned preview revision.
    pub(crate) fn directory_for_path(
        &self,
        path: &Path,
    ) -> Result<Option<IndexedEntry>, crate::index::Error> {
        if !path.starts_with(&self.root) {
            return Err(crate::index::Error::Invalid(
                "preview path is outside the root",
            ));
        }
        let read = self.read.lock().map_err(|_| {
            crate::index::Error::Scan(io::Error::other("preview reader unavailable"))
        })?;
        let actual = read.watermark();
        if actual != self.revision {
            return Err(crate::index::Error::Conflict {
                expected: self.revision,
                actual,
            });
        }
        Ok(read
            .by_path(&self.root, path)?
            .filter(|entry| entry.entry.kind == EntryKind::Directory))
    }

    /// Read one directory from the pinned published preview revision.
    pub(crate) fn directory(
        &self,
        directory: Option<EntryId>,
        after: Option<EntryId>,
        before: Option<EntryId>,
        limit: u32,
    ) -> Result<Option<PreviewPage>, crate::index::Error> {
        if !(1..=crate::api::MAX_QUERY_PAGE).contains(&limit)
            || (after.is_some() && before.is_some())
        {
            return Err(crate::index::Error::Invalid(
                "invalid preview directory page",
            ));
        }
        let read = self.read.lock().map_err(|_| {
            crate::index::Error::Scan(io::Error::other("preview reader unavailable"))
        })?;
        let actual = read.watermark();
        if actual != self.revision {
            return Err(crate::index::Error::Conflict {
                expected: self.revision,
                actual,
            });
        }
        let Some(reference_at) = read.root_reference(&self.root)? else {
            return Ok(None);
        };
        let directory = match directory {
            Some(id) => read.entry(&self.root, id)?,
            None => read.by_path(&self.root, &self.root)?,
        }
        .filter(|entry| entry.entry.kind == EntryKind::Directory);
        let Some(directory) = directory else {
            return Ok(None);
        };
        let ancestors = read.ancestry(&self.root, directory.entry.id)?;
        let mut children = if let Some(before) = before {
            read.children_before(&self.root, directory.entry.id, before, limit + 1)?
        } else {
            read.children_after(&self.root, directory.entry.id, after, limit + 1)?
        };
        let overflow = children.len() > limit as usize;
        if overflow {
            children.pop();
        }
        if before.is_some() {
            children.reverse();
        }
        let next = (before.is_some() || overflow)
            .then(|| children.last().map(|child| child.entry.id))
            .flatten();
        let previous = (after.is_some() || (before.is_some() && overflow))
            .then(|| children.first().map(|child| child.entry.id))
            .flatten();
        let page = PreviewPage {
            reference_at,
            directory,
            children,
            next,
            previous,
            ancestors,
        };
        fit_page_to_transport(
            page,
            &self.root,
            self.revision,
            before.is_some(),
            crate::api::bridge::MAX_FRAME_BYTES,
        )
        .map(Some)
        .map_err(crate::index::Error::Scan)
    }
}

impl PreviewDirectory {
    /// Prefer the index's filesystem, but do not place provisional copies in
    /// a parent that fails the platform's replacement and permission checks.
    fn for_service(parent: Option<&Path>) -> io::Result<Self> {
        let Some(parent) = parent else {
            return Self::create(None);
        };
        match Self::create(Some(parent)) {
            Ok(directory) => Ok(directory),
            Err(preferred) => Self::create(None).map_err(|fallback| {
                io::Error::new(
                    fallback.kind(),
                    format!("preview staging directory unavailable: {preferred}; private fallback unavailable: {fallback}"),
                )
            }),
        }
    }

    pub fn acknowledge(&self) {
        self.installed.store(true, Ordering::Release);
    }
    pub fn installed(&self) -> bool {
        self.installed.load(Ordering::Acquire)
    }
}

impl PreviewDirectory {
    pub(crate) fn create(parent: Option<&Path>) -> io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("zdirstat-preview-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        #[cfg(windows)]
        let default_parent = if parent.is_none() {
            Some(private_windows::default_parent()?)
        } else {
            None
        };
        #[cfg(windows)]
        let private_parent = private_windows::PrivateDirectory::create(
            parent
                .or(default_parent.as_deref())
                .expect("a preview parent is selected"),
        )?;
        #[cfg(windows)]
        let directory = builder.tempdir_in(private_parent.path())?;
        #[cfg(unix)]
        let directory = {
            let selected = parent
                .map(Path::to_path_buf)
                .unwrap_or_else(std::env::temp_dir);
            let trusted = private_unix::trusted_parent(&selected)?;
            builder.tempdir_in(trusted)?
        };
        #[cfg(not(any(windows, unix)))]
        let directory = match parent {
            Some(parent) => builder.tempdir_in(parent)?,
            None => builder.tempdir()?,
        };
        #[cfg(windows)]
        let excluded = private_parent.path();
        #[cfg(not(windows))]
        let excluded = directory.path();
        let registration = crate::scan::internal_paths::InternalDirectory::register(excluded)?;
        Ok(Self {
            directory,
            _registration: registration,
            installed: AtomicBool::new(false),
            #[cfg(windows)]
            _private_parent: private_parent,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        self.directory.path()
    }
}

pub const ROOT_PAGE_LIMIT_MESSAGE: &str =
    "Scan preview shows only the first page of this directory";

/// Disk-backed, non-authoritative root pages for a foreground scan.
#[doc(hidden)]
pub struct ScanPreview {
    root: PathBuf,
    inner: PreviewIndex,
}

impl ScanPreview {
    pub fn new(root: PathBuf) -> io::Result<Self> {
        let inner = PreviewIndex::new(root.clone())?;
        Ok(Self { root, inner })
    }

    /// Returns true when a provider fallback discards the previous preview.
    pub fn accept(&mut self, event: ScanEvent<'_>) -> io::Result<bool> {
        if matches!(event, ScanEvent::Fallback) {
            self.inner = PreviewIndex::new(self.root.clone())?;
            return Ok(true);
        }
        self.inner.accept(event)?;
        Ok(false)
    }

    pub fn snapshot(&mut self) -> io::Result<Option<crate::snapshot::Snapshot>> {
        self.inner.root_snapshot(1)
    }
}

impl PreviewIndex {
    /// Parent selected for a new private foreground preview.
    pub(crate) fn default_staging_parent() -> io::Result<PathBuf> {
        #[cfg(windows)]
        {
            private_windows::default_parent()
        }
        #[cfg(not(windows))]
        {
            Ok(std::env::temp_dir())
        }
    }

    /// Project one bounded root page while the scan is still in progress.
    /// The temporary index retains the rest of the discovered tree on disk.
    pub(crate) fn root_snapshot(
        &mut self,
        generation: u64,
    ) -> io::Result<Option<crate::snapshot::Snapshot>> {
        let handle = self.publish(generation, Revision(0))?;
        let Some(page) = handle
            .directory(None, None, None, crate::api::MAX_QUERY_PAGE)
            .map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        let limited = page.next.is_some() || page.previous.is_some();
        let ages = std::iter::once(&page.directory)
            .chain(&page.children)
            .filter(|indexed| indexed.entry.kind == EntryKind::Directory)
            .map(|indexed| {
                (
                    indexed.entry.id,
                    crate::snapshot::IndexedAge {
                        modified: indexed.newest_file_mtime,
                        created: indexed.earliest_file_birth,
                    },
                )
            })
            .collect::<Vec<_>>();
        let mut root = page.directory.entry;
        root.parent = None;
        root.coverage = Coverage::Partial;
        let root_id = root.id;
        let root_path = root.path.clone();
        let mut entries = Vec::with_capacity(page.children.len() + 1);
        entries.push(root);
        for child in page.children {
            let mut entry = child.entry;
            if entry.kind == EntryKind::Directory {
                entry.coverage = Coverage::Partial;
            }
            entries.push(entry);
        }
        let mut issues = if limited {
            vec![crate::snapshot::ScanIssue {
                path: root_path,
                kind: io::ErrorKind::Other,
                message: ROOT_PAGE_LIMIT_MESSAGE.into(),
            }]
        } else {
            Vec::new()
        };
        crate::index::describe_unreported_gaps(entries.iter(), &mut issues);
        let times = crate::snapshot::SnapshotTimes {
            started_at: page.reference_at,
            finished_at: page.reference_at,
            reference_at: page.reference_at,
        };
        crate::snapshot::Snapshot::new(
            root_id,
            entries,
            times,
            crate::snapshot::ByteAttribution::OncePerObject,
            issues,
        )
        .map(|snapshot| Some(snapshot.with_indexed_ages(ages)))
        .map_err(io::Error::other)
    }

    pub fn new(root: PathBuf) -> io::Result<Self> {
        Self::create(root, None)
    }

    /// Keep service previews alongside the index's staging files.
    pub(crate) fn new_in(root: PathBuf, parent: &Path) -> io::Result<Self> {
        Self::create(root, Some(parent))
    }

    fn create(root: PathBuf, parent: Option<&Path>) -> io::Result<Self> {
        let epoch = NEXT_EPOCH
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| io::Error::other("preview epoch exhausted"))?;
        let directory = Arc::new(PreviewDirectory::for_service(parent)?);
        let index =
            Index::open(directory.path().join("preview.sqlite")).map_err(io::Error::other)?;
        Ok(Self {
            epoch,
            index,
            directory,
            root,
            pending: Vec::with_capacity(BATCH),
            revision: Revision(0),
            root_revision: Revision(0),
            last_parent: None,
            failed_directory: false,
            files_found: 0,
            files_sized: 0,
            discovery_complete: false,
            published: None,
        })
    }

    /// Seed a private temporary preview from one pinned committed revision.
    /// SQLite copies bounded page batches and cancellation never changes the
    /// authoritative index. The temporary copy is removed with the preview.
    pub(crate) fn from_committed(
        root: PathBuf,
        source: &Index,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Self> {
        use rusqlite::backup::{Backup, StepResult};

        let epoch = NEXT_EPOCH
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| io::Error::other("preview epoch exhausted"))?;
        let directory = Arc::new(PreviewDirectory::for_service(Some(
            source.staging_directory(),
        ))?);
        let source_read = source.read().map_err(io::Error::other)?;
        let revision = source_read.watermark();
        let root_revision = source_read.root_revision(&root).map_err(io::Error::other)?;
        let pages: i64 = source_read
            .connection
            .pragma_query_value(None, "page_count", |row| row.get(0))
            .map_err(io::Error::other)?;
        let page_size: i64 = source_read
            .connection
            .pragma_query_value(None, "page_size", |row| row.get(0))
            .map_err(io::Error::other)?;
        let pages =
            u64::try_from(pages).map_err(|_| io::Error::other("invalid preview page count"))?;
        let page_size =
            u64::try_from(page_size).map_err(|_| io::Error::other("invalid preview page size"))?;
        let bytes = pages
            .checked_mul(page_size)
            .ok_or_else(|| io::Error::other("preview space estimate overflow"))?;
        require_preview_space(crate::volumes::available_space(directory.path())?, bytes)?;
        let path = directory.path().join("preview.sqlite");
        let mut destination = rusqlite::Connection::open(&path).map_err(io::Error::other)?;
        {
            let backup =
                Backup::new(&source_read.connection, &mut destination).map_err(io::Error::other)?;
            let mut busy_since = None;
            loop {
                if cancelled() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "preview copy cancelled",
                    ));
                }
                let result = backup.step(128).map_err(io::Error::other)?;
                let remaining = u64::try_from(backup.progress().remaining)
                    .map_err(|_| io::Error::other("invalid preview copy progress"))?
                    .checked_mul(page_size)
                    .ok_or_else(|| io::Error::other("preview space estimate overflow"))?;
                require_preview_space(
                    crate::volumes::available_space(directory.path())?,
                    remaining,
                )?;
                match result {
                    StepResult::Done => break,
                    StepResult::More => {
                        busy_since = None;
                        // Leave room for the service's scanner and writer on
                        // small machines while keeping cancellation responsive.
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    StepResult::Busy | StepResult::Locked => {
                        let since = busy_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_secs(5) {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "preview copy is busy",
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => return Err(io::Error::other("unexpected preview copy state")),
                }
            }
        }
        drop(destination);
        drop(source_read);
        let index = Index::open(&path).map_err(io::Error::other)?;
        let read = index.read().map_err(io::Error::other)?;
        if read.watermark() != revision
            || read.root_revision(&root).map_err(io::Error::other)? != root_revision
        {
            return Err(io::Error::other("preview copy revision changed"));
        }
        drop(read);
        Ok(Self {
            epoch,
            index,
            directory,
            root,
            pending: Vec::with_capacity(BATCH),
            revision,
            root_revision,
            last_parent: None,
            failed_directory: false,
            files_found: 0,
            files_sized: 0,
            discovery_complete: false,
            published: None,
        })
    }

    pub fn database(&self) -> PathBuf {
        self.directory.directory.path().join("preview.sqlite")
    }
    /// Only the preview's owner may write through this handle.
    pub(crate) fn private_index(&self) -> Index {
        self.index.clone()
    }
    pub fn owner(&self) -> Arc<PreviewDirectory> {
        Arc::clone(&self.directory)
    }

    /// Publish a read-only handle that pins both the database identity and
    /// its temporary directory for as long as any consumer retains it.
    pub fn pinned_reader(&mut self) -> io::Result<Index> {
        self.flush()?;
        let owner: Arc<dyn Send + Sync> = self.owner();
        Index::open_existing_pinned_with_owner(self.database(), Some(owner))
            .map_err(io::Error::other)
    }

    pub fn publish(&mut self, generation: u64, base: Revision) -> io::Result<PreviewHandle> {
        if let Some((prior_generation, prior_base)) = self.published {
            if generation < prior_generation
                || (generation == prior_generation && base < prior_base)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "preview base regressed",
                ));
            }
            if generation == prior_generation && base != prior_base {
                self.epoch = NEXT_EPOCH
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                        value.checked_add(1)
                    })
                    .map_err(|_| io::Error::other("preview epoch exhausted"))?;
            }
        }
        let index = self.pinned_reader()?;
        let read = index.read().map_err(io::Error::other)?;
        self.published = Some((generation, base));
        Ok(PreviewHandle {
            generation,
            epoch: self.epoch,
            base,
            root: self.root.clone(),
            revision: self.revision,
            files_found: self.files_found,
            files_sized: self.files_sized,
            discovery_complete: self.discovery_complete,
            index,
            read: Arc::new(Mutex::new(read)),
        })
    }
    pub fn revision(&self) -> Revision {
        self.revision
    }

    /// Start a new progress pass without discarding the provisional tree.
    /// A new epoch prevents clients from comparing its reset counters with
    /// the preceding discovery pass.
    pub(crate) fn reset_progress(&mut self) -> io::Result<()> {
        self.epoch = NEXT_EPOCH
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| io::Error::other("preview epoch exhausted"))?;
        self.files_found = 0;
        self.files_sized = 0;
        self.discovery_complete = false;
        Ok(())
    }

    pub fn accept(&mut self, event: ScanEvent<'_>) -> io::Result<()> {
        match event {
            ScanEvent::FileFound => {
                self.files_found = self.files_found.saturating_add(1);
            }
            ScanEvent::DiscoveryFinished => {
                self.discovery_complete = true;
            }
            ScanEvent::Observed(observation) => {
                let coverage = if observation.kind == EntryKind::Directory {
                    Coverage::Unobserved
                } else {
                    Coverage::Complete
                };
                self.accept_observation(observation, coverage, true)?;
            }
            ScanEvent::DirectoryFinished { path, coverage } => {
                self.finish_directory(path, coverage)?
            }
            // A fallback starts a new generation; the owner must replace this index.
            ScanEvent::Fallback => {
                return Err(io::Error::other("scan preview generation was reset"));
            }
            _ => {}
        }
        Ok(())
    }

    /// A remote direct-MFT observation has no proven continuity, even when
    /// its individual metadata was read successfully.
    pub(crate) fn accept_provisional(&mut self, observation: &Observation) -> io::Result<()> {
        self.accept_provisional_update(observation, true)
    }

    /// A discovered file with metadata errors remains visible but has not
    /// been sized successfully. Do not confuse partial coverage with a
    /// successful size observation in the progress counters.
    pub(crate) fn accept_incomplete(&mut self, observation: &Observation) -> io::Result<()> {
        if observation.kind == EntryKind::File {
            self.files_found = self.files_found.saturating_add(1);
        }
        self.accept_observation(observation, Coverage::Partial, false)
    }

    /// Repeated observations update metadata without counting another file.
    pub(crate) fn accept_provisional_update(
        &mut self,
        observation: &Observation,
        is_new: bool,
    ) -> io::Result<()> {
        if is_new && observation.kind == EntryKind::File {
            self.files_found = self.files_found.saturating_add(1);
        }
        self.accept_observation(observation, Coverage::Partial, is_new)
    }

    /// Remove a directory that vanished before the managed traversal reached it.
    pub(crate) fn remove(&mut self, path: &Path) -> io::Result<()> {
        if path == self.root || !path.starts_with(&self.root) {
            return Err(io::Error::other("invalid preview removal"));
        }
        self.last_parent = None;
        self.pending.push(Change::Remove {
            path: path.to_owned(),
            at: SystemTime::now(),
        });
        if self.pending.len() >= BATCH {
            self.flush()?;
        }
        Ok(())
    }

    /// Retain last-known data as stale when a resumed branch cannot be read.
    pub(crate) fn mark_stale(&mut self, path: &Path) -> io::Result<()> {
        self.flush()?;
        self.last_parent = None;
        self.failed_directory = true;
        self.pending.push(Change::MarkStale {
            path: path.to_owned(),
            at: SystemTime::now(),
        });
        self.flush()
    }

    fn accept_observation(
        &mut self,
        observation: &Observation,
        coverage: Coverage,
        count_file: bool,
    ) -> io::Result<()> {
        if count_file && observation.has_known_file_size() {
            self.files_sized = self.files_sized.saturating_add(1);
        }
        if self.failed_directory {
            let read = self.index.read().map_err(io::Error::other)?;
            if read
                .by_path(&self.root, &observation.path)
                .map_err(io::Error::other)?
                .is_some_and(|entry| entry.entry.stale)
            {
                return Ok(());
            }
        }
        if !self.parent_allowed(&observation.path)? {
            return Ok(());
        }
        if self
            .last_parent
            .as_ref()
            .is_some_and(|(parent, _)| parent == &observation.path)
        {
            self.last_parent = None;
        }
        self.pending.push(Change::Put {
            observation: observation.clone(),
            coverage,
        });
        if self.pending.len() >= BATCH {
            self.flush()?;
        }
        Ok(())
    }

    // Directory enumeration can fail after descendant work has already been
    // queued. A stale parent fences those late observations without retaining
    // an unbounded set of failed paths in memory.
    fn parent_allowed(&mut self, path: &Path) -> io::Result<bool> {
        if path == self.root {
            return Ok(true);
        }
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("preview observation has no parent"))?;
        if let Some((cached, allowed)) = &self.last_parent
            && cached == parent
        {
            return Ok(*allowed);
        }
        if let Some(kind) = self.pending.iter().rev().find_map(|change| match change {
            Change::Put { observation, .. } if observation.path == parent => Some(observation.kind),
            _ => None,
        }) {
            if kind != EntryKind::Directory {
                return Err(io::Error::other(
                    "scan observation has a non-directory parent",
                ));
            }
            self.last_parent = Some((parent.to_owned(), true));
            return Ok(true);
        }
        let read = self.index.read().map_err(io::Error::other)?;
        let mut ancestor = parent;
        let allowed = loop {
            if let Some(entry) = read
                .by_path(&self.root, ancestor)
                .map_err(io::Error::other)?
            {
                if entry.entry.stale {
                    break false;
                }
                if ancestor == parent {
                    if entry.entry.kind != EntryKind::Directory {
                        return Err(io::Error::other(
                            "scan observation has a non-directory parent",
                        ));
                    }
                    break true;
                }
                return Err(io::Error::other(
                    "scan observation arrived before its parent",
                ));
            }
            if ancestor == self.root {
                return Err(io::Error::other("scan observation arrived before its root"));
            }
            ancestor = ancestor
                .parent()
                .ok_or_else(|| io::Error::other("preview observation is outside its root"))?;
        };
        self.last_parent = Some((parent.to_owned(), allowed));
        Ok(allowed)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        require_preview_space(crate::volumes::available_space(self.directory.path())?, 0)?;
        let changes = std::mem::replace(&mut self.pending, Vec::with_capacity(BATCH));
        let update = Update::changes(self.root.clone(), self.root_revision, changes);
        if let Some(revision) = self
            .index
            .commit_revision(&[update])
            .map_err(io::Error::other)?
        {
            self.revision = revision;
            self.root_revision = revision;
        }
        Ok(())
    }

    fn finish_directory(&mut self, path: &Path, coverage: Coverage) -> io::Result<()> {
        if coverage != Coverage::Unobserved {
            if let Some(Change::Put { coverage: pending_coverage, .. }) = self.pending.iter_mut().rev().find(|change| {
                matches!(change, Change::Put { observation, .. } if observation.path == path)
            }) {
                *pending_coverage = coverage;
                return Ok(());
            }
        } else {
            self.flush()?;
        }
        let read = self.index.read().map_err(io::Error::other)?;
        let Some(directory) = read.by_path(&self.root, path).map_err(io::Error::other)? else {
            return Ok(());
        };
        drop(read);
        if coverage == Coverage::Unobserved {
            self.last_parent = None;
            self.failed_directory = true;
            loop {
                let read = self.index.read().map_err(io::Error::other)?;
                let children = read
                    .children_after(&self.root, directory.entry.id, None, BATCH as u32)
                    .map_err(io::Error::other)?;
                drop(read);
                if children.is_empty() {
                    break;
                }
                let at = SystemTime::now();
                self.pending
                    .extend(children.into_iter().map(|child| Change::Remove {
                        path: child.entry.path,
                        at,
                    }));
                self.flush()?;
            }
            self.pending.push(Change::MarkStale {
                path: path.to_owned(),
                at: SystemTime::now(),
            });
            return self.flush();
        }
        if directory.entry.stale {
            return Ok(());
        }
        let entry = directory.entry;
        self.pending.push(Change::Put {
            observation: Observation {
                path: entry.path,
                kind: entry.kind,
                object: entry.object,
                links: directory.links,
                bytes: entry.observed_bytes,
                observed_at: entry.observed_at.unwrap_or_else(SystemTime::now),
                modified_at: entry.modified_at,
                created_at: entry.created_at,
            },
            coverage,
        });
        if coverage == Coverage::Unobserved || self.pending.len() >= BATCH {
            self.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Bytes};

    fn observed(path: PathBuf, kind: EntryKind) -> Observation {
        Observation {
            path,
            kind,
            object: None,
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Known(1),
                allocated: Bytes::Known(1),
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        }
    }

    #[test]
    fn search_uses_pinned_preview_revision_and_honors_cancellation() {
        use crate::query::{Backend, Filters, Preview, Query, View};
        use crate::snapshot::ByteMetric;

        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        for observation in [
            observed(root.clone(), EntryKind::Directory),
            observed(root.join("first"), EntryKind::File),
        ] {
            preview.accept(ScanEvent::Observed(&observation)).unwrap();
        }
        let old = Preview(preview.publish(1, Revision(0)).unwrap());
        preview
            .accept(ScanEvent::Observed(&observed(
                root.join("second"),
                EntryKind::File,
            )))
            .unwrap();
        let new = Preview(preview.publish(1, Revision(0)).unwrap());
        let query = Query {
            view: View::List,
            text: Default::default(),
            scope: Some(root.clone()),
            metric: ByteMetric::Apparent,
            filters: Filters::default(),
        };
        let old_page = old.page(&query, 10, None, &|| false).unwrap();
        let new_page = new.page(&query, 10, None, &|| false).unwrap();
        assert!(
            old_page
                .hits
                .iter()
                .any(|hit| hit.indexed.entry.path == root.join("first"))
        );
        assert!(
            !old_page
                .hits
                .iter()
                .any(|hit| hit.indexed.entry.path == root.join("second"))
        );
        assert!(
            new_page
                .hits
                .iter()
                .any(|hit| hit.indexed.entry.path == root.join("second"))
        );
        assert!(matches!(
            new.page(&query, 10, None, &|| true),
            Err(crate::query::Error::Cancelled)
        ));
    }

    #[test]
    fn foreground_scan_preview_discards_the_previous_provider_on_fallback() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = ScanPreview::new(root.clone()).unwrap();
        let directory = observed(root.clone(), EntryKind::Directory);
        let old = observed(root.join("old"), EntryKind::File);
        assert!(!preview.accept(ScanEvent::Observed(&directory)).unwrap());
        assert!(!preview.accept(ScanEvent::Observed(&old)).unwrap());
        assert!(
            preview
                .snapshot()
                .unwrap()
                .unwrap()
                .entries()
                .any(|entry| entry.path == old.path)
        );
        assert!(preview.accept(ScanEvent::Fallback).unwrap());
        assert!(preview.snapshot().unwrap().is_none());
        let new = observed(root.join("new"), EntryKind::File);
        preview.accept(ScanEvent::Observed(&directory)).unwrap();
        preview.accept(ScanEvent::Observed(&new)).unwrap();
        let snapshot = preview.snapshot().unwrap().unwrap();
        assert!(snapshot.entries().any(|entry| entry.path == new.path));
        assert!(!snapshot.entries().any(|entry| entry.path == old.path));
    }

    #[test]
    fn root_snapshot_labels_truncated_directory_page() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        for number in 0..=crate::api::MAX_QUERY_PAGE {
            preview
                .accept(ScanEvent::Observed(&observed(
                    root.join(format!("file-{number:04}")),
                    EntryKind::File,
                )))
                .unwrap();
        }
        let snapshot = preview.root_snapshot(1).unwrap().unwrap();
        assert_eq!(
            snapshot.entries().count(),
            crate::api::MAX_QUERY_PAGE as usize + 1
        );
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message.contains("first page"))
        );
    }

    #[test]
    fn preview_counts_only_files_with_known_apparent_size() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        let directory = observed(root.clone(), EntryKind::Directory);
        preview.accept(ScanEvent::Observed(&directory)).unwrap();
        let known = observed(root.join("known"), EntryKind::File);
        let mut unknown = observed(root.join("unknown"), EntryKind::File);
        unknown.bytes.apparent = Bytes::Unknown;
        for file in [&known, &unknown] {
            preview.accept(ScanEvent::FileFound).unwrap();
            preview.accept(ScanEvent::Observed(file)).unwrap();
        }
        let page = preview.publish(1, Revision(0)).unwrap();
        assert_eq!((page.files_sized, page.files_found), (1, 2));
        assert_eq!(
            page.directory(None, None, None, 10)
                .unwrap()
                .unwrap()
                .children
                .len(),
            2
        );
    }

    #[test]
    fn flushed_preview_matches_final_scan_entries_with_hard_links() {
        use std::io::{Seek, SeekFrom, Write};
        use std::ops::ControlFlow;

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("file"), b"contents").unwrap();
        std::fs::hard_link(root.join("file"), root.join("nested/alias")).unwrap();
        let mut sparse = std::fs::File::create(root.join("nested/sparse")).unwrap();
        sparse.seek(SeekFrom::Start(1024 * 1024)).unwrap();
        sparse.write_all(b"x").unwrap();
        drop(sparse);
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        let mut observations = 0;
        let scan = index
            .scan_with_method(&root, false, |event| {
                if matches!(event, ScanEvent::Observed(_)) {
                    observations += 1;
                }
                preview.accept(event).unwrap();
                // Exercise separate transactions, as during live publication.
                if observations == 2 {
                    preview.flush().unwrap();
                    observations += 1;
                }
                ControlFlow::Continue(())
            })
            .unwrap();
        preview.flush().unwrap();
        index.commit_revision(&[scan]).unwrap();

        let preview_read = preview.index.read().unwrap();
        let final_read = index.read().unwrap();
        let preview_snapshot = preview_read.snapshot(&root).unwrap().unwrap();
        let final_snapshot = final_read.snapshot(&root).unwrap().unwrap();
        let normalize = |snapshot: &crate::snapshot::Snapshot| {
            let mut entries: Vec<_> = snapshot
                .entries()
                .map(|entry| {
                    let parent = entry
                        .parent
                        .map(|id| snapshot.entry(id).unwrap().path.clone());
                    let mut entry = entry.clone();
                    entry.id = EntryId(0);
                    entry.parent = None;
                    (entry, parent)
                })
                .collect();
            entries.sort_by(|left, right| left.0.path.cmp(&right.0.path));
            entries
        };
        assert_eq!(normalize(&preview_snapshot), normalize(&final_snapshot));
        assert!(preview_snapshot.issues().is_empty());
        assert!(final_snapshot.issues().is_empty());

        // Matching entries alone do not make the provisional database a
        // completed scan: only the final refresh records scan times and
        // issues. In particular, replacing the final commit with the preview
        // would silently lose that evidence for incomplete scans.
        assert!(preview_read.completed_scan(&root).unwrap().is_none());
        assert!(final_read.completed_scan(&root).unwrap().is_some());
    }

    #[test]
    fn preview_space_checks_preserve_writer_reserve_and_reject_overflow() {
        let needed = PREVIEW_RESERVE_BYTES + PREVIEW_WRITE_HEADROOM + 4096;
        assert!(require_preview_space(needed, 4096).is_ok());
        assert_eq!(
            require_preview_space(needed - 1, 4096).unwrap_err().kind(),
            io::ErrorKind::StorageFull
        );
        assert!(require_preview_space(u64::MAX, u64::MAX).is_err());
    }

    #[test]
    fn service_preview_is_kept_under_the_index_staging_directory() {
        #[cfg(windows)]
        let private_parent =
            private_windows::PrivateDirectory::create(&private_windows::default_parent().unwrap())
                .unwrap();
        #[cfg(windows)]
        let root = dunce::canonicalize(private_parent.path()).unwrap();
        #[cfg(not(windows))]
        let fixture = tempfile::tempdir().unwrap();
        #[cfg(not(windows))]
        let root = dunce::canonicalize(fixture.path()).unwrap();
        drop(PreviewDirectory::create(Some(&root)).expect("create preview in preferred parent"));
        let preview = PreviewIndex::new_in(root.clone(), &root).unwrap();
        let database = preview.database();
        assert!(dunce::canonicalize(&database).unwrap().starts_with(&root));
        assert!(crate::scan::internal_paths::contains(&database));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(database.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        drop(preview);
        assert!(!database.exists());
    }

    #[test]
    fn unavailable_preferred_parent_uses_private_fallback() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let missing = fixture.path().join("missing");
        let preview = PreviewIndex::new_in(root, &missing).unwrap();
        assert!(!preview.database().starts_with(missing));
        assert!(crate::scan::internal_paths::contains(&preview.database()));
    }

    #[test]
    fn committed_custom_index_can_seed_a_private_preview() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let source = Index::open(fixture.path().join("custom.sqlite")).unwrap();
        let scan = source
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        source.commit_revision(&[scan]).unwrap();
        let base = source.read().unwrap().watermark();
        let mut preview = PreviewIndex::from_committed(root.clone(), &source, || false).unwrap();
        let page = preview
            .publish(1, base)
            .unwrap()
            .directory(None, None, None, 10)
            .unwrap()
            .unwrap();
        assert_eq!(page.directory.entry.path, root);
        assert!(crate::scan::internal_paths::contains(&preview.database()));
    }

    #[cfg(unix)]
    #[test]
    fn writable_by_others_parent_uses_private_fallback() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = tempfile::tempdir().unwrap();
        let untrusted = fixture.path().join("shared");
        std::fs::create_dir(&untrusted).unwrap();
        std::fs::set_permissions(&untrusted, std::fs::Permissions::from_mode(0o777)).unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let source = Index::open(untrusted.join("index.sqlite")).unwrap();
        let preview = PreviewIndex::from_committed(root, &source, || false).unwrap();
        assert!(!preview.database().starts_with(&untrusted));
        let mode = std::fs::metadata(preview.database().parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn published_progress_belongs_to_the_current_scan_attempt() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        preview.accept(ScanEvent::FileFound).unwrap();
        preview.accept(ScanEvent::FileFound).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.join("one"),
                EntryKind::File,
            )))
            .unwrap();
        let first = preview.publish(7, Revision(0)).unwrap();
        assert_eq!(
            (
                first.files_sized,
                first.files_found,
                first.discovery_complete
            ),
            (1, 2, false)
        );
        preview.accept(ScanEvent::DiscoveryFinished).unwrap();
        let complete = preview.publish(7, Revision(0)).unwrap();
        assert_eq!(
            (
                complete.files_sized,
                complete.files_found,
                complete.discovery_complete
            ),
            (1, 2, true)
        );
        let registry = PreviewRegistry::default();
        registry.publish(first.clone()).unwrap();
        registry.publish(complete).unwrap();
        assert!(registry.publish(first.clone()).is_err());
        preview.reset_progress().unwrap();
        let recheck = preview.publish(7, Revision(0)).unwrap();
        assert_ne!(recheck.epoch, first.epoch);
        assert_eq!(
            (
                recheck.files_sized,
                recheck.files_found,
                recheck.discovery_complete
            ),
            (0, 0, false)
        );
        let page = recheck.directory(None, None, None, 10).unwrap().unwrap();
        assert!(
            page.children
                .iter()
                .any(|entry| entry.entry.path == root.join("one"))
        );
        registry.publish(recheck).unwrap();
        assert!(registry.publish(first.clone()).is_err());
        let mut replacement = PreviewIndex::new(root).unwrap();
        let fresh = replacement.publish(7, Revision(0)).unwrap();
        assert_ne!(fresh.epoch, first.epoch);
        assert_eq!(
            (
                fresh.files_sized,
                fresh.files_found,
                fresh.discovery_complete
            ),
            (0, 0, false)
        );
    }

    #[test]
    fn advancing_committed_base_fences_old_published_pages() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        let first = preview.publish(7, Revision(3)).unwrap();
        preview.accept(ScanEvent::FileFound).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.join("new"),
                EntryKind::File,
            )))
            .unwrap();
        let next = preview.publish(7, Revision(4)).unwrap();
        assert!(next.epoch > first.epoch);
        assert_eq!(
            first
                .directory(None, None, None, 10)
                .unwrap()
                .unwrap()
                .children
                .len(),
            0
        );
        assert_eq!(
            next.directory(None, None, None, 10)
                .unwrap()
                .unwrap()
                .children
                .len(),
            1
        );
        let registry = PreviewRegistry::default();
        registry.publish(first.clone()).unwrap();
        registry.publish(next.clone()).unwrap();
        assert!(registry.publish(first).is_err());
        assert!(preview.publish(7, Revision(3)).is_err());
        let same_base = preview.publish(7, Revision(4)).unwrap();
        assert_eq!(same_base.epoch, next.epoch);
    }

    #[test]
    fn vanished_pending_directory_disappears_from_later_preview() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.join("gone"),
                EntryKind::Directory,
            )))
            .unwrap();
        let before = preview.publish(2, Revision(1)).unwrap();
        preview.remove(&root.join("gone")).unwrap();
        let after = preview.publish(2, Revision(1)).unwrap();
        assert_eq!(
            before
                .directory(None, None, None, 10)
                .unwrap()
                .unwrap()
                .children
                .len(),
            1
        );
        assert!(
            after
                .directory(None, None, None, 10)
                .unwrap()
                .unwrap()
                .children
                .is_empty()
        );
        assert!(preview.remove(&root).is_err());
        assert!(
            preview
                .remove(&fixture.path().parent().unwrap().join("outside"))
                .is_err()
        );
    }

    #[test]
    fn committed_seed_keeps_existing_entries_and_supports_divergent_root_revision() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        let other = fixture.path().join("other");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(root.join("old"), b"old").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let other = dunce::canonicalize(other).unwrap();
        let private = PreviewIndex::new(root.clone()).unwrap();
        let source =
            Index::open(private.database().parent().unwrap().join("source.sqlite")).unwrap();
        let scan = source
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        source.commit_revision(&[scan]).unwrap();
        let scan = source
            .scan(&other, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        source.commit_revision(&[scan]).unwrap();
        let source_read = source.read().unwrap();
        assert!(source_read.root_revision(&root).unwrap() < source_read.watermark());
        let base = source_read.watermark();
        drop(source_read);
        let mut preview = PreviewIndex::from_committed(root.clone(), &source, || false).unwrap();
        preview.accept(ScanEvent::FileFound).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.join("new"),
                EntryKind::File,
            )))
            .unwrap();
        let page = preview
            .publish(1, base)
            .unwrap()
            .directory(None, None, None, 10)
            .unwrap()
            .unwrap();
        assert_eq!(page.children.len(), 2);
        assert!(
            source
                .read()
                .unwrap()
                .by_path(&root, &root.join("new"))
                .unwrap()
                .is_none()
        );
        preview.mark_stale(&root).unwrap();
        let stale = preview
            .publish(1, base)
            .unwrap()
            .directory(None, None, None, 10)
            .unwrap()
            .unwrap();
        assert!(stale.directory.entry.stale);
        assert!(stale.children.iter().all(|entry| entry.entry.stale));
        assert_eq!(
            PreviewIndex::from_committed(root, &source, || true)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[test]
    fn pinned_reader_retains_preview_after_the_producer_stops() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        let database = preview.database();
        let reader = preview.pinned_reader().unwrap();
        drop(preview);
        assert!(database.exists());
        assert!(
            reader
                .read()
                .unwrap()
                .by_path(&root, &root)
                .unwrap()
                .is_some()
        );
        drop(reader);
        assert!(!database.exists());
    }

    #[test]
    fn published_pages_are_bounded_and_remain_pinned_during_writes() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.join("one"),
                EntryKind::File,
            )))
            .unwrap();
        let first = preview.publish(7, Revision(3)).unwrap();
        assert_eq!((first.generation, first.base), (7, Revision(3)));
        let page = first.directory(None, None, None, 1).unwrap().unwrap();
        assert_eq!(page.children.len(), 1);
        assert_eq!(page.children[0].entry.path, root.join("one"));
        preview
            .accept(ScanEvent::Observed(&observed(
                root.join("two"),
                EntryKind::File,
            )))
            .unwrap();
        preview.flush().unwrap();
        assert_eq!(
            first
                .directory(None, None, None, 10)
                .unwrap()
                .unwrap()
                .children
                .len(),
            1
        );
        let next = preview.publish(7, Revision(3)).unwrap();
        let page = next.directory(None, None, None, 1).unwrap().unwrap();
        assert_eq!(page.children.len(), 1);
        assert!(page.next.is_some());
        drop(preview);
        assert!(next.directory(None, None, None, 1).unwrap().is_some());
    }

    #[test]
    fn registry_fences_late_publications_and_old_revisions() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        let first = preview.publish(7, Revision(3)).unwrap();
        let registry = PreviewRegistry::default();
        registry.publish(first.clone()).unwrap();
        assert!(registry.get(&root, 7, first.epoch, first.revision).is_ok());
        let request = crate::api::PreviewDirectoryRequest {
            instance: "instance".into(),
            root: root.clone(),
            generation: 7,
            epoch: first.epoch,
            revision: first.revision,
            directory: None,
            after: None,
            before: None,
            limit: 1,
        };
        assert!(registry.directory(&request).unwrap().is_some());
        preview
            .accept(ScanEvent::Observed(&observed(
                root.join("one"),
                EntryKind::File,
            )))
            .unwrap();
        let newer = preview.publish(7, Revision(3)).unwrap();
        registry.publish(newer.clone()).unwrap();
        // A read that already pinned the earlier revision may finish while a
        // newer revision of the same attempt is published.
        assert!(registry.ensure_current_attempt(&first).is_ok());
        assert!(registry.directory(&request).unwrap().is_some());
        assert!(registry.publish(first.clone()).is_err());
        {
            let mut slots = registry.0.lock().unwrap();
            PreviewRegistry::expire_previous(
                &mut slots,
                Instant::now() + PreviewRegistry::PREVIOUS_LIFETIME,
            );
        }
        assert!(matches!(
            registry.directory(&request),
            Err(PreviewReadError::Changed)
        ));
        // Expiration releases the registry's pin, not an already-admitted read.
        assert!(registry.ensure_current_attempt(&first).is_ok());
        assert!(first.directory(None, None, None, 1).unwrap().is_some());
        preview
            .accept(ScanEvent::Observed(&observed(
                root.join("two"),
                EntryKind::File,
            )))
            .unwrap();
        let latest = preview.publish(7, Revision(3)).unwrap();
        registry.publish(latest.clone()).unwrap();
        assert!(matches!(
            registry.directory(&request),
            Err(PreviewReadError::Changed)
        ));
        assert!(registry.get(&root, 7, newer.epoch, newer.revision).is_ok());
        registry.close(&root, 7, latest.epoch).unwrap();
        assert!(registry.ensure_current_attempt(&newer).is_err());
        assert!(registry.get(&root, 7, newer.epoch, newer.revision).is_err());
        assert!(registry.publish(newer.clone()).is_err());
        let mut replacement = PreviewIndex::new(root.clone()).unwrap();
        let replacement_handle = replacement.publish(7, Revision(3)).unwrap();
        registry.publish(replacement_handle.clone()).unwrap();
        registry.close(&root, 7, newer.epoch).unwrap();
        assert!(
            registry
                .get(
                    &root,
                    7,
                    replacement_handle.epoch,
                    replacement_handle.revision
                )
                .is_ok()
        );
        let next = preview.publish(8, Revision(3)).unwrap();
        registry.publish(next.clone()).unwrap();
        registry.close(&root, 7, replacement_handle.epoch).unwrap();
        assert!(registry.get(&root, 8, next.epoch, next.revision).is_ok());
    }

    #[test]
    fn transport_sized_pages_keep_forward_and_reverse_cursors() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        for name in ["aaaa", "bbbb", "cccc"] {
            preview
                .accept(ScanEvent::Observed(&observed(
                    root.join(name),
                    EntryKind::File,
                )))
                .unwrap();
        }
        let handle = preview.publish(9, Revision(4)).unwrap();
        let full = handle.directory(None, None, None, 8).unwrap().unwrap();
        assert_eq!(full.children.len(), 3);
        let empty = crate::api::PreviewDirectoryPage {
            page: crate::api::DirectoryPage {
                watermark: handle.revision,
                reference_at: full.reference_at,
                directory: full.directory.clone(),
                children: Vec::new(),
                next: full.next,
                previous: full.previous,
            },
            ancestors: full.ancestors.clone(),
        };
        let fixed = json_size(&empty).unwrap()
            + json_size(&EncodedRoot(&root)).unwrap()
            + PAGE_ENVELOPE_RESERVE;
        let child_limit = full
            .children
            .iter()
            .map(|entry| json_size(entry).unwrap())
            .max()
            .unwrap()
            + 1;
        let first = full.children.first().unwrap().entry.id;
        let last = full.children.last().unwrap().entry.id;
        let forward =
            fit_page_to_transport(full, &root, handle.revision, false, fixed + child_limit)
                .unwrap();
        assert_eq!(forward.children.len(), 1);
        assert_eq!(forward.children[0].entry.id, first);
        assert_eq!(forward.next, Some(first));
        let full = handle.directory(None, None, None, 8).unwrap().unwrap();
        let reverse =
            fit_page_to_transport(full, &root, handle.revision, true, fixed + child_limit).unwrap();
        assert_eq!(reverse.children.len(), 1);
        assert_eq!(reverse.children[0].entry.id, last);
        assert_eq!(reverse.previous, Some(last));
    }

    #[test]
    fn previous_revision_reads_have_a_global_limit() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        let first = preview.publish(1, Revision(0)).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(
                root.join("file"),
                EntryKind::File,
            )))
            .unwrap();
        let second = preview.publish(1, Revision(0)).unwrap();
        let registry = PreviewRegistry::default();
        for number in 0..=PreviewRegistry::MAX_PREVIOUS {
            let path = root.join(format!("scope-{number}"));
            let mut old = first.clone();
            old.root = path.clone();
            let mut new = second.clone();
            new.root = path.clone();
            registry.publish(old).unwrap();
            registry.publish(new.clone()).unwrap();
            assert!(registry.get(&path, 1, first.epoch, first.revision).is_ok());
        }
        let slots = registry.0.lock().unwrap();
        assert_eq!(
            slots
                .values()
                .filter(|slot| slot.previous.is_some())
                .count(),
            PreviewRegistry::MAX_PREVIOUS
        );
        drop(slots);
        let mut slots = registry.0.lock().unwrap();
        PreviewRegistry::expire_previous(
            &mut slots,
            Instant::now() + PreviewRegistry::PREVIOUS_LIFETIME,
        );
        assert!(slots.values().all(|slot| slot.previous.is_none()));
        assert!(slots.values().all(|slot| slot.handle.is_some()));
    }

    #[test]
    fn streams_bounded_batches_and_invalidates_unobserved_children() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        let directory = observed(root.clone(), EntryKind::Directory);
        preview.accept(ScanEvent::Observed(&directory)).unwrap();
        preview
            .accept(ScanEvent::DirectoryFinished {
                path: &root,
                coverage: Coverage::Complete,
            })
            .unwrap();
        assert_eq!(preview.pending.len(), 1);
        for number in 0..700 {
            let file = observed(root.join(format!("file-{number}")), EntryKind::File);
            preview.accept(ScanEvent::Observed(&file)).unwrap();
            assert!(preview.pending.len() < BATCH);
        }
        preview.flush().unwrap();
        let read = preview.index.read().unwrap();
        assert_eq!(
            read.by_path(&root, &root)
                .unwrap()
                .unwrap()
                .entry
                .descendants
                .files,
            700
        );
        assert_eq!(
            read.by_path(&root, &root).unwrap().unwrap().direct_coverage,
            Coverage::Complete
        );
        drop(read);
        preview
            .accept(ScanEvent::DirectoryFinished {
                path: &root,
                coverage: Coverage::Unobserved,
            })
            .unwrap();
        let read = preview.index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap();
        assert_eq!(root_entry.entry.descendants.files, 0);
        assert_eq!(root_entry.direct_coverage, Coverage::Unobserved);
        assert!(root_entry.entry.stale);
        assert!(read.by_path(&root, &root.join("file-0")).unwrap().is_none());
        drop(read);
        // Work already queued by the scanner must not revive an unobserved tree.
        let late = observed(root.join("late"), EntryKind::File);
        preview.accept(ScanEvent::Observed(&late)).unwrap();
        preview.accept(ScanEvent::Observed(&directory)).unwrap();
        let replacement = observed(root.clone(), EntryKind::File);
        preview.accept(ScanEvent::Observed(&replacement)).unwrap();
        preview
            .accept(ScanEvent::DirectoryFinished {
                path: &root,
                coverage: Coverage::Complete,
            })
            .unwrap();
        preview.flush().unwrap();
        let read = preview.index.read().unwrap();
        assert!(read.by_path(&root, &root.join("late")).unwrap().is_none());
        assert!(read.by_path(&root, &root).unwrap().unwrap().entry.stale);
    }

    #[test]
    fn late_descendants_of_failed_directory_are_discarded_but_siblings_continue() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        for path in [
            root.clone(),
            root.join("failed"),
            root.join("failed/child"),
            root.join("good"),
        ] {
            let observation = observed(path, EntryKind::Directory);
            preview.accept(ScanEvent::Observed(&observation)).unwrap();
        }
        preview
            .accept(ScanEvent::DirectoryFinished {
                path: &root.join("failed"),
                coverage: Coverage::Unobserved,
            })
            .unwrap();
        let late = observed(root.join("failed/child/late"), EntryKind::File);
        let good = observed(root.join("good/fresh"), EntryKind::File);
        preview.accept(ScanEvent::Observed(&late)).unwrap();
        preview.accept(ScanEvent::Observed(&good)).unwrap();
        preview.flush().unwrap();
        let read = preview.index.read().unwrap();
        assert!(
            read.by_path(&root, &root.join("failed/child/late"))
                .unwrap()
                .is_none()
        );
        assert!(
            read.by_path(&root, &root.join("failed"))
                .unwrap()
                .unwrap()
                .entry
                .stale
        );
        assert!(
            read.by_path(&root, &root.join("good/fresh"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn temporary_database_outlives_cloned_local_clients() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut preview = PreviewIndex::new(root.clone()).unwrap();
        preview
            .accept(ScanEvent::Observed(&observed(root, EntryKind::Directory)))
            .unwrap();
        preview.flush().unwrap();
        let database = preview.database();
        let directory = database.parent().unwrap().to_owned();
        let owner = preview.owner();
        let local =
            crate::api::LocalIndex::open_with_owner(&database, Some(owner.clone())).unwrap();
        let client = local.client();
        let read = local.index().read().unwrap();
        drop(owner);
        drop(preview);
        drop(local);
        assert!(
            directory.exists(),
            "a live client still owns the preview index"
        );
        drop(client);
        assert!(
            directory.exists(),
            "a pinned read still owns the preview index"
        );
        drop(read);
        assert!(
            !directory.exists(),
            "the preview directory should be removed after its last client"
        );
    }
}
