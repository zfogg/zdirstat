//! Parallel caller-token directory enumeration for the Windows fallback.
use std::sync::atomic::{AtomicBool, Ordering};

use super::{windows_dirinfo::DirectoryReader, *};

struct Job {
    parent: usize,
    node: Node,
}

struct DirectoryResult {
    worker: usize,
    job: Job,
    children: Vec<Observation>,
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
    jobs: mpsc::Receiver<Job>,
    messages: &mpsc::SyncSender<Message>,
    cancelled: &AtomicBool,
    token: &Option<std::sync::Arc<std::os::windows::io::OwnedHandle>>,
) -> io::Result<()> {
    native::apply_worker_token(token)?;
    let mut reusable_buffer = None;
    let mut discovered = 0u64;
    while let Ok(job) = jobs.recv() {
        if cancelled.load(Ordering::Acquire) {
            return Err(interrupted());
        }
        let path = &job.node.entry.path;
        let mut children = Vec::new();
        let mut listing_error = None;
        let mut failure = None;
        let reader = job
            .node
            .entry
            .object
            .ok_or_else(|| io::Error::other("directory identity unavailable"))
            .and_then(|object| DirectoryReader::open_reusing(path, object, reusable_buffer.take()));
        match reader {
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
                // The coordinator checks this directory immediately before
                // and after publishing its children. Reopening it here adds
                // no identity evidence between those two checks.
            }
            Err(error) => failure = Some(error),
        }
        messages
            .send(Message::Finished(DirectoryResult {
                worker: id,
                job,
                children,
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
) -> io::Result<()> {
    let DirectoryResult {
        job,
        mut children,
        listing_error,
        failure,
        ..
    } = result;
    let Job { parent, mut node } = job;
    let path = node.entry.path.clone();
    let initial = failure.or_else(|| verify_directory(&node.entry).err());
    if let Some(error) = initial {
        node.entry.stale = error.kind() != io::ErrorKind::PermissionDenied;
        node.entry.coverage = Coverage::Unobserved;
        node.retain_missing = true;
        scan.issue(&path, &error);
        scan.nodes[parent] = node;
        scan.emit(ScanEvent::DirectoryFinished {
            path: &path,
            coverage: Coverage::Unobserved,
        });
        return Ok(());
    }
    let first_child = scan.nodes.len();
    let queued = scan.directories.len();
    let mut coverage = Coverage::Partial;
    if let Some(error) = listing_error {
        scan.issue(&path, &error);
    }
    children.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let mut duplicate = false;
    children.dedup_by(|a, b| {
        let same = a.path == b.path;
        duplicate |= same;
        same
    });
    if duplicate {
        scan.issue(
            &path,
            &io::Error::other("directory changed during enumeration"),
        );
    }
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
    if let Err(error) = verify_directory(&node.entry) {
        scan.nodes.truncate(first_child);
        scan.directories.truncate(queued);
        node.entry.stale = true;
        coverage = Coverage::Unobserved;
        scan.issue(&path, &error);
    }
    node.entry.coverage = coverage;
    node.retain_missing = true;
    scan.nodes[parent] = node;
    scan.emit(ScanEvent::DirectoryFinished {
        path: &path,
        coverage,
    });
    Ok(())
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
    let workers = workers.clamp(1, MAX_WORKERS);
    let cancelled = AtomicBool::new(false);
    let mut scan = Scan::new(&mut on_event);
    scan.emit(ScanEvent::Started(&root));
    scan.add(None, root_observation, root_issues);
    let outcome = thread::scope(|scope| {
        let (messages, received) = mpsc::sync_channel::<Message>(workers * 4);
        let mut senders = Vec::with_capacity(workers);
        for id in 0..workers {
            let (sender, jobs) = mpsc::sync_channel::<Job>(1);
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
            let mut active = 0usize;
            loop {
                while !idle.is_empty() && !scan.cancelled {
                    let Some((parent, node)) = scan.next_directory()? else {
                        break;
                    };
                    let id = idle.pop().unwrap();
                    senders[id]
                        .send(Job { parent, node })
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
                        idle.push(result.worker);
                        publish_directory(&mut scan, result)?;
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
            tree.snapshot
                .issues()
                .iter()
                .any(|issue| issue.path == canonical)
        );
    }

    #[test]
    fn emits_parents_before_descendants() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("one/two")).unwrap();
        fs::write(root.path().join("one/two/file"), b"x").unwrap();
        let mut observed = Vec::new();
        scan(root.path(), None, 2, |event| {
            if let ScanEvent::Observed(observation) = event {
                observed.push(observation.path.clone());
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
                .position(|observed| observed == &path)
                .unwrap();
            let parent = path.parent().unwrap();
            let parent_index = observed
                .iter()
                .position(|observed| observed == parent)
                .unwrap();
            assert!(parent_index < index, "parent must be emitted first");
        }
    }
}
