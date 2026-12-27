//! Snapshot adapter for the Dust traversal and observation hooks.

use std::{sync::Arc, time::Duration};

use super::dust::{
    DustObservation, DustPAtomicInfo, DustRuntimeErrors, DustWalkData, dust_walk_it,
};
use super::*;

/// Opens a complete local snapshot using Dust for traversal and native
/// observations for the metadata that Dust does not retain.
#[derive(Debug, Default, Clone, Copy)]
pub struct DustSnapshotProvider;

impl DustSnapshotProvider {
    /// Report scoped file discovery and observations while the walk runs.
    /// A native fallback starts a fresh progress generation.
    pub fn dust_open_reporting(
        &self,
        root: &Path,
        apparent_only: bool,
        report: &(dyn Fn(ScanEvent<'_>) + Send + Sync),
    ) -> io::Result<Snapshot> {
        let started = Instant::now();
        let operation = telemetry::enabled().then(|| telemetry::operation("scan"));
        let attached = operation.as_ref().map(|operation| operation.attach());
        report(ScanEvent::Started(root));
        let observe = |observation: &Observation| {
            if observation.kind == EntryKind::File {
                report(ScanEvent::FileFound);
            }
            report(ScanEvent::Observed(observation));
        };
        let result = match dust_try_open_inner(root, !apparent_only, None, Some(&observe)) {
            Ok(Some(snapshot)) => {
                report(ScanEvent::DiscoveryFinished);
                Ok(snapshot)
            }
            Ok(None) | Err(_) => {
                report(ScanEvent::Fallback);
                NativeSnapshotProvider.scan(root, None, |event| {
                    report(event);
                    ControlFlow::Continue(())
                })
            }
        };
        if let Some(operation) = &operation {
            let mut counts = [0; 4];
            if let Ok(snapshot) = &result {
                for entry in snapshot.entries() {
                    counts[dust_kind_index(entry.kind)] += 1;
                }
            }
            record_scan_metrics(
                operation,
                "root",
                counts,
                result
                    .as_ref()
                    .map_or(0, |snapshot| snapshot.issues().len() as u64),
                started.elapsed(),
                result.as_ref().ok(),
            );
        }
        drop(attached);
        if let Some(operation) = operation {
            operation.finish(if result.is_ok() {
                Outcome::Success
            } else {
                Outcome::Error
            });
        }
        result
    }

    /// Try a complete Dust-backed scan that can be stopped by its caller.
    /// A cancelled walk is discarded and reported as interrupted.
    pub fn dust_try_open_cancellable(
        &self,
        root: &Path,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> io::Result<Option<Snapshot>> {
        dust_try_open_inner(root, true, Some(cancelled), None)
    }

    pub(crate) fn dust_try_open_progressive(
        &self,
        root: &Path,
        include_allocation: bool,
        cancelled: &std::sync::atomic::AtomicBool,
        progress: &(dyn Fn(&Observation) + Send + Sync),
    ) -> io::Result<Option<Snapshot>> {
        if !telemetry::enabled() {
            return dust_try_open_inner(root, include_allocation, Some(cancelled), Some(progress));
        }
        let operation = telemetry::operation("scan");
        let attached = operation.attach();
        let started = Instant::now();
        let result = dust_try_open_inner(root, include_allocation, Some(cancelled), Some(progress));
        let mut counts = [0; 4];
        if let Ok(Some(snapshot)) = &result {
            for entry in snapshot.entries() {
                counts[dust_kind_index(entry.kind)] += 1;
            }
        }
        record_scan_metrics(
            &operation,
            "root",
            counts,
            0,
            started.elapsed(),
            result.as_ref().ok().and_then(Option::as_ref),
        );
        drop(attached);
        operation.finish(match &result {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Outcome::Cancelled,
            Ok(Some(_)) => Outcome::Success,
            _ => Outcome::Error,
        });
        result
    }

    /// Open a snapshot while notifying a terminal caller that work continues.
    pub fn dust_open_with_progress(
        &self,
        root: &Path,
        apparent_only: bool,
        mut tick: impl FnMut(),
    ) -> io::Result<Snapshot> {
        let token = native::worker_token()?;
        let parent = telemetry::enabled().then(telemetry::Context::current);
        thread::scope(|scope| {
            let (finished, done) = mpsc::sync_channel(1);
            let worker = scope.spawn(move || {
                let _parent = parent.map(|context| context.attach());
                let result = native::apply_worker_token(&token).and_then(|()| {
                    if apparent_only {
                        self.dust_open_apparent(root)
                    } else {
                        self.open(root)
                    }
                });
                let _ = finished.send(());
                result
            });
            loop {
                match done.recv_timeout(Duration::from_millis(100)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => tick(),
                }
            }
            worker
                .join()
                .map_err(|_| io::Error::other("scan worker panicked"))?
        })
    }

    /// Try the Dust-backed scan without falling back to the native walker.
    /// `None` means the Dust result could not be reconciled with the current
    /// filesystem or the caller's security context.
    pub fn dust_try_open(&self, root: &Path) -> io::Result<Option<Snapshot>> {
        dust_try_open(root, true)
    }

    /// Try an apparent-size scan without the separate Windows allocation and
    /// link-count query. Allocation remains explicitly unknown; identity and
    /// access checks are still performed. Unix obtains both with its normal stat.
    pub fn dust_try_open_apparent(&self, root: &Path) -> io::Result<Option<Snapshot>> {
        dust_try_open(root, false)
    }

    /// Open an apparent-size snapshot, falling back to a complete native scan
    /// if Dust's observations cannot be reconciled.
    pub fn dust_open_apparent(&self, root: &Path) -> io::Result<Snapshot> {
        dust_open(root, false)
    }
}

impl LocalSnapshotProvider for DustSnapshotProvider {
    type Error = io::Error;

    fn open(&self, root: &Path) -> io::Result<Snapshot> {
        dust_open(root, true)
    }
}

fn dust_open(root: &Path, include_allocation: bool) -> io::Result<Snapshot> {
    if !telemetry::enabled() {
        return match dust_try_open(root, include_allocation) {
            Ok(Some(snapshot)) => Ok(snapshot),
            Ok(None) | Err(_) => {
                NativeSnapshotProvider.scan(root, None, |_| ControlFlow::Continue(()))
            }
        };
    }
    let operation = telemetry::operation("scan");
    let attached = operation.attach();
    let started = Instant::now();
    let mut counts = [0_u64; 4];
    let mut issue_count = 0;
    let result = match dust_try_open(root, include_allocation) {
        Ok(Some(snapshot)) => {
            for entry in snapshot.entries() {
                counts[dust_kind_index(entry.kind)] += 1;
            }
            Ok(snapshot)
        }
        // Dust may omit errors. Preserve the native scanner's coverage and
        // error semantics when the two observations cannot be reconciled.
        Ok(None) | Err(_) => NativeSnapshotProvider
            .scan_impl(
                root,
                PriorSnapshot::Ready(None),
                &[],
                MAX_WORKERS,
                None,
                None,
                |event| {
                    match event {
                        ScanEvent::Observed(observation) => {
                            counts[dust_kind_index(observation.kind)] += 1;
                        }
                        ScanEvent::Issue(_) => issue_count += 1,
                        _ => {}
                    }
                    ControlFlow::Continue(())
                },
            )
            .map(|tree| tree.snapshot),
    };
    record_scan_metrics(
        &operation,
        "root",
        counts,
        issue_count,
        started.elapsed(),
        result.as_ref().ok(),
    );
    drop(attached);
    operation.finish(if result.is_ok() {
        Outcome::Success
    } else {
        Outcome::Error
    });
    result
}

fn dust_kind_index(kind: EntryKind) -> usize {
    match kind {
        EntryKind::File => 0,
        EntryKind::Directory => 1,
        EntryKind::Symlink => 2,
        EntryKind::Other => 3,
    }
}

fn dust_try_open(root: &Path, include_allocation: bool) -> io::Result<Option<Snapshot>> {
    dust_try_open_inner(root, include_allocation, None, None)
}

fn dust_try_open_inner(
    root: &Path,
    include_allocation: bool,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
    progress: Option<&(dyn Fn(&Observation) + Send + Sync)>,
) -> io::Result<Option<Snapshot>> {
    let check_cancelled = || {
        if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
            Err(io::Error::new(io::ErrorKind::Interrupted, "scan stopped"))
        } else {
            Ok(())
        }
    };
    check_cancelled()?;
    let started_at = SystemTime::now();
    let root = absolute_root(root)?;
    let token = native::worker_token()?;
    // Dust uses the global Rayon pool; it cannot carry a caller's Windows
    // impersonation token into its own traversal threads.
    #[cfg(windows)]
    if token.is_some() {
        return Ok(None);
    }

    let (root_observation, root_issues) = native::observe(&root)?;
    if root_observation.kind != EntryKind::Directory || !root_issues.is_empty() {
        return Ok(None);
    }
    let Some(root_object) = root_observation.object else {
        return Ok(None);
    };
    #[cfg(windows)]
    let ntfs_volume = native::dust_ntfs_volume(&root, root_object);
    #[cfg(not(windows))]
    let ntfs_volume = None;
    // Dust's Windows handle API reports the 32-bit volume serial. Native
    // observations still use and verify the complete volume identity.
    #[cfg(windows)]
    let dust_volume = u64::from(root_object.volume as u32);
    #[cfg(not(windows))]
    let dust_volume = root_object.volume;

    let errors = Arc::new(Mutex::new(DustRuntimeErrors::default()));
    let filetime = None;
    let progress_directories = progress.map(|emit| {
        emit(&root_observation);
        Mutex::new(HashMap::from([(root.clone(), root_object)]))
    });
    let observe_directory = |entry: &fs::DirEntry| {
        let Some((emit, directories)) = progress.zip(progress_directories.as_ref()) else {
            return false;
        };
        let Ok((observation, issues)) = native::observe(&entry.path()) else {
            return false;
        };
        if !issues.is_empty()
            || observation.kind != EntryKind::Directory
            || observation
                .object
                .is_none_or(|object| object.volume != root_object.volume)
        {
            return false;
        }
        let mut directories = directories.lock().unwrap();
        let Some(parent) = observation.path.parent() else {
            return false;
        };
        if !directories.contains_key(parent) {
            return false;
        }
        let object = observation.object.unwrap();
        let mut ancestor = Some(parent);
        while let Some(path) = ancestor {
            if directories.get(path) == Some(&object) {
                return false;
            }
            if path == root.as_path() {
                break;
            }
            ancestor = path.parent();
        }
        emit(&observation);
        directories.insert(observation.path, object);
        true
    };
    let observe = |entry: &fs::DirEntry| {
        #[cfg(windows)]
        let metadata = entry.metadata().ok();
        #[cfg(not(windows))]
        let metadata = None;
        #[cfg(windows)]
        let sparse = {
            use std::os::windows::fs::MetadataExt;
            metadata
                .as_ref()
                .is_some_and(|value| value.file_attributes() & 0x200 != 0)
        };
        #[cfg(not(windows))]
        let sparse = false;
        let (observation, issues) = native::apply_worker_token(&token)
            .and_then(|()| {
                native::observe_owned_with_metadata(
                    entry.path(),
                    metadata,
                    include_allocation,
                    ntfs_volume,
                )
            })
            .ok()?;
        if !issues.is_empty() {
            return None;
        }
        if let Some((emit, directories)) = progress.zip(progress_directories.as_ref())
            && observation
                .path
                .parent()
                .is_some_and(|parent| directories.lock().unwrap().contains_key(parent))
        {
            emit(&observation);
        }
        Some(DustObservation {
            observation,
            sparse,
        })
    };
    let data = DustWalkData {
        observe: Some(&observe),
        observe_directory: progress
            .map(|_| &observe_directory as &super::dust::DustObserveDirectory<'_>),
        cancelled,
        ignore_directories: HashSet::new(),
        filter_regex: &[],
        invert_filter_regex: &[],
        allowed_filesystems: HashSet::from([dust_volume]),
        filter_modified_time: None,
        filter_accessed_time: None,
        filter_changed_time: None,
        use_apparent_size: true,
        by_filecount: false,
        by_filetime: &filetime,
        ignore_hidden: false,
        follow_links: false,
        progress_data: Arc::new(DustPAtomicInfo::default()),
        errors: Arc::clone(&errors),
        has_any_filter: true,
    };
    let mut roots = dust_walk_it(HashSet::from([root.clone()]), &data);
    check_cancelled()?;
    let errors = errors.lock().unwrap();
    if roots.len() != 1
        || !errors.no_permissions.is_empty()
        || !errors.file_not_found.is_empty()
        || !errors.unknown_error.is_empty()
        || errors.interrupted_error != 0
    {
        return Ok(None);
    }
    drop(errors);
    let dust_root = roots.pop().unwrap();
    if dust_root.name != root {
        return Ok(None);
    }

    let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
    let mut scan = Scan::new(&mut on_event);
    scan.add(None, root_observation, root_issues);
    let mut pending = vec![(0, dust_root)];
    let mut directories = Vec::new();
    while let Some((index, dust_directory)) = pending.pop() {
        check_cancelled()?;
        let directory = scan.nodes[index].entry.clone();
        if check_directory(&directory).is_err() {
            return Ok(None);
        }
        #[cfg(unix)]
        if fs::metadata(directory.path.join(".")).is_err() {
            return Ok(None);
        }
        let Some(children) = dust_directory_children(&directory.path)? else {
            return Ok(None);
        };
        let mut children: HashMap<_, _> = children
            .into_iter()
            .map(|child| (child.name, (child.is_file, child.metadata)))
            .collect();
        if children.len() != dust_directory.children.len() {
            return Ok(None);
        }
        for mut child in dust_directory.children {
            check_cancelled()?;
            if child.name.parent() != Some(directory.path.as_path()) {
                return Ok(None);
            }
            let Some(name) = child.name.file_name() else {
                return Ok(None);
            };
            let Some((is_file, metadata)) = children.remove(name) else {
                return Ok(None);
            };
            if is_file == Some(true) {
                if !child.children.is_empty() {
                    return Ok(None);
                }
                let Some(observed) = child.observation.take() else {
                    return Ok(None);
                };
                let DustObservation {
                    observation,
                    sparse,
                } = *observed;
                if observation.kind != EntryKind::File
                    || (!sparse && observation.bytes.apparent != Bytes::Known(child.size))
                {
                    return Ok(None);
                }
                scan.add(Some(index), observation, Vec::new());
                continue;
            }
            let (observation, issues) = native::observe_with_metadata(&child.name, metadata)?;
            if !issues.is_empty() || observation.kind == EntryKind::File {
                return Ok(None);
            }
            let kind = observation.kind;
            let next = scan.nodes.len();
            scan.add(Some(index), observation, issues);
            if kind == EntryKind::Directory {
                if scan.nodes[next].retain_missing {
                    pending.push((next, child));
                }
            } else if !child.children.is_empty() {
                return Ok(None);
            }
        }
        if check_directory(&directory).is_err() {
            return Ok(None);
        }
        directories.push((index, directory));
    }
    for (index, directory) in directories {
        if check_directory(&directory).is_err() {
            return Ok(None);
        }
        scan.nodes[index].entry.coverage = Coverage::Complete;
        scan.nodes[index].retain_missing = false;
    }
    check_cancelled()?;
    Ok(Some(scan.finish(None, started_at)?.snapshot))
}

fn dust_directory_children(path: &Path) -> io::Result<Option<Vec<DirectoryChild>>> {
    #[cfg(windows)]
    let entries = native::read_dir(path)?;
    #[cfg(not(windows))]
    let entries = fs::read_dir(path)?.map(|entry| entry.map(DirectoryChild::from_entry));
    match entries.collect::<io::Result<Vec<_>>>() {
        Ok(children) => Ok(Some(children)),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_tree_uses_dust_and_retains_native_metadata() {
        let tree = tempfile::tempdir().unwrap();
        let directory = tree.path().join("nested");
        fs::create_dir(&directory).unwrap();
        fs::create_dir(tree.path().join("empty")).unwrap();
        let file_path = directory.join("file");
        fs::write(&file_path, b"payload").unwrap();
        match fs::hard_link(&file_path, tree.path().join("alias")) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::Unsupported => return,
            Err(error) => panic!("hard-link creation failed: {error}"),
        }
        let snapshot = dust_try_open(tree.path(), true)
            .unwrap()
            .expect("Dust fast path");
        assert_eq!(snapshot.root().subtree_bytes.apparent, Bytes::Known(7));
        let file = snapshot
            .entries()
            .find(|entry| entry.path == file_path)
            .unwrap();
        let alias = snapshot
            .entries()
            .find(|entry| entry.path == tree.path().join("alias"))
            .unwrap();
        assert_eq!(file.object, alias.object);
        assert!(file.object.is_some());
        assert_ne!(file.observed_bytes.allocated, Bytes::Unknown);

        let apparent = dust_try_open(tree.path(), false)
            .unwrap()
            .expect("Dust apparent path");
        assert_eq!(apparent.root().subtree_bytes.apparent, Bytes::Known(7));
        let apparent_file = apparent
            .entries()
            .find(|entry| entry.path == file_path)
            .unwrap();
        let apparent_alias = apparent
            .entries()
            .find(|entry| entry.path == tree.path().join("alias"))
            .unwrap();
        assert_eq!(apparent_file.object, file.object);
        assert_eq!(apparent_file.object, apparent_alias.object);
        assert_eq!(apparent_file.modified_at, file.modified_at);
        assert_eq!(apparent_file.created_at, file.created_at);
        #[cfg(windows)]
        {
            assert_eq!(apparent_file.observed_bytes.allocated, Bytes::Unknown);
            assert_eq!(apparent.root().subtree_bytes.allocated, Bytes::Unknown);
            if let Some(volume) =
                native::dust_ntfs_volume(tree.path(), snapshot.root().object.unwrap())
            {
                eprintln!("verified NTFS metadata identity path");
                let (fast, fast_issues) = native::observe_owned_with_metadata(
                    file_path.clone(),
                    None,
                    false,
                    Some(volume),
                )
                .unwrap();
                let (full, full_issues) = native::observe(&file_path).unwrap();
                assert!(fast_issues.is_empty() && full_issues.is_empty());
                assert_eq!(fast.object, full.object);
                assert_eq!(fast.links, full.links);
                assert_eq!(fast.links, Some(2));
                let (mut full_fast, full_fast_issues) = native::observe_owned_with_metadata(
                    file_path.clone(),
                    None,
                    true,
                    Some(volume),
                )
                .unwrap();
                assert!(full_fast_issues.is_empty());
                full_fast.observed_at = full.observed_at;
                assert_eq!(full_fast, full);
                let (fallback, fallback_issues) = native::observe_owned_with_metadata(
                    file_path.clone(),
                    None,
                    false,
                    Some(volume.wrapping_add(1)),
                )
                .unwrap();
                assert!(fallback_issues.is_empty());
                assert_eq!(fallback.object, full.object);
                let (mut full_fallback, full_fallback_issues) =
                    native::observe_owned_with_metadata(
                        file_path.clone(),
                        None,
                        true,
                        Some(volume.wrapping_add(1)),
                    )
                    .unwrap();
                assert!(full_fallback_issues.is_empty());
                full_fallback.observed_at = full.observed_at;
                assert_eq!(full_fallback, full);
            } else {
                eprintln!("NTFS identity path unavailable on this filesystem");
            }
        }
        #[cfg(unix)]
        assert_eq!(
            apparent_file.observed_bytes.allocated,
            file.observed_bytes.allocated
        );
    }
}
