//! Bounded lower bounds for a read-only, parent-first direct MFT traversal.
use std::{collections::HashMap, path::PathBuf, sync::Mutex};

use crate::{
    api::{self, direct_snapshot::DirectReadObserver},
    index::IndexedEntry,
    snapshot::{ByteSizes, Bytes, Counts, EntryId, EntryKind, ObjectId, Snapshot},
};

const MAX_DIRECTORIES: usize = 1_000_000;
const MAX_DEPTH: usize = 4096;

#[derive(Clone, Copy)]
struct Directory {
    parent: Option<EntryId>,
    object: Option<ObjectId>,
    counts: Counts,
    apparent: Option<u64>,
    allocated: Option<u64>,
}

impl Directory {
    fn new(parent: Option<EntryId>, object: Option<ObjectId>) -> Self {
        Self {
            parent,
            object,
            counts: Counts::default(),
            apparent: None,
            allocated: None,
        }
    }
}

#[derive(Default)]
struct State {
    version: u64,
    epoch: u64,
    valid: bool,
    directories: HashMap<EntryId, Directory>,
}

/// The source instance is fixed for the lifetime of this view. Resnapshot
/// attempts clear the accumulated state before accepting another page.
pub(super) struct DirectReadTotals {
    instance: String,
    root: EntryId,
    path: PathBuf,
    state: Mutex<State>,
}

impl DirectReadTotals {
    pub fn new(handle: &api::DirectDirectoryHandle) -> Self {
        Self {
            instance: handle.instance.clone(),
            root: handle.id,
            path: handle.path.clone(),
            state: Mutex::new(State::default()),
        }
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
    pub fn project(&self, page: &Snapshot) -> Result<(Snapshot, u64), api::Error> {
        if page.root().id != self.root || page.root().path != self.path {
            return Err(api::Error::DirectResnapshot);
        }
        let state = self
            .state
            .lock()
            .map_err(|_| api::Error::DirectResnapshot)?;
        let mut entries = Vec::new();
        for item in page.entries() {
            let mut entry = item.clone();
            if item.kind == EntryKind::Directory {
                let directory = state
                    .valid
                    .then(|| state.directories.get(&item.id))
                    .flatten();
                if let Some(directory) = directory {
                    if directory.parent != item.parent || directory.object != item.object {
                        return Err(api::Error::DirectResnapshot);
                    }
                    entry.descendants = directory.counts;
                    entry.subtree_bytes = ByteSizes {
                        apparent: directory.apparent.map_or(Bytes::Unknown, Bytes::Partial),
                        allocated: directory.allocated.map_or(Bytes::Unknown, Bytes::Partial),
                    };
                } else {
                    entry.descendants = Counts::default();
                    entry.subtree_bytes = ByteSizes {
                        apparent: Bytes::Unknown,
                        allocated: Bytes::Unknown,
                    };
                }
            }
            entries.push(entry);
        }
        let epoch = state.epoch;
        drop(state);
        Snapshot::new(
            page.root().id,
            entries,
            page.times(),
            page.attribution(),
            page.issues().to_vec(),
        )
        .map(|snapshot| (snapshot, epoch))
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
        state.directories.clear();
        state
            .directories
            .insert(self.root, Directory::new(None, None));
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
            if !state.valid {
                return Err(api::Error::DirectResnapshot);
            }
            for indexed in entries {
                let entry = &indexed.entry;
                let parent = entry.parent.ok_or(api::Error::DirectResnapshot)?;
                let directory = entry.kind == EntryKind::Directory;
                let file = entry.kind == EntryKind::File;
                if directory
                    && (state.directories.len() >= MAX_DIRECTORIES
                        || state.directories.contains_key(&entry.id))
                {
                    return Err(api::Error::Protocol(
                        "partial MFT directory limit or duplicate ID".into(),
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
                let mut depth = 0;
                while let Some(id) = next {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        return Err(api::Error::Protocol(
                            "partial MFT ancestry limit exceeded".into(),
                        ));
                    }
                    let node = state
                        .directories
                        .get_mut(&id)
                        .ok_or(api::Error::DirectResnapshot)?;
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
                }
                if directory {
                    state
                        .directories
                        .insert(entry.id, Directory::new(Some(parent), entry.object));
                }
            }
            Ok(())
        })();
        if apply.is_err() {
            state.valid = false;
            state.directories.clear();
            state.epoch = state.epoch.saturating_add(1);
        }
        state.version = state.version.saturating_add(1);
        apply
    }

    fn invalidate(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.valid = false;
        state.directories.clear();
        state.version = state.version.saturating_add(1);
        state.epoch = state.epoch.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::direct_mft::{DirectContinuity, LinkIdentity, ObservedLink};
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
}
