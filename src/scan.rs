//! Native, read-only filesystem observations and their in-memory snapshot provider.

mod native;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs, io,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{Mutex, mpsc},
    thread,
    time::SystemTime,
};

use crate::snapshot::{
    ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind,
    LocalSnapshotProvider, ObjectId, ScanIssue, Snapshot, SnapshotTimes,
};

const BATCH_SIZE: usize = 32;
const MAX_WORKERS: usize = 8;
const ZERO: ByteSizes = ByteSizes {
    apparent: Bytes::Known(0),
    allocated: Bytes::Known(0),
};

/// A direct observation before snapshot-wide hard-link attribution.
#[derive(Debug)]
pub struct Observation {
    pub path: PathBuf,
    pub kind: EntryKind,
    pub object: Option<ObjectId>,
    /// Native link count, including names outside the scan root, when available.
    pub links: Option<u64>,
    pub bytes: ByteSizes,
    pub observed_at: SystemTime,
    pub modified_at: Option<SystemTime>,
    pub created_at: Option<SystemTime>,
}

#[derive(Debug)]
pub enum ScanEvent<'a> {
    Started(&'a Path),
    Observed(&'a Observation),
    Issue(&'a ScanIssue),
    /// Completion of this directory's own enumeration. Descendants can still be pending.
    DirectoryFinished {
        path: &'a Path,
        coverage: Coverage,
    },
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NativeSnapshotProvider;

impl LocalSnapshotProvider for NativeSnapshotProvider {
    type Error = io::Error;

    fn open(&self, root: &Path) -> io::Result<Snapshot> {
        self.scan(root, None, |_| ControlFlow::Continue(()))
    }
}

impl NativeSnapshotProvider {
    /// Stream observations and freeze the result. Breaking from the callback cancels
    /// further traversal and returns a partial snapshot if the root is available.
    /// Pass a prior snapshot of the same root to preserve IDs and recover stale entries.
    pub fn scan(
        &self,
        root: &Path,
        previous: Option<&Snapshot>,
        mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    ) -> io::Result<Snapshot> {
        let started_at = SystemTime::now();
        let root = absolute_root(root)?;
        if previous.is_some_and(|snapshot| snapshot.root().path != root) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "previous snapshot is for a different scan root",
            ));
        }
        let mut scan = Scan::new(&mut on_event);
        scan.emit(ScanEvent::Started(&root));
        if !scan.cancelled {
            match native::observe(&root) {
                Ok((observation, issues)) => {
                    scan.add(None, observation, issues);
                    scan.walk();
                }
                Err(error) => {
                    scan.issue(&root, &error);
                    if previous.is_none() {
                        return Err(error);
                    }
                }
            }
        }
        if scan.cancelled {
            let error = io::Error::new(io::ErrorKind::Interrupted, "filesystem scan cancelled");
            scan.issue(&root, &error);
            if scan.nodes.is_empty() && previous.is_none() {
                return Err(error);
            }
        }
        scan.finish(previous, started_at)
    }
}

fn absolute_root(root: &Path) -> io::Result<PathBuf> {
    if root.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty scan root",
        ));
    }
    // Preserve native names and parent components. Remove trailing separators
    // so observing a symlink root has the same no-follow behavior as a child.
    Ok(std::path::absolute(root)?.components().collect())
}

struct Node {
    entry: Entry,
    parent: Option<usize>,
    retain_missing: bool,
}

type StatResult = (PathBuf, io::Result<(Observation, Vec<io::Error>)>);

struct Scan<'a, F> {
    on_event: &'a mut F,
    cancelled: bool,
    nodes: Vec<Node>,
    directories: VecDeque<usize>,
    issues: Vec<ScanIssue>,
    failed_paths: HashSet<PathBuf>,
}

impl<'a, F: FnMut(ScanEvent<'_>) -> ControlFlow<()>> Scan<'a, F> {
    fn new(on_event: &'a mut F) -> Self {
        Self {
            on_event,
            cancelled: false,
            nodes: Vec::new(),
            directories: VecDeque::new(),
            issues: Vec::new(),
            failed_paths: HashSet::new(),
        }
    }

    fn emit(&mut self, event: ScanEvent<'_>) {
        self.cancelled |= (self.on_event)(event).is_break();
    }

    fn issue(&mut self, path: &Path, error: &io::Error) {
        let issue = ScanIssue {
            path: path.to_owned(),
            kind: error.kind(),
            message: error.to_string(),
        };
        self.emit(ScanEvent::Issue(&issue));
        self.issues.push(issue);
    }

    fn add(&mut self, parent: Option<usize>, observation: Observation, issues: Vec<io::Error>) {
        self.emit(ScanEvent::Observed(&observation));
        for issue in issues {
            self.issue(&observation.path, &issue);
        }
        let mut entry = Entry {
            id: EntryId(0),
            parent: None,
            path: observation.path,
            kind: observation.kind,
            object: observation.object,
            observed_bytes: observation.bytes,
            subtree_bytes: ZERO,
            descendants: Counts::default(),
            observed_at: Some(observation.observed_at),
            modified_at: observation.modified_at,
            created_at: observation.created_at,
            coverage: Coverage::Complete,
            stale: false,
        };
        let mut retain_missing = false;
        if entry.kind == EntryKind::Directory {
            entry.coverage = Coverage::Unobserved;
            if let Some(reason) = self.directory_boundary(parent, entry.object) {
                self.issue(&entry.path, &io::Error::other(reason));
                self.emit(ScanEvent::DirectoryFinished {
                    path: &entry.path,
                    coverage: Coverage::Unobserved,
                });
            } else {
                retain_missing = true;
                self.directories.push_back(self.nodes.len());
            }
        }
        self.nodes.push(Node {
            entry,
            parent,
            retain_missing,
        });
    }

    fn directory_boundary(
        &self,
        mut parent: Option<usize>,
        object: Option<ObjectId>,
    ) -> Option<&'static str> {
        let object = object?;
        let root = self.nodes.first()?;
        if root
            .entry
            .object
            .is_some_and(|root| root.volume != object.volume)
        {
            return Some("directory is on a different filesystem");
        }
        while let Some(index) = parent {
            let ancestor = &self.nodes[index];
            if ancestor.entry.object == Some(object) {
                return Some("directory repeats an ancestor filesystem object");
            }
            parent = ancestor.parent;
        }
        None
    }

    fn walk(&mut self) {
        if self.cancelled || self.directories.is_empty() {
            return;
        }
        let workers = thread::available_parallelism().map_or(1, |count| count.get());
        // One batch at a time bounds both queues and amortizes worker wakeups.
        let (send_paths, paths) = mpsc::channel::<PathBuf>();
        let paths = Mutex::new(paths);
        let paths = &paths;
        let (results, read_results) = mpsc::channel();
        thread::scope(move |scope| {
            for _ in 0..workers.min(MAX_WORKERS) {
                let results = results.clone();
                scope.spawn(move || {
                    loop {
                        let path = paths.lock().unwrap().recv();
                        let Ok(path) = path else { break };
                        let result = native::observe(&path);
                        if results.send((path, result)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(results);
            while !self.cancelled {
                let Some(index) = self.directories.pop_front() else {
                    break;
                };
                let path = self.nodes[index].entry.path.clone();
                let mut coverage = Coverage::Unobserved;
                let mut retain_missing = true;
                match open_directory(&self.nodes[index].entry) {
                    Ok(read_dir) => {
                        (coverage, retain_missing) =
                            self.read_directory(index, &path, read_dir, &send_paths, &read_results);
                    }
                    Err(error) => self.issue(&path, &error),
                }
                let node = &mut self.nodes[index];
                node.retain_missing = retain_missing;
                node.entry.coverage = coverage;
                self.emit(ScanEvent::DirectoryFinished {
                    path: &path,
                    coverage,
                });
            }
        });
    }

    fn read_directory(
        &mut self,
        parent: usize,
        path: &Path,
        mut children: fs::ReadDir,
        send_paths: &mpsc::Sender<PathBuf>,
        results: &mpsc::Receiver<StatResult>,
    ) -> (Coverage, bool) {
        let mut coverage = Coverage::Complete;
        let mut retain_missing = false;
        let mut reached_end = false;
        while !reached_end && !self.cancelled {
            let mut pending = 0;
            for _ in 0..BATCH_SIZE {
                match children.next() {
                    Some(Ok(child)) => {
                        send_paths.send(path.join(child.file_name())).unwrap();
                        pending += 1;
                    }
                    Some(Err(error)) => {
                        coverage = Coverage::Partial;
                        retain_missing = true;
                        self.issue(path, &error);
                        if self.cancelled {
                            break;
                        }
                    }
                    None => {
                        reached_end = true;
                        break;
                    }
                }
            }
            for _ in 0..pending {
                if self.cancelled {
                    return (Coverage::Partial, true);
                }
                if !self.record_child(parent, results.recv().unwrap()) {
                    coverage = Coverage::Partial;
                }
            }
        }
        if reached_end {
            (coverage, retain_missing)
        } else {
            (Coverage::Partial, true)
        }
    }

    fn record_child(&mut self, parent: usize, (path, result): StatResult) -> bool {
        match result {
            Ok((observation, issues)) => {
                self.add(Some(parent), observation, issues);
                true
            }
            Err(error) => {
                self.issue(&path, &error);
                self.failed_paths.insert(path);
                false
            }
        }
    }

    fn finish(
        mut self,
        previous: Option<&Snapshot>,
        started_at: SystemTime,
    ) -> io::Result<Snapshot> {
        if let Some(previous) = previous {
            self.retain(previous);
        }
        assign_ids(&mut self.nodes, previous)?;
        account(&mut self.nodes);
        let finished_at = SystemTime::now();
        let root = self.nodes[0].entry.id;
        Snapshot::new(
            root,
            self.nodes.into_iter().map(|node| node.entry),
            SnapshotTimes {
                started_at,
                finished_at,
                reference_at: finished_at,
            },
            ByteAttribution::OncePerObject,
            self.issues,
        )
        .map_err(io::Error::other)
    }

    fn retain(&mut self, previous: &Snapshot) {
        let mut current: HashMap<_, _> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.entry.path.clone(), index))
            .collect();
        let mut old_entries: Vec<_> = previous.entries().collect();
        old_entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        for entry in old_entries {
            if current.contains_key(&entry.path) {
                continue;
            }
            let parent = if let Some(old_parent) = entry.parent.and_then(|id| previous.entry(id)) {
                let Some(&parent) = current.get(&old_parent.path) else {
                    continue;
                };
                let node = &self.nodes[parent];
                if node.entry.kind != EntryKind::Directory
                    || !compatible_object(old_parent.object, node.entry.object)
                    || !(node.retain_missing || self.failed_paths.contains(&entry.path))
                {
                    continue;
                }
                Some(parent)
            } else {
                None
            };
            let mut entry = entry.clone();
            entry.stale = true;
            entry.coverage = Coverage::Unobserved;
            current.insert(entry.path.clone(), self.nodes.len());
            self.nodes.push(Node {
                entry,
                parent,
                retain_missing: true,
            });
        }
    }
}

fn compatible_object(old: Option<ObjectId>, new: Option<ObjectId>) -> bool {
    old.zip(new).is_none_or(|(old, new)| old == new)
}

fn open_directory(entry: &Entry) -> io::Result<fs::ReadDir> {
    let check = || {
        let (current, _) = native::observe(&entry.path)?;
        if current.kind != EntryKind::Directory || !compatible_object(entry.object, current.object)
        {
            return Err(io::Error::other("directory changed before enumeration"));
        }
        Ok(())
    };
    check()?;
    let directory = fs::read_dir(&entry.path)?;
    check()?;
    Ok(directory)
}

fn assign_ids(nodes: &mut [Node], previous: Option<&Snapshot>) -> io::Result<()> {
    let previous_ids: HashMap<_, _> = previous
        .into_iter()
        .flat_map(Snapshot::entries)
        .map(|entry| (entry.path.as_path(), entry.id))
        .collect();
    let mut next_id = previous_ids.values().map(|id| id.0).max().unwrap_or(0);
    for index in 0..nodes.len() {
        let parent = nodes[index].parent.map(|parent| nodes[parent].entry.id);
        let entry = &mut nodes[index].entry;
        entry.parent = parent;
        entry.id = if let Some(&id) = previous_ids.get(entry.path.as_path()) {
            id
        } else {
            next_id = next_id
                .checked_add(1)
                .ok_or_else(|| io::Error::other("entry ID exhausted"))?;
            EntryId(next_id)
        };
    }
    Ok(())
}

fn account(nodes: &mut [Node]) {
    let mut owners: HashMap<ObjectId, usize> = HashMap::new();
    for (index, node) in nodes.iter().enumerate() {
        let entry = &node.entry;
        if let (EntryKind::File, Some(object)) = (entry.kind, entry.object) {
            let owner = owners.entry(object).or_insert(index);
            let current = &nodes[*owner].entry;
            if (entry.stale, &entry.path) < (current.stale, &current.path) {
                *owner = index;
            }
        }
    }
    // A subtree with no chargeable files makes no contribution to its parent.
    // An actual file with a measured zero is a contribution.
    let mut totals = vec![None; nodes.len()];
    for node in nodes.iter_mut() {
        node.entry.descendants = Counts::default();
    }
    for index in (0..nodes.len()).rev() {
        let (ancestors, rest) = nodes.split_at_mut(index);
        let node = &mut rest[0];
        let entry = &mut node.entry;
        if entry.kind == EntryKind::File {
            totals[index] = match entry.object {
                Some(object) if owners[&object] == index => Some(entry.observed_bytes),
                None => Some(incomplete(entry.observed_bytes)),
                _ => None,
            };
        }
        let contribution = totals[index].map(|total| {
            if entry.coverage == Coverage::Complete {
                total
            } else {
                incomplete(total)
            }
        });
        entry.subtree_bytes = contribution.unwrap_or(if entry.coverage == Coverage::Complete {
            ZERO
        } else {
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            }
        });
        let Some(parent_index) = node.parent else {
            continue;
        };
        let parent = &mut ancestors[parent_index].entry;
        parent.descendants.files +=
            entry.descendants.files + u64::from(entry.kind == EntryKind::File);
        parent.descendants.directories +=
            entry.descendants.directories + u64::from(entry.kind == EntryKind::Directory);
        if let Some(bytes) = contribution {
            totals[parent_index] = Some(totals[parent_index].map_or(bytes, |total| ByteSizes {
                apparent: sum(total.apparent, bytes.apparent),
                allocated: sum(total.allocated, bytes.allocated),
            }));
        }
        if entry.coverage != Coverage::Complete && parent.coverage == Coverage::Complete {
            parent.coverage = Coverage::Partial;
        }
    }
}

fn incomplete(bytes: ByteSizes) -> ByteSizes {
    let partial = |value| match value {
        Bytes::Known(bytes) => Bytes::Partial(bytes),
        _ => value,
    };
    ByteSizes {
        apparent: partial(bytes.apparent),
        allocated: partial(bytes.allocated),
    }
}

fn sum(left: Bytes, right: Bytes) -> Bytes {
    match (left, right) {
        (Bytes::Known(a), Bytes::Known(b)) => a
            .checked_add(b)
            .map_or(Bytes::Partial(u64::MAX), Bytes::Known),
        (Bytes::Unknown, Bytes::Unknown) => Bytes::Unknown,
        (Bytes::Unknown, Bytes::Known(bytes) | Bytes::Partial(bytes))
        | (Bytes::Known(bytes) | Bytes::Partial(bytes), Bytes::Unknown) => Bytes::Partial(bytes),
        (Bytes::Partial(a), Bytes::Partial(b) | Bytes::Known(b))
        | (Bytes::Known(a), Bytes::Partial(b)) => Bytes::Partial(a.saturating_add(b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_vanishing_between_listing_and_metadata_emits_its_native_path() {
        let root = std::env::temp_dir().join(format!("zdirstat-stat-race-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let file = root.join("vanishing");
        fs::write(&file, b"test").unwrap();
        let previous = NativeSnapshotProvider.open(&root).unwrap();
        let listed = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        fs::remove_file(&file).unwrap();
        let (observation, issues) = native::observe(&root).unwrap();
        let result = native::observe(&listed);
        fs::remove_dir(&root).unwrap();

        let mut events = Vec::new();
        let mut on_event = |event: ScanEvent<'_>| {
            if let ScanEvent::Issue(issue) = event {
                events.push((issue.path.clone(), issue.kind));
            }
            ControlFlow::Continue(())
        };
        let mut scan = Scan::new(&mut on_event);
        scan.add(None, observation, issues);
        assert!(!scan.record_child(0, (listed.clone(), result)));
        scan.nodes[0].entry.coverage = Coverage::Partial;
        scan.nodes[0].retain_missing = false;
        let snapshot = scan.finish(Some(&previous), SystemTime::now()).unwrap();
        assert!(events.contains(&(listed.clone(), io::ErrorKind::NotFound)));
        let entry = snapshot
            .entries()
            .find(|entry| entry.path == listed)
            .unwrap();
        assert!(entry.stale);
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Partial(4));
    }

    #[test]
    fn byte_sums_preserve_unavailability_and_flag_overflow() {
        assert_eq!(sum(Bytes::Known(0), Bytes::Unknown), Bytes::Partial(0));
        assert_eq!(sum(Bytes::Known(8), Bytes::Unknown), Bytes::Partial(8));
        assert_eq!(sum(Bytes::Known(8), Bytes::Partial(4)), Bytes::Partial(12));
        assert_eq!(
            sum(Bytes::Known(u64::MAX), Bytes::Known(1)),
            Bytes::Partial(u64::MAX)
        );
    }
}
