//! Disk-backed, non-authoritative observations from one scan generation.
//!
//! This index is separate from the committed index: a refresh must never show
//! an old row as if it had been observed by the new scan.

use std::{
    collections::{BTreeMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use crate::{
    index::{Change, Index, IndexedEntry, Revision, Update},
    scan::{Observation, ScanEvent},
    snapshot::{Coverage, EntryId, EntryKind},
};

const BATCH: usize = 256;

pub(crate) struct PreviewIndex {
    // Drop the database before the directory on Windows.
    index: Index,
    directory: Arc<PreviewDirectory>,
    root: PathBuf,
    pending: Vec<Change>,
    revision: Revision,
    last_parent: Option<(PathBuf, bool)>,
    failed_directory: bool,
}

pub(crate) struct PreviewDirectory {
    directory: crate::index::private_temp::PrivateTempDir,
    _registration: crate::scan::internal_paths::InternalDirectory,
    installed: AtomicBool,
}

/// A revision-fenced, non-authoritative scan view. The pinned index retains
/// its temporary directory while a page request is in flight.
#[derive(Clone)]
pub struct PublishedPreview {
    pub(crate) generation: u64,
    pub(crate) epoch: u64,
    pub(crate) base: Revision,
    pub(crate) revision: Revision,
    pub(crate) root: PathBuf,
    owner: Arc<PreviewDirectory>,
    index: Index,
}

impl std::fmt::Debug for PublishedPreview {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PublishedPreview")
            .field("generation", &self.generation)
            .field("epoch", &self.epoch)
            .field("base", &self.base)
            .field("revision", &self.revision)
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

pub(crate) struct PreviewPageRequest {
    pub producer: u64,
    pub root: PathBuf,
    pub generation: u64,
    pub epoch: u64,
    pub base: Revision,
    pub revision: Revision,
    pub directory: Option<EntryId>,
    pub after: Option<EntryId>,
    pub before: Option<EntryId>,
    pub limit: u32,
}

pub(crate) struct PreviewPage {
    pub page: crate::api::DirectoryPage,
    pub ancestors: Vec<IndexedEntry>,
}

// Leave room for the bridge envelope and the preview descriptor. The page
// itself is counted using the same JSON encoding as the transport, including
// native paths, rather than assuming a fixed byte size per entry.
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
    mut result: PreviewPage,
    root: &Path,
    before: bool,
    limit: usize,
) -> io::Result<PreviewPage> {
    let children = std::mem::take(&mut result.page.children);
    let root_size = json_size(&EncodedRoot(root))?;
    let fixed = json_size(&result.page)?
        .checked_add(json_size(&result.ancestors)?)
        .and_then(|size| size.checked_add(root_size))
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
    let child_count = children.len();
    let truncated = retained < child_count;
    result.page.children = if before {
        children.into_iter().skip(child_count - retained).collect()
    } else {
        children.into_iter().take(retained).collect()
    };
    if truncated && before {
        result.page.previous = result.page.children.first().map(|entry| entry.entry.id);
    } else if truncated {
        result.page.next = result.page.children.last().map(|entry| entry.entry.id);
    }
    Ok(result)
}

/// Keep only one live publication per source; retained tombstones reject
/// delayed messages after a generation closes. Capacity exhaustion fails
/// closed instead of evicting a fence.
#[derive(Clone, Default)]
pub(crate) struct PreviewRegistry(Arc<Mutex<PreviewRegistryState>>);

#[derive(Default)]
struct PreviewRegistryState {
    producer: u64,
    roots: BTreeMap<PathBuf, PreviewSlot>,
}

struct PreviewSlot {
    generation: u64,
    epoch: u64,
    current: Option<PublishedPreview>,
}

impl PreviewRegistry {
    // Match the index's configured-root bound instead of introducing a
    // smaller independent limit for previews.
    const MAX_ROOTS: usize = super::storage::MAX_ROOTS as usize;

    fn validate_root(root: &Path) -> io::Result<()> {
        if !root.is_absolute()
            || root.as_os_str().len() > 32 * 1024
            || root
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid preview root",
            ));
        }
        Ok(())
    }

    /// Retire all pages from the preceding authenticated producer. Callers
    /// must carry the returned token with every publication and request.
    pub fn begin_producer(&self) -> io::Result<u64> {
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("preview registry unavailable"))?;
        let producer = state
            .producer
            .checked_add(1)
            .ok_or_else(|| io::Error::other("preview producer generations exhausted"))?;
        state.producer = producer;
        let retired = std::mem::take(&mut state.roots);
        drop(state);
        drop(retired);
        Ok(producer)
    }

    pub fn publish(&self, producer: u64, preview: PublishedPreview) -> io::Result<()> {
        Self::validate_root(&preview.root)?;
        if preview.epoch == u64::MAX {
            return Err(io::Error::other("invalid preview epoch"));
        }
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("preview registry unavailable"))?;
        if producer == 0 || state.producer != producer {
            return Err(io::Error::other("preview producer is stale"));
        }
        let roots = &mut state.roots;
        if !roots.contains_key(&preview.root) && roots.len() >= Self::MAX_ROOTS {
            return Err(io::Error::other("preview registry is full"));
        }
        if let Some(slot) = roots.get(&preview.root) {
            let incoming = (preview.generation, preview.epoch);
            let current = (slot.generation, slot.epoch);
            if incoming < current || (incoming == current && slot.current.is_none()) {
                return Err(io::Error::other("preview generation is closed or stale"));
            }
            if incoming == current
                && let Some(previous) = &slot.current
                && (preview.base != previous.base
                    || preview.revision < previous.revision
                    || !Arc::ptr_eq(&preview.owner, &previous.owner))
            {
                return Err(io::Error::other(
                    "preview publication changed identity or regressed",
                ));
            }
        }
        let retired = roots.insert(
            preview.root.clone(),
            PreviewSlot {
                generation: preview.generation,
                epoch: preview.epoch,
                current: Some(preview),
            },
        );
        drop(state);
        drop(retired);
        Ok(())
    }

    pub fn close_epoch(
        &self,
        producer: u64,
        root: &Path,
        generation: u64,
        epoch: u64,
    ) -> io::Result<()> {
        Self::validate_root(root)?;
        if epoch == u64::MAX {
            return Err(io::Error::other("invalid preview epoch"));
        }
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("preview registry unavailable"))?;
        if producer == 0 || state.producer != producer {
            return Err(io::Error::other("preview producer is stale"));
        }
        let roots = &mut state.roots;
        if !roots.contains_key(root) && roots.len() >= Self::MAX_ROOTS {
            return Err(io::Error::other("preview registry is full"));
        }
        if roots
            .get(root)
            .is_some_and(|slot| (slot.generation, slot.epoch) > (generation, epoch))
        {
            return Ok(());
        }
        let retired = roots.insert(
            root.to_owned(),
            PreviewSlot {
                generation,
                epoch,
                current: None,
            },
        );
        drop(state);
        drop(retired);
        Ok(())
    }

    /// Closing a generation fences every epoch, including a delayed fallback
    /// publication that was produced before the close was observed.
    pub fn close_generation(&self, producer: u64, root: &Path, generation: u64) -> io::Result<()> {
        Self::validate_root(root)?;
        let mut state = self
            .0
            .lock()
            .map_err(|_| io::Error::other("preview registry unavailable"))?;
        if producer == 0 || state.producer != producer {
            return Err(io::Error::other("preview producer is stale"));
        }
        let roots = &mut state.roots;
        if !roots.contains_key(root) && roots.len() >= Self::MAX_ROOTS {
            return Err(io::Error::other("preview registry is full"));
        }
        if roots
            .get(root)
            .is_some_and(|slot| slot.generation > generation)
        {
            return Ok(());
        }
        let retired = roots.insert(
            root.to_owned(),
            PreviewSlot {
                generation,
                epoch: u64::MAX,
                current: None,
            },
        );
        drop(state);
        drop(retired);
        Ok(())
    }

    pub fn current(&self, producer: u64, preview: &PublishedPreview) -> bool {
        self.0
            .lock()
            .ok()
            .and_then(|state| {
                if producer == 0 || state.producer != producer {
                    return None;
                }
                state
                    .roots
                    .get(&preview.root)
                    .and_then(|slot| slot.current.as_ref())
                    .map(|current| {
                        current.generation == preview.generation
                            && current.epoch == preview.epoch
                            && current.base == preview.base
                            && current.revision == preview.revision
                            && Arc::ptr_eq(&current.owner, &preview.owner)
                    })
            })
            .unwrap_or(false)
    }

    pub fn get(
        &self,
        producer: u64,
        root: &Path,
        generation: u64,
        epoch: u64,
        base: Revision,
        revision: Revision,
    ) -> Option<PublishedPreview> {
        let state = self.0.lock().ok()?;
        if producer == 0 || state.producer != producer {
            return None;
        }
        state
            .roots
            .get(root)?
            .current
            .as_ref()
            .filter(|current| {
                current.generation == generation
                    && current.epoch == epoch
                    && current.base == base
                    && current.revision == revision
            })
            .cloned()
    }

    /// Fetch one bounded page, then recheck its producer and publication.
    /// Consumers must also fence installation against later changes.
    pub fn page(&self, request: &PreviewPageRequest) -> io::Result<PreviewPage> {
        self.page_checked(request, || {})
    }

    fn page_checked(
        &self,
        request: &PreviewPageRequest,
        after_read: impl FnOnce(),
    ) -> io::Result<PreviewPage> {
        let preview = self
            .get(
                request.producer,
                &request.root,
                request.generation,
                request.epoch,
                request.base,
                request.revision,
            )
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "scan preview changed"))?;
        let page = preview.page(request)?;
        after_read();
        if !self.current(request.producer, &preview) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "scan preview changed",
            ));
        }
        Ok(page)
    }
}

impl PublishedPreview {
    pub(crate) fn read(&self) -> io::Result<crate::index::Read> {
        let read = self.index.read().map_err(io::Error::other)?;
        if read.watermark() != self.revision {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "scan preview revision changed",
            ));
        }
        Ok(read)
    }

    pub(crate) fn page(&self, request: &PreviewPageRequest) -> io::Result<PreviewPage> {
        if request.root != self.root
            || !(1..=crate::api::MAX_QUERY_PAGE).contains(&request.limit)
            || (request.after.is_some() && request.before.is_some())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid preview page request",
            ));
        }
        let read = self.read()?;
        let reference_at = read
            .root_reference(&self.root)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "preview root is unavailable")
            })?;
        let directory = match request.directory {
            Some(id) => read.entry(&self.root, id),
            None => read.by_path(&self.root, &self.root),
        }
        .map_err(io::Error::other)?
        .filter(|entry| entry.entry.kind == EntryKind::Directory)
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "preview directory is unavailable")
        })?;
        let mut ancestors = vec![directory.clone()];
        let mut seen = HashSet::from([directory.entry.id]);
        while let Some(parent) = ancestors.last().and_then(|entry| entry.entry.parent) {
            if !seen.insert(parent) {
                return Err(io::Error::other("preview ancestry contains a cycle"));
            }
            let parent = read
                .entry(&self.root, parent)
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("preview ancestry is incomplete"))?;
            let child = &ancestors.last().expect("ancestry is nonempty").entry;
            if parent.entry.kind != EntryKind::Directory
                || child.path.parent() != Some(parent.entry.path.as_path())
            {
                return Err(io::Error::other("preview ancestry is inconsistent"));
            }
            ancestors.push(parent);
        }
        if ancestors
            .last()
            .is_none_or(|entry| entry.entry.path != self.root)
        {
            return Err(io::Error::other("preview ancestry has a different root"));
        }
        ancestors.reverse();
        let mut children = if let Some(before) = request.before {
            read.children_before(&self.root, directory.entry.id, before, request.limit + 1)
        } else {
            read.children_after(
                &self.root,
                directory.entry.id,
                request.after,
                request.limit + 1,
            )
        }
        .map_err(io::Error::other)?;
        let overflow = children.len() > request.limit as usize;
        if overflow {
            children.pop();
        }
        if request.before.is_some() {
            children.reverse();
        }
        let next = (request.before.is_some() || overflow)
            .then(|| children.last().map(|child| child.entry.id))
            .flatten();
        let previous = (request.after.is_some() || (request.before.is_some() && overflow))
            .then(|| children.first().map(|child| child.entry.id))
            .flatten();
        fit_page_to_transport(
            PreviewPage {
                page: crate::api::DirectoryPage {
                    watermark: self.revision,
                    reference_at,
                    directory,
                    children,
                    next,
                    previous,
                },
                ancestors,
            },
            &self.root,
            request.before.is_some(),
            crate::api::bridge::MAX_FRAME_BYTES,
        )
    }
}

impl PreviewDirectory {
    pub fn acknowledge(&self) {
        self.installed.store(true, Ordering::Release);
    }
    pub fn installed(&self) -> bool {
        self.installed.load(Ordering::Acquire)
    }
}

impl PreviewIndex {
    pub fn new(root: PathBuf) -> io::Result<Self> {
        let directory = crate::index::private_temp::PrivateTempDir::new("zdirstat-preview-")?;
        let registration =
            crate::scan::internal_paths::InternalDirectory::register(directory.path())?;
        let index =
            Index::open(directory.path().join("preview.sqlite")).map_err(io::Error::other)?;
        let directory = Arc::new(PreviewDirectory {
            directory,
            _registration: registration,
            installed: AtomicBool::new(false),
        });
        Ok(Self {
            index,
            directory,
            root,
            pending: Vec::with_capacity(BATCH),
            revision: Revision(0),
            last_parent: None,
            failed_directory: false,
        })
    }

    pub fn database(&self) -> PathBuf {
        self.directory.directory.path().join("preview.sqlite")
    }
    pub fn owner(&self) -> Arc<PreviewDirectory> {
        Arc::clone(&self.directory)
    }
    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn publish(
        &mut self,
        generation: u64,
        epoch: u64,
        base: Revision,
    ) -> io::Result<Option<PublishedPreview>> {
        self.flush()?;
        if self.revision == Revision(0) {
            return Ok(None);
        }
        let owner: Arc<dyn Send + Sync> = self.owner();
        let index = Index::open_existing_pinned_with_owner(&self.database(), Some(owner))
            .map_err(io::Error::other)?;
        Ok(Some(PublishedPreview {
            generation,
            epoch,
            base,
            revision: self.revision,
            root: self.root.clone(),
            owner: self.owner(),
            index,
        }))
    }

    pub fn accept(&mut self, event: ScanEvent<'_>) -> io::Result<()> {
        match event {
            ScanEvent::Observed(observation) => {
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
                    coverage: if observation.kind == EntryKind::Directory {
                        Coverage::Unobserved
                    } else {
                        Coverage::Complete
                    },
                });
                if self.pending.len() >= BATCH {
                    self.flush()?;
                }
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
        let changes = std::mem::replace(&mut self.pending, Vec::with_capacity(BATCH));
        let update = Update::changes(self.root.clone(), self.revision, changes);
        if let Some(revision) = self
            .index
            .commit_revision(&[update])
            .map_err(io::Error::other)?
        {
            self.revision = revision;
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

    #[cfg(unix)]
    #[test]
    fn preview_directory_is_private_at_creation() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let preview = PreviewIndex::new(root).unwrap();
        let mode = std::fs::metadata(preview.directory.directory.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
    }

    #[test]
    fn transport_sized_pages_keep_forward_and_reverse_cursors() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut scan = PreviewIndex::new(root.clone()).unwrap();
        scan.accept(ScanEvent::Observed(&observed(
            root.clone(),
            EntryKind::Directory,
        )))
        .unwrap();
        for name in ["aaaa", "bbbb", "cccc"] {
            scan.accept(ScanEvent::Observed(&observed(
                root.join(name),
                EntryKind::File,
            )))
            .unwrap();
        }
        let preview = scan.publish(9, 0, Revision(4)).unwrap().unwrap();
        let request = PreviewPageRequest {
            producer: 1,
            root: root.clone(),
            generation: 9,
            epoch: 0,
            base: Revision(4),
            revision: preview.revision,
            directory: None,
            after: None,
            before: None,
            limit: 8,
        };
        let full = preview.page(&request).unwrap();
        assert_eq!(full.page.children.len(), 3);
        let mut header = full.page.clone();
        header.children.clear();
        let fixed = json_size(&header).unwrap()
            + json_size(&full.ancestors).unwrap()
            + json_size(&EncodedRoot(&root)).unwrap()
            + PAGE_ENVELOPE_RESERVE;
        let child_limit = full
            .page
            .children
            .iter()
            .map(|entry| json_size(entry).unwrap())
            .max()
            .unwrap()
            + 1;
        let first_id = full.page.children[0].entry.id;
        let last_id = full.page.children.last().unwrap().entry.id;
        let forward = fit_page_to_transport(full, &root, false, fixed + child_limit).unwrap();
        assert_eq!(forward.page.children.len(), 1);
        assert_eq!(forward.page.children[0].entry.id, first_id);
        assert_eq!(forward.page.next, Some(first_id));
        let reverse = fit_page_to_transport(
            preview.page(&request).unwrap(),
            &root,
            true,
            fixed + child_limit,
        )
        .unwrap();
        assert_eq!(reverse.page.children.len(), 1);
        assert_eq!(reverse.page.children[0].entry.id, last_id);
        assert_eq!(reverse.page.previous, Some(last_id));
    }

    #[test]
    fn preview_pages_are_bounded_and_reject_retired_producers() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let branch = root.join("branch");
        let mut scan = PreviewIndex::new(root.clone()).unwrap();
        for (path, kind) in [
            (root.clone(), EntryKind::Directory),
            (branch.clone(), EntryKind::Directory),
            (branch.join("leaf"), EntryKind::File),
            (root.join("other"), EntryKind::File),
        ] {
            scan.accept(ScanEvent::Observed(&observed(path, kind)))
                .unwrap();
        }
        let preview = scan.publish(9, 0, Revision(4)).unwrap().unwrap();
        let registry = PreviewRegistry::default();
        let producer = registry.begin_producer().unwrap();
        registry.publish(producer, preview.clone()).unwrap();
        let mut request = PreviewPageRequest {
            producer,
            root: root.clone(),
            generation: 9,
            epoch: 0,
            base: Revision(4),
            revision: preview.revision,
            directory: None,
            after: None,
            before: None,
            limit: 1,
        };
        let first = registry.page(&request).unwrap();
        assert_eq!(first.page.children.len(), 1);
        assert_eq!(first.ancestors.len(), 1);
        let first_child = first.page.children[0].entry.clone();
        request.after = first.page.next;
        assert!(request.after.is_some());
        let second = registry.page(&request).unwrap();
        assert_eq!(second.page.children.len(), 1);
        let second_child = second.page.children[0].entry.clone();
        assert_ne!(first_child.id, second_child.id);
        assert_eq!(
            HashSet::from([first_child.path.clone(), second_child.path.clone()]),
            HashSet::from([branch.clone(), root.join("other")]),
        );
        let branch_id = [first_child, second_child]
            .into_iter()
            .find(|entry| entry.path == branch)
            .expect("branch appears in the paged children")
            .id;
        request.after = None;
        request.directory = Some(branch_id);
        let child = registry.page(&request).unwrap();
        assert_eq!(child.ancestors.len(), 2);
        assert_eq!(child.page.children[0].entry.path, branch.join("leaf"));
        request.limit = 0;
        assert_eq!(
            registry.page(&request).err().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
        request.limit = 1;
        let error = registry
            .page_checked(&request, || {
                registry.begin_producer().unwrap();
            })
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn published_preview_fences_revisions_and_closed_generations() {
        let fixture = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(fixture.path()).unwrap();
        let mut scan = PreviewIndex::new(root.clone()).unwrap();
        scan.accept(ScanEvent::Observed(&observed(
            root.clone(),
            EntryKind::Directory,
        )))
        .unwrap();
        let first = scan.publish(7, 0, Revision(3)).unwrap().unwrap();
        let registry = PreviewRegistry::default();
        assert!(registry.publish(0, first.clone()).is_err());
        let producer = registry.begin_producer().unwrap();
        registry.publish(producer, first.clone()).unwrap();
        assert!(registry.current(producer, &first));
        scan.accept(ScanEvent::Observed(&observed(
            root.join("new"),
            EntryKind::File,
        )))
        .unwrap();
        let second = scan.publish(7, 0, Revision(3)).unwrap().unwrap();
        assert_eq!(
            first.read().err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        registry.publish(producer, second.clone()).unwrap();
        assert!(!registry.current(producer, &first));
        assert!(registry.current(producer, &second));
        assert!(
            registry
                .get(producer, &root, 7, 0, Revision(3), first.revision)
                .is_none()
        );
        assert!(
            registry
                .get(producer, &root, 7, 0, Revision(3), second.revision)
                .is_some()
        );
        assert!(registry.publish(producer, first.clone()).is_err());
        registry.close_epoch(producer, &root, 7, 0).unwrap();
        assert!(!registry.current(producer, &second));
        assert!(registry.publish(producer, second).is_err());
        let next_epoch = scan.publish(7, 1, Revision(3)).unwrap().unwrap();
        registry.publish(producer, next_epoch.clone()).unwrap();
        registry.close_epoch(producer, &root, 7, 0).unwrap();
        assert!(registry.current(producer, &next_epoch));
        registry.close_generation(producer, &root, 7).unwrap();
        let delayed_epoch = scan.publish(7, 2, Revision(3)).unwrap().unwrap();
        assert!(registry.publish(producer, delayed_epoch).is_err());
        let next_generation = scan.publish(8, 0, Revision(3)).unwrap().unwrap();
        registry.publish(producer, next_generation.clone()).unwrap();
        registry.close_generation(producer, &root, 7).unwrap();
        assert!(registry.current(producer, &next_generation));
        let in_flight = next_generation.read().unwrap();
        let replacement = registry.begin_producer().unwrap();
        assert!(!registry.current(producer, &next_generation));
        assert!(in_flight.by_path(&root, &root).unwrap().is_some());
        assert!(registry.publish(producer, next_generation.clone()).is_err());
        assert!(registry.close_generation(producer, &root, 8).is_err());
        registry
            .publish(replacement, next_generation.clone())
            .unwrap();
        assert!(registry.current(replacement, &next_generation));
    }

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
