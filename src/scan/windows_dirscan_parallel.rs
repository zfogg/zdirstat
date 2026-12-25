//! Parallel caller-token directory enumeration for the Windows fallback.
use std::sync::atomic::{AtomicBool, Ordering};

use super::{windows_dirinfo::DirectoryReader, *};

struct Job {
    parent: usize,
    node: Node,
}

enum Task {
    Scan(Job),
    Verify(Entry),
}

struct PendingDirectory {
    parent: usize,
    node: Node,
    children: std::ops::Range<usize>,
    directories: std::collections::VecDeque<usize>,
}

struct DirectoryResult {
    worker: usize,
    job: Job,
    children: Vec<Observation>,
    duplicate: bool,
    listing_error: Option<io::Error>,
    failure: Option<io::Error>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "the bounded queue avoids a separate allocation for every directory"
)]
enum Message {
    Progress,
    Finished(DirectoryResult),
    Verified {
        worker: usize,
        failure: Option<io::Error>,
    },
    Failed(io::Error),
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "filesystem scan cancelled")
}

fn verify_directory(entry: &Entry) -> io::Result<()> {
    match entry.object {
        Some(expected) => DirectoryReader::verify_path(&entry.path, expected),
        None => check_directory(entry),
    }
}

fn worker(
    id: usize,
    jobs: mpsc::Receiver<Task>,
    messages: &mpsc::SyncSender<Message>,
    cancelled: &AtomicBool,
    token: &Option<std::sync::Arc<std::os::windows::io::OwnedHandle>>,
) -> io::Result<()> {
    native::apply_worker_token(token)?;
    let mut reusable_buffer = None;
    let mut discovered = 0u64;
    while let Ok(task) = jobs.recv() {
        if cancelled.load(Ordering::Acquire) {
            return Err(interrupted());
        }
        let job = match task {
            Task::Scan(job) => job,
            Task::Verify(entry) => {
                let failure = verify_directory(&entry).err();
                messages
                    .send(Message::Verified {
                        worker: id,
                        failure,
                    })
                    .map_err(|_| interrupted())?;
                continue;
            }
        };
        let path = &job.node.entry.path;
        let mut children = Vec::new();
        let mut listing_error = None;
        let expected_object = job.node.entry.object;
        let reader = expected_object
            .ok_or_else(|| io::Error::other("directory identity unavailable"))
            .and_then(|object| DirectoryReader::open_reusing(path, object, reusable_buffer.take()));
        let mut duplicate = false;
        let failure = match reader {
            Ok(mut reader) => {
                while let Some(result) = reader.next(path) {
                    if cancelled.load(Ordering::Acquire) {
                        return Err(interrupted());
                    }
                    match result {
                        Ok(child) => {
                            children.try_reserve(1).map_err(io::Error::other)?;
                            children.push(child);
                            discovered = discovered.saturating_add(1);
                            if discovered.is_multiple_of(256) {
                                messages
                                    .send(Message::Progress)
                                    .map_err(|_| interrupted())?;
                            }
                        }
                        Err(error) => {
                            listing_error = Some(error);
                            break;
                        }
                    }
                }
                reusable_buffer = Some(reader.into_buffer());
                if children.len() > 1 {
                    children.sort_unstable_by(|a, b| a.path.file_name().cmp(&b.path.file_name()));
                    children.dedup_by(|a, b| {
                        let same = a.path.file_name() == b.path.file_name();
                        duplicate |= same;
                        same
                    });
                }
                None
            }
            Err(error) => Some(error),
        };
        messages
            .send(Message::Finished(DirectoryResult {
                worker: id,
                job,
                children,
                duplicate,
                listing_error,
                failure,
            }))
            .map_err(|_| interrupted())?;
    }
    Ok(())
}

fn publish_directory<F: FnMut(ScanEvent<'_>) -> ControlFlow<()>>(
    scan: &mut Scan<'_, F>,
    result: DirectoryResult,
) -> io::Result<Option<PendingDirectory>> {
    let DirectoryResult {
        job,
        children,
        duplicate,
        listing_error,
        failure,
        ..
    } = result;
    let Job { parent, mut node } = job;
    if let Some(error) = failure {
        let path = node.entry.path.clone();
        node.entry.stale = error.kind() != io::ErrorKind::PermissionDenied;
        node.entry.coverage = Coverage::Unobserved;
        node.retain_missing = true;
        scan.issue(&path, &error);
        scan.nodes[parent] = node;
        scan.emit(ScanEvent::DirectoryFinished {
            path: &path,
            coverage: Coverage::Unobserved,
        });
        return Ok(None);
    }
    let first_child = scan.nodes.len();
    let queued = scan.directories.len();
    if let Some(error) = listing_error {
        scan.issue(&node.entry.path, &error);
    }
    if duplicate {
        scan.issue(
            &node.entry.path,
            &io::Error::other("directory changed during enumeration"),
        );
    }
    scan.nodes
        .try_reserve(children.len())
        .map_err(io::Error::other)?;
    for mut child in children {
        if scan.cancelled {
            break;
        }
        if child.object.is_none() {
            match native::observe(&child.path) {
                Ok((replacement, issues)) if issues.is_empty() => child = replacement,
                Ok((_, issues)) => {
                    for error in issues {
                        scan.issue(&child.path, &error);
                    }
                    continue;
                }
                Err(error) => {
                    scan.issue(&child.path, &error);
                    continue;
                }
            }
        }
        if child.kind == EntryKind::File {
            scan.emit(ScanEvent::FileFound);
        }
        scan.add(Some(parent), child, Vec::new());
    }
    Ok(Some(PendingDirectory {
        parent,
        node,
        children: first_child..scan.nodes.len(),
        directories: scan.directories.split_off(queued),
    }))
}

fn complete_directory<F: FnMut(ScanEvent<'_>) -> ControlFlow<()>>(
    scan: &mut Scan<'_, F>,
    mut pending: PendingDirectory,
    failure: Option<io::Error>,
    invalid: &mut Vec<std::ops::Range<usize>>,
) {
    let path = pending.node.entry.path.clone();
    let coverage = if let Some(error) = failure {
        if !pending.children.is_empty() {
            invalid.push(pending.children);
        }
        pending.node.entry.stale = true;
        scan.issue(&path, &error);
        Coverage::Unobserved
    } else {
        scan.directories.append(&mut pending.directories);
        Coverage::Partial
    };
    pending.node.entry.coverage = coverage;
    pending.node.retain_missing = true;
    scan.nodes[pending.parent] = pending.node;
    scan.emit(ScanEvent::DirectoryFinished {
        path: &path,
        coverage,
    });
}

fn remove_invalid_nodes(
    nodes: &mut Vec<Node>,
    invalid: &[std::ops::Range<usize>],
) -> io::Result<()> {
    if invalid.is_empty() {
        return Ok(());
    }
    let mut removed = Vec::new();
    removed
        .try_reserve_exact(nodes.len())
        .map_err(io::Error::other)?;
    removed.resize(nodes.len(), false);
    for range in invalid {
        let slice = removed
            .get_mut(range.clone())
            .ok_or_else(|| io::Error::other("invalid directory rollback range"))?;
        slice.fill(true);
    }
    let mut mapping = Vec::new();
    mapping
        .try_reserve_exact(nodes.len())
        .map_err(io::Error::other)?;
    mapping.resize(nodes.len(), usize::MAX);
    let mut old = 0;
    let mut kept = 0;
    let mut invalid_parent = false;
    nodes.retain_mut(|node| {
        let index = old;
        old += 1;
        if removed[index] {
            return false;
        }
        if let Some(parent) = node.parent {
            let Some(&mapped) = mapping.get(parent) else {
                invalid_parent = true;
                return false;
            };
            if mapped == usize::MAX {
                invalid_parent = true;
                return false;
            }
            node.parent = Some(mapped);
        }
        mapping[index] = kept;
        kept += 1;
        true
    });
    if invalid_parent {
        Err(io::Error::other("removed directory has surviving children"))
    } else {
        Ok(())
    }
}

/// Scan with independently opened directory handles and bounded worker messages.
pub(super) fn scan(
    root: &Path,
    previous: Option<&Snapshot>,
    workers: usize,
    mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<ScanTree> {
    let started = SystemTime::now();
    let root = absolute_root(root)?;
    if previous.is_some_and(|snapshot| snapshot.root().path != root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "previous snapshot is for a different scan root",
        ));
    }
    let (root_observation, root_issues) = native::observe(&root)?;
    if root_observation.kind != EntryKind::Directory {
        return Err(io::Error::other("scan root is not a directory"));
    }
    let root_object = root_observation
        .object
        .ok_or_else(|| io::Error::other("root identity unavailable"))?;
    // Probe support before emitting any observations, so ordinary walking can
    // still be selected safely if this information class is unavailable.
    let mut probe = DirectoryReader::open(&root, root_object)?;
    let _ = probe.next(&root).transpose()?;
    drop(probe);
    let token = native::worker_token()?;
    let workers = workers.clamp(1, 32);
    let cancelled = AtomicBool::new(false);
    let mut scan = Scan::new(&mut on_event);
    scan.emit(ScanEvent::Started(&root));
    scan.add(None, root_observation, root_issues);
    let mut invalid = Vec::new();
    let outcome = thread::scope(|scope| {
        let (messages, received) = mpsc::sync_channel::<Message>(workers * 4);
        let mut senders = Vec::with_capacity(workers);
        for id in 0..workers {
            let (sender, jobs) = mpsc::sync_channel::<Task>(1);
            senders.push(sender);
            let messages = messages.clone();
            let token = token.clone();
            let cancelled = &cancelled;
            scope.spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker(id, jobs, &messages, cancelled, &token)
                }));
                let error = match result {
                    Ok(Ok(())) => return,
                    Ok(Err(error)) => error,
                    Err(_) => io::Error::other("directory scan worker panicked"),
                };
                let _ = messages.send(Message::Failed(error));
            });
        }
        drop(messages);
        let result = (|| {
            let mut idle: Vec<_> = (0..workers).collect();
            let mut pending: Vec<Option<PendingDirectory>> = (0..workers).map(|_| None).collect();
            let mut active = 0usize;
            loop {
                while !idle.is_empty() && !scan.cancelled {
                    let Some((parent, node)) = scan.next_directory()? else {
                        break;
                    };
                    let id = idle.pop().unwrap();
                    senders[id]
                        .send(Task::Scan(Job { parent, node }))
                        .map_err(|_| io::Error::other("directory scan worker stopped"))?;
                    active += 1;
                }
                if scan.cancelled {
                    return Err(interrupted());
                }
                if active == 0 {
                    break;
                }
                match received
                    .recv()
                    .map_err(|_| io::Error::other("directory scan workers stopped"))?
                {
                    Message::Progress => scan.emit(ScanEvent::Discovering),
                    Message::Finished(result) => {
                        active -= 1;
                        let worker = result.worker;
                        if let Some(directory) = publish_directory(&mut scan, result)? {
                            let entry = directory.node.entry.clone();
                            pending[worker] = Some(directory);
                            senders[worker].send(Task::Verify(entry)).map_err(|_| {
                                io::Error::other("directory verification worker stopped")
                            })?;
                            active += 1;
                        } else {
                            idle.push(worker);
                        }
                    }
                    Message::Verified { worker, failure } => {
                        active -= 1;
                        let directory = pending[worker]
                            .take()
                            .ok_or_else(|| io::Error::other("unexpected directory verification"))?;
                        complete_directory(&mut scan, directory, failure, &mut invalid);
                        idle.push(worker);
                    }
                    Message::Failed(error) => return Err(error),
                }
            }
            Ok(())
        })();
        cancelled.store(true, Ordering::Release);
        drop(received);
        drop(senders);
        result
    });
    outcome?;
    remove_invalid_nodes(&mut scan.nodes, &invalid)?;
    scan.issue(
        &root,
        &io::Error::new(
            io::ErrorKind::Unsupported,
            super::windows_dirscan::UNFENCED_DIRECTORY_ISSUE,
        ),
    );
    scan.emit(ScanEvent::DiscoveryFinished);
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(interrupted());
    }
    // This foreground fallback returns only the snapshot to its caller.
    // Avoid building a second per-entry observation map that it discards.
    scan.finish(previous, started)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_compacts_interleaved_nodes_and_remaps_parents() {
        let root = tempfile::tempdir().unwrap();
        let bad = root.path().join("bad");
        let good = root.path().join("good");
        fs::create_dir(&bad).unwrap();
        fs::create_dir(&good).unwrap();
        fs::write(bad.join("child"), b"bad").unwrap();
        fs::write(good.join("child"), b"good").unwrap();
        let mut callback = |_: ScanEvent<'_>| ControlFlow::Continue(());
        let mut scan = Scan::new(&mut callback);
        for (parent, path) in [
            (None, root.path().to_owned()),
            (Some(0), bad.clone()),
            (Some(0), good.clone()),
            (Some(1), bad.join("child")),
            (Some(2), good.join("child")),
        ] {
            let (observation, issues) = native::observe(&path).unwrap();
            scan.add(parent, observation, issues);
        }
        let invalid = 3..4;
        remove_invalid_nodes(&mut scan.nodes, std::slice::from_ref(&invalid)).unwrap();
        assert_eq!(scan.nodes.len(), 4);
        assert_eq!(scan.nodes[3].entry.path, good.join("child"));
        assert_eq!(scan.nodes[3].parent, Some(2));
    }

    #[test]
    fn concurrent_verification_matches_native_tree() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..128 {
            let directory = root.path().join(format!("directory-{index:03}"));
            fs::create_dir(&directory).unwrap();
            for file in 0..3 {
                fs::write(
                    directory.join(format!("file-{file}")),
                    vec![1; index + file + 1],
                )
                .unwrap();
            }
        }
        let fast = scan(root.path(), None, 8, |_| ControlFlow::Continue(()))
            .unwrap()
            .snapshot;
        let native = NativeSnapshotProvider
            .scan(root.path(), None, |_| ControlFlow::Continue(()))
            .unwrap();
        let entries = |snapshot: &Snapshot| {
            snapshot
                .entries()
                .map(|entry| {
                    (
                        entry.path.clone(),
                        (entry.kind, entry.object, entry.observed_bytes.apparent),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        assert_eq!(entries(&fast), entries(&native));
        assert_eq!(fast.root().descendants, native.root().descendants);
    }

    #[test]
    fn retains_hard_links_and_missing_prior_entries() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        let file = root.path().join("first");
        fs::write(&file, [1u8; 8193]).unwrap();
        fs::hard_link(&file, root.path().join("sub/alias")).unwrap();
        let previous = scan(root.path(), None, 2, |_| ControlFlow::Continue(())).unwrap();
        let root_path = absolute_root(root.path()).unwrap();
        let first = previous
            .snapshot
            .entries()
            .find(|entry| entry.path == root_path.join("first"))
            .unwrap();
        let alias = previous
            .snapshot
            .entries()
            .find(|entry| entry.path == root_path.join("sub/alias"))
            .unwrap();
        assert_eq!(first.object, alias.object);
        assert_eq!(
            previous.snapshot.root().subtree_bytes.apparent,
            Bytes::Partial(8193)
        );
        fs::remove_file(&file).unwrap();
        let current = scan(root.path(), Some(&previous.snapshot), 2, |_| {
            ControlFlow::Continue(())
        })
        .unwrap();
        let retained = current
            .snapshot
            .entries()
            .find(|entry| entry.path == root_path.join("first"))
            .unwrap();
        assert!(retained.stale);
        assert_eq!(current.snapshot.root().coverage, Coverage::Partial);
    }

    #[test]
    fn cancellation_stops_workers() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("file"), b"x").unwrap();
        let error = scan(root.path(), None, 2, |event| {
            if matches!(event, ScanEvent::FileFound) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .err()
        .expect("scan should stop");
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn denied_directory_is_unobserved() {
        let root = tempfile::tempdir().unwrap();
        let denied = root.path().join("denied");
        fs::create_dir(&denied).unwrap();
        fs::write(denied.join("inside"), b"secret").unwrap();
        let acl = super::super::windows_dirscan::windows_security::DenyAcl::apply(
            &denied,
            windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY,
        )
        .unwrap();
        let object = native::observe(&denied).unwrap().0.object.unwrap();
        match super::super::windows_dirinfo::DirectoryReader::open(&denied, object)
            .and_then(|mut reader| reader.next(&denied).transpose())
        {
            Ok(_) => return, // The effective token can bypass this fixture ACL.
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
        }
        let tree = scan(root.path(), None, 2, |_| ControlFlow::Continue(())).unwrap();
        let path = absolute_root(&denied).unwrap();
        let entry = tree
            .snapshot
            .entries()
            .find(|entry| entry.path == path)
            .unwrap();
        assert_eq!(entry.coverage, Coverage::Unobserved);
        assert!(
            tree.snapshot
                .issues()
                .iter()
                .any(|issue| issue.path == path && issue.kind == io::ErrorKind::PermissionDenied)
        );
        assert!(
            !tree
                .snapshot
                .entries()
                .any(|entry| entry.path == path.join("inside"))
        );
        drop(acl);
    }

    #[test]
    fn changed_directory_omits_children_from_final_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("directory");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("file"), b"x").unwrap();
        fs::create_dir(directory.join("nested")).unwrap();
        fs::write(directory.join("nested/grandchild"), b"x").unwrap();
        fs::create_dir(root.path().join("sibling")).unwrap();
        fs::write(root.path().join("sibling/file"), b"ok").unwrap();
        let canonical = absolute_root(&directory).unwrap();
        let mut changed = false;
        let tree = scan(root.path(), None, 2, |event| {
            if let ScanEvent::Observed(observation) = event
                && observation.path == canonical.join("file")
            {
                fs::rename(&directory, root.path().join("old-directory")).unwrap();
                fs::create_dir(&directory).unwrap();
                changed = true;
            }
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(changed);
        let entry = tree
            .snapshot
            .entries()
            .find(|entry| entry.path == canonical)
            .unwrap();
        assert_eq!(entry.coverage, Coverage::Unobserved);
        assert!(
            !tree
                .snapshot
                .entries()
                .any(|entry| entry.path == canonical.join("file"))
        );
        assert!(
            !tree
                .snapshot
                .entries()
                .any(|entry| entry.path == canonical.join("nested/grandchild"))
        );
        assert!(
            tree.snapshot.entries().any(
                |entry| entry.path == absolute_root(&root.path().join("sibling/file")).unwrap()
            )
        );
        assert!(
            tree.snapshot
                .issues()
                .iter()
                .any(|issue| issue.path == canonical)
        );
    }

    #[test]
    fn changed_directory_retains_prior_children_as_stale() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("directory");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("file"), b"original").unwrap();
        let previous = scan(root.path(), None, 2, |_| ControlFlow::Continue(()))
            .unwrap()
            .snapshot;
        let canonical = absolute_root(&directory).unwrap();
        let mut changed = false;
        let current = scan(root.path(), Some(&previous), 2, |event| {
            if let ScanEvent::Observed(observation) = event
                && observation.path == canonical.join("file")
            {
                fs::rename(&directory, root.path().join("old-directory")).unwrap();
                fs::create_dir(&directory).unwrap();
                changed = true;
            }
            ControlFlow::Continue(())
        })
        .unwrap()
        .snapshot;
        assert!(changed);
        let retained = current
            .entries()
            .find(|entry| entry.path == canonical.join("file"))
            .unwrap();
        assert!(retained.stale);
        assert_eq!(retained.coverage, Coverage::Unobserved);
    }

    #[test]
    fn emits_parents_before_descendants() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("one/two")).unwrap();
        fs::write(root.path().join("one/two/file"), b"x").unwrap();
        let mut observed = Vec::new();
        let mut finished = Vec::new();
        let mut sequence = 0usize;
        scan(root.path(), None, 2, |event| {
            sequence += 1;
            if let ScanEvent::Observed(observation) = event {
                observed.push((observation.path.clone(), sequence));
            }
            if let ScanEvent::DirectoryFinished { path, .. } = event {
                finished.push((path.to_owned(), sequence));
            }
            ControlFlow::Continue(())
        })
        .unwrap();
        let root = absolute_root(root.path()).unwrap();
        for path in [
            root.join("one"),
            root.join("one/two"),
            root.join("one/two/file"),
        ] {
            let index = observed
                .iter()
                .position(|(observed, _)| observed == &path)
                .unwrap();
            let parent = path.parent().unwrap();
            let parent_index = observed
                .iter()
                .position(|(observed, _)| observed == parent)
                .unwrap();
            assert!(parent_index < index, "parent must be emitted first");
            if parent != root {
                let ancestor = parent.parent().unwrap();
                let finished_at = finished
                    .iter()
                    .find(|(path, _)| path == ancestor)
                    .unwrap()
                    .1;
                assert!(
                    finished_at < observed[index].1,
                    "ancestor must be verified before scanning its child directory"
                );
            }
        }
    }
}
