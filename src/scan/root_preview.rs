//! Bounded, conservative root projection when disk staging is inside a scan.
use super::{Observation, ScanEvent};
use crate::snapshot::{
    ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind, ObjectId,
    ScanIssue, Snapshot, SnapshotTimes,
};
use std::{collections::HashMap, io, path::PathBuf, time::SystemTime};

const CHILD_LIMIT: usize = crate::api::MAX_QUERY_PAGE as usize;
const OBJECT_LIMIT: usize = 250_000;
const OWNER_PATH_BYTES_LIMIT: usize = 64 * 1024 * 1024;
const BLOCKED_LIMIT: usize = 64;
const BLOCKED_PATH_BYTES_LIMIT: usize = 1024 * 1024;
pub const PARTIAL_MESSAGE: &str =
    "Preview omits unavailable, unknown-identity or over-budget file sizes";

struct Owner {
    path: PathBuf,
    child: Option<usize>,
    bytes: ByteSizes,
    path_cost: usize,
}

#[derive(Default)]
struct Totals {
    apparent: u128,
    allocated: u128,
    apparent_count: usize,
    allocated_count: usize,
}

pub(super) struct RootPreview {
    root: PathBuf,
    started: SystemTime,
    entry: Option<Entry>,
    children: Vec<Entry>,
    root_age: crate::snapshot::IndexedAge,
    child_ages: Vec<crate::snapshot::IndexedAge>,
    ages_valid: bool,
    by_path: HashMap<PathBuf, usize>,
    owners: HashMap<ObjectId, Option<Owner>>,
    owner_path_bytes: usize,
    owner_path_limit: usize,
    root_totals: Totals,
    child_totals: Vec<Totals>,
    child_limit: usize,
    object_limit: usize,
    blocked: Vec<PathBuf>,
    blocked_path_bytes: usize,
    limited: bool,
    omitted: bool,
    valid: bool,
}

impl RootPreview {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            started: SystemTime::now(),
            entry: None,
            children: Vec::new(),
            root_age: empty_age(),
            child_ages: Vec::new(),
            ages_valid: true,
            by_path: HashMap::new(),
            owners: HashMap::new(),
            owner_path_bytes: 0,
            owner_path_limit: OWNER_PATH_BYTES_LIMIT,
            root_totals: Totals::default(),
            child_totals: Vec::new(),
            child_limit: CHILD_LIMIT,
            object_limit: OBJECT_LIMIT,
            blocked: Vec::new(),
            blocked_path_bytes: 0,
            limited: false,
            omitted: false,
            valid: true,
        }
    }

    /// Returns false when previously published data must be discarded.
    pub(super) fn accept(&mut self, event: ScanEvent<'_>) -> io::Result<bool> {
        if !self.valid {
            return Ok(false);
        }
        match event {
            ScanEvent::DirectoryFinished {
                coverage: Coverage::Unobserved,
                path,
            } => self.block_unavailable(path)?,
            ScanEvent::Issue(issue)
                if matches!(
                    issue.kind,
                    io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                ) =>
            {
                self.block_unavailable(&issue.path)?
            }
            ScanEvent::Observed(observation) => self.observe(observation)?,
            _ => {}
        }
        Ok(self.valid)
    }

    fn block_unavailable(&mut self, path: &std::path::Path) -> io::Result<()> {
        if path == self.root {
            self.valid = false;
            return Ok(());
        }
        if self.blocked.iter().any(|blocked| path.starts_with(blocked)) {
            return Ok(());
        }
        let cost = path.as_os_str().len().saturating_mul(4);
        if self.blocked.len() == BLOCKED_LIMIT
            || cost > BLOCKED_PATH_BYTES_LIMIT.saturating_sub(self.blocked_path_bytes)
        {
            self.valid = false;
            return Ok(());
        }
        self.forget_unobserved(path)?;
        self.blocked.push(path.to_owned());
        self.blocked_path_bytes += cost;
        Ok(())
    }

    fn observe(&mut self, observation: &Observation) -> io::Result<()> {
        if self
            .blocked
            .iter()
            .any(|blocked| observation.path.starts_with(blocked))
        {
            return Ok(());
        }
        if observation.path == self.root {
            match &self.entry {
                Some(prior)
                    if prior.kind != observation.kind || prior.object != observation.object =>
                {
                    self.valid = false
                }
                None => self.entry = Some(make_entry(observation, EntryId(1), None)),
                _ => {}
            }
            return Ok(());
        }
        let relative = observation
            .path
            .strip_prefix(&self.root)
            .map_err(|_| io::Error::other("scan observation is outside its root"))?;
        let Some(std::path::Component::Normal(first)) = relative.components().next() else {
            return Err(io::Error::other("invalid scan observation path"));
        };
        if relative
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(io::Error::other("invalid scan observation path"));
        }
        let child_path = self.root.join(first);
        let direct = observation.path == child_path;
        if direct && !self.by_path.contains_key(&child_path) {
            if self.children.len() == self.child_limit {
                self.limited = true;
            } else {
                let index = self.children.len();
                self.children.push(make_entry(
                    observation,
                    EntryId(index as u64 + 2),
                    Some(EntryId(1)),
                ));
                self.child_ages.push(empty_age());
                self.child_totals.push(Totals::default());
                self.by_path.insert(child_path.clone(), index);
            }
        }
        if direct && let Some(index) = self.by_path.get(&child_path) {
            let prior = &self.children[*index];
            if prior.kind != observation.kind || prior.object != observation.object {
                self.valid = false;
                return Ok(());
            }
        }
        let Some(root) = self.entry.as_mut() else {
            return Err(io::Error::other("scan observation arrived before its root"));
        };
        if observation.kind == EntryKind::Directory {
            root.descendants.directories = root.descendants.directories.saturating_add(1);
            if !direct && let Some(index) = self.by_path.get(&child_path) {
                let child = &mut self.children[*index];
                child.descendants.directories = child.descendants.directories.saturating_add(1);
            }
            return Ok(());
        }
        if observation.kind != EntryKind::File {
            return Ok(());
        }
        root.descendants.files = root.descendants.files.saturating_add(1);
        let child = self.by_path.get(&child_path).copied();
        if self.ages_valid {
            update_age(&mut self.root_age, observation, self.started);
        }
        if !direct && let Some(index) = child {
            self.children[index].descendants.files =
                self.children[index].descendants.files.saturating_add(1);
            if self.ages_valid {
                update_age(&mut self.child_ages[index], observation, self.started);
            }
        }
        let Some(object) = observation.object else {
            self.omitted = true;
            return Ok(());
        };
        let previous = self.owners.remove(&object);
        match previous {
            Some(None) => {
                self.owners.insert(object, None);
                return Ok(());
            }
            Some(Some(previous))
                if previous.path == observation.path && previous.bytes != observation.bytes =>
            {
                self.valid = false;
                return Ok(());
            }
            Some(Some(previous)) if previous.path <= observation.path => {
                self.owners.insert(object, Some(previous));
                return Ok(());
            }
            Some(Some(previous)) => {
                self.owner_path_bytes -= previous.path_cost;
                self.apply_totals(previous.child, previous.bytes, false);
            }
            None if self.owners.len() >= self.object_limit => {
                self.omitted = true;
                return Ok(());
            }
            None => {}
        }
        let path_cost = observation.path.as_os_str().len().saturating_mul(4);
        if path_cost > self.owner_path_limit.saturating_sub(self.owner_path_bytes) {
            self.omitted = true;
            self.owners.insert(object, None);
            return Ok(());
        }
        if matches!(
            observation.bytes.apparent,
            Bytes::Unknown | Bytes::Partial(_)
        ) || matches!(
            observation.bytes.allocated,
            Bytes::Unknown | Bytes::Partial(_)
        ) {
            self.omitted = true;
        }
        self.apply_totals(child, observation.bytes, true);
        self.owner_path_bytes += path_cost;
        self.owners.insert(
            object,
            Some(Owner {
                path: observation.path.clone(),
                child,
                bytes: observation.bytes,
                path_cost,
            }),
        );
        Ok(())
    }

    fn apply_totals(&mut self, child: Option<usize>, sizes: ByteSizes, add: bool) {
        self.root_totals.apply(sizes, add);
        if let Some(root) = &mut self.entry {
            root.subtree_bytes = self.root_totals.bytes();
        }
        if let Some(index) = child {
            self.child_totals[index].apply(sizes, add);
            self.children[index].subtree_bytes = self.child_totals[index].bytes();
        }
    }

    fn forget_unobserved(&mut self, path: &std::path::Path) -> io::Result<()> {
        if path.strip_prefix(&self.root).ok().is_none_or(|relative| {
            relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        }) {
            return Err(io::Error::other("unobserved directory is outside its root"));
        }
        let affected = self
            .owners
            .iter()
            .filter_map(|(id, owner)| {
                owner
                    .as_ref()
                    .filter(|owner| owner.path.starts_with(path))
                    .map(|_| *id)
            })
            .collect::<Vec<_>>();
        for id in affected {
            if let Some(Some(owner)) = self.owners.get_mut(&id).map(Option::take) {
                self.owner_path_bytes -= owner.path_cost;
                self.apply_totals(owner.child, owner.bytes, false);
            }
        }
        self.omitted = true;
        self.ages_valid = false;
        self.root_age = empty_age();
        for age in &mut self.child_ages {
            *age = empty_age();
        }
        if let Some(index) = self.by_path.get(path) {
            let entry = &mut self.children[*index];
            entry.coverage = Coverage::Unobserved;
            entry.object = None;
            entry.observed_bytes = ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            };
            entry.observed_at = None;
            entry.modified_at = None;
            entry.created_at = None;
        }
        Ok(())
    }

    pub(super) fn snapshot(&self) -> io::Result<Option<Snapshot>> {
        let Some(root) = &self.entry else {
            return Ok(None);
        };
        if !self.valid {
            return Ok(None);
        }
        let mut entries = Vec::with_capacity(self.children.len() + 1);
        entries.push(root.clone());
        entries.extend(self.children.iter().cloned());
        let mut issues = Vec::new();
        if self.limited {
            issues.push(ScanIssue {
                path: self.root.clone(),
                kind: io::ErrorKind::Other,
                message: crate::index::preview::ROOT_PAGE_LIMIT_MESSAGE.into(),
            });
        }
        if self.omitted {
            issues.push(ScanIssue {
                path: self.root.clone(),
                kind: io::ErrorKind::Other,
                message: PARTIAL_MESSAGE.into(),
            });
        }
        let ages = std::iter::once((EntryId(1), self.root_age)).chain(
            self.children
                .iter()
                .zip(&self.child_ages)
                .filter(|(entry, _)| entry.kind == EntryKind::Directory)
                .map(|(entry, age)| (entry.id, *age)),
        );
        Snapshot::new(
            EntryId(1),
            entries,
            SnapshotTimes {
                started_at: self.started,
                finished_at: SystemTime::now(),
                reference_at: self.started,
            },
            ByteAttribution::OncePerObject,
            issues,
        )
        .map(|snapshot| Some(snapshot.with_indexed_ages(ages)))
        .map_err(io::Error::other)
    }
}

fn make_entry(observation: &Observation, id: EntryId, parent: Option<EntryId>) -> Entry {
    Entry {
        id,
        parent,
        path: observation.path.clone(),
        kind: observation.kind,
        object: observation.object,
        observed_bytes: observation.bytes,
        subtree_bytes: ByteSizes {
            apparent: Bytes::Unknown,
            allocated: Bytes::Unknown,
        },
        descendants: Counts::default(),
        observed_at: Some(observation.observed_at),
        modified_at: observation.modified_at,
        created_at: observation.created_at,
        coverage: Coverage::Partial,
        stale: false,
    }
}

impl Totals {
    fn apply(&mut self, value: ByteSizes, add: bool) {
        fn apply_one(total: &mut u128, count: &mut usize, value: Bytes, add: bool) {
            let amount = match value {
                Bytes::Known(value) | Bytes::Partial(value) => value,
                Bytes::Unknown => return,
            };
            if add {
                *total += u128::from(amount);
                *count += 1;
            } else {
                *total -= u128::from(amount);
                *count -= 1;
            }
        }
        apply_one(
            &mut self.apparent,
            &mut self.apparent_count,
            value.apparent,
            add,
        );
        apply_one(
            &mut self.allocated,
            &mut self.allocated_count,
            value.allocated,
            add,
        );
    }

    fn bytes(&self) -> ByteSizes {
        fn value(amount: u128, count: usize) -> Bytes {
            if count == 0 {
                Bytes::Unknown
            } else {
                Bytes::Partial(u64::try_from(amount).unwrap_or(u64::MAX))
            }
        }
        ByteSizes {
            apparent: value(self.apparent, self.apparent_count),
            allocated: value(self.allocated, self.allocated_count),
        }
    }
}

fn empty_age() -> crate::snapshot::IndexedAge {
    crate::snapshot::IndexedAge {
        modified: None,
        created: None,
    }
}

fn update_age(
    age: &mut crate::snapshot::IndexedAge,
    observation: &Observation,
    reference: SystemTime,
) {
    if let Some(value) = observation.modified_at.filter(|value| *value <= reference) {
        age.modified = Some(age.modified.map_or(value, |old| old.max(value)));
    }
    if let Some(value) = observation.created_at.filter(|value| *value <= reference) {
        age.created = Some(age.created.map_or(value, |old| old.min(value)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(
        path: PathBuf,
        kind: EntryKind,
        object: Option<ObjectId>,
        links: Option<u64>,
    ) -> Observation {
        Observation {
            path,
            kind,
            object,
            links,
            bytes: ByteSizes {
                apparent: Bytes::Known(7),
                allocated: Bytes::Known(8),
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        }
    }

    #[test]
    fn root_projection_counts_each_known_object_once_and_omits_unknown_identities() {
        let root = std::env::temp_dir().join("preview-root");
        let child = root.join("directory");
        let object = ObjectId { volume: 1, file: 2 };
        let mut preview = RootPreview::new(root.clone());
        for item in [
            observation(root.clone(), EntryKind::Directory, None, None),
            observation(child.clone(), EntryKind::Directory, None, None),
            observation(child.join("one"), EntryKind::File, Some(object), Some(1)),
            observation(
                child.join("duplicate"),
                EntryKind::File,
                Some(object),
                Some(1),
            ),
            observation(
                child.join("hardlink"),
                EntryKind::File,
                Some(ObjectId { volume: 1, file: 3 }),
                Some(2),
            ),
            observation(child.join("unknown"), EntryKind::File, None, None),
        ] {
            assert!(preview.accept(ScanEvent::Observed(&item)).unwrap());
        }
        let snapshot = preview.snapshot().unwrap().unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(14));
        assert_eq!(
            snapshot
                .entries()
                .find(|entry| entry.path == child)
                .unwrap()
                .subtree_bytes
                .allocated,
            Bytes::Partial(16)
        );
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == PARTIAL_MESSAGE)
        );
        assert!(
            preview
                .accept(ScanEvent::DirectoryFinished {
                    path: &child,
                    coverage: Coverage::Unobserved,
                })
                .unwrap()
        );
        preview
            .accept(ScanEvent::Observed(&observation(
                child.join("late"),
                EntryKind::File,
                Some(ObjectId {
                    volume: 1,
                    file: 99,
                }),
                Some(1),
            )))
            .unwrap();
        let snapshot = preview.snapshot().unwrap().unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Unknown);
        assert_eq!(
            snapshot
                .entries()
                .find(|entry| entry.path == child)
                .unwrap()
                .coverage,
            Coverage::Unobserved
        );
    }

    #[test]
    fn root_projection_bounds_children_and_labels_omissions() {
        let root = std::env::temp_dir().join("preview-root");
        let mut preview = RootPreview::new(root.clone());
        preview
            .accept(ScanEvent::Observed(&observation(
                root.clone(),
                EntryKind::Directory,
                None,
                None,
            )))
            .unwrap();
        for number in 0..=CHILD_LIMIT {
            preview
                .accept(ScanEvent::Observed(&observation(
                    root.join(format!("{number}")),
                    EntryKind::File,
                    None,
                    None,
                )))
                .unwrap();
        }
        let snapshot = preview.snapshot().unwrap().unwrap();
        assert_eq!(snapshot.entries().count(), CHILD_LIMIT + 1);
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == crate::index::preview::ROOT_PAGE_LIMIT_MESSAGE)
        );
    }

    #[test]
    fn root_projection_stops_charging_when_identity_budget_is_full() {
        let root = std::env::temp_dir().join("preview-root");
        let mut preview = RootPreview::new(root.clone());
        preview.object_limit = 1;
        preview
            .accept(ScanEvent::Observed(&observation(
                root.clone(),
                EntryKind::Directory,
                None,
                None,
            )))
            .unwrap();
        for number in 2..=3 {
            preview
                .accept(ScanEvent::Observed(&observation(
                    root.join(format!("{number}")),
                    EntryKind::File,
                    Some(ObjectId {
                        volume: 1,
                        file: number,
                    }),
                    Some(1),
                )))
                .unwrap();
        }
        let snapshot = preview.snapshot().unwrap().unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(7));
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == PARTIAL_MESSAGE)
        );
    }

    #[test]
    fn root_projection_moves_hard_link_charge_to_earlier_path() {
        let root = std::env::temp_dir().join("preview-root");
        let a = root.join("a");
        let z = root.join("z");
        let object = ObjectId {
            volume: 1,
            file: 42,
        };
        let mut preview = RootPreview::new(root.clone());
        for item in [
            observation(root.clone(), EntryKind::Directory, None, None),
            observation(z.clone(), EntryKind::Directory, None, None),
            observation(a.clone(), EntryKind::Directory, None, None),
            observation(z.join("file"), EntryKind::File, Some(object), None),
            observation(a.join("file"), EntryKind::File, Some(object), Some(2)),
        ] {
            preview.accept(ScanEvent::Observed(&item)).unwrap();
        }
        let snapshot = preview.snapshot().unwrap().unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(7));
        assert_eq!(
            snapshot
                .entries()
                .find(|entry| entry.path == a)
                .unwrap()
                .subtree_bytes
                .apparent,
            Bytes::Partial(7)
        );
        assert_eq!(
            snapshot
                .entries()
                .find(|entry| entry.path == z)
                .unwrap()
                .subtree_bytes
                .apparent,
            Bytes::Unknown
        );
    }

    #[test]
    fn root_projection_disables_objects_when_owner_path_budget_is_full() {
        let root = std::env::temp_dir().join("preview-root");
        let mut preview = RootPreview::new(root.clone());
        preview.owner_path_limit = 0;
        preview
            .accept(ScanEvent::Observed(&observation(
                root.clone(),
                EntryKind::Directory,
                None,
                None,
            )))
            .unwrap();
        preview
            .accept(ScanEvent::Observed(&observation(
                root.join("file"),
                EntryKind::File,
                Some(ObjectId { volume: 1, file: 4 }),
                None,
            )))
            .unwrap();
        let snapshot = preview.snapshot().unwrap().unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Unknown);
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == PARTIAL_MESSAGE)
        );
    }

    #[test]
    fn root_projection_drops_old_owner_if_earlier_path_exceeds_budget() {
        let root = std::env::temp_dir().join("preview-root");
        let first = root.join("z");
        let earlier = root.join("a-longer-name");
        let object = ObjectId { volume: 1, file: 8 };
        let mut preview = RootPreview::new(root.clone());
        preview.owner_path_limit = first.as_os_str().len() * 4;
        for item in [
            observation(root.clone(), EntryKind::Directory, None, None),
            observation(first.clone(), EntryKind::File, Some(object), None),
            observation(earlier, EntryKind::File, Some(object), None),
        ] {
            preview.accept(ScanEvent::Observed(&item)).unwrap();
        }
        let snapshot = preview.snapshot().unwrap().unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Unknown);
        assert_eq!(
            snapshot
                .entries()
                .find(|entry| entry.path == first)
                .unwrap()
                .subtree_bytes
                .apparent,
            Bytes::Unknown
        );
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == PARTIAL_MESSAGE)
        );
    }

    #[test]
    fn root_projection_invalidates_when_same_path_changes_size() {
        let root = std::env::temp_dir().join("preview-root");
        let object = ObjectId { volume: 1, file: 8 };
        let mut preview = RootPreview::new(root.clone());
        preview
            .accept(ScanEvent::Observed(&observation(
                root.clone(),
                EntryKind::Directory,
                None,
                None,
            )))
            .unwrap();
        let mut file = observation(root.join("file"), EntryKind::File, Some(object), None);
        preview.accept(ScanEvent::Observed(&file)).unwrap();
        file.bytes.apparent = Bytes::Known(99);
        assert!(!preview.accept(ScanEvent::Observed(&file)).unwrap());
        assert!(preview.snapshot().unwrap().is_none());
    }

    #[test]
    fn root_projection_forgets_unobserved_subtree_and_keeps_other_sizes() {
        let root = std::env::temp_dir().join("preview-root");
        let bad = root.join("bad");
        let good = root.join("good");
        let mut preview = RootPreview::new(root.clone());
        for item in [
            observation(root.clone(), EntryKind::Directory, None, None),
            observation(bad.clone(), EntryKind::Directory, None, None),
            observation(good.clone(), EntryKind::Directory, None, None),
            observation(
                bad.join("file"),
                EntryKind::File,
                Some(ObjectId {
                    volume: 1,
                    file: 10,
                }),
                None,
            ),
            observation(
                good.join("file"),
                EntryKind::File,
                Some(ObjectId {
                    volume: 1,
                    file: 11,
                }),
                None,
            ),
        ] {
            preview.accept(ScanEvent::Observed(&item)).unwrap();
        }
        assert!(
            preview
                .accept(ScanEvent::DirectoryFinished {
                    path: &bad,
                    coverage: Coverage::Unobserved
                })
                .unwrap()
        );
        preview
            .accept(ScanEvent::Observed(&observation(
                bad.join("late"),
                EntryKind::File,
                Some(ObjectId {
                    volume: 1,
                    file: 12,
                }),
                None,
            )))
            .unwrap();
        let snapshot = preview.snapshot().unwrap().unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(7));
        assert_eq!(
            snapshot
                .entries()
                .find(|entry| entry.path == good)
                .unwrap()
                .subtree_bytes
                .apparent,
            Bytes::Partial(7)
        );
        assert_eq!(
            snapshot
                .entries()
                .find(|entry| entry.path == bad)
                .unwrap()
                .subtree_bytes
                .apparent,
            Bytes::Unknown
        );
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == PARTIAL_MESSAGE)
        );
    }

    #[test]
    fn root_projection_removes_a_file_when_a_later_issue_reports_it_missing() {
        let root = std::env::temp_dir().join("preview-root");
        let lost = root.join("lost");
        let mut preview = RootPreview::new(root.clone());
        for item in [
            observation(root.clone(), EntryKind::Directory, None, None),
            observation(
                lost.clone(),
                EntryKind::File,
                Some(ObjectId {
                    volume: 1,
                    file: 20,
                }),
                None,
            ),
            observation(
                root.join("kept"),
                EntryKind::File,
                Some(ObjectId {
                    volume: 1,
                    file: 21,
                }),
                None,
            ),
        ] {
            preview.accept(ScanEvent::Observed(&item)).unwrap();
        }
        let issue = ScanIssue {
            path: lost.clone(),
            kind: io::ErrorKind::NotFound,
            message: "vanished".into(),
        };
        assert!(preview.accept(ScanEvent::Issue(&issue)).unwrap());
        let snapshot = preview.snapshot().unwrap().unwrap();
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(7));
        assert_eq!(
            snapshot
                .entries()
                .find(|entry| entry.path == lost)
                .unwrap()
                .subtree_bytes
                .apparent,
            Bytes::Unknown
        );
        assert_eq!(
            snapshot
                .entries()
                .find(|entry| entry.path == lost)
                .unwrap()
                .observed_bytes
                .apparent,
            Bytes::Unknown
        );
        assert!(
            snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == PARTIAL_MESSAGE)
        );
    }

    #[test]
    fn root_projection_tracks_descendant_age_and_discards_it_after_loss() {
        let root = std::env::temp_dir().join("preview-root");
        let child = root.join("directory");
        let mut preview = RootPreview::new(root.clone());
        preview
            .accept(ScanEvent::Observed(&observation(
                root.clone(),
                EntryKind::Directory,
                None,
                None,
            )))
            .unwrap();
        preview
            .accept(ScanEvent::Observed(&observation(
                child.clone(),
                EntryKind::Directory,
                None,
                None,
            )))
            .unwrap();
        let mut file = observation(
            child.join("file"),
            EntryKind::File,
            Some(ObjectId {
                volume: 1,
                file: 13,
            }),
            None,
        );
        let timestamp = preview.started - std::time::Duration::from_secs(60);
        file.modified_at = Some(timestamp);
        file.created_at = Some(timestamp);
        preview.accept(ScanEvent::Observed(&file)).unwrap();
        let snapshot = preview.snapshot().unwrap().unwrap();
        let directory = snapshot
            .entries()
            .find(|entry| entry.path == child)
            .unwrap();
        assert_eq!(
            snapshot.indexed_age(directory.id).unwrap().modified,
            Some(timestamp)
        );
        preview
            .accept(ScanEvent::DirectoryFinished {
                path: &child,
                coverage: Coverage::Unobserved,
            })
            .unwrap();
        let snapshot = preview.snapshot().unwrap().unwrap();
        let directory = snapshot
            .entries()
            .find(|entry| entry.path == child)
            .unwrap();
        assert_eq!(snapshot.indexed_age(directory.id).unwrap().modified, None);
    }

    #[test]
    fn root_projection_invalidates_when_unobserved_path_budget_is_exhausted() {
        let root = std::env::temp_dir().join("preview-root");
        let mut preview = RootPreview::new(root.clone());
        preview
            .accept(ScanEvent::Observed(&observation(
                root.clone(),
                EntryKind::Directory,
                None,
                None,
            )))
            .unwrap();
        for number in 0..BLOCKED_LIMIT {
            assert!(
                preview
                    .accept(ScanEvent::DirectoryFinished {
                        path: &root.join(format!("unreadable-{number}")),
                        coverage: Coverage::Unobserved,
                    })
                    .unwrap()
            );
        }
        assert!(
            !preview
                .accept(ScanEvent::DirectoryFinished {
                    path: &root.join("too-many"),
                    coverage: Coverage::Unobserved,
                })
                .unwrap()
        );
        assert!(preview.snapshot().unwrap().is_none());
    }
}
