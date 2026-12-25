//! Disk-backed, non-authoritative preview of one fresh direct-MFT stream.
//!
//! The identity table is temporary and is removed with the preview. It fences
//! IDs and native paths across batches without retaining a full tree in RAM.
use crate::{
    index::{
        IndexedEntry, NativePath, Revision,
        preview::{PreviewDirectory, PreviewIndex},
    },
    scan::Observation,
    snapshot::{
        ByteAttribution, ByteSizes, Bytes, Coverage, EntryId, EntryKind, ScanIssue, Snapshot,
        SnapshotTimes,
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

pub(crate) const MAX_PREVIEW_ENTRIES: usize = 100_000;
pub(crate) const MAX_PREVIEW_PATH_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("direct MFT preview exceeds its memory limits")]
struct PreviewSnapshotLimit;

pub(crate) fn preview_error(error: io::Error) -> super::Error {
    if error
        .get_ref()
        .is_some_and(|source| source.is::<PreviewSnapshotLimit>())
    {
        super::Error::DirectSnapshotLimit
    } else {
        super::Error::Protocol(format!("direct MFT preview: {error}"))
    }
}

pub(crate) struct DirectPreview {
    // Close the identity database before the temporary preview directory.
    identities: Connection,
    preview: PreviewIndex,
    root: PathBuf,
    root_id: EntryId,
    scope: PathBuf,
    files: u64,
    poisoned: bool,
    started: SystemTime,
}

/// A read-only traversal's private, disk-backed preview. Each restart changes
/// the generation, so a consumer can clear frames from the previous attempt.
#[derive(Default)]
pub(crate) struct ReadPreview {
    state: Mutex<ReadPreviewState>,
}

#[derive(Default)]
struct ReadPreviewState {
    generation: u64,
    revision: u64,
    handle: Option<super::DirectDirectoryHandle>,
    preview: Option<DirectPreview>,
}

impl ReadPreview {
    pub(crate) fn generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .generation
    }

    /// Return only a changed generation/revision. The caller must verify the
    /// handle before displaying it and discard it when the generation changes.
    pub(crate) fn snapshot_since(
        &self,
        previous: Option<(u64, u64)>,
    ) -> Result<Option<(u64, u64, super::DirectDirectoryHandle, Snapshot)>, super::Error> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| super::Error::DirectResnapshot)?;
        let key = (state.generation, state.revision);
        if previous == Some(key) {
            return Ok(None);
        }
        let Some(handle) = state.handle.clone() else {
            return Ok(None);
        };
        let preview = state
            .preview
            .as_mut()
            .ok_or(super::Error::DirectResnapshot)?;
        let snapshot = preview
            .snapshot_bounded(MAX_PREVIEW_ENTRIES, MAX_PREVIEW_PATH_BYTES)
            .map_err(preview_error)?;
        Ok(Some((key.0, key.1, handle, snapshot)))
    }
}

impl super::direct_snapshot::DirectReadObserver for ReadPreview {
    fn begin(&self, handle: &super::DirectDirectoryHandle) -> Result<(), super::Error> {
        let preview = DirectPreview::new_at(handle.path.clone(), handle.path.clone(), handle.id)
            .map_err(|error| super::Error::Protocol(format!("direct MFT preview: {error}")))?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| super::Error::DirectResnapshot)?;
        state.generation = state.generation.wrapping_add(1);
        state.revision = 0;
        state.handle = Some(handle.clone());
        state.preview = Some(preview);
        Ok(())
    }

    fn page(&self, entries: &[IndexedEntry]) -> Result<(), super::Error> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| super::Error::DirectResnapshot)?;
        let preview = state
            .preview
            .as_mut()
            .ok_or(super::Error::DirectResnapshot)?;
        let mut start = 0;
        let mut bytes = 0usize;
        for (index, entry) in entries.iter().enumerate() {
            let size = super::direct_live::encoded_entry_bytes(std::slice::from_ref(entry))
                .map_err(|error| super::Error::Protocol(format!("direct MFT preview: {error}")))?;
            if size > super::direct_live::MAX_BATCH_BYTES {
                return Err(super::Error::Protocol(
                    "direct MFT preview entry exceeds its limit".into(),
                ));
            }
            if index - start == super::direct_live::MAX_BATCH_ITEMS
                || size > super::direct_live::MAX_BATCH_BYTES - bytes
            {
                preview
                    .ingest(&entries[start..index], &[])
                    .map_err(|error| {
                        super::Error::Protocol(format!("direct MFT preview: {error}"))
                    })?;
                start = index;
                bytes = 0;
            }
            bytes += size;
        }
        if start < entries.len() {
            preview
                .ingest(&entries[start..], &[])
                .map_err(|error| super::Error::Protocol(format!("direct MFT preview: {error}")))?;
            state.revision = state.revision.wrapping_add(1);
        }
        Ok(())
    }

    fn invalidate(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.revision = 0;
        state.handle = None;
        state.preview = None;
    }
}

/// Load a fresh direct stream without consulting a previous snapshot. The
/// staging databases are temporary and do not become the service index.
pub async fn load_fresh_direct(
    client: &super::Client,
    requested: &Path,
    progress: &dyn crate::loading::LoadingProgressReporter,
) -> Result<Snapshot, super::Error> {
    load_fresh_direct_inner(client, requested, progress, None).await
}

/// Show only observations from the newly admitted direct traversal. A failed
/// traversal invalidates every provisional frame before returning.
pub async fn load_fresh_direct_with_preview(
    client: &super::Client,
    requested: &Path,
    progress: &dyn crate::loading::LoadingProgressReporter,
    publish: &mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>,
) -> Result<Snapshot, super::Error> {
    let result = load_fresh_direct_inner(client, requested, progress, Some(&mut *publish)).await;
    if result.is_err() {
        let _ = publish(None);
    }
    result
}

/// One pinned, provisional publication from a freshly restarted direct scan.
/// The instance must be revalidated before and after consuming a publication.
#[derive(Clone, Debug)]
pub struct FreshDirectPage {
    pub root: PathBuf,
    pub instance: String,
    pub handle: crate::index::preview::PreviewHandle,
    /// Whether initial discovery has completed for this instance.
    pub finished: bool,
}

/// Stream disk-backed publications without materializing the entire tree.
/// An error invalidates every previously published page.
pub async fn stream_fresh_direct_pages(
    client: &super::Client,
    requested: &Path,
    progress: &dyn crate::loading::LoadingProgressReporter,
    publish: &mut dyn FnMut(Option<FreshDirectPage>) -> std::ops::ControlFlow<()>,
) -> Result<FreshDirectPage, super::Error> {
    let result =
        stream_fresh_direct_pages_inner(client, requested, progress, &mut *publish, false).await;
    if result.is_err() {
        let _ = publish(None);
    }
    result
}

/// Keep a fresh preview subscribed after initial discovery so live changes
/// update it and a disconnect or invalidation clears the consumer's view.
pub async fn follow_fresh_direct_pages(
    client: &super::Client,
    requested: &Path,
    progress: &dyn crate::loading::LoadingProgressReporter,
    publish: &mut dyn FnMut(Option<FreshDirectPage>) -> std::ops::ControlFlow<()>,
) -> Result<(), super::Error> {
    let result =
        stream_fresh_direct_pages_inner(client, requested, progress, &mut *publish, true).await;
    let _ = publish(None);
    result.map(|_| ())
}

async fn stream_fresh_direct_pages_inner(
    client: &super::Client,
    requested: &Path,
    progress: &dyn crate::loading::LoadingProgressReporter,
    publish: &mut dyn FnMut(Option<FreshDirectPage>) -> std::ops::ControlFlow<()>,
    follow: bool,
) -> Result<FreshDirectPage, super::Error> {
    use super::{direct_live::DirectLiveEvent, direct_mft::DirectContinuity};
    use crate::flow::{InputFlowThrottle, TimedGate};

    let (root, scope, mut stream) = client
        .start_fresh_direct_mft(requested, progress, || progress.is_cancelled())
        .await?;
    if stream.continuity() == DirectContinuity::Unknown {
        return Err(super::Error::DirectUnavailable);
    }
    let instance = stream.instance().to_owned();
    let mut preview = DirectPreview::new(root.clone(), scope).map_err(preview_error)?;
    let mut finished = false;
    let mut gate = TimedGate::new(
        std::time::Duration::from_millis(500),
        std::time::Instant::now(),
    );
    loop {
        if progress.is_cancelled() {
            return Err(super::Error::Cancelled);
        }
        let receive = stream.recv();
        tokio::pin!(receive);
        let event = loop {
            let delay = gate.delay(std::time::Instant::now());
            tokio::select! {
                result = &mut receive => break result?,
                _ = wait_for_loading_cancellation(progress) => return Err(super::Error::Cancelled),
                _ = async { tokio::time::sleep(delay.unwrap_or_default()).await }, if delay.is_some() => {
                    if gate.take_ready(std::time::Instant::now())
                        && let Some(handle) = preview.pinned().map_err(preview_error)?
                    {
                        client.verify_direct_mft_root(&root, &instance).await?;
                        if publish(Some(FreshDirectPage {
                            root: root.clone(),
                            instance: instance.clone(),
                            handle,
                            finished,
                        })).is_break() {
                            return Err(super::Error::Cancelled);
                        }
                    }
                }
            }
        };
        match event {
            DirectLiveEvent::Batch {
                entries,
                directories,
                ..
            } => {
                preview
                    .ingest(&entries, &directories)
                    .map_err(preview_error)?;
                progress.report(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Files,
                    completed: preview.files(),
                    total: None,
                });
                gate.changed();
            }
            DirectLiveEvent::Finished { .. } => {
                client.verify_direct_mft_root(&root, &instance).await?;
                let handle = preview.pinned().map_err(preview_error)?.ok_or_else(|| {
                    super::Error::Protocol(
                        "requested directory was not observed during the refresh".into(),
                    )
                })?;
                client.verify_direct_mft_root(&root, &instance).await?;
                progress.report(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Files,
                    completed: preview.files(),
                    total: Some(preview.files()),
                });
                let page = FreshDirectPage {
                    root: root.clone(),
                    instance: instance.clone(),
                    handle,
                    finished: true,
                };
                if !follow {
                    return Ok(page);
                }
                finished = true;
                if publish(Some(page)).is_break() {
                    return Err(super::Error::Cancelled);
                }
            }
            DirectLiveEvent::Invalidated { .. } => return Err(super::Error::DirectResnapshot),
        }
    }
}

async fn wait_for_loading_cancellation(progress: &dyn crate::loading::LoadingProgressReporter) {
    while !progress.is_cancelled() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn load_fresh_direct_inner(
    client: &super::Client,
    requested: &Path,
    progress: &dyn crate::loading::LoadingProgressReporter,
    mut publish: Option<&mut dyn FnMut(Option<Snapshot>) -> std::ops::ControlFlow<()>>,
) -> Result<Snapshot, super::Error> {
    use super::{direct_live::DirectLiveEvent, direct_mft::DirectContinuity};
    use crate::flow::{InputFlowThrottle, TimedGate};
    let (root, scope, mut stream) = client
        .start_fresh_direct_mft(requested, progress, || false)
        .await?;
    if stream.continuity() == DirectContinuity::Unknown {
        return Err(super::Error::DirectUnavailable);
    }
    let instance = stream.instance().to_owned();
    let mut preview = DirectPreview::new(root.clone(), scope)?;
    let mut gate = TimedGate::new(
        std::time::Duration::from_millis(500),
        std::time::Instant::now(),
    );
    loop {
        match stream.recv().await? {
            DirectLiveEvent::Batch {
                entries,
                directories,
                ..
            } => {
                preview.ingest(&entries, &directories)?;
                if let Some(publish) = publish.as_mut() {
                    gate.changed();
                    if gate.take_ready(std::time::Instant::now()) {
                        match preview.snapshot_bounded(MAX_PREVIEW_ENTRIES, MAX_PREVIEW_PATH_BYTES)
                        {
                            Ok(snapshot) => {
                                client.verify_direct_mft_root(&root, &instance).await?;
                                if publish(Some(snapshot)).is_break() {
                                    return Err(super::Error::Protocol(
                                        "direct MFT preview cancelled".into(),
                                    ));
                                }
                            }
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => return Err(preview_error(error)),
                        }
                    }
                }
                progress.report(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Files,
                    completed: preview.files(),
                    total: None,
                });
            }
            DirectLiveEvent::Finished { .. } => {
                client.verify_direct_mft_root(&root, &instance).await?;
                let snapshot = preview
                    .snapshot_bounded(MAX_PREVIEW_ENTRIES, MAX_PREVIEW_PATH_BYTES)
                    .map_err(preview_error)?;
                client.verify_direct_mft_root(&root, &instance).await?;
                progress.report(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Files,
                    completed: preview.files(),
                    total: Some(preview.files()),
                });
                return Ok(snapshot);
            }
            DirectLiveEvent::Invalidated { .. } => return Err(super::Error::DirectResnapshot),
        }
    }
}

impl DirectPreview {
    pub(crate) fn new(root: PathBuf, scope: PathBuf) -> io::Result<Self> {
        Self::new_at(root, scope, EntryId(1))
    }

    /// Use the upstream identity of an already selected directory as the
    /// root; the private preview assigns its own IDs to projected entries.
    pub(crate) fn new_at(root: PathBuf, scope: PathBuf, root_id: EntryId) -> io::Result<Self> {
        if !root.is_absolute()
            || root_id.0 == 0
            || !scope.starts_with(&root)
            || scope
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid direct preview scope",
            ));
        }
        let started = SystemTime::now();
        let mut preview = PreviewIndex::new(root.clone())?;
        let owner = preview.owner();
        let identities = Connection::open(owner.path().join("direct-identities.sqlite"))
            .map_err(io::Error::other)?;
        identities.execute_batch("CREATE TABLE identities (id BLOB PRIMARY KEY, path BLOB NOT NULL UNIQUE, directory INTEGER NOT NULL, kind TEXT NOT NULL, object BLOB) WITHOUT ROWID;")
            .map_err(io::Error::other)?;
        identities
            .execute(
                "INSERT INTO identities VALUES (?1, ?2, 1, ?3, NULL)",
                params![
                    root_id.0.to_be_bytes().as_slice(),
                    NativePath::new(&root).0,
                    serde_json::to_string(&EntryKind::Directory).map_err(io::Error::other)?
                ],
            )
            .map_err(io::Error::other)?;
        // The root is a scope placeholder, not a complete metadata claim.
        preview.accept_provisional(&Observation {
            path: root.clone(),
            kind: EntryKind::Directory,
            object: None,
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
            observed_at: started,
            modified_at: None,
            created_at: None,
        })?;
        Ok(Self {
            identities,
            preview,
            root,
            root_id,
            scope,
            files: 0,
            poisoned: false,
            started,
        })
    }

    pub(crate) fn ingest(
        &mut self,
        entries: &[IndexedEntry],
        directories: &[super::direct_mft::DirectoryProgress],
    ) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::other("direct preview is invalidated"));
        }
        let result = self.ingest_batch(entries, directories);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    fn ingest_batch(
        &mut self,
        entries: &[IndexedEntry],
        directories: &[super::direct_mft::DirectoryProgress],
    ) -> io::Result<()> {
        if entries.len() > super::direct_live::MAX_BATCH_ITEMS
            || directories.len() > super::direct_live::MAX_DIRECTORY_UPDATES
            || super::direct_live::validate_entry_bytes(entries).is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "direct preview batch exceeds its limit",
            ));
        }
        let transaction = self.identities.transaction().map_err(io::Error::other)?;
        let mut observations = Vec::with_capacity(entries.len());
        let mut batch_ids = std::collections::HashSet::with_capacity(entries.len());
        let mut batch_paths = std::collections::HashSet::with_capacity(entries.len());
        for indexed in entries {
            let entry = &indexed.entry;
            let parent = entry
                .parent
                .ok_or_else(|| io::Error::other("direct preview entry has no parent"))?;
            let path = &entry.path;
            if entry.id.0 <= 1
                || entry.id == self.root_id
                || entry.id == parent
                || !path.starts_with(&self.root)
                || path == &self.root
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
                || entry.stale
                || entry.coverage == Coverage::Complete
                || indexed.direct_coverage == Coverage::Complete
                || !batch_ids.insert(entry.id)
                || !batch_paths.insert(path)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid direct preview observation",
                ));
            }
            let parent_row: Option<(Vec<u8>, bool)> = transaction
                .query_row(
                    "SELECT path, directory FROM identities WHERE id = ?1",
                    [parent.0.to_be_bytes().as_slice()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(io::Error::other)?;
            let (parent_path, is_directory) = parent_row.ok_or_else(|| {
                io::Error::other("direct preview observation arrived before its parent")
            })?;
            if !is_directory
                || path.parent().map(NativePath::new).map(|path| path.0) != Some(parent_path)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "direct preview parent identity mismatch",
                ));
            }
            let native_path = NativePath::new(path).0;
            let kind = serde_json::to_string(&entry.kind).map_err(io::Error::other)?;
            let object = entry
                .object
                .map(|object| serde_json::to_vec(&object))
                .transpose()
                .map_err(io::Error::other)?;
            let prior: Option<(Vec<u8>, String, Option<Vec<u8>>)> = transaction
                .query_row(
                    "SELECT path, kind, object FROM identities WHERE id = ?1",
                    [entry.id.0.to_be_bytes().as_slice()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(io::Error::other)?;
            let is_new = if let Some((old_path, old_kind, old_object)) = prior {
                if old_path != native_path
                    || old_kind != kind
                    || object.is_none()
                    || old_object != object
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "direct preview identity changed or cannot be verified",
                    ));
                }
                false
            } else {
                transaction
                    .execute(
                        "INSERT INTO identities VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            entry.id.0.to_be_bytes().as_slice(),
                            native_path,
                            entry.kind == EntryKind::Directory,
                            kind,
                            object
                        ],
                    )
                    .map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("duplicate direct preview identity: {error}"),
                        )
                    })?;
                true
            };
            observations.push((
                Observation {
                    path: path.clone(),
                    kind: entry.kind,
                    object: entry.object,
                    links: indexed.links,
                    bytes: entry.observed_bytes,
                    observed_at: entry.observed_at.ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "direct observation lacks a timestamp",
                        )
                    })?,
                    modified_at: entry.modified_at,
                    created_at: entry.created_at,
                },
                is_new,
            ));
        }
        for directory in directories {
            let valid: Option<bool> = transaction
                .query_row(
                    "SELECT directory FROM identities WHERE id = ?1",
                    [directory.id.0.to_be_bytes().as_slice()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(io::Error::other)?;
            if valid != Some(true) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unknown direct preview directory",
                ));
            }
        }
        transaction.commit().map_err(io::Error::other)?;
        for (observation, is_new) in observations {
            if is_new && observation.kind == EntryKind::File {
                self.files = self.files.saturating_add(1);
            }
            self.preview
                .accept_provisional_update(&observation, is_new)?;
        }
        Ok(())
    }

    pub(crate) fn publish(&mut self) -> io::Result<bool> {
        if self.poisoned {
            return Err(io::Error::other("direct preview is invalidated"));
        }
        let result = self.publish_inner();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }
    /// Pin one immutable publication for a paged reader. Later staged
    /// writes cannot change pages read through this handle.
    pub(crate) fn pinned(&mut self) -> io::Result<Option<crate::index::preview::PreviewHandle>> {
        if !self.publish()? {
            return Ok(None);
        }
        self.preview.publish(1, Revision(0)).map(Some)
    }

    /// Check stream aggregates against the same pinned provisional index that
    /// will supply pages. Upstream entry IDs are not preview entry IDs.
    pub(crate) fn matches_directory_progress(
        &mut self,
        directories: &[super::direct_mft::DirectoryProgress],
    ) -> io::Result<bool> {
        let Some(pinned) = self.pinned()? else {
            return Ok(false);
        };
        for directory in directories {
            let row: Option<(Vec<u8>, bool)> = self
                .identities
                .query_row(
                    "SELECT path, directory FROM identities WHERE id = ?1",
                    [directory.id.0.to_be_bytes().as_slice()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(io::Error::other)?;
            let Some((path, true)) = row else {
                return Ok(false);
            };
            let path = NativePath(path).decode().map_err(io::Error::other)?;
            let Some(entry) = pinned.directory_for_path(&path).map_err(io::Error::other)? else {
                return Ok(false);
            };
            if entry.entry.descendants != directory.descendants
                || entry.entry.subtree_bytes != directory.subtree_bytes
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn publish_inner(&mut self) -> io::Result<bool> {
        self.preview.flush()?;
        let kind: Option<bool> = self
            .identities
            .query_row(
                "SELECT directory FROM identities WHERE path = ?1",
                [NativePath::new(&self.scope).0],
                |row| row.get(0),
            )
            .optional()
            .map_err(io::Error::other)?;
        if kind == Some(false) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "requested direct scope is not a directory",
            ));
        }
        Ok(kind == Some(true))
    }
    pub(crate) fn scope(&self) -> &Path {
        &self.scope
    }
    pub(crate) fn database(&self) -> PathBuf {
        self.preview.database()
    }
    pub(crate) fn owner(&self) -> Arc<PreviewDirectory> {
        self.preview.owner()
    }
    pub(crate) fn revision(&self) -> Revision {
        self.preview.revision()
    }
    pub(crate) fn files(&self) -> u64 {
        self.files
    }

    /// Materialize the selected scope for a noninteractive renderer. The
    /// temporary index is read in pages; allocation failures are explicit.
    #[cfg(test)]
    pub(crate) fn snapshot(&mut self) -> io::Result<Snapshot> {
        self.snapshot_bounded(usize::MAX, usize::MAX)
    }

    pub(crate) fn snapshot_bounded(
        &mut self,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> io::Result<Snapshot> {
        if !self.publish()? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "requested directory was not observed during the refresh",
            ));
        }
        let read = crate::index::Index::read_existing(self.database()).map_err(io::Error::other)?;
        let root = read
            .by_path(&self.root, &self.scope)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("direct preview scope disappeared"))?
            .entry;
        let mut entries = Vec::new();
        let mut after = None;
        let mut path_bytes = 0usize;
        loop {
            let page = read
                .entries_after(&self.root, after, 512)
                .map_err(io::Error::other)?;
            if page.is_empty() {
                break;
            }
            after = page.last().map(|entry| entry.entry.id);
            entries.try_reserve(page.len()).map_err(io::Error::other)?;
            for indexed in page {
                let mut entry = indexed.entry;
                if !entry.path.starts_with(&self.scope) {
                    continue;
                }
                path_bytes = path_bytes
                    .checked_add(entry.path.as_os_str().len().saturating_mul(8))
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::OutOfMemory, PreviewSnapshotLimit)
                    })?;
                if entries.len() >= max_entries || path_bytes > max_path_bytes {
                    return Err(io::Error::new(
                        io::ErrorKind::OutOfMemory,
                        PreviewSnapshotLimit,
                    ));
                }
                if entry.id == root.id {
                    entry.parent = None;
                }
                entries.push(entry);
            }
        }
        Snapshot::new(
            root.id,
            entries,
            SnapshotTimes {
                started_at: self.started,
                finished_at: SystemTime::now(),
                reference_at: self.started,
            },
            ByteAttribution::OncePerObject,
            vec![ScanIssue {
                path: self.scope.clone(),
                kind: io::ErrorKind::Unsupported,
                message:
                    "Direct MFT results are provisional; notifications can be delayed or missed"
                        .into(),
            }],
        )
        .map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::direct_mft::{LinkIdentity, ObservedLink};
    use crate::api::direct_snapshot::DirectReadObserver;

    #[tokio::test]
    async fn cancellation_wait_does_not_restart_a_pending_receive() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let cancelled = Arc::new(AtomicBool::new(false));
        let progress = crate::loading::LoadingTracker::with_cancellation(
            crate::loading::LoadingKind::RemoteIndex,
            cancelled.clone(),
        );
        let received = tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(80)) => true,
            _ = wait_for_loading_cancellation(&progress) => false,
        };
        assert!(received);
        cancelled.store(true, Ordering::Release);
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_loading_cancellation(&progress),
        )
        .await
        .unwrap();
    }

    #[test]
    fn read_preview_advances_and_invalidates_its_generation() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let handle = super::super::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            instance: "instance".into(),
            id: EntryId(42),
            continuity: super::super::direct_mft::DirectContinuity::Observed,
        };
        let preview = ReadPreview::default();
        preview.begin(&handle).unwrap();
        preview
            .page(&[entry(2, 42, root.join("first"), EntryKind::File)])
            .unwrap();
        let (generation, revision, _, snapshot) = preview.snapshot_since(None).unwrap().unwrap();
        assert_eq!(snapshot.entries().count(), 2);
        assert_ne!(snapshot.root().coverage, Coverage::Complete);
        assert!(
            preview
                .snapshot_since(Some((generation, revision)))
                .unwrap()
                .is_none()
        );
        preview
            .page(&[entry(3, 42, root.join("second"), EntryKind::File)])
            .unwrap();
        let (_, next, _, snapshot) = preview
            .snapshot_since(Some((generation, revision)))
            .unwrap()
            .unwrap();
        assert_ne!(revision, next);
        assert_eq!(snapshot.entries().count(), 3);
        preview.invalidate();
        assert_ne!(generation, preview.generation());
        assert!(preview.snapshot_since(None).unwrap().is_none());
        preview.begin(&handle).unwrap();
        let (_, _, _, snapshot) = preview.snapshot_since(None).unwrap().unwrap();
        assert_eq!(snapshot.entries().count(), 1);
    }

    #[test]
    fn selected_directory_with_nonroot_identity_can_be_a_preview_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let mut preview = DirectPreview::new_at(root.clone(), root.clone(), EntryId(42)).unwrap();
        preview
            .ingest(&[entry(2, 42, root.join("file"), EntryKind::File)], &[])
            .unwrap();
        assert!(preview.publish().unwrap());
        let snapshot = preview.snapshot().unwrap();
        assert_eq!(snapshot.root().path, root);
        assert_eq!(
            snapshot
                .entries()
                .filter(|entry| entry.kind == EntryKind::File)
                .count(),
            1
        );
        assert_ne!(snapshot.root().coverage, Coverage::Complete);
    }

    #[test]
    fn existing_preview_reports_entry_and_path_limits_for_paged_handoff() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let mut preview = DirectPreview::new_at(root.clone(), root.clone(), EntryId(42)).unwrap();
        preview
            .ingest(&[entry(2, 42, root.join("file"), EntryKind::File)], &[])
            .unwrap();
        let entries = preview.snapshot_bounded(1, usize::MAX).unwrap_err();
        assert!(matches!(
            preview_error(entries),
            super::super::Error::DirectSnapshotLimit
        ));
        let bytes = preview.snapshot_bounded(10, 0).unwrap_err();
        assert!(matches!(
            preview_error(bytes),
            super::super::Error::DirectSnapshotLimit
        ));
        assert_eq!(preview.snapshot().unwrap().entries().count(), 2);
        assert!(matches!(
            preview_error(io::Error::other("unrelated")),
            super::super::Error::Protocol(_)
        ));
    }

    #[test]
    fn existing_direct_preview_supports_forward_and_backward_pages() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let mut preview = DirectPreview::new_at(root.clone(), root.clone(), EntryId(42)).unwrap();
        let entries = [
            entry(2, 42, root.join("a"), EntryKind::File),
            entry(3, 42, root.join("b"), EntryKind::File),
            entry(4, 42, root.join("c"), EntryKind::File),
        ];
        preview.ingest(&entries, &[]).unwrap();
        assert!(preview.publish().unwrap());
        let owner: Arc<dyn Send + Sync> = preview.owner();
        let local =
            super::super::LocalIndex::open_with_owner(&preview.database(), Some(owner)).unwrap();
        let client = local.client();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut request = super::super::DirectoryRequest {
                root,
                directory: None,
                after: None,
                before: None,
                limit: 1,
                watermark: None,
            };
            let first = client.directory(&request).await.unwrap();
            assert_eq!(first.children.len(), 1);
            assert!(first.previous.is_none());
            request.after = first.next;
            request.watermark = Some(first.watermark);
            let second = client.directory(&request).await.unwrap();
            assert_eq!(second.children.len(), 1);
            assert_ne!(first.children[0].entry.id, second.children[0].entry.id);
            request.after = None;
            request.before = second.previous;
            let back = client.directory(&request).await.unwrap();
            assert_eq!(back.children[0].entry.id, first.children[0].entry.id);
            assert_ne!(back.directory.entry.coverage, Coverage::Complete);
        });
    }

    #[test]
    fn pinned_direct_page_does_not_advance_with_later_staging() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let mut preview = DirectPreview::new(root.clone(), root.clone()).unwrap();
        preview
            .ingest(&[entry(2, 1, root.join("first"), EntryKind::File)], &[])
            .unwrap();
        let first = preview.pinned().unwrap().unwrap();
        assert_eq!(
            first
                .directory(None, None, None, 10)
                .unwrap()
                .unwrap()
                .children
                .len(),
            1
        );
        preview
            .ingest(&[entry(3, 1, root.join("later"), EntryKind::File)], &[])
            .unwrap();
        let second = preview.pinned().unwrap().unwrap();
        assert_eq!(
            first
                .directory(None, None, None, 10)
                .unwrap()
                .unwrap()
                .children
                .len(),
            1
        );
        assert_eq!(
            second
                .directory(None, None, None, 10)
                .unwrap()
                .unwrap()
                .children
                .len(),
            2
        );
        assert!(second.revision > first.revision);
    }

    fn entry(id: u64, parent: u64, path: PathBuf, kind: EntryKind) -> IndexedEntry {
        ObservedLink {
            id,
            parent_id: parent,
            link: LinkIdentity {
                parent,
                reference: id,
                name: path.file_name().unwrap().to_owned(),
            },
            observation: Observation {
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
    fn preview_applies_verified_updates_and_rejects_identity_reuse() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let path = root.join("file");
        let object = crate::snapshot::ObjectId {
            volume: 1,
            file: 42,
        };
        let mut first = entry(2, 1, path.clone(), EntryKind::File);
        first.entry.object = Some(object);
        let mut preview = DirectPreview::new(root.clone(), root.clone()).unwrap();
        preview.ingest(&[first.clone()], &[]).unwrap();
        preview.publish().unwrap();

        let mut updated = first.clone();
        updated.entry.observed_bytes.apparent = Bytes::Known(25);
        preview.ingest(&[updated.clone()], &[]).unwrap();
        preview.publish().unwrap();
        assert_eq!(preview.files(), 1);
        let read = crate::index::Index::read_existing(preview.database()).unwrap();
        let result = read.by_path(&root, &path).unwrap().unwrap();
        assert_eq!(result.entry.observed_bytes.apparent, Bytes::Known(25));
        drop(read);

        updated.entry.object = Some(crate::snapshot::ObjectId {
            volume: 1,
            file: 43,
        });
        assert!(preview.ingest(&[updated], &[]).is_err());
        assert!(preview.publish().is_err());

        let mut unknown = DirectPreview::new(root.clone(), root.clone()).unwrap();
        first.entry.object = None;
        unknown.ingest(&[first.clone()], &[]).unwrap();
        assert!(unknown.ingest(&[first], &[]).is_err());
    }

    #[test]
    fn preview_is_disk_backed_scoped_and_partial() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let scope = root.join("sub");
        let mut preview = DirectPreview::new(root.clone(), scope.clone()).unwrap();
        assert!(!preview.publish().unwrap());
        preview
            .ingest(
                &[
                    entry(2, 1, scope.clone(), EntryKind::Directory),
                    entry(3, 2, scope.join("fresh"), EntryKind::File),
                ],
                &[],
            )
            .unwrap();
        assert!(preview.publish().unwrap());
        assert_eq!(preview.files(), 1);
        let read = crate::index::Index::read_existing(preview.database()).unwrap();
        let child = read.by_path(&root, &scope.join("fresh")).unwrap().unwrap();
        assert_eq!(child.entry.coverage, Coverage::Partial);
        assert_eq!(child.entry.observed_bytes.apparent, Bytes::Known(7));
        let directory = read.by_path(&root, &scope).unwrap().unwrap();
        assert_eq!(directory.entry.coverage, Coverage::Partial);
        assert!(!preview.owner().path().as_os_str().is_empty());
        drop(read);
        let snapshot = preview.snapshot().unwrap();
        assert_eq!(snapshot.root().path, scope);
        assert!(
            snapshot
                .entries()
                .any(|entry| entry.path.ends_with("fresh"))
        );
        assert!(snapshot.entries().all(|entry| !entry.stale));
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message.contains("provisional"))
        );
    }

    #[test]
    fn preview_accepts_large_bounded_live_batches() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let mut preview = DirectPreview::new(root.clone(), root.clone()).unwrap();
        let entries: Vec<_> = (2..1026)
            .map(|id| entry(id, 1, root.join(format!("file-{id}")), EntryKind::File))
            .collect();
        preview.ingest(&entries, &[]).unwrap();
        assert!(preview.publish().unwrap());
        assert_eq!(preview.files(), 1024);
        let read = crate::index::Index::read_existing(preview.database()).unwrap();
        assert!(
            read.by_path(&root, &root.join("file-1025"))
                .unwrap()
                .is_some()
        );
        drop(read);
        let oversized = vec![entries[0].clone(); super::super::direct_live::MAX_BATCH_ITEMS + 1];
        assert!(preview.ingest(&oversized, &[]).is_err());

        let mut byte_bounded = DirectPreview::new(root.clone(), root.clone()).unwrap();
        let large = entry(
            2,
            1,
            root.join("x".repeat(4 * 1024 * 1024)),
            EntryKind::File,
        );
        assert!(byte_bounded.ingest(&[large], &[]).is_err());
        assert!(byte_bounded.publish().is_err());
    }

    #[test]
    fn preview_fails_closed_on_stale_or_inconsistent_identity() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let mut preview = DirectPreview::new(root.clone(), root.clone()).unwrap();
        preview
            .ingest(&[entry(2, 1, root.join("sub"), EntryKind::Directory)], &[])
            .unwrap();
        preview.publish().unwrap();
        assert!(
            preview
                .ingest(&[entry(3, 2, root.join("wrong"), EntryKind::File)], &[])
                .is_err()
        );
        assert!(preview.publish().is_err());
        assert!(preview.ingest(&[], &[]).is_err());

        let mut duplicate = DirectPreview::new(root.clone(), root.clone()).unwrap();
        duplicate
            .ingest(&[entry(2, 1, root.join("same"), EntryKind::File)], &[])
            .unwrap();
        assert!(
            duplicate
                .ingest(&[entry(2, 1, root.join("other"), EntryKind::File)], &[])
                .is_err()
        );
    }
}
