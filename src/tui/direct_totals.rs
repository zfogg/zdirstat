//! Bounded lower bounds for a read-only, parent-first direct MFT traversal.
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};

use crate::{
    api::{self, direct::snapshot::DirectReadObserver},
    index::IndexedEntry,
    snapshot::{
        ByteSizes, Bytes, Counts, Coverage, EntryId, EntryKind, IndexedAge, ObjectId, Snapshot,
    },
};

const MAX_CACHED_DIRECTORIES: usize = 8192;
const MAX_DEPTH: usize = 4096;

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Directory {
    parent: Option<EntryId>,
    object: Option<ObjectId>,
    counts: Counts,
    apparent: Option<u64>,
    allocated: Option<u64>,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    age_usable: bool,
}

impl Directory {
    fn new(parent: Option<EntryId>, object: Option<ObjectId>) -> Self {
        Self {
            parent,
            object,
            counts: Counts::default(),
            apparent: None,
            allocated: None,
            modified: None,
            created: None,
            age_usable: true,
        }
    }
}

#[derive(Default)]
struct State {
    version: u64,
    epoch: u64,
    valid: bool,
    directories: HashMap<EntryId, Directory>,
    access_order: BTreeMap<u64, EntryId>,
    access_index: HashMap<EntryId, u64>,
    access_sequence: u64,
    settling: bool,
    complete: bool,
    stage: Option<Arc<Mutex<crate::api::direct::traversal_stage::DirectTraversalStage>>>,
}

impl State {
    fn project_entry(
        &mut self,
        item: &crate::snapshot::Entry,
        stage: Option<&Arc<Mutex<crate::api::direct::traversal_stage::DirectTraversalStage>>>,
    ) -> Result<(crate::snapshot::Entry, Option<IndexedAge>), api::Error> {
        let mut entry = item.clone();
        let mut age = None;
        if item.kind == EntryKind::Directory {
            let directory = if self.valid {
                self.directory(item.id)?
            } else {
                None
            };
            if let Some(directory) = directory {
                if directory.parent != item.parent || directory.object != item.object {
                    return Err(api::Error::DirectResnapshot);
                }
                entry.descendants = directory.counts;
                entry.subtree_bytes = ByteSizes {
                    apparent: directory.apparent.map_or(Bytes::Unknown, Bytes::Partial),
                    allocated: directory.allocated.map_or(Bytes::Unknown, Bytes::Partial),
                };
                if self.complete && directory.age_usable {
                    age = Some(IndexedAge {
                        modified: directory.modified,
                        created: directory.created,
                    });
                }
            } else {
                entry.descendants = Counts::default();
                entry.subtree_bytes = ByteSizes {
                    apparent: Bytes::Unknown,
                    allocated: Bytes::Unknown,
                };
            }
        } else if item.kind == EntryKind::File
            && let (Some(stage), Some(object)) = (stage, item.object)
            && let Some(group) = stage
                .lock()
                .map_err(|_| api::Error::DirectResnapshot)?
                .hardlink_owner(object)?
        {
            let partial = |value| match value {
                Bytes::Known(n) | Bytes::Partial(n) => Bytes::Partial(n),
                Bytes::Unknown => Bytes::Unknown,
            };
            entry.subtree_bytes = if group.consistent && item.path == group.path {
                ByteSizes {
                    apparent: partial(group.bytes.apparent),
                    allocated: partial(group.bytes.allocated),
                }
            } else {
                ByteSizes {
                    apparent: Bytes::Unknown,
                    allocated: Bytes::Unknown,
                }
            };
        }
        Ok((entry, age))
    }

    fn touch_directory(&mut self, id: EntryId) -> Result<(), api::Error> {
        let next = self
            .access_sequence
            .checked_add(1)
            .ok_or(api::Error::DirectResnapshot)?;
        if let Some(previous) = self.access_index.insert(id, next) {
            self.access_order.remove(&previous);
        }
        self.access_order.insert(next, id);
        self.access_sequence = next;
        Ok(())
    }

    fn clear_directories(&mut self) {
        self.directories.clear();
        self.access_order.clear();
        self.access_index.clear();
        self.access_sequence = 0;
    }

    fn directory(&mut self, id: EntryId) -> Result<Option<Directory>, api::Error> {
        if let Some(&directory) = self.directories.get(&id) {
            self.touch_directory(id)?;
            return Ok(Some(directory));
        }
        let Some(stage) = &self.stage else {
            return Ok(None);
        };
        let stage = stage.lock().map_err(|_| api::Error::DirectResnapshot)?;
        stage
            .directory_total(id)?
            .map(|value| {
                bincode::deserialize(&value).map_err(|error| {
                    api::Error::Protocol(format!("invalid staged MFT directory total: {error}"))
                })
            })
            .transpose()
    }

    fn put_directory(&mut self, id: EntryId, directory: Directory) -> Result<(), api::Error> {
        if !self.directories.contains_key(&id) && self.directories.len() >= MAX_CACHED_DIRECTORIES {
            let Some(stage) = &self.stage else {
                return Err(api::Error::Protocol(
                    "partial MFT directory cache exhausted without staging".into(),
                ));
            };
            let (&sequence, &old_id) = self
                .access_order
                .first_key_value()
                .ok_or(api::Error::DirectResnapshot)?;
            let old = self
                .directories
                .get(&old_id)
                .ok_or(api::Error::DirectResnapshot)?;
            let value = bincode::serialize(old).map_err(|error| {
                api::Error::Protocol(format!("cannot encode MFT directory total: {error}"))
            })?;
            stage
                .lock()
                .map_err(|_| api::Error::DirectResnapshot)?
                .store_directory_total(old_id, &value)?;
            self.directories.remove(&old_id);
            self.access_order.remove(&sequence);
            self.access_index.remove(&old_id);
        }
        self.directories.insert(id, directory);
        self.touch_directory(id)?;
        Ok(())
    }
}

/// The source instance is fixed for the lifetime of this view. Resnapshot
/// attempts clear the accumulated state before accepting another page.
pub(super) struct DirectReadTotals {
    instance: String,
    root: EntryId,
    path: PathBuf,
    settle_hardlinks: bool,
    state: Mutex<State>,
}

impl DirectReadTotals {
    /// A complete, settled pass can be projected entry by entry only while
    /// both counters remain unchanged. This is not a live-continuity proof.
    pub fn settled_generation(&self) -> Result<(u64, u64), api::Error> {
        let state = self
            .state
            .lock()
            .map_err(|_| api::Error::DirectResnapshot)?;
        if !self.settle_hardlinks || !state.valid || !state.complete || state.stage.is_none() {
            return Err(api::Error::DirectResnapshot);
        }
        Ok((state.epoch, state.version))
    }

    /// Project one observation from that same completed traversal without
    /// materializing its siblings. Non-root entries must match the recorded
    /// identity and file-observation digest.
    pub fn project_settled_entry(
        &self,
        indexed: &IndexedEntry,
        generation: (u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<IndexedEntry, api::Error> {
        if cancelled() {
            return Err(api::Error::Cancelled);
        }
        let item = &indexed.entry;
        if !item.path.starts_with(&self.path)
            || (item.id == self.root
                && (item.path != self.path
                    || item.parent.is_some()
                    || item.kind != EntryKind::Directory))
            || (item.id != self.root && item.path == self.path)
            || item.stale
            || item.coverage == Coverage::Complete
            || indexed.direct_coverage == Coverage::Complete
            || matches!(item.subtree_bytes.apparent, Bytes::Known(_))
            || matches!(item.subtree_bytes.allocated, Bytes::Known(_))
        {
            return Err(api::Error::DirectResnapshot);
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| api::Error::DirectResnapshot)?;
        if !self.settle_hardlinks
            || !state.valid
            || !state.complete
            || (state.epoch, state.version) != generation
        {
            return Err(api::Error::DirectResnapshot);
        }
        let stage = state
            .stage
            .as_ref()
            .ok_or(api::Error::DirectResnapshot)?
            .clone();
        if item.id != self.root {
            stage
                .lock()
                .map_err(|_| api::Error::DirectResnapshot)?
                .verify_observed_indexed(indexed)?;
        }
        let (entry, age) = state.project_entry(item, Some(&stage))?;
        if cancelled() {
            return Err(api::Error::Cancelled);
        }
        let mut result = indexed.clone();
        result.entry = entry;
        if result.entry.kind == EntryKind::Directory {
            result.newest_file_mtime = age.and_then(|value| value.modified);
            result.earliest_file_birth = age.and_then(|value| value.created);
        }
        Ok(result)
    }

    pub(super) fn stage_for_generation(
        &self,
        handle: &api::DirectDirectoryHandle,
        generation: (u64, u64),
    ) -> Result<Arc<Mutex<crate::api::direct::traversal_stage::DirectTraversalStage>>, api::Error>
    {
        if handle.instance != self.instance || handle.id != self.root || handle.path != self.path {
            return Err(api::Error::DirectResnapshot);
        }
        let state = self
            .state
            .lock()
            .map_err(|_| api::Error::DirectResnapshot)?;
        if !self.settle_hardlinks
            || !state.valid
            || !state.complete
            || (state.epoch, state.version) != generation
        {
            return Err(api::Error::DirectResnapshot);
        }
        state.stage.clone().ok_or(api::Error::DirectResnapshot)
    }

    pub fn new(handle: &api::DirectDirectoryHandle) -> Self {
        Self {
            instance: handle.instance.clone(),
            root: handle.id,
            path: handle.path.clone(),
            settle_hardlinks: false,
            state: Mutex::new(State::default()),
        }
    }

    pub fn with_hardlink_settlement(handle: &api::DirectDirectoryHandle) -> Self {
        let mut result = Self::new(handle);
        result.settle_hardlinks = true;
        result
    }

    pub fn version(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .version
    }

    pub fn epoch(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .epoch
    }

    /// Only visible directory entries are copied. Unknown or not-yet-read
    /// directories remain unknown; files retain their page-level attribution.
    #[cfg(test)]
    pub fn project(&self, page: &Snapshot) -> Result<(Snapshot, u64), api::Error> {
        self.project_cancellable(page, &|| false)
    }

    pub fn project_cancellable(
        &self,
        page: &Snapshot,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(Snapshot, u64), api::Error> {
        if cancelled() {
            return Err(api::Error::Cancelled);
        }
        if page.root().id != self.root || page.root().path != self.path {
            return Err(api::Error::DirectResnapshot);
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| api::Error::DirectResnapshot)?;
        let stage = if self.settle_hardlinks && state.valid && state.complete {
            let stage = state
                .stage
                .as_ref()
                .ok_or(api::Error::DirectResnapshot)?
                .clone();
            stage
                .lock()
                .map_err(|_| api::Error::DirectResnapshot)?
                .verify_entries_cancellable(page, cancelled)?;
            Some(stage)
        } else {
            None
        };
        let mut entries = Vec::new();
        let mut ages = Vec::new();
        for (index, item) in page.entries().enumerate() {
            if index % 256 == 0 && cancelled() {
                return Err(api::Error::Cancelled);
            }
            let (entry, age) = state.project_entry(item, stage.as_ref())?;
            if let Some(age) = age {
                ages.push((entry.id, age));
            }
            entries.push(entry);
        }
        let epoch = state.epoch;
        drop(stage);
        drop(state);
        if cancelled() {
            return Err(api::Error::Cancelled);
        }
        Snapshot::new(
            page.root().id,
            entries,
            page.times(),
            page.attribution(),
            page.issues().to_vec(),
        )
        .map(|snapshot| (snapshot.with_indexed_ages(ages), epoch))
        .map_err(|error| api::Error::Protocol(format!("invalid partial MFT totals: {error}")))
    }
}

impl DirectReadObserver for DirectReadTotals {
    fn begin(&self, handle: &api::DirectDirectoryHandle) -> Result<(), api::Error> {
        if handle.instance != self.instance || handle.id != self.root || handle.path != self.path {
            return Err(api::Error::DirectResnapshot);
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| api::Error::DirectResnapshot)?;
        state.clear_directories();
        state.settling = false;
        state.complete = false;
        state.stage = None;
        state.put_directory(self.root, Directory::new(None, None))?;
        state.valid = true;
        state.version = state.version.saturating_add(1);
        state.epoch = state.epoch.saturating_add(1);
        Ok(())
    }

    fn page(&self, entries: &[IndexedEntry]) -> Result<(), api::Error> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| api::Error::DirectResnapshot)?;
        let apply = (|| {
            if !state.valid || state.settling || state.complete {
                return Err(api::Error::DirectResnapshot);
            }
            for indexed in entries {
                let entry = &indexed.entry;
                let parent = entry.parent.ok_or(api::Error::DirectResnapshot)?;
                let directory = entry.kind == EntryKind::Directory;
                let file = entry.kind == EntryKind::File;
                if directory && state.directory(entry.id)?.is_some() {
                    return Err(api::Error::Protocol(
                        "duplicate partial MFT directory ID".into(),
                    ));
                }
                let contribution = |value| match value {
                    Bytes::Known(n) | Bytes::Partial(n) => Some(n),
                    Bytes::Unknown => None,
                };
                let apparent = (file && indexed.links == Some(1))
                    .then(|| contribution(entry.observed_bytes.apparent))
                    .flatten();
                let allocated = (file && indexed.links == Some(1))
                    .then(|| contribution(entry.observed_bytes.allocated))
                    .flatten();
                let mut next = Some(parent);
                let now = SystemTime::now();
                let mut depth = 0;
                while let Some(id) = next {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        return Err(api::Error::Protocol(
                            "partial MFT ancestry limit exceeded".into(),
                        ));
                    }
                    let mut node = state.directory(id)?.ok_or(api::Error::DirectResnapshot)?;
                    node.counts.files = node
                        .counts
                        .files
                        .checked_add(u64::from(file))
                        .ok_or(api::Error::DirectResnapshot)?;
                    node.counts.directories = node
                        .counts
                        .directories
                        .checked_add(u64::from(directory))
                        .ok_or(api::Error::DirectResnapshot)?;
                    if file {
                        match entry.modified_at {
                            Some(time) if time <= now => {
                                node.modified =
                                    Some(node.modified.map_or(time, |previous| previous.max(time)))
                            }
                            _ => node.age_usable = false,
                        }
                    }
                    match entry.created_at {
                        Some(time) if time <= now => {
                            node.created =
                                Some(node.created.map_or(time, |previous| previous.min(time)))
                        }
                        _ => node.age_usable = false,
                    }
                    for (total, value) in [
                        (&mut node.apparent, apparent),
                        (&mut node.allocated, allocated),
                    ] {
                        if let Some(value) = value {
                            *total = Some(
                                total
                                    .unwrap_or(0)
                                    .checked_add(value)
                                    .ok_or(api::Error::DirectResnapshot)?,
                            );
                        }
                    }
                    next = node.parent;
                    state.put_directory(id, node)?;
                }
                if directory {
                    state.put_directory(entry.id, Directory::new(Some(parent), entry.object))?;
                }
            }
            Ok(())
        })();
        if apply.is_err() {
            state.valid = false;
            state.clear_directories();
            state.stage = None;
            state.epoch = state.epoch.saturating_add(1);
        }
        state.version = state.version.saturating_add(1);
        apply
    }

    fn attach_stage(
        &self,
        stage: Arc<Mutex<crate::api::direct::traversal_stage::DirectTraversalStage>>,
    ) -> Result<(), api::Error> {
        if self.settle_hardlinks {
            let mut state = self
                .state
                .lock()
                .map_err(|_| api::Error::DirectResnapshot)?;
            if !state.valid {
                return Err(api::Error::DirectResnapshot);
            }
            state.stage = Some(stage);
        }
        Ok(())
    }

    fn finish_batch(&self, limit: usize) -> Result<bool, api::Error> {
        if !self.settle_hardlinks {
            return Ok(true);
        }
        if !(1..=512).contains(&limit) {
            return Err(api::Error::Protocol(
                "invalid MFT settlement batch size".into(),
            ));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| api::Error::DirectResnapshot)?;
        let result = (|| {
            if !state.valid {
                return Err(api::Error::DirectResnapshot);
            }
            if state.complete {
                return Ok(true);
            }
            state.settling = true;
            let stage = state
                .stage
                .as_ref()
                .ok_or(api::Error::DirectResnapshot)?
                .clone();
            let charges = stage
                .lock()
                .map_err(|_| api::Error::DirectResnapshot)?
                .pending_hardlinks(limit)?;
            for group in &charges {
                if group.consistent {
                    let known = |value| match value {
                        Bytes::Known(n) | Bytes::Partial(n) => Some(n),
                        Bytes::Unknown => None,
                    };
                    let mut next = Some(group.parent);
                    let mut depth = 0;
                    while let Some(id) = next {
                        depth += 1;
                        if depth > MAX_DEPTH {
                            return Err(api::Error::Protocol(
                                "MFT settlement ancestry limit exceeded".into(),
                            ));
                        }
                        let mut directory =
                            state.directory(id)?.ok_or(api::Error::DirectResnapshot)?;
                        for (total, value) in [
                            (&mut directory.apparent, known(group.bytes.apparent)),
                            (&mut directory.allocated, known(group.bytes.allocated)),
                        ] {
                            if let Some(value) = value {
                                *total = Some(
                                    total
                                        .unwrap_or(0)
                                        .checked_add(value)
                                        .ok_or(api::Error::DirectResnapshot)?,
                                );
                            }
                        }
                        next = directory.parent;
                        state.put_directory(id, directory)?;
                    }
                }
            }
            stage
                .lock()
                .map_err(|_| api::Error::DirectResnapshot)?
                .mark_hardlinks_settled(&charges)?;
            state.complete = charges.len() < limit;
            Ok(state.complete)
        })();
        if result.is_err() {
            state.valid = false;
            state.clear_directories();
            state.settling = false;
            state.stage = None;
            state.epoch = state.epoch.saturating_add(1);
        }
        state.version = state.version.saturating_add(1);
        result
    }

    fn invalidate(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.valid = false;
        state.clear_directories();
        state.settling = false;
        state.complete = false;
        state.stage = None;
        state.version = state.version.saturating_add(1);
        state.epoch = state.epoch.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::direct::mft::{DirectContinuity, LinkIdentity, ObservedLink};
    use std::time::SystemTime;

    fn item(id: u64, parent: u64, kind: EntryKind, links: Option<u64>, size: u64) -> IndexedEntry {
        let path = std::env::temp_dir().join(format!("direct-total-{id}"));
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
                links,
                bytes: ByteSizes {
                    apparent: Bytes::Known(size),
                    allocated: Bytes::Known(size),
                },
                observed_at: SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed()
    }

    #[test]
    fn projection_retains_descendant_ages_without_loading_the_files() {
        use std::time::Duration;
        let root = std::env::temp_dir();
        let handle = api::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            instance: "generation-a".into(),
            id: EntryId(1),
            continuity: DirectContinuity::Observed,
        };
        let totals = DirectReadTotals::with_hardlink_settlement(&handle);
        totals.begin(&handle).unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let stage = Arc::new(Mutex::new(
            crate::api::direct::traversal_stage::DirectTraversalStage::new(
                handle.id,
                &root,
                protected.path(),
            )
            .unwrap(),
        ));
        totals.attach_stage(stage.clone()).unwrap();
        let now = SystemTime::now();
        let earlier = now - Duration::from_secs(10);
        let newest = now - Duration::from_secs(5);
        let mut directory = item(2, 1, EntryKind::Directory, Some(1), 0);
        directory.entry.created_at = Some(earlier);
        let mut file = item(3, 2, EntryKind::File, Some(1), 9);
        file.entry.modified_at = Some(newest);
        file.entry.created_at = Some(newest);
        stage
            .lock()
            .unwrap()
            .append(handle.id, &[directory.clone()], 0)
            .unwrap();
        stage
            .lock()
            .unwrap()
            .append(directory.entry.id, &[file.clone()], 0)
            .unwrap();
        totals.page(&[directory.clone(), file.clone()]).unwrap();
        assert!(totals.finish_batch(256).unwrap());
        let generation = totals.settled_generation().unwrap();
        let single_directory = totals
            .project_settled_entry(&directory, generation, &|| false)
            .unwrap();
        assert_eq!(
            single_directory.entry.subtree_bytes.apparent,
            Bytes::Partial(9)
        );
        assert_eq!(single_directory.newest_file_mtime, Some(newest));
        let mut changed_directory = directory.clone();
        changed_directory.entry.created_at = None;
        assert!(matches!(
            totals.project_settled_entry(&changed_directory, generation, &|| false),
            Err(api::Error::DirectResnapshot)
        ));
        let single_file = totals
            .project_settled_entry(&file, generation, &|| false)
            .unwrap();
        assert_eq!(single_file.entry.subtree_bytes.apparent, Bytes::Partial(9));
        let mut changed_file = file.clone();
        changed_file.entry.observed_bytes.apparent = Bytes::Partial(10);
        assert!(matches!(
            totals.project_settled_entry(&changed_file, generation, &|| false),
            Err(api::Error::DirectResnapshot)
        ));
        let mut changed_links = file.clone();
        changed_links.links = Some(2);
        assert!(matches!(
            totals.project_settled_entry(&changed_links, generation, &|| false),
            Err(api::Error::DirectResnapshot)
        ));
        let mut falsely_complete = file.clone();
        falsely_complete.direct_coverage = Coverage::Complete;
        assert!(matches!(
            totals.project_settled_entry(&falsely_complete, generation, &|| false),
            Err(api::Error::DirectResnapshot)
        ));
        assert!(matches!(
            totals.project_settled_entry(&file, generation, &|| true),
            Err(api::Error::Cancelled)
        ));
        let mut root_entry = item(1, 1, EntryKind::Directory, None, 0).entry;
        root_entry.parent = None;
        root_entry.path = root;
        let page = Snapshot::new(
            EntryId(1),
            [root_entry, directory.entry.clone()],
            crate::snapshot::SnapshotTimes {
                started_at: now,
                finished_at: now,
                reference_at: now,
            },
            crate::snapshot::ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();
        let (projected, _) = totals.project(&page).unwrap();
        assert_eq!(
            projected.indexed_age(EntryId(1)).unwrap().modified,
            Some(newest)
        );
        assert_eq!(
            projected.indexed_age(EntryId(1)).unwrap().created,
            Some(earlier)
        );
        assert_eq!(
            projected.indexed_age(EntryId(2)).unwrap().created,
            Some(newest)
        );
        let age = crate::map::TileDetails::for_entry(&projected, EntryId(2))
            .unwrap()
            .age;
        assert_eq!(age.age.timestamp, Some(newest));
        assert!(age.incomplete_scan);

        let mut future = item(4, 2, EntryKind::File, Some(1), 1);
        future.entry.modified_at = Some(SystemTime::now() + Duration::from_secs(60));
        future.entry.created_at = Some(now);
        totals.begin(&handle).unwrap();
        assert!(matches!(
            totals.project_settled_entry(&directory, generation, &|| false),
            Err(api::Error::DirectResnapshot)
        ));
        let stage = Arc::new(Mutex::new(
            crate::api::direct::traversal_stage::DirectTraversalStage::new(
                handle.id,
                &handle.root,
                protected.path(),
            )
            .unwrap(),
        ));
        totals.attach_stage(stage.clone()).unwrap();
        let mut directory = item(2, 1, EntryKind::Directory, Some(1), 0);
        directory.entry.created_at = Some(earlier);
        stage
            .lock()
            .unwrap()
            .append(handle.id, &[directory.clone()], 0)
            .unwrap();
        stage
            .lock()
            .unwrap()
            .append(directory.entry.id, &[future.clone()], 0)
            .unwrap();
        totals.page(&[directory, future]).unwrap();
        assert!(totals.finish_batch(256).unwrap());
        let (partial, _) = totals.project(&page).unwrap();
        assert!(partial.indexed_age(EntryId(1)).is_none());
        assert!(partial.indexed_age(EntryId(2)).is_none());
        totals.invalidate();
        assert!(
            totals
                .project(&page)
                .unwrap()
                .0
                .indexed_age(EntryId(1))
                .is_none()
        );
    }

    #[test]
    fn directory_totals_survive_cache_eviction_and_updates() {
        let root = std::env::temp_dir();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let stage = crate::api::direct::traversal_stage::DirectTraversalStage::new(
            EntryId(1),
            &root,
            protected.path(),
        )
        .unwrap();
        let mut state = State {
            stage: Some(Arc::new(Mutex::new(stage))),
            ..State::default()
        };
        for id in 0..(MAX_CACHED_DIRECTORIES as u64 + 20) {
            let mut directory = Directory::new(
                None,
                Some(ObjectId {
                    volume: 4,
                    file: u128::from(id),
                }),
            );
            directory.apparent = Some(id);
            state.put_directory(EntryId(id), directory).unwrap();
        }
        assert_eq!(state.directories.len(), MAX_CACHED_DIRECTORIES);
        for id in 0..(MAX_CACHED_DIRECTORIES as u64 + 20) {
            assert_eq!(
                state.directory(EntryId(id)).unwrap().unwrap().apparent,
                Some(id)
            );
            assert_eq!(
                state.directory(EntryId(id)).unwrap().unwrap().object,
                Some(ObjectId {
                    volume: 4,
                    file: u128::from(id)
                })
            );
        }
        let evicted = (0..(MAX_CACHED_DIRECTORIES as u64 + 20))
            .find(|id| !state.directories.contains_key(&EntryId(*id)))
            .unwrap();
        let mut directory = state.directory(EntryId(evicted)).unwrap().unwrap();
        directory.apparent = Some(123456);
        state.put_directory(EntryId(evicted), directory).unwrap();
        assert_eq!(
            state.directory(EntryId(evicted)).unwrap().unwrap().apparent,
            Some(123456)
        );
    }

    #[test]
    fn directory_cache_keeps_recent_ancestors_resident() {
        let root = std::env::temp_dir();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let stage = crate::api::direct::traversal_stage::DirectTraversalStage::new(
            EntryId(1),
            &root,
            protected.path(),
        )
        .unwrap();
        let mut state = State {
            stage: Some(Arc::new(Mutex::new(stage))),
            ..State::default()
        };
        for id in 0..MAX_CACHED_DIRECTORIES as u64 {
            state
                .put_directory(EntryId(id), Directory::new(None, None))
                .unwrap();
        }
        state.directory(EntryId(0)).unwrap().unwrap();
        state
            .put_directory(
                EntryId(MAX_CACHED_DIRECTORIES as u64),
                Directory::new(None, None),
            )
            .unwrap();
        assert!(state.directories.contains_key(&EntryId(0)));
        assert!(!state.directories.contains_key(&EntryId(1)));
        assert!(state.directory(EntryId(1)).unwrap().is_some());
        assert_eq!(state.access_order.len(), MAX_CACHED_DIRECTORIES);
        assert_eq!(state.access_index.len(), MAX_CACHED_DIRECTORIES);
    }

    #[test]
    fn traversal_updates_an_evicted_directory_and_projects_its_total() {
        let root = std::env::temp_dir();
        let handle = api::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            instance: "generation-a".into(),
            id: EntryId(1),
            continuity: DirectContinuity::Observed,
        };
        let totals = DirectReadTotals::with_hardlink_settlement(&handle);
        totals.begin(&handle).unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let stage = Arc::new(Mutex::new(
            crate::api::direct::traversal_stage::DirectTraversalStage::new(
                handle.id,
                &root,
                protected.path(),
            )
            .unwrap(),
        ));
        totals.attach_stage(stage.clone()).unwrap();
        let directories: Vec<_> = (2..MAX_CACHED_DIRECTORIES as u64 + 12)
            .map(|id| item(id, 1, EntryKind::Directory, Some(1), 0))
            .collect();
        for (index, page) in directories.chunks(256).enumerate() {
            stage
                .lock()
                .unwrap()
                .append(handle.id, page, index * 256)
                .unwrap();
            totals.page(page).unwrap();
        }
        let evicted = {
            let state = totals.state.lock().unwrap();
            directories
                .iter()
                .find(|directory| !state.directories.contains_key(&directory.entry.id))
                .unwrap()
                .clone()
        };
        let mut file = item(
            MAX_CACHED_DIRECTORIES as u64 + 100,
            evicted.entry.id.0,
            EntryKind::File,
            Some(1),
            9,
        );
        file.entry.path = evicted.entry.path.join("child");
        stage
            .lock()
            .unwrap()
            .append(evicted.entry.id, &[file.clone()], 0)
            .unwrap();
        totals.page(&[file.clone()]).unwrap();
        assert!(totals.finish_batch(256).unwrap());
        let mut root_entry = item(1, 1, EntryKind::Directory, None, 0).entry;
        root_entry.parent = None;
        root_entry.path = root;
        let page = Snapshot::new(
            EntryId(1),
            [root_entry, evicted.entry, file.entry],
            crate::snapshot::SnapshotTimes {
                started_at: SystemTime::UNIX_EPOCH,
                finished_at: SystemTime::UNIX_EPOCH,
                reference_at: SystemTime::UNIX_EPOCH,
            },
            crate::snapshot::ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();
        let (projected, _) = totals.project(&page).unwrap();
        assert_eq!(projected.root().subtree_bytes.apparent, Bytes::Partial(9));
        assert_eq!(
            projected
                .entries()
                .find(|entry| entry.parent == Some(EntryId(1)))
                .unwrap()
                .subtree_bytes
                .apparent,
            Bytes::Partial(9)
        );
    }

    #[test]
    fn partial_totals_grow_without_charging_unresolved_hard_links_and_reset_on_retry() {
        let handle = api::DirectDirectoryHandle {
            root: std::env::temp_dir(),
            path: std::env::temp_dir(),
            instance: "generation-a".into(),
            id: EntryId(1),
            continuity: DirectContinuity::Observed,
        };
        let totals = DirectReadTotals::new(&handle);
        totals.begin(&handle).unwrap();
        totals
            .page(&[item(2, 1, EntryKind::Directory, Some(1), 0)])
            .unwrap();
        let before = totals.version();
        totals
            .page(&[
                item(3, 2, EntryKind::File, Some(1), 3),
                item(4, 2, EntryKind::File, Some(2), 100),
            ])
            .unwrap();
        assert!(totals.version() > before);
        {
            let state = totals.state.lock().unwrap();
            for id in [EntryId(1), EntryId(2)] {
                let directory = state.directories.get(&id).unwrap();
                assert_eq!(directory.counts.files, 2);
                assert_eq!(directory.apparent, Some(3));
                assert_eq!(directory.allocated, Some(3));
            }
            assert_eq!(state.directories[&EntryId(1)].counts.directories, 1);
        }
        let mut root = item(1, 1, EntryKind::Directory, None, 0).entry;
        root.parent = None;
        root.path = handle.path.clone();
        let directory = item(2, 1, EntryKind::Directory, Some(1), 0).entry;
        let page = Snapshot::new(
            EntryId(1),
            [root, directory],
            crate::snapshot::SnapshotTimes {
                started_at: SystemTime::UNIX_EPOCH,
                finished_at: SystemTime::UNIX_EPOCH,
                reference_at: SystemTime::UNIX_EPOCH,
            },
            crate::snapshot::ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();
        let (partial, epoch) = totals.project(&page).unwrap();
        assert_eq!(partial.root().subtree_bytes.apparent, Bytes::Partial(3));
        assert_eq!(
            partial.entry(EntryId(2)).unwrap().subtree_bytes.apparent,
            Bytes::Partial(3)
        );
        totals.invalidate();
        assert!(!totals.state.lock().unwrap().valid);
        assert_ne!(totals.epoch(), epoch);
        assert_eq!(
            totals
                .project(&partial)
                .unwrap()
                .0
                .root()
                .subtree_bytes
                .apparent,
            Bytes::Unknown
        );
        totals.begin(&handle).unwrap();
        let state = totals.state.lock().unwrap();
        assert_eq!(state.directories.len(), 1);
        assert_eq!(state.directories[&EntryId(1)].apparent, None);
        drop(state);
        let mut other = handle.clone();
        other.instance = "generation-b".into();
        assert!(matches!(
            totals.begin(&other),
            Err(api::Error::DirectResnapshot)
        ));
    }

    #[test]
    fn overflow_discards_the_entire_partial_attempt() {
        let handle = api::DirectDirectoryHandle {
            root: std::env::temp_dir(),
            path: std::env::temp_dir(),
            instance: "generation-a".into(),
            id: EntryId(1),
            continuity: DirectContinuity::Observed,
        };
        let totals = DirectReadTotals::new(&handle);
        totals.begin(&handle).unwrap();
        totals
            .page(&[item(2, 1, EntryKind::File, Some(1), u64::MAX)])
            .unwrap();
        assert!(
            totals
                .page(&[item(3, 1, EntryKind::File, Some(1), 1)])
                .is_err()
        );
        let state = totals.state.lock().unwrap();
        assert!(!state.valid);
        assert!(state.directories.is_empty());
    }

    #[test]
    fn settlement_attributes_hardlinks_once_to_lexical_owner() {
        let root = std::env::temp_dir();
        let handle = api::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            instance: "generation-a".into(),
            id: EntryId(1),
            continuity: DirectContinuity::Observed,
        };
        let totals = DirectReadTotals::with_hardlink_settlement(&handle);
        totals.begin(&handle).unwrap();
        let mut late_dir = item(2, 1, EntryKind::Directory, Some(1), 0);
        late_dir.entry.path = root.join("z");
        let mut early_dir = item(3, 1, EntryKind::Directory, Some(1), 0);
        early_dir.entry.path = root.join("a");
        let object = ObjectId {
            volume: 1,
            file: 42,
        };
        let mut late = item(4, 2, EntryKind::File, Some(2), 7);
        late.entry.path = root.join("z/file");
        late.entry.object = Some(object);
        let mut early = item(5, 3, EntryKind::File, Some(2), 7);
        early.entry.path = root.join("a/file");
        early.entry.object = Some(object);
        let mut other = item(6, 2, EntryKind::File, Some(2), 5);
        other.entry.path = root.join("z/other");
        other.entry.object = Some(ObjectId {
            volume: 1,
            file: 43,
        });
        let mut root_entry = item(1, 1, EntryKind::Directory, None, 0).entry;
        root_entry.parent = None;
        root_entry.path = root.clone();
        let page = Snapshot::new(
            EntryId(1),
            [
                root_entry,
                late_dir.entry.clone(),
                early_dir.entry.clone(),
                late.entry.clone(),
                early.entry.clone(),
                other.entry.clone(),
            ],
            crate::snapshot::SnapshotTimes {
                started_at: SystemTime::UNIX_EPOCH,
                finished_at: SystemTime::UNIX_EPOCH,
                reference_at: SystemTime::UNIX_EPOCH,
            },
            crate::snapshot::ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let mut stage = crate::api::direct::traversal_stage::DirectTraversalStage::new(
            EntryId(1),
            &root,
            protected.path(),
        )
        .unwrap();
        stage
            .append(EntryId(1), &[late_dir.clone(), early_dir.clone()], 1)
            .unwrap();
        stage
            .append(EntryId(2), &[late.clone(), other.clone()], 3)
            .unwrap();
        stage.append(EntryId(3), &[early.clone()], 5).unwrap();
        totals.attach_stage(Arc::new(Mutex::new(stage))).unwrap();
        totals
            .page(&[late_dir, early_dir, late, early, other])
            .unwrap();
        assert_eq!(
            totals.state.lock().unwrap().directories[&EntryId(1)].apparent,
            None
        );
        assert!(!totals.finish_batch(1).unwrap());
        assert!(!totals.finish_batch(1).unwrap());
        assert!(totals.finish_batch(1).unwrap());
        let state = totals.state.lock().unwrap();
        assert_eq!(state.directories[&EntryId(1)].apparent, Some(12));
        assert_eq!(state.directories[&EntryId(2)].apparent, Some(5));
        assert_eq!(state.directories[&EntryId(3)].apparent, Some(7));
        assert_eq!(state.directories[&EntryId(1)].counts.files, 3);
        assert!(state.complete);
        drop(state);
        let (projected, _) = totals.project(&page).unwrap();
        assert_eq!(
            projected.entry(EntryId(4)).unwrap().subtree_bytes.apparent,
            Bytes::Unknown
        );
        assert_eq!(
            projected.entry(EntryId(5)).unwrap().subtree_bytes.apparent,
            Bytes::Partial(7)
        );
        assert_eq!(
            projected.entry(EntryId(6)).unwrap().subtree_bytes.apparent,
            Bytes::Partial(5)
        );
        assert!(totals.finish_batch(1).unwrap());
        totals.invalidate();
        drop(totals);
        drop(protected);
    }

    #[test]
    fn conflicting_hardlink_observations_invalidate_the_attempt() {
        let root = std::env::temp_dir();
        let handle = api::DirectDirectoryHandle {
            root: root.clone(),
            path: root,
            instance: "generation-a".into(),
            id: EntryId(1),
            continuity: DirectContinuity::Observed,
        };
        let totals = DirectReadTotals::with_hardlink_settlement(&handle);
        totals.begin(&handle).unwrap();
        let mut first = item(2, 1, EntryKind::File, Some(2), 7);
        first.entry.object = Some(ObjectId {
            volume: 1,
            file: 42,
        });
        let mut second = item(3, 1, EntryKind::File, Some(2), 8);
        second.entry.object = first.entry.object;
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let mut stage = crate::api::direct::traversal_stage::DirectTraversalStage::new(
            handle.id,
            &handle.root,
            protected.path(),
        )
        .unwrap();
        assert!(matches!(
            stage.append(handle.id, &[first, second], 0),
            Err(api::Error::DirectResnapshot)
        ));
        totals.invalidate();
        assert!(!totals.state.lock().unwrap().valid);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with sample/hello.txt and sample/sub/hardlink.txt"]
    fn snapshot_free_view_attributes_real_ntfs_image_hardlinks() {
        use crate::api::{
            self, Refresh, RefreshReply,
            direct::{
                self,
                mft::{
                    Checkpoint, DirectoryNode, Guarded, MemoryFrontier, QuerySession, Raw,
                    VerifiedObservation, WithMetadata,
                },
            },
            source::{DirectMftPageSource, IncrementalDirectorySource},
        };
        use crate::scan::ntfs::index::DirectoryIndex;
        use std::{io, ops::ControlFlow, path::Path};

        struct NoRefresh;
        impl Refresh for NoRefresh {
            fn roots(&self) -> Vec<PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                panic!("a read-only view requested refresh")
            }
        }

        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let stage = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRefresh)).unwrap();
        let worker_root = root.clone();
        let (sender, worker) = direct::mft::spawn_direct_worker(4, move |requests| {
            let volume = ntfs_mft::Volume::from_device_path(&image).map_err(io::Error::other)?;
            let mft = volume.raw_mft().map_err(io::Error::other)?;
            let mut directory_index = DirectoryIndex::new(std::fs::File::open(&image)?)?;
            let volume_root = directory_index.root_reference()?;
            let mut sample = None;
            directory_index.visit_children(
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
            )?;
            let reference = sample.ok_or_else(|| io::Error::other("sample directory missing"))?;
            let metadata = VerifiedObservation::new(&mft, directory_index, 0, || Ok(()))?;
            // The unmounted fixture is immutable during this test; this is not
            // evidence of continuity on a live volume.
            let checkpoint = Checkpoint {
                instance: [1; 16],
                volume: [2; 16],
                journal: 1,
                generation: 1,
                continuity: DirectContinuity::Observed,
            };
            let guarded = Guarded::new(
                Raw(&mft),
                || Ok(checkpoint.clone()),
                |_, path: &Path| {
                    if path.starts_with(&worker_root) {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::PermissionDenied.into())
                    }
                },
            );
            let source = WithMetadata::new(
                guarded,
                |parent: &Path, link: &direct::mft::LinkIdentity| metadata.read(parent, link),
                |_, path: &Path| {
                    if path.starts_with(&worker_root) {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::PermissionDenied.into())
                    }
                },
            );
            let mut query = QuerySession::new(
                source,
                DirectoryNode {
                    reference,
                    id: 1,
                    path: worker_root.clone(),
                },
                MemoryFrontier::new(128)?,
                128,
            )?;
            direct::mft::serve_direct_requests(&mut query, requests);
            Ok(())
        })
        .unwrap();
        sender.mark_test_observed();
        let service = sender.clone();
        api.attach_direct(root.clone(), sender).unwrap();
        let client = api::Client::in_process(api.clone())
            .with_direct_stage_directory(stage.path().to_owned());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            while service.scan_next(4096, 64).await.unwrap().is_some() {}
            let service_page = service.page(1, None, 4096, 64).await.unwrap();
            let service_hello = service_page
                .entries
                .iter()
                .find(|entry| entry.entry.path.ends_with("hello.txt"))
                .unwrap();
            assert_eq!(
                service_hello.entry.subtree_bytes.apparent,
                Bytes::Partial(5)
            );
            let service_sub = service_page
                .entries
                .iter()
                .find(|entry| entry.entry.path.ends_with("sub"))
                .unwrap();
            assert_eq!(service_sub.entry.subtree_bytes.apparent, Bytes::Unknown);
            let service_child = service
                .page(service_sub.entry.id.0, None, 4096, 64)
                .await
                .unwrap();
            let service_alias = service_child
                .entries
                .iter()
                .find(|entry| entry.entry.path.ends_with("hardlink.txt"))
                .unwrap();
            assert_eq!(service_alias.entry.object, service_hello.entry.object);
            assert_eq!(service_alias.entry.subtree_bytes.apparent, Bytes::Unknown);
            let handle = client
                .resolve_direct_mft_directory(&root, 128)
                .await
                .unwrap()
                .unwrap();
            let totals = DirectReadTotals::with_hardlink_settlement(&handle);
            let tracker =
                crate::loading::LoadingTracker::new(crate::loading::LoadingKind::LocalMftDirectory);
            crate::api::direct::snapshot::visit_existing_observed(
                &client, &root, &tracker, &totals,
            )
            .await
            .unwrap();
            let mut page = DirectMftPageSource::new(client.clone(), handle, 128).unwrap();
            let root_page = page
                .next_snapshot()
                .await
                .unwrap()
                .unwrap()
                .snapshot
                .unwrap();
            let (root_view, _) = totals.project(&root_page).unwrap();
            assert_eq!(root_view.root().subtree_bytes.apparent, Bytes::Partial(5));
            assert_eq!(root_view.root().descendants.files, 2);
            let hello = root_view
                .entries()
                .find(|entry| entry.path.ends_with("hello.txt"))
                .unwrap();
            assert_eq!(hello.subtree_bytes.apparent, Bytes::Partial(5));
            use crate::map::{
                CellRect, Glyphs, LayoutRequest, MapLayout, TerminalFrame, TerminalMetrics,
                TerminalText, TerminalViewport, TileId,
            };
            use crate::snapshot::ByteMetric;
            let metrics = TerminalMetrics::default();
            let layout = metrics
                .treemap()
                .layout(
                    &root_view,
                    LayoutRequest {
                        root: root_view.root().id,
                        metric: ByteMetric::Apparent,
                        bounds: metrics.bounds(40, 12),
                    },
                )
                .unwrap();
            assert!(
                layout
                    .tiles
                    .iter()
                    .any(|tile| tile.id == TileId::Entry(hello.id))
            );
            let clip = CellRect {
                left: 0,
                top: 0,
                right: 40,
                bottom: 12,
            };
            let frame = TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip));
            let text = TerminalText {
                glyphs: Glyphs::Ascii,
            }
            .render(&root_view, &layout, &frame, clip, ByteMetric::Apparent);
            assert!(text.contains("hello.txt"), "{text}");
            let sub = root_view
                .entries()
                .find(|entry| entry.path.ends_with("sub"))
                .unwrap();
            assert_eq!(sub.subtree_bytes.apparent, Bytes::Unknown);
            let mut sub_page = page.navigate_to(sub.id).unwrap().unwrap();
            let sub_snapshot = sub_page
                .next_snapshot()
                .await
                .unwrap()
                .unwrap()
                .snapshot
                .unwrap();
            let (sub_view, _) = totals.project(&sub_snapshot).unwrap();
            let alias = sub_view
                .entries()
                .find(|entry| entry.path.ends_with("hardlink.txt"))
                .unwrap();
            assert_eq!(alias.object, hello.object);
            assert_eq!(alias.subtree_bytes.apparent, Bytes::Unknown);
            totals.invalidate();
            assert!(std::fs::read_dir(stage.path()).unwrap().next().is_none());
        });
        let paged = crate::tui::local_scan::LocalScanFeed::start_direct_source_with_limits(
            client.clone(),
            root.clone(),
            false,
            true,
            Some((1, 1)),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let (hello_id, sub_id) = loop {
            let state = paged.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if !state.active
                && paged.has_remote_page()
                && let Some(snapshot) = state.snapshot
                && let Some(focus) = paged.take_handoff_focus(&snapshot)
            {
                assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(5));
                assert_eq!(focus, snapshot.root().id);
                let hello = snapshot
                    .entries()
                    .find(|entry| entry.path.ends_with("hello.txt"))
                    .unwrap();
                let sub = snapshot
                    .entries()
                    .find(|entry| entry.path.ends_with("sub"))
                    .unwrap();
                assert_eq!(hello.subtree_bytes.apparent, Bytes::Partial(5));
                break (hello.object, sub.id);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "real image did not switch to paged view"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        paged.browse_remote_directory(Some(sub_id));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        loop {
            let state = paged.view.borrow().clone();
            assert!(state.problem.is_none(), "{:?}", state.problem);
            if paged.has_remote_page()
                && let Some(snapshot) = state.snapshot
                && let Some(alias) = snapshot
                    .entries()
                    .find(|entry| entry.path.ends_with("hardlink.txt"))
            {
                assert_eq!(alias.object, hello_id);
                assert_eq!(alias.subtree_bytes.apparent, Bytes::Unknown);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "real image child page did not load"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(paged);
        api.detach_direct(&root).unwrap();
        worker.join().unwrap().unwrap();
    }
}
