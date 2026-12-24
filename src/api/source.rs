//! Snapshot-source adapter for a read-only indexed API.
use std::{
    collections::{HashSet, VecDeque},
    future::Future,
    io,
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use super::{Client, Error};
use crate::{
    flow::{InputFlowThrottle, TimedGate},
    loading::{LoadingKind, LoadingProgress, LoadingReporter, SnapshotSource},
    scan::preview::{IncrementalSnapshotSource, ProgressiveSnapshot},
    snapshot::{EntryKind, Snapshot},
};

/// Loads an existing committed remote snapshot without requesting a scan.
pub struct RemoteIndexSource {
    pub client: Client,
    pub requested: PathBuf,
    pub canonical: PathBuf,
}

fn retry_canonical_root(error: &Error) -> bool {
    matches!(error, Error::Response { status, code, .. }
        if *status == 404 || code == "invalid_request")
}

/// Drop an in-flight request when its consumer no longer needs the result.
pub async fn cancel_remote<T>(
    progress: &dyn LoadingReporter,
    future: impl Future<Output = T>,
) -> io::Result<T> {
    tokio::pin!(future);
    loop {
        if progress.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "remote index loading cancelled",
            ));
        }
        tokio::select! {
            biased;
            _ = tokio::time::sleep(Duration::from_millis(25)) => {},
            result = &mut future => {
                if progress.is_cancelled() {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "remote index loading cancelled"));
                }
                return Ok(result);
            },
        }
    }
}

impl SnapshotSource for RemoteIndexSource {
    fn load(
        &mut self,
        progress: &dyn LoadingReporter,
        publish: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        self.load_mode(progress, Some(publish))
    }
}

impl RemoteIndexSource {
    /// A caller that only needs the final snapshot can avoid walking all
    /// directory pages before the bounded snapshot download.
    pub fn load_without_preview(
        &mut self,
        progress: &dyn LoadingReporter,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        self.load_mode(progress, None)
    }

    fn load_mode(
        &mut self,
        progress: &dyn LoadingReporter,
        publish: Option<&mut dyn FnMut(Snapshot) -> ControlFlow<()>>,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let download = |completed, total| {
            progress.set_progress(LoadingProgress {
                kind: LoadingKind::RemoteIndexBytes,
                completed,
                total,
            })
        };
        let expected = if let Some(publish) = publish {
            let first = |root: &Path| super::DirectoryRequest {
                root: root.to_owned(),
                directory: None,
                after: None,
                before: None,
                limit: super::MAX_QUERY_PAGE,
                watermark: None,
            };
            let mut selected = self.requested.clone();
            let mut first_page = runtime.block_on(cancel_remote(
                progress,
                self.client.directory(&first(&selected)),
            ))?;
            if first_page.as_ref().is_err_and(retry_canonical_root)
                && self.canonical != self.requested
            {
                selected = self.canonical.clone();
                first_page = runtime.block_on(cancel_remote(
                    progress,
                    self.client.directory(&first(&selected)),
                ))?;
            }
            match first_page {
                Ok(page) => Some(runtime.block_on(cancel_remote(
                    progress,
                    stream_remote_index(
                        &self.client,
                        &selected,
                        &selected,
                        None,
                        page,
                        progress,
                        publish,
                    ),
                ))??),
                // Older servers may not implement directory paging. Preserve the
                // existing bounded snapshot download for that compatibility path.
                Err(Error::Response { status: 404, .. }) => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let response = runtime.block_on(cancel_remote(progress, async {
            match self
                .client
                .snapshot_with_progress(&self.requested, &download)
                .await
            {
                Err(error) if self.canonical != self.requested && retry_canonical_root(&error) => {
                    self.client
                        .snapshot_with_progress(&self.canonical, &download)
                        .await
                }
                result => result,
            }
        }))??;
        if expected.is_some_and(|revision| revision != response.watermark) {
            return Err(io::Error::other("remote index changed while loading; retry").into());
        }
        let snapshot = response
            .snapshot
            .ok_or_else(|| format!("no committed index exists for {}", self.requested.display()))?
            .into_snapshot()?;
        if dunce::simplified(&snapshot.root().path) != dunce::simplified(&self.requested)
            && dunce::simplified(&snapshot.root().path) != dunce::simplified(&self.canonical)
        {
            return Err(Error::Protocol("remote index returned a different root".into()).into());
        }
        progress.set_progress(LoadingProgress {
            kind: LoadingKind::RemoteIndex,
            completed: 0,
            total: Some(snapshot.root().descendants.files),
        });
        progress.set_total(snapshot.root().descendants.files);
        for entry in snapshot.entries() {
            if entry.kind == EntryKind::File {
                progress.advance(1);
            }
        }
        progress.finish();
        Ok(snapshot)
    }

    /// Publish a selected directory from the same indexed revision as the
    /// final scoped snapshot, without fetching entries outside that scope.
    pub fn load_scoped(
        &mut self,
        selected: &super::LocalDirectory,
        progress: &dyn LoadingReporter,
        publish: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        let root = &selected.source.path;
        let scope = &selected.directory.path;
        if !root.is_absolute()
            || !scope.starts_with(root)
            || scope
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || selected.directory.kind != EntryKind::Directory
        {
            return Err(Error::Protocol("invalid remote index scope".into()).into());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let request = super::DirectoryRequest {
            root: root.clone(),
            directory: Some(selected.directory.id),
            after: None,
            before: None,
            limit: super::MAX_QUERY_PAGE,
            watermark: Some(selected.revision),
        };
        let first =
            runtime.block_on(cancel_remote(progress, self.client.directory(&request)))??;
        if first.watermark != selected.revision {
            return Err(io::Error::other("remote index changed while loading; retry").into());
        }
        let revision = runtime.block_on(cancel_remote(
            progress,
            stream_remote_index(
                &self.client,
                root,
                scope,
                Some(selected.directory.id),
                first,
                progress,
                publish,
            ),
        ))??;
        let download = |completed, total| {
            progress.set_progress(LoadingProgress {
                kind: LoadingKind::RemoteIndexBytes,
                completed,
                total,
            });
        };
        let response = runtime.block_on(cancel_remote(
            progress,
            self.client
                .scoped_snapshot_at_with_progress(root, scope, Some(revision), &download),
        ))??;
        if response.watermark != revision {
            return Err(io::Error::other("remote index changed while loading; retry").into());
        }
        let snapshot = response
            .snapshot
            .ok_or("requested indexed directory is unavailable")?
            .into_snapshot()?;
        if snapshot.root().id != selected.directory.id || snapshot.root().path != *scope {
            return Err(
                Error::Protocol("remote index returned a different directory".into()).into(),
            );
        }
        progress.set_progress(LoadingProgress {
            kind: LoadingKind::RemoteIndex,
            completed: snapshot
                .entries()
                .filter(|entry| entry.kind == EntryKind::File)
                .count() as u64,
            total: None,
        });
        progress.finish();
        Ok(snapshot)
    }
}

async fn stream_remote_index(
    client: &Client,
    root: &Path,
    scope: &Path,
    expected_id: Option<crate::snapshot::EntryId>,
    first: super::DirectoryPage,
    progress: &dyn LoadingReporter,
    publish: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
) -> Result<crate::index::Revision, Box<dyn std::error::Error + Send + Sync>> {
    let revision = first.watermark;
    let reference_at = first.reference_at;
    let root_entry = &first.directory.entry;
    if (scope == root && root_entry.parent.is_some())
        || expected_id.is_some_and(|id| root_entry.id != id)
        || root_entry.kind != EntryKind::Directory
        || dunce::simplified(&root_entry.path) != dunce::simplified(scope)
    {
        return Err(Error::Protocol("remote index returned a different root".into()).into());
    }
    progress.set_progress(LoadingProgress {
        kind: LoadingKind::RemoteIndex,
        completed: 0,
        total: Some(root_entry.descendants.files),
    });
    let mut preview = ProgressiveSnapshot::new(crate::index::MAX_SNAPSHOT_ENTRIES as usize);
    let mut seen = HashSet::new();
    let mut bytes = 0_u64;
    let mut queue = VecDeque::new();
    let mut gate = TimedGate::new(Duration::from_millis(500), Instant::now());
    seen.insert(root_entry.id);
    preview.accept_indexed(&first.directory)?;
    let mut page = first;
    loop {
        let indexed_directory = page.directory.clone();
        let directory = &indexed_directory.entry;
        let mut after = None;
        loop {
            if page.watermark != revision
                || page.reference_at != reference_at
                || page.directory != indexed_directory
                || page.children.len() > super::MAX_QUERY_PAGE as usize
                || page
                    .children
                    .windows(2)
                    .any(|pair| pair[0].entry.id >= pair[1].entry.id)
                || page
                    .next
                    .is_some_and(|id| page.children.last().map(|entry| entry.entry.id) != Some(id))
                || page
                    .previous
                    .is_some_and(|id| page.children.first().map(|entry| entry.entry.id) != Some(id))
            {
                return Err(Error::Protocol("invalid remote index page".into()).into());
            }
            for child in &page.children {
                if child.entry.parent != Some(directory.id)
                    || child.entry.path.parent() != Some(directory.path.as_path())
                    || after.is_some_and(|id| child.entry.id <= id)
                    || !seen.insert(child.entry.id)
                {
                    return Err(Error::Protocol("invalid remote index child".into()).into());
                }
                bytes = bytes.saturating_add(bincode::serialized_size(child)?);
                if bytes > 64 * 1024 * 1024 {
                    return Err(
                        io::Error::other("remote index preview exceeded its byte limit").into(),
                    );
                }
                preview.accept_indexed(child)?;
                if child.entry.kind == EntryKind::Directory {
                    queue.push_back((child.entry.id, child.entry.path.clone()));
                } else if child.entry.kind == EntryKind::File {
                    progress.advance(1);
                }
                gate.changed();
            }
            if gate.take_ready(Instant::now())
                && let Some(snapshot) = preview.snapshot()?
                && publish(snapshot).is_break()
            {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "remote index loading cancelled",
                )
                .into());
            }
            let Some(next) = page.next else { break };
            if after.is_some_and(|old| next <= old) {
                return Err(Error::Protocol("remote index cursor did not advance".into()).into());
            }
            after = Some(next);
            page = client
                .directory(&super::DirectoryRequest {
                    root: root.to_owned(),
                    directory: Some(directory.id),
                    after,
                    before: None,
                    limit: super::MAX_QUERY_PAGE,
                    watermark: Some(revision),
                })
                .await?;
        }
        let Some((id, path)) = queue.pop_front() else {
            break;
        };
        page = client
            .directory(&super::DirectoryRequest {
                root: root.to_owned(),
                directory: Some(id),
                after: None,
                before: None,
                limit: super::MAX_QUERY_PAGE,
                watermark: Some(revision),
            })
            .await?;
        if page.directory.entry.id != id || page.directory.entry.path != path {
            return Err(Error::Protocol("remote index directory changed".into()).into());
        }
    }
    // Do not leave the last pages hidden while the final snapshot is being
    // downloaded. Respect the same two-per-second gate as intermediate views.
    while let Some(delay) = gate.delay(Instant::now()) {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if gate.take_ready(Instant::now())
            && let Some(snapshot) = preview.snapshot()?
            && publish(snapshot).is_break()
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "remote index loading cancelled",
            )
            .into());
        }
    }
    Ok(revision)
}

/// One bounded directory-page view. `snapshot` is absent for an empty pending
/// page so a renderer can retain its current map while the source makes progress.
pub struct DirectSnapshotPage {
    pub snapshot: Option<Snapshot>,
    pub has_more: bool,
}

/// Source of bounded partial snapshots without materializing a whole tree.
pub trait IncrementalDirectorySource {
    fn next_snapshot(
        &mut self,
    ) -> impl Future<Output = Result<Option<DirectSnapshotPage>, Error>> + '_;
}

/// Reads pages of one verified direct-MFT directory, retaining bounded prior
/// pages and throttling materialization to two snapshots per second. Even the
/// final view remains partial until live-volume continuity is established.
pub struct DirectMftPageSource {
    client: Client,
    pager: super::DirectDirectoryPager,
    accumulated: DirectPageAccumulator,
    scope_root: PathBuf,
    instance: String,
    page_limit: u32,
    ancestors: Vec<crate::snapshot::Entry>,
    current: crate::snapshot::Entry,
    current_progress: Option<super::direct_mft::DirectoryProgress>,
    next_materialize: Option<tokio::time::Instant>,
    failed: Option<DirectSourceFailure>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DirectSourceFailure {
    CancelledRead,
    Invalid,
}

impl DirectMftPageSource {
    pub fn new(
        client: Client,
        handle: super::DirectDirectoryHandle,
        limit: u32,
    ) -> Result<Self, Error> {
        Self::new_bounded(client, handle, limit, 250_000, 64 * 1024 * 1024)
    }

    /// Bound both retained entries and their native path storage. Reaching a
    /// limit is an explicit error; the source must then be restarted.
    pub fn new_bounded(
        client: Client,
        handle: super::DirectDirectoryHandle,
        limit: u32,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> Result<Self, Error> {
        if !handle.path.is_absolute()
            || !handle.path.starts_with(&handle.root)
            || handle
                .path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(Error::Protocol("invalid direct MFT directory scope".into()));
        }
        let current = direct_page_snapshot(&handle.path, handle.id, Vec::new())?
            .root()
            .clone();
        Self::for_directory(
            client,
            handle.root,
            handle.instance,
            limit,
            Vec::new(),
            current,
            max_entries,
            max_path_bytes,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "source identity, location and explicit resource limits"
    )]
    fn for_directory(
        client: Client,
        scope_root: PathBuf,
        instance: String,
        limit: u32,
        ancestors: Vec<crate::snapshot::Entry>,
        current: crate::snapshot::Entry,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> Result<Self, Error> {
        let accumulated = DirectPageAccumulator::new(
            current.path.clone(),
            current.id,
            max_entries,
            max_path_bytes,
        )?;
        let pager = super::DirectDirectoryPager::new(
            scope_root.clone(),
            Some(current.id),
            Some(instance.clone()),
            limit,
        )?;
        Ok(Self {
            client,
            pager,
            accumulated,
            scope_root,
            instance,
            page_limit: limit,
            ancestors,
            current,
            current_progress: None,
            next_materialize: None,
            failed: None,
        })
    }

    pub fn directory_id(&self) -> crate::snapshot::EntryId {
        self.current.id
    }

    pub(crate) fn directory_entry(&self) -> &crate::snapshot::Entry {
        &self.current
    }

    pub async fn verify(&self) -> Result<(), Error> {
        self.client
            .verify_direct_mft_root(&self.scope_root, &self.instance)
            .await
    }

    /// Collapse a bounded sequence only after selecting the visible directory.
    /// This keeps root aggregate updates that precede an unrelated observation
    /// of the current directory, while retaining wire-order semantics for its
    /// children. Invalid intermediate observations still invalidate the source.
    pub(crate) async fn apply_live_ordered(
        &mut self,
        batches: std::collections::VecDeque<(
            Vec<crate::index::IndexedEntry>,
            Vec<super::direct_mft::DirectoryProgress>,
        )>,
    ) -> Result<Option<Snapshot>, Error> {
        use crate::snapshot::{Bytes, Coverage, EntryKind};
        if self.failed.is_some() {
            return Err(Error::Protocol(
                "direct MFT page source must be restarted".into(),
            ));
        }
        let prepared = (|| {
            fn contribution(bytes: crate::snapshot::Bytes) -> Result<u128, Error> {
                match bytes {
                    Bytes::Partial(value) => Ok(u128::from(value)),
                    Bytes::Unknown => Ok(0),
                    Bytes::Known(_) => Err(Error::DirectResnapshot),
                }
            }
            fn replace_sizes(
                totals: &mut [u128; 2],
                previous: Option<crate::snapshot::ByteSizes>,
                next: crate::snapshot::ByteSizes,
            ) -> Result<(), Error> {
                let previous = previous.unwrap_or(crate::snapshot::ByteSizes {
                    apparent: Bytes::Unknown,
                    allocated: Bytes::Unknown,
                });
                for ((total, old), new) in totals
                    .iter_mut()
                    .zip([previous.apparent, previous.allocated])
                    .zip([next.apparent, next.allocated])
                {
                    let old = contribution(old)?;
                    let new = contribution(new)?;
                    *total = total
                        .checked_sub(old)
                        .and_then(|value| value.checked_add(new))
                        .ok_or(Error::DirectResnapshot)?;
                }
                Ok(())
            }
            let mut entries = std::collections::BTreeMap::<_, crate::index::IndexedEntry>::new();
            let mut directories =
                std::collections::BTreeMap::<_, super::direct_mft::DirectoryProgress>::new();
            let mut sizes = std::collections::HashMap::new();
            let mut totals = [0_u128; 2];
            for entry in self.accumulated.entries.values() {
                totals[0] = totals[0]
                    .checked_add(contribution(entry.entry.subtree_bytes.apparent)?)
                    .ok_or(Error::DirectResnapshot)?;
                totals[1] = totals[1]
                    .checked_add(contribution(entry.entry.subtree_bytes.allocated)?)
                    .ok_or(Error::DirectResnapshot)?;
            }
            for (batch_entries, batch_directories) in batches {
                let mut ids = std::collections::HashSet::new();
                let mut paths = std::collections::HashSet::new();
                let mut batch_progress = std::collections::BTreeMap::new();
                for progress in &batch_directories {
                    if batch_progress.insert(progress.id, progress).is_some() {
                        return Err(Error::DirectResnapshot);
                    }
                }
                for entry in batch_entries {
                    let item = &entry.entry;
                    if !ids.insert(item.id) || !paths.insert(item.path.clone()) {
                        return Err(Error::DirectResnapshot);
                    }
                    if item.parent != Some(self.current.id) {
                        continue;
                    }
                    if item.id == self.current.id
                        || item.path.parent() != Some(self.current.path.as_path())
                        || item.coverage == Coverage::Complete
                        || entry.direct_coverage == Coverage::Complete
                        || item.stale
                        || matches!(item.subtree_bytes.apparent, Bytes::Known(_))
                        || matches!(item.subtree_bytes.allocated, Bytes::Known(_))
                    {
                        return Err(Error::DirectResnapshot);
                    }
                    if let Some(previous) = entries
                        .get(&item.id)
                        .or_else(|| self.accumulated.entries.get(&item.id))
                    {
                        let old = &previous.entry;
                        if old.path != item.path
                            || old.parent != item.parent
                            || old.kind != item.kind
                            || old.object != item.object
                        {
                            return Err(Error::DirectResnapshot);
                        }
                        if old.object.is_none() {
                            let mut effective = previous.clone();
                            if let Some(progress) = directories.get(&item.id) {
                                effective.entry.descendants = progress.descendants;
                                effective.entry.subtree_bytes = progress.subtree_bytes;
                            }
                            let mut incoming = entry.clone();
                            if let Some(progress) = batch_progress.get(&item.id) {
                                effective.entry.descendants = progress.descendants;
                                effective.entry.subtree_bytes = progress.subtree_bytes;
                                incoming.entry.descendants = progress.descendants;
                                incoming.entry.subtree_bytes = progress.subtree_bytes;
                            }
                            if effective != incoming {
                                return Err(Error::DirectResnapshot);
                            }
                        }
                    }
                    // A later visible child observation supersedes its older
                    // aggregate. An observation of the current directory has
                    // another parent and must not erase the root aggregate.
                    directories.remove(&item.id);
                    let previous = sizes.get(&item.id).copied().or_else(|| {
                        self.accumulated
                            .entries
                            .get(&item.id)
                            .map(|old| old.entry.subtree_bytes)
                    });
                    replace_sizes(&mut totals, previous, item.subtree_bytes)?;
                    sizes.insert(item.id, item.subtree_bytes);
                    entries.insert(item.id, entry);
                }
                for progress in batch_directories {
                    let stored = self.accumulated.entries.get(&progress.id);
                    let pending = entries.get(&progress.id);
                    if progress.id != self.current.id && stored.is_none() && pending.is_none() {
                        continue;
                    }
                    if matches!(progress.subtree_bytes.apparent, Bytes::Known(_))
                        || matches!(progress.subtree_bytes.allocated, Bytes::Known(_))
                        || stored
                            .into_iter()
                            .chain(pending)
                            .any(|entry| entry.entry.kind != EntryKind::Directory)
                    {
                        return Err(Error::DirectResnapshot);
                    }
                    if progress.id != self.current.id {
                        let previous = sizes
                            .get(&progress.id)
                            .copied()
                            .or_else(|| stored.map(|entry| entry.entry.subtree_bytes));
                        replace_sizes(&mut totals, previous, progress.subtree_bytes)?;
                        sizes.insert(progress.id, progress.subtree_bytes);
                    }
                    directories.insert(progress.id, progress);
                }
                if totals.iter().any(|total| *total > u128::from(u64::MAX)) {
                    return Err(Error::DirectResnapshot);
                }
            }
            Ok((
                entries.into_values().collect(),
                directories.into_values().collect(),
            ))
        })();
        match prepared {
            Ok((entries, directories)) => self.apply_live(entries, directories).await,
            Err(error) => {
                self.failed = Some(DirectSourceFailure::Invalid);
                Err(error)
            }
        }
    }

    /// Merge observations for the visible directory. Paging may later return
    /// the same links; matching identities are reconciled without double
    /// counting, while conflicting identities invalidate the view.
    pub async fn apply_live(
        &mut self,
        entries: Vec<crate::index::IndexedEntry>,
        directories: Vec<super::direct_mft::DirectoryProgress>,
    ) -> Result<Option<Snapshot>, Error> {
        if self.failed.is_some() {
            return Err(Error::Protocol(
                "direct MFT page source must be restarted".into(),
            ));
        }
        let mut incoming: Vec<_> = entries
            .into_iter()
            .filter(|entry| entry.entry.parent == Some(self.current.id))
            .collect();
        let relevant: Vec<_> = directories
            .into_iter()
            .filter(|item| {
                item.id == self.current.id
                    || self.accumulated.entries.contains_key(&item.id)
                    || incoming.iter().any(|entry| entry.entry.id == item.id)
            })
            .collect();
        if incoming.is_empty() && relevant.is_empty() {
            return Ok(None);
        }
        if let Some(deadline) = self.next_materialize
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep_until(deadline).await;
        }
        let result = (|| {
            for progress in relevant {
                if matches!(
                    progress.subtree_bytes.apparent,
                    crate::snapshot::Bytes::Known(_)
                ) || matches!(
                    progress.subtree_bytes.allocated,
                    crate::snapshot::Bytes::Known(_)
                ) {
                    return Err(Error::Protocol(
                        "complete bytes in direct MFT aggregate".into(),
                    ));
                }
                if progress.id == self.current.id {
                    self.current_progress = Some(progress);
                } else {
                    for child in self
                        .accumulated
                        .entries
                        .get_mut(&progress.id)
                        .into_iter()
                        .chain(
                            incoming
                                .iter_mut()
                                .filter(|entry| entry.entry.id == progress.id),
                        )
                    {
                        if child.entry.kind != crate::snapshot::EntryKind::Directory {
                            return Err(Error::Protocol(
                                "direct MFT aggregate is not a directory".into(),
                            ));
                        }
                        child.entry.descendants = progress.descendants;
                        child.entry.subtree_bytes = progress.subtree_bytes;
                    }
                }
            }
            let snapshot = self.accumulated.accept_live(incoming)?;
            self.with_ancestors(snapshot)
        })();
        match result {
            Ok(snapshot) => {
                self.next_materialize =
                    Some(tokio::time::Instant::now() + Duration::from_millis(500));
                Ok(Some(snapshot))
            }
            Err(error) => {
                self.failed = Some(DirectSourceFailure::Invalid);
                Err(error)
            }
        }
    }

    fn inherit_deadline(&self, mut next: Self) -> Self {
        next.next_materialize = self.next_materialize;
        next
    }

    /// Reopen the same directory after an in-flight read was cancelled.
    pub fn restart(&self) -> Result<Self, Error> {
        if self.failed == Some(DirectSourceFailure::Invalid) {
            return Err(Error::Protocol(
                "direct MFT page source must be restarted from the root".into(),
            ));
        }
        Self::for_directory(
            self.client.clone(),
            self.scope_root.clone(),
            self.instance.clone(),
            self.page_limit,
            self.ancestors.clone(),
            self.current.clone(),
            self.accumulated.max_entries,
            self.accumulated.max_path_bytes,
        )
        .map(|next| self.inherit_deadline(next))
    }

    /// Open a directory already observed in this source. Its server identity
    /// stays tied to the same instance and its ancestors remain available for
    /// map navigation; the new directory is read from its first page.
    pub fn open_child(&self, id: crate::snapshot::EntryId) -> Result<Self, Error> {
        if self.failed == Some(DirectSourceFailure::Invalid) {
            return Err(Error::Protocol(
                "direct MFT page source must be restarted".into(),
            ));
        }
        let child = self
            .accumulated
            .entries
            .get(&id)
            .ok_or_else(|| Error::Protocol("direct MFT child is unavailable".into()))?;
        if child.entry.kind != crate::snapshot::EntryKind::Directory
            || child.entry.parent != Some(self.current.id)
        {
            return Err(Error::Protocol(
                "direct MFT child is not a directory".into(),
            ));
        }
        let mut ancestors = self.ancestors.clone();
        ancestors.push(self.current.clone());
        let path_bytes = ancestors.iter().try_fold(0usize, |sum, entry| {
            sum.checked_add(entry.path.as_os_str().len().saturating_mul(4))
        });
        if ancestors.len() > 1024 || path_bytes.is_none_or(|bytes| bytes > 16 * 1024 * 1024) {
            return Err(Error::Protocol("direct MFT ancestry limit exceeded".into()));
        }
        Self::for_directory(
            self.client.clone(),
            self.scope_root.clone(),
            self.instance.clone(),
            self.page_limit,
            ancestors,
            child.entry.clone(),
            self.accumulated.max_entries,
            self.accumulated.max_path_bytes,
        )
        .map(|next| self.inherit_deadline(next))
    }

    /// Return to an ancestor by re-reading its pages under the same instance.
    pub fn open_parent(&self) -> Result<Option<Self>, Error> {
        if self.failed == Some(DirectSourceFailure::Invalid) {
            return Err(Error::Protocol(
                "direct MFT page source must be restarted".into(),
            ));
        }
        let mut ancestors = self.ancestors.clone();
        let Some(parent) = ancestors.pop() else {
            return Ok(None);
        };
        Self::for_directory(
            self.client.clone(),
            self.scope_root.clone(),
            self.instance.clone(),
            self.page_limit,
            ancestors,
            parent,
            self.accumulated.max_entries,
            self.accumulated.max_path_bytes,
        )
        .map(|next| Some(self.inherit_deadline(next)))
    }

    /// Select an already-observed child or an ancestor after cancelling an
    /// in-flight page. A fresh pager revalidates the same service instance.
    pub fn navigate_to(&self, id: crate::snapshot::EntryId) -> Result<Option<Self>, Error> {
        if self.failed == Some(DirectSourceFailure::Invalid) {
            return Err(Error::Protocol(
                "direct MFT page source must be restarted".into(),
            ));
        }
        if id == self.current.id {
            return Ok(None);
        }
        if let Some(index) = self.ancestors.iter().position(|entry| entry.id == id) {
            return Self::for_directory(
                self.client.clone(),
                self.scope_root.clone(),
                self.instance.clone(),
                self.page_limit,
                self.ancestors[..index].to_vec(),
                self.ancestors[index].clone(),
                self.accumulated.max_entries,
                self.accumulated.max_path_bytes,
            )
            .map(|next| Some(self.inherit_deadline(next)));
        }
        self.open_child(id).map(Some)
    }

    fn with_ancestors(&self, snapshot: Snapshot) -> Result<Snapshot, Error> {
        use crate::snapshot::{ByteSizes, Bytes, Counts, Coverage};
        let mut current = snapshot.root().clone();
        if let Some(progress) = &self.current_progress {
            current.descendants = progress.descendants;
            current.subtree_bytes = progress.subtree_bytes;
        }
        current.parent = self.current.parent;
        current.object = self.current.object;
        current.observed_bytes = self.current.observed_bytes;
        current.observed_at = self.current.observed_at;
        current.modified_at = self.current.modified_at;
        current.created_at = self.current.created_at;
        let mut ancestors = self.ancestors.clone();
        for ancestor in &mut ancestors {
            ancestor.coverage = Coverage::Partial;
            ancestor.subtree_bytes = ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            };
            ancestor.descendants = Counts::default();
        }
        let root = ancestors.first().map_or(current.id, |entry| entry.id);
        let current_id = current.id;
        let children = snapshot
            .entries()
            .filter(|entry| entry.id != current_id)
            .cloned();
        Snapshot::new(
            root,
            ancestors
                .into_iter()
                .chain(std::iter::once(current))
                .chain(children),
            snapshot.times(),
            snapshot.attribution(),
            snapshot.issues().to_vec(),
        )
        .map_err(|error| Error::Protocol(format!("invalid direct MFT ancestry: {error}")))
    }
}

impl IncrementalDirectorySource for DirectMftPageSource {
    async fn next_snapshot(&mut self) -> Result<Option<DirectSnapshotPage>, Error> {
        if self.failed.is_some() {
            return Err(Error::Protocol(
                "direct MFT page source must be restarted".into(),
            ));
        }
        if self.pager.is_finished() {
            return Ok(None);
        }
        // A cancelled request may have consumed a single-use server cursor.
        // Poison this source if the future is dropped in flight; retrying it
        // could otherwise silently skip a page.
        struct ReadGuard<'a> {
            failed: &'a mut Option<DirectSourceFailure>,
            complete: bool,
        }
        impl Drop for ReadGuard<'_> {
            fn drop(&mut self) {
                if !self.complete {
                    *self.failed = Some(DirectSourceFailure::CancelledRead);
                }
            }
        }
        let deadline = self
            .next_materialize
            .unwrap_or_else(tokio::time::Instant::now);
        let pager = &mut self.pager;
        let client = &self.client;
        let response: Result<_, Error> = {
            let mut guard = ReadGuard {
                failed: &mut self.failed,
                complete: false,
            };
            let result = async {
                const TARGET_ENTRIES: usize = 4096;
                const MAX_ENTRIES: usize = TARGET_ENTRIES + super::MAX_QUERY_PAGE as usize;
                const TARGET_PATH_BYTES: usize = 8 * 1024 * 1024;
                const MAX_PATH_BYTES: usize = 16 * 1024 * 1024;
                let mut entries = Vec::new();
                let mut path_bytes = 0usize;
                let mut has_more = true;
                while has_more {
                    let Some(page) = pager.next_page(client).await? else {
                        has_more = false;
                        break;
                    };
                    has_more = page.next.is_some();
                    if entries
                        .len()
                        .checked_add(page.entries.len())
                        .is_none_or(|count| count > MAX_ENTRIES)
                    {
                        return Err(Error::Protocol(
                            "direct MFT batch entry limit exceeded".into(),
                        ));
                    }
                    for child in &page.entries {
                        path_bytes = path_bytes
                            .checked_add(child.entry.path.as_os_str().len().saturating_mul(4))
                            .ok_or_else(|| {
                                Error::Protocol("direct MFT batch path limit exceeded".into())
                            })?;
                        if path_bytes > MAX_PATH_BYTES {
                            return Err(Error::Protocol(
                                "direct MFT batch path limit exceeded".into(),
                            ));
                        }
                    }
                    entries.extend(page.entries);
                    if !has_more
                        || tokio::time::Instant::now() >= deadline
                        || entries.len() >= TARGET_ENTRIES
                        || path_bytes >= TARGET_PATH_BYTES
                    {
                        break;
                    }
                }
                if tokio::time::Instant::now() < deadline {
                    tokio::time::sleep_until(deadline).await;
                }
                Ok((entries, has_more))
            }
            .await;
            guard.complete = true;
            result
        };
        let (entries, has_more) = match response {
            Ok(value) => value,
            Err(error) => {
                self.failed = Some(DirectSourceFailure::Invalid);
                return Err(error);
            }
        };
        let snapshot = if entries.is_empty() && has_more {
            None
        } else {
            match self
                .accumulated
                .accept(entries)
                .and_then(|snapshot| self.with_ancestors(snapshot))
            {
                Ok(snapshot) => Some(snapshot),
                Err(error) => {
                    self.failed = Some(DirectSourceFailure::Invalid);
                    return Err(error);
                }
            }
        };
        self.next_materialize = Some(tokio::time::Instant::now() + Duration::from_millis(500));
        Ok(Some(DirectSnapshotPage { snapshot, has_more }))
    }
}

struct DirectPageAccumulator {
    directory: PathBuf,
    directory_id: crate::snapshot::EntryId,
    entries: std::collections::BTreeMap<crate::snapshot::EntryId, crate::index::IndexedEntry>,
    paths: std::collections::HashSet<PathBuf>,
    live_ids: std::collections::HashSet<crate::snapshot::EntryId>,
    path_bytes: usize,
    max_entries: usize,
    max_path_bytes: usize,
}

impl DirectPageAccumulator {
    fn new(
        directory: PathBuf,
        directory_id: crate::snapshot::EntryId,
        max_entries: usize,
        max_path_bytes: usize,
    ) -> Result<Self, Error> {
        if directory_id.0 == 0
            || !(1..=1_000_000).contains(&max_entries)
            || !(1..=256 * 1024 * 1024).contains(&max_path_bytes)
        {
            return Err(Error::Protocol("invalid direct MFT view limits".into()));
        }
        Ok(Self {
            directory,
            directory_id,
            entries: Default::default(),
            paths: Default::default(),
            live_ids: Default::default(),
            path_bytes: 0,
            max_entries,
            max_path_bytes,
        })
    }

    fn accept(&mut self, incoming: Vec<crate::index::IndexedEntry>) -> Result<Snapshot, Error> {
        self.merge(incoming, false)
    }

    fn accept_live(
        &mut self,
        incoming: Vec<crate::index::IndexedEntry>,
    ) -> Result<Snapshot, Error> {
        self.merge(incoming, true)
    }

    fn merge(
        &mut self,
        incoming: Vec<crate::index::IndexedEntry>,
        live: bool,
    ) -> Result<Snapshot, Error> {
        let mut fresh = Vec::new();
        let mut replacements = std::collections::BTreeMap::new();
        let mut reconciled = Vec::new();
        let mut ids = std::collections::HashSet::with_capacity(incoming.len());
        let mut paths = std::collections::HashSet::with_capacity(incoming.len());
        for child in incoming {
            let entry = &child.entry;
            if !ids.insert(entry.id) || !paths.insert(entry.path.clone()) {
                return Err(Error::Protocol("duplicate direct MFT batch entry".into()));
            }
            if let Some(existing) = self.entries.get(&entry.id) {
                let old = &existing.entry;
                if old.path != entry.path
                    || old.parent != entry.parent
                    || old.kind != entry.kind
                    || old.object != entry.object
                {
                    return Err(Error::DirectResnapshot);
                }
                if !live && !self.live_ids.contains(&entry.id) {
                    return Err(Error::Protocol("duplicate direct MFT page entry".into()));
                }
                if live {
                    if old.object.is_none() && existing != &child {
                        return Err(Error::DirectResnapshot);
                    }
                    replacements.insert(entry.id, child);
                } else {
                    // A page that overlaps a live observation can have been
                    // read earlier. Keep the live value and retire only its
                    // pending-page marker.
                    reconciled.push(entry.id);
                }
            } else {
                if self.paths.contains(&entry.path) {
                    return Err(Error::DirectResnapshot);
                }
                fresh.push(child);
            }
        }
        let count = self
            .entries
            .len()
            .checked_add(fresh.len())
            .ok_or_else(|| Error::Protocol("direct MFT view entry limit exceeded".into()))?;
        if count > self.max_entries {
            return Err(Error::Protocol(
                "direct MFT view entry limit exceeded".into(),
            ));
        }
        let mut path_bytes = self.path_bytes;
        for child in &fresh {
            let entry = &child.entry;
            // Paths are retained in both the entry and lookup set; four bytes
            // per native unit is conservative on the supported platforms.
            path_bytes = path_bytes
                .checked_add(entry.path.as_os_str().len().saturating_mul(8))
                .ok_or_else(|| Error::Protocol("direct MFT view path limit exceeded".into()))?;
            if path_bytes > self.max_path_bytes {
                return Err(Error::Protocol(
                    "direct MFT view path limit exceeded".into(),
                ));
            }
        }
        // Validate and materialize before changing retained state, so an error
        // cannot expose a partially applied page.
        let snapshot = direct_page_snapshot(
            &self.directory,
            self.directory_id,
            self.entries
                .values()
                .map(|existing| {
                    replacements
                        .get(&existing.entry.id)
                        .unwrap_or(existing)
                        .clone()
                })
                .chain(fresh.iter().cloned())
                .collect(),
        )?;
        for (id, child) in replacements {
            self.entries.insert(id, child);
        }
        for id in reconciled {
            self.live_ids.remove(&id);
        }
        for child in fresh {
            if live {
                self.live_ids.insert(child.entry.id);
            }
            self.paths.insert(child.entry.path.clone());
            self.entries.insert(child.entry.id, child);
        }
        self.path_bytes = path_bytes;
        Ok(snapshot)
    }
}

fn direct_page_snapshot(
    directory: &std::path::Path,
    directory_id: crate::snapshot::EntryId,
    children: Vec<crate::index::IndexedEntry>,
) -> Result<Snapshot, Error> {
    use crate::snapshot::{
        ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryKind, SnapshotTimes,
    };
    let mut apparent = None::<u64>;
    let mut allocated = None::<u64>;
    let mut counts = Counts::default();
    for child in &children {
        let entry = &child.entry;
        if entry.parent != Some(directory_id)
            || entry.path.parent() != Some(directory)
            || entry.coverage == Coverage::Complete
            || child.direct_coverage == Coverage::Complete
            || entry.stale
        {
            return Err(Error::Protocol("invalid direct MFT directory page".into()));
        }
        match entry.kind {
            EntryKind::File => {
                counts.files = counts
                    .files
                    .checked_add(1)
                    .ok_or_else(|| Error::Protocol("direct MFT count overflow".into()))?
            }
            EntryKind::Directory => {
                counts.directories = counts
                    .directories
                    .checked_add(1)
                    .ok_or_else(|| Error::Protocol("direct MFT count overflow".into()))?
            }
            _ => {}
        }
        for (value, sum) in [
            (entry.subtree_bytes.apparent, &mut apparent),
            (entry.subtree_bytes.allocated, &mut allocated),
        ] {
            match value {
                Bytes::Known(_) => {
                    return Err(Error::Protocol(
                        "complete bytes in provisional MFT page".into(),
                    ));
                }
                Bytes::Partial(value) => {
                    *sum =
                        Some(sum.unwrap_or(0).checked_add(value).ok_or_else(|| {
                            Error::Protocol("direct MFT byte count overflow".into())
                        })?)
                }
                Bytes::Unknown => {}
            }
        }
    }
    let unknown = ByteSizes {
        apparent: Bytes::Unknown,
        allocated: Bytes::Unknown,
    };
    let root = Entry {
        id: directory_id,
        parent: None,
        path: directory.to_owned(),
        kind: EntryKind::Directory,
        object: None,
        observed_bytes: unknown,
        subtree_bytes: ByteSizes {
            apparent: apparent.map_or(Bytes::Unknown, Bytes::Partial),
            allocated: allocated.map_or(Bytes::Unknown, Bytes::Partial),
        },
        descendants: counts,
        observed_at: None,
        modified_at: None,
        created_at: None,
        coverage: Coverage::Partial,
        stale: false,
    };
    let now = SystemTime::now();
    Snapshot::new(
        directory_id,
        std::iter::once(root).chain(children.into_iter().map(|child| child.entry)),
        SnapshotTimes {
            started_at: now,
            finished_at: now,
            reference_at: now,
        },
        ByteAttribution::OncePerObject,
        Vec::new(),
    )
    .map_err(|error| Error::Protocol(format!("invalid direct MFT snapshot: {error}")))
}

#[cfg(test)]
mod direct_page_tests {
    use super::*;
    use crate::{
        api::direct_mft::{LinkIdentity, ObservedLink},
        scan::Observation,
        snapshot::{ByteSizes, Bytes, Coverage, EntryId, EntryKind},
    };

    #[test]
    fn canonical_root_retry_is_limited_to_alias_errors() {
        let response = |status, code: &str| Error::Response {
            status,
            code: code.into(),
            message: String::new(),
        };
        assert!(retry_canonical_root(&response(404, "missing_root")));
        assert!(retry_canonical_root(&response(400, "invalid_request")));
        assert!(!retry_canonical_root(&response(403, "forbidden")));
        assert!(!retry_canonical_root(&Error::Timeout));
    }

    #[test]
    fn remote_index_source_publishes_and_can_cancel_without_refresh() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        struct ReadOnly {
            root: PathBuf,
            calls: Arc<AtomicUsize>,
        }
        impl crate::api::Refresh for ReadOnly {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.root.clone()]
            }
            fn request(&self, _: &Path) -> crate::api::RefreshReply {
                self.calls.fetch_add(1, Ordering::SeqCst);
                crate::api::RefreshReply::Busy
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("nested/file"), b"old").unwrap();
        std::fs::write(root.join("sibling"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let api = crate::api::Api::new(
            index.clone(),
            Arc::new(ReadOnly {
                root: root.clone(),
                calls: calls.clone(),
            }),
        )
        .unwrap();
        let (endpoint_tx, endpoint_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let bound = crate::api::ListenerConfig {
                    port: 0,
                    ..Default::default()
                }
                .bind(api)
                .await
                .unwrap();
                let address = bound
                    .addresses()
                    .iter()
                    .find(|address| address.is_ipv4())
                    .unwrap();
                endpoint_tx.send(format!("http://{address}")).unwrap();
                bound
                    .serve(async {
                        let _ = stop_rx.await;
                    })
                    .await
                    .unwrap();
            });
        });
        let endpoint = endpoint_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut source = RemoteIndexSource {
            client: Client::new(&endpoint, None, None).unwrap(),
            requested: root.clone(),
            canonical: root.clone(),
        };
        let tracker = crate::loading::LoadingTracker::new(LoadingKind::RemoteIndex);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut inconsistent = runtime
            .block_on(source.client.directory(&super::super::DirectoryRequest {
                root: root.clone(),
                directory: None,
                after: None,
                before: None,
                limit: super::super::MAX_QUERY_PAGE,
                watermark: Some(revision),
            }))
            .unwrap();
        inconsistent.reference_at += Duration::from_secs(1);
        let error = runtime
            .block_on(stream_remote_index(
                &source.client,
                &root,
                &root,
                None,
                inconsistent,
                &tracker,
                &mut |_| ControlFlow::Continue(()),
            ))
            .unwrap_err();
        assert!(error.to_string().contains("invalid remote index page"));
        let mut previews = Vec::new();
        let snapshot = source
            .load(&tracker, &mut |view| {
                previews.push(view);
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(!previews.is_empty());
        assert_eq!(previews[0].root().path, root);
        assert!(
            previews[0].entries().count() >= 3,
            "the first preview should include the first page of discovered children"
        );
        assert!(
            previews
                .last()
                .unwrap()
                .entries()
                .any(|entry| entry.path == root.join("nested/file")),
            "the final pending page must be published before the snapshot download"
        );
        assert!(
            snapshot
                .entries()
                .any(|entry| entry.path == root.join("nested/file"))
        );
        assert_eq!(index.read().unwrap().watermark(), revision);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let nested = root.join("nested");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let selected = runtime
            .block_on(
                source
                    .client
                    .existing_index_directory(&nested, &nested, true, true),
            )
            .unwrap()
            .unwrap();
        let mut scoped_previews = Vec::new();
        let scoped = source
            .load_scoped(&selected, &tracker, &mut |view| {
                scoped_previews.push(view);
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(scoped.root().path, nested);
        assert!(scoped_previews.iter().any(|view| {
            view.entries()
                .any(|entry| entry.path == root.join("nested/file"))
        }));
        assert!(
            !scoped
                .entries()
                .any(|entry| entry.path == root.join("sibling"))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        // A server can reject a noncanonical spelling before finding the
        // configured root. Both progressive and final reads must retry it.
        let mut alias = RemoteIndexSource {
            client: Client::new(&endpoint, None, None).unwrap(),
            requested: PathBuf::from("relative-root"),
            canonical: root.clone(),
        };
        let mut alias_previews = 0;
        let alias_snapshot = alias
            .load(&tracker, &mut |_| {
                alias_previews += 1;
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(alias_previews > 0);
        assert_eq!(alias_snapshot.root().path, root);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let mut called = false;
        let error = source
            .load(&tracker, &mut |_| {
                called = true;
                ControlFlow::Break(())
            })
            .unwrap_err();
        assert!(called);
        assert!(
            matches!(error.downcast_ref::<io::Error>(), Some(error) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let mut cancelled_final = false;
        let error = source
            .load(&tracker, &mut |view| {
                if view
                    .entries()
                    .any(|entry| entry.path == root.join("nested/file"))
                {
                    cancelled_final = true;
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap_err();
        assert!(cancelled_final, "the final preview was not offered");
        assert!(
            matches!(error.downcast_ref::<io::Error>(), Some(error) if error.kind() == io::ErrorKind::Interrupted)
        );
        use crate::loading::LoadingSource;
        assert_eq!(tracker.progress().kind, LoadingKind::RemoteIndex);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let mut changed = false;
        let result = source.load(&tracker, &mut |_| {
            if !changed {
                changed = true;
                std::fs::write(root.join("new"), b"new").unwrap();
                let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
                index.commit_revision(&[update]).unwrap();
            }
            ControlFlow::Continue(())
        });
        assert!(changed);
        assert!(
            result.is_err(),
            "a changed revision must not finish as the old view"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(source);
        let _ = stop_tx.send(());
        server.join().unwrap();
    }

    fn child(directory: &std::path::Path) -> crate::index::IndexedEntry {
        ObservedLink {
            id: 2,
            parent_id: 1,
            link: LinkIdentity {
                parent: 1,
                reference: 2,
                name: "one".into(),
            },
            observation: Observation {
                path: directory.join("one"),
                kind: EntryKind::File,
                object: None,
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(3),
                    allocated: Bytes::Known(4),
                },
                observed_at: SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed()
    }

    #[tokio::test]
    async fn ordered_live_updates_keep_current_directory_aggregate() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_owned();
        let mut current = child(&root);
        current.entry.kind = EntryKind::Directory;
        let handle = super::super::DirectDirectoryHandle {
            root: root.clone(),
            path: current.entry.path.clone(),
            instance: "a".repeat(32),
            id: current.entry.id,
            continuity: Default::default(),
        };
        let client = Client::new("http://127.0.0.1:8118", None, None).unwrap();
        let mut source =
            DirectMftPageSource::new_bounded(client, handle, 4, 10, 1_000_000).unwrap();
        let progress = super::super::direct_mft::DirectoryProgress {
            id: current.entry.id,
            descendants: crate::snapshot::Counts {
                files: 7,
                directories: 0,
            },
            subtree_bytes: ByteSizes {
                apparent: Bytes::Partial(23),
                allocated: Bytes::Partial(24),
            },
        };
        // This observation describes the current directory as its parent's
        // child, so it is irrelevant to the visible children. It must not
        // erase the root aggregate that arrived in the preceding batch.
        let batches = std::collections::VecDeque::from([
            (Vec::new(), vec![progress]),
            (vec![current], Vec::new()),
        ]);
        let snapshot = source.apply_live_ordered(batches).await.unwrap().unwrap();
        assert_eq!(snapshot.root().descendants.files, 7);
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(23));
    }

    #[tokio::test]
    async fn ordered_live_updates_reject_hidden_conflicts_and_keep_child_order() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_owned();
        let make_source = || {
            let handle = super::super::DirectDirectoryHandle {
                root: root.clone(),
                path: root.clone(),
                instance: "a".repeat(32),
                id: EntryId(1),
                continuity: Default::default(),
            };
            let client = Client::new("http://127.0.0.1:8118", None, None).unwrap();
            DirectMftPageSource::new_bounded(client, handle, 4, 10, 1_000_000).unwrap()
        };
        let mut first = child(&root);
        first.entry.object = Some(crate::snapshot::ObjectId {
            volume: 1,
            file: 42,
        });
        let mut changed = first.clone();
        changed.entry.object.as_mut().unwrap().file += 1;
        let mut source = make_source();
        let batches = std::collections::VecDeque::from([
            (vec![first.clone()], Vec::new()),
            (vec![changed], Vec::new()),
            (vec![first.clone()], Vec::new()),
        ]);
        assert!(matches!(
            source.apply_live_ordered(batches).await,
            Err(Error::DirectResnapshot)
        ));

        let mut large = first.clone();
        large.entry.subtree_bytes.apparent = Bytes::Partial(u64::MAX);
        let mut second = first.clone();
        second.entry.id = EntryId(3);
        second.entry.path = root.join("two");
        second.entry.object.as_mut().unwrap().file += 1;
        second.entry.subtree_bytes.apparent = Bytes::Partial(1);
        let mut later = second.clone();
        later.entry.subtree_bytes.apparent = Bytes::Partial(0);
        let mut source = make_source();
        let batches = std::collections::VecDeque::from([
            (vec![large], Vec::new()),
            (vec![second], Vec::new()),
            (vec![later], Vec::new()),
        ]);
        assert!(matches!(
            source.apply_live_ordered(batches).await,
            Err(Error::DirectResnapshot)
        ));

        let mut unverified = first.clone();
        unverified.entry.object = None;
        let mut unverified_change = unverified.clone();
        unverified_change.entry.subtree_bytes.apparent = Bytes::Partial(4);
        let mut source = make_source();
        let batches = std::collections::VecDeque::from([
            (vec![unverified], Vec::new()),
            (vec![unverified_change], Vec::new()),
        ]);
        assert!(matches!(
            source.apply_live_ordered(batches).await,
            Err(Error::DirectResnapshot)
        ));

        let invalid_progress = super::super::direct_mft::DirectoryProgress {
            id: EntryId(1),
            descendants: crate::snapshot::Counts::default(),
            subtree_bytes: ByteSizes {
                apparent: Bytes::Known(1),
                allocated: Bytes::Unknown,
            },
        };
        let valid_progress = super::super::direct_mft::DirectoryProgress {
            subtree_bytes: ByteSizes {
                apparent: Bytes::Partial(1),
                allocated: Bytes::Unknown,
            },
            ..invalid_progress.clone()
        };
        let mut source = make_source();
        let batches = std::collections::VecDeque::from([
            (Vec::new(), vec![invalid_progress]),
            (Vec::new(), vec![valid_progress]),
        ]);
        assert!(matches!(
            source.apply_live_ordered(batches).await,
            Err(Error::DirectResnapshot)
        ));

        let mut invalid = first.clone();
        invalid.entry.subtree_bytes.apparent = Bytes::Known(3);
        let mut source = make_source();
        let batches = std::collections::VecDeque::from([
            (vec![invalid], Vec::new()),
            (vec![first.clone()], Vec::new()),
        ]);
        assert!(matches!(
            source.apply_live_ordered(batches).await,
            Err(Error::DirectResnapshot)
        ));

        let mut source = make_source();
        let batches =
            std::collections::VecDeque::from([(vec![first.clone(), first.clone()], Vec::new())]);
        assert!(matches!(
            source.apply_live_ordered(batches).await,
            Err(Error::DirectResnapshot)
        ));

        let mut unverified_directory = first.clone();
        unverified_directory.entry.kind = EntryKind::Directory;
        unverified_directory.entry.object = None;
        let mut source = make_source();
        source
            .apply_live(vec![unverified_directory.clone()], Vec::new())
            .await
            .unwrap();
        let unverified_progress = super::super::direct_mft::DirectoryProgress {
            id: unverified_directory.entry.id,
            descendants: crate::snapshot::Counts {
                files: 1,
                directories: 0,
            },
            subtree_bytes: ByteSizes {
                apparent: Bytes::Partial(99),
                allocated: Bytes::Partial(99),
            },
        };
        let batches = std::collections::VecDeque::from([
            (Vec::new(), vec![unverified_progress.clone()]),
            (vec![unverified_directory.clone()], Vec::new()),
        ]);
        assert!(matches!(
            source.apply_live_ordered(batches).await,
            Err(Error::DirectResnapshot)
        ));

        let mut source = make_source();
        source
            .apply_live(vec![unverified_directory.clone()], Vec::new())
            .await
            .unwrap();
        let newer_progress = super::super::direct_mft::DirectoryProgress {
            subtree_bytes: ByteSizes {
                apparent: Bytes::Partial(5),
                allocated: Bytes::Partial(5),
            },
            ..unverified_progress.clone()
        };
        let batches = std::collections::VecDeque::from([
            (Vec::new(), vec![unverified_progress]),
            (vec![unverified_directory], vec![newer_progress]),
        ]);
        let snapshot = source.apply_live_ordered(batches).await.unwrap().unwrap();
        assert_eq!(
            snapshot.entry(EntryId(2)).unwrap().subtree_bytes.apparent,
            Bytes::Partial(5)
        );

        let mut child_directory = first;
        child_directory.entry.kind = EntryKind::Directory;
        child_directory.entry.subtree_bytes.apparent = Bytes::Partial(1);
        let mut source = make_source();
        source
            .apply_live(vec![child_directory.clone()], Vec::new())
            .await
            .unwrap();
        let old = super::super::direct_mft::DirectoryProgress {
            id: child_directory.entry.id,
            descendants: crate::snapshot::Counts {
                files: 3,
                directories: 0,
            },
            subtree_bytes: ByteSizes {
                apparent: Bytes::Partial(99),
                allocated: Bytes::Partial(99),
            },
        };
        child_directory.entry.subtree_bytes.apparent = Bytes::Partial(5);
        let batches = std::collections::VecDeque::from([
            (Vec::new(), vec![old]),
            (vec![child_directory], Vec::new()),
        ]);
        let snapshot = source.apply_live_ordered(batches).await.unwrap().unwrap();
        assert_eq!(
            snapshot.entry(EntryId(2)).unwrap().subtree_bytes.apparent,
            Bytes::Partial(5)
        );
    }

    #[test]
    fn snapshot_is_partial_and_rejects_wrong_parent_or_complete_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let mut item = child(directory.path());
        let snapshot =
            direct_page_snapshot(directory.path(), EntryId(1), vec![item.clone()]).unwrap();
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(3));
        assert_eq!(snapshot.root().descendants.files, 1);
        item.entry.path = directory.path().join("elsewhere").join("one");
        assert!(direct_page_snapshot(directory.path(), EntryId(1), vec![item]).is_err());
        let mut item = child(directory.path());
        item.entry.subtree_bytes.apparent = Bytes::Known(3);
        assert!(direct_page_snapshot(directory.path(), EntryId(1), vec![item]).is_err());
    }

    #[test]
    fn accumulation_grows_and_rejects_pages_atomically_at_limits() {
        let directory = tempfile::tempdir().unwrap();
        let mut accumulator =
            DirectPageAccumulator::new(directory.path().to_owned(), EntryId(1), 2, 1_000_000)
                .unwrap();
        let first = child(directory.path());
        let snapshot = accumulator.accept(vec![first.clone()]).unwrap();
        assert_eq!(snapshot.root().descendants.files, 1);
        assert!(accumulator.accept(vec![first]).is_err());
        assert_eq!(accumulator.entries.len(), 1);
        let mut second = child(directory.path());
        second.entry.id = EntryId(3);
        second.entry.path = directory.path().join("two");
        let snapshot = accumulator.accept(vec![second]).unwrap();
        assert_eq!(snapshot.root().descendants.files, 2);
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(6));
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
        let mut third = child(directory.path());
        third.entry.id = EntryId(4);
        third.entry.path = directory.path().join("three");
        assert!(accumulator.accept(vec![third]).is_err());
        assert_eq!(accumulator.entries.len(), 2);
    }

    #[test]
    fn live_updates_replace_verified_entries_and_survive_late_pages() {
        let directory = tempfile::tempdir().unwrap();
        let mut accumulator =
            DirectPageAccumulator::new(directory.path().to_owned(), EntryId(1), 2, 1_000_000)
                .unwrap();
        let mut first = child(directory.path());
        first.entry.object = Some(crate::snapshot::ObjectId {
            volume: 1,
            file: 42,
        });
        accumulator.accept_live(vec![first.clone()]).unwrap();
        let mut updated = first.clone();
        updated.entry.observed_bytes.apparent = Bytes::Known(25);
        updated.entry.subtree_bytes.apparent = Bytes::Partial(25);
        let live = accumulator.accept_live(vec![updated.clone()]).unwrap();
        assert_eq!(live.root().descendants.files, 1);
        assert_eq!(live.root().subtree_bytes.apparent, Bytes::Partial(25));
        let page = accumulator.accept(vec![first]).unwrap();
        assert_eq!(page.root().subtree_bytes.apparent, Bytes::Partial(25));
        let mut wrong = updated;
        wrong.entry.object = Some(crate::snapshot::ObjectId {
            volume: 1,
            file: 43,
        });
        assert!(matches!(
            accumulator.accept_live(vec![wrong]),
            Err(Error::DirectResnapshot)
        ));
        assert_eq!(
            accumulator
                .entries
                .get(&EntryId(2))
                .unwrap()
                .entry
                .observed_bytes
                .apparent,
            Bytes::Known(25)
        );

        let mut unknown =
            DirectPageAccumulator::new(directory.path().to_owned(), EntryId(1), 2, 1_000_000)
                .unwrap();
        let mut first = child(directory.path());
        unknown.accept(vec![first.clone()]).unwrap();
        first.entry.observed_bytes.apparent = Bytes::Known(50);
        assert!(matches!(
            unknown.accept_live(vec![first]),
            Err(Error::DirectResnapshot)
        ));
    }

    #[test]
    fn live_and_page_overlap_is_deduplicated_but_conflicts_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let mut accumulator =
            DirectPageAccumulator::new(directory.path().to_owned(), EntryId(1), 2, 1_000_000)
                .unwrap();
        let item = child(directory.path());
        let live = accumulator.accept_live(vec![item.clone()]).unwrap();
        assert_eq!(live.root().descendants.files, 1);
        let page = accumulator.accept(vec![item.clone()]).unwrap();
        assert_eq!(page.root().descendants.files, 1);
        assert!(accumulator.accept(vec![item.clone()]).is_err());
        assert_eq!(
            accumulator
                .accept_live(vec![item.clone()])
                .unwrap()
                .root()
                .descendants
                .files,
            1
        );
        let mut conflict = item;
        conflict.entry.path = directory.path().join("other");
        assert!(accumulator.accept_live(vec![conflict]).is_err());
        assert_eq!(accumulator.entries.len(), 1);
    }

    #[tokio::test]
    async fn live_observations_respect_the_shared_materialization_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_owned();
        let client = Client::new("http://127.0.0.1:8118", None, None).unwrap();
        let handle = super::super::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            instance: "a".repeat(32),
            id: EntryId(1),
            continuity: Default::default(),
        };
        let mut source =
            DirectMftPageSource::new_bounded(client, handle, 4, 10, 1_000_000).unwrap();
        let mut item = child(&root);
        item.entry.object = Some(crate::snapshot::ObjectId {
            volume: 1,
            file: 42,
        });
        let snapshot = source
            .apply_live(vec![item.clone()], Vec::new())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.root().descendants.files, 1);
        let start = tokio::time::Instant::now();
        item.entry.observed_bytes.apparent = Bytes::Known(9);
        item.entry.subtree_bytes.apparent = Bytes::Partial(9);
        let snapshot = source
            .apply_live(vec![item], Vec::new())
            .await
            .unwrap()
            .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(450));
        assert_eq!(snapshot.root().descendants.files, 1);
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(9));
    }

    #[tokio::test]
    async fn live_directory_totals_update_tiles_and_root_as_partial() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_owned();
        let client = Client::new("http://127.0.0.1:8118", None, None).unwrap();
        let handle = super::super::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            instance: "a".repeat(32),
            id: EntryId(1),
            continuity: Default::default(),
        };
        let mut source =
            DirectMftPageSource::new_bounded(client, handle, 4, 10, 1_000_000).unwrap();
        let mut item = child(&root);
        item.entry.kind = EntryKind::Directory;
        item.entry.subtree_bytes = ByteSizes {
            apparent: Bytes::Unknown,
            allocated: Bytes::Unknown,
        };
        let totals = ByteSizes {
            apparent: Bytes::Partial(20),
            allocated: Bytes::Partial(24),
        };
        let counts = crate::snapshot::Counts {
            files: 3,
            directories: 0,
        };
        let updates = vec![
            super::super::direct_mft::DirectoryProgress {
                id: EntryId(1),
                descendants: counts,
                subtree_bytes: totals,
            },
            super::super::direct_mft::DirectoryProgress {
                id: EntryId(2),
                descendants: counts,
                subtree_bytes: totals,
            },
        ];
        let snapshot = source
            .apply_live(vec![item], updates)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.root().subtree_bytes, totals);
        assert_eq!(snapshot.entry(EntryId(2)).unwrap().subtree_bytes, totals);
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
    }

    #[test]
    fn child_and_parent_sources_preserve_ancestry_and_partial_totals() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let client = Client::new("http://127.0.0.1:8118", None, None).unwrap();
        let handle = super::super::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            instance: "a".repeat(32),
            id: EntryId(1),
            continuity: Default::default(),
        };
        let mut source =
            DirectMftPageSource::new_bounded(client, handle, 4, 10, 1_000_000).unwrap();
        let mut child_dir = child(&root);
        child_dir.entry.kind = EntryKind::Directory;
        child_dir.entry.subtree_bytes = ByteSizes {
            apparent: Bytes::Unknown,
            allocated: Bytes::Unknown,
        };
        source.accumulated.accept(vec![child_dir.clone()]).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        source.next_materialize = Some(deadline);
        let mut nested = source.open_child(EntryId(2)).unwrap();
        assert_eq!(nested.next_materialize, Some(deadline));
        let mut leaf = child(&child_dir.entry.path);
        leaf.entry.id = EntryId(3);
        leaf.entry.parent = Some(EntryId(2));
        let page = nested.accumulated.accept(vec![leaf]).unwrap();
        let snapshot = nested.with_ancestors(page).unwrap();
        assert_eq!(snapshot.root().id, EntryId(1));
        assert_eq!(snapshot.root().coverage, Coverage::Partial);
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Unknown);
        assert_eq!(snapshot.entry(EntryId(2)).unwrap().parent, Some(EntryId(1)));
        assert_eq!(snapshot.entry(EntryId(3)).unwrap().parent, Some(EntryId(2)));
        let parent = nested.open_parent().unwrap().unwrap();
        assert_eq!(parent.directory_id(), EntryId(1));
        assert_eq!(parent.next_materialize, Some(deadline));
        assert!(parent.open_parent().unwrap().is_none());
        nested.failed = Some(DirectSourceFailure::CancelledRead);
        assert_eq!(
            nested
                .navigate_to(EntryId(1))
                .unwrap()
                .unwrap()
                .directory_id(),
            EntryId(1)
        );
        nested.failed = Some(DirectSourceFailure::Invalid);
        assert!(nested.open_parent().is_err());
    }

    #[tokio::test]
    async fn fetching_pages_continues_before_the_next_render_deadline() {
        use crate::api::direct_mft::{self, DirectQuery, DirectoryProgress, QueryPage};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        struct NoRoots;
        impl crate::api::Refresh for NoRoots {
            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &std::path::Path) -> crate::api::RefreshReply {
                unreachable!()
            }
        }
        struct Pages {
            root: PathBuf,
            calls: Arc<AtomicUsize>,
        }
        impl DirectQuery for Pages {
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> std::io::Result<QueryPage> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let name = format!("file{n}");
                let entry = ObservedLink {
                    id: n as u64 + 2,
                    parent_id: 1,
                    link: LinkIdentity {
                        parent: 1,
                        reference: n as u64 + 2,
                        name: name.clone().into(),
                    },
                    observation: Observation {
                        path: self.root.join(name),
                        kind: EntryKind::File,
                        object: None,
                        links: Some(1),
                        bytes: ByteSizes {
                            apparent: Bytes::Known(3),
                            allocated: Bytes::Known(4),
                        },
                        observed_at: SystemTime::UNIX_EPOCH,
                        modified_at: None,
                        created_at: None,
                    },
                }
                .into_provisional_indexed();
                Ok(QueryPage {
                    entries: vec![entry],
                    next: (n < 2).then(|| format!("{:048x}", n + 1)),
                })
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> std::io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                Ok(None)
            }
            fn lookup(&self, _: u64) -> std::io::Result<Observation> {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            }
            fn take_directory_updates(
                &mut self,
                _: usize,
            ) -> std::io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = crate::api::Api::new(index, Arc::new(NoRoots)).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_calls = calls.clone();
        let worker_root = root.clone();
        let (sender, worker) = direct_mft::spawn_direct_worker(2, move |requests| {
            direct_mft::serve_direct_requests(
                &mut Pages {
                    root: worker_root,
                    calls: worker_calls,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let instance = api.attach_direct(root.clone(), sender).unwrap();
        let client = Client::in_process(api.clone());
        let handle = super::super::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            instance,
            id: EntryId(1),
            continuity: Default::default(),
        };
        let mut source = DirectMftPageSource::new(client, handle, 1).unwrap();
        source.next_materialize = Some(tokio::time::Instant::now() + Duration::from_secs(5));
        assert!(
            tokio::time::timeout(Duration::from_secs(2), source.next_snapshot())
                .await
                .is_err()
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "page reads should not wait for rendering"
        );
        assert_eq!(
            source.failed,
            Some(DirectSourceFailure::CancelledRead),
            "cancelled buffered pages must not be reused"
        );
        assert!(api.detach_direct(&root).unwrap());
        worker.join().unwrap().unwrap();
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn cancellation_drops_an_inflight_request() {
        struct OnDrop(Arc<AtomicBool>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let tracker = crate::loading::LoadingTracker::with_cancellation(
            LoadingKind::RemoteIndex,
            cancelled.clone(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let guard = OnDrop(dropped.clone());
            let request = async move {
                let _guard = guard;
                std::future::pending::<()>().await
            };
            let signal = async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                cancelled.store(true, Ordering::Release);
            };
            let (result, ()) = tokio::join!(cancel_remote(&tracker, request), signal);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        });
        assert!(dropped.load(Ordering::Acquire));
    }

    #[test]
    fn cancellation_wins_when_request_completes_at_the_same_time() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let tracker = crate::loading::LoadingTracker::with_cancellation(
            LoadingKind::RemoteIndex,
            cancelled.clone(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(cancel_remote(&tracker, async {
            cancelled.store(true, Ordering::Release);
            1
        }));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }
}
