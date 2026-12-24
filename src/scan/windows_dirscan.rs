//! User-token Windows directory scan using batched native metadata.
//!
//! This is a separate source from raw MFT scanning. It never opens a volume,
//! and records unknown hard-link counts and incomplete allocation evidence.
use super::{windows_dirinfo::DirectoryReader, *};

pub(super) const UNFENCED_DIRECTORY_ISSUE: &str =
    "Windows batched directory scan is provisional: individual file identities were not rechecked";

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../tests/support/windows_security.rs"]
pub(super) mod windows_security;

/// Scan under the caller's effective token. Unsupported root enumeration is
/// returned before any observations so the caller may safely use the walker.
pub(super) fn scan(
    root: &Path,
    previous: Option<&Snapshot>,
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
    let mut root_reader = DirectoryReader::open(&root, root_object)?;
    let first = root_reader.next(&root).transpose()?;

    let mut scan = Scan::new(&mut on_event);
    scan.emit(ScanEvent::Started(&root));
    scan.add(None, root_observation, root_issues);
    let mut first_reader = Some((root_reader, first));
    let mut reusable_buffer = None;
    let mut count = 0u64;
    while let Some((parent, mut node)) = scan.next_directory()? {
        if scan.cancelled {
            break;
        }
        let path = node.entry.path.clone();
        let initial = if parent == 0 {
            Ok(first_reader.take().expect("root reader"))
        } else {
            node.entry
                .object
                .ok_or_else(|| io::Error::other("directory identity unavailable"))
                .and_then(|object| {
                    DirectoryReader::open_reusing(&path, object, reusable_buffer.take())
                })
                .map(|reader| (reader, None))
        };
        let (mut reader, first) = match initial {
            Ok(reader) => reader,
            Err(error) => {
                node.entry.coverage = Coverage::Unobserved;
                node.retain_missing = true;
                scan.issue(&path, &error);
                scan.nodes[parent] = node;
                scan.emit(ScanEvent::DirectoryFinished {
                    path: &path,
                    coverage: Coverage::Unobserved,
                });
                continue;
            }
        };
        let first_child = scan.nodes.len();
        let queued = scan.directories.len();
        let mut children = Vec::new();
        let mut listing_error = None;
        if let Some(first) = first {
            children.try_reserve(1).map_err(io::Error::other)?;
            children.push(first);
        }
        while let Some(result) = reader.next(&path) {
            match result {
                Ok(value) => {
                    children.try_reserve(1).map_err(io::Error::other)?;
                    children.push(value);
                    count += 1;
                    if count % 256 == 0 {
                        scan.emit(ScanEvent::Discovering);
                        if scan.cancelled {
                            break;
                        }
                    }
                }
                Err(error) => {
                    listing_error = Some(error);
                    break;
                }
            }
        }
        reusable_buffer = Some(reader.into_buffer());
        if scan.cancelled {
            break;
        }
        if let Err(error) = check_directory(&node.entry) {
            node.entry.stale = true;
            node.entry.coverage = Coverage::Unobserved;
            node.retain_missing = true;
            scan.issue(&path, &error);
            scan.nodes[parent] = node;
            scan.emit(ScanEvent::DirectoryFinished {
                path: &path,
                coverage: Coverage::Unobserved,
            });
            continue;
        }
        // Directory-entry metadata is read under the caller's permissions, but
        // individual children are not reopened. Keep omissions provisional so
        // a live rename cannot be committed as a confirmed deletion.
        let mut coverage = Coverage::Partial;
        if let Some(error) = listing_error {
            scan.issue(&path, &error);
        }
        // A changing directory can return the same path twice across batches.
        // Do not publish two identities for one path or claim full coverage.
        children.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let mut duplicate = false;
        children.dedup_by(|a, b| {
            let same = a.path == b.path;
            duplicate |= same;
            same
        });
        if duplicate {
            coverage = Coverage::Partial;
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
                coverage = Coverage::Partial;
                match native::observe(&child.path) {
                    Ok((replacement, issues)) if issues.is_empty() => child = replacement,
                    Ok((_, issues)) => {
                        coverage = Coverage::Partial;
                        for error in issues {
                            scan.issue(&child.path, &error);
                        }
                        continue;
                    }
                    Err(error) => {
                        coverage = Coverage::Partial;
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
        if let Err(error) = check_directory(&node.entry) {
            scan.nodes.truncate(first_child);
            scan.directories.truncate(queued);
            node.entry.stale = true;
            coverage = Coverage::Unobserved;
            scan.issue(&path, &error);
        }
        node.entry.coverage = coverage;
        node.retain_missing = coverage != Coverage::Complete;
        scan.nodes[parent] = node;
        scan.emit(ScanEvent::DirectoryFinished {
            path: &path,
            coverage,
        });
    }
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    scan.issue(
        &root,
        &io::Error::new(io::ErrorKind::Unsupported, UNFENCED_DIRECTORY_ISSUE),
    );
    scan.emit(ScanEvent::DiscoveryFinished);
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    scan.finish_with_observations(previous, started)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_token_scan_preserves_paths_and_hard_link_identity() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        let file = root.path().join("first");
        fs::write(&file, [1u8; 8193]).unwrap();
        fs::hard_link(&file, root.path().join("sub/alias")).unwrap();
        let root_path = absolute_root(root.path()).unwrap();
        let tree = scan(root.path(), None, |_| ControlFlow::Continue(())).unwrap();
        let first = tree
            .snapshot
            .entries()
            .find(|entry| entry.path == root_path.join("first"))
            .unwrap();
        let alias = tree
            .snapshot
            .entries()
            .find(|entry| entry.path == root_path.join("sub/alias"))
            .unwrap();
        assert_eq!(first.object, alias.object);
        assert_eq!(first.observed_bytes.apparent, Bytes::Known(8193));
        assert_eq!(alias.observed_bytes.apparent, Bytes::Known(8193));
        assert_eq!(
            tree.snapshot.root().subtree_bytes.apparent,
            Bytes::Partial(8193)
        );
        assert_eq!(tree.observations[&first.id].1, None);
        assert_eq!(tree.snapshot.root().coverage, Coverage::Partial);
    }

    #[test]
    fn user_token_scan_honors_cancellation() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("file"), b"x").unwrap();
        let error = scan(root.path(), None, |event| {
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
    fn provisional_scan_retains_a_missing_previous_entry() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("missing-later");
        fs::write(&file, b"known").unwrap();
        let previous = scan(root.path(), None, |_| ControlFlow::Continue(())).unwrap();
        fs::remove_file(&file).unwrap();
        let current = scan(root.path(), Some(&previous.snapshot), |_| {
            ControlFlow::Continue(())
        })
        .unwrap();
        let path = absolute_root(&file).unwrap();
        let retained = current
            .snapshot
            .entries()
            .find(|entry| entry.path == path)
            .unwrap();
        assert!(retained.stale);
        assert_eq!(retained.coverage, Coverage::Unobserved);
        assert_eq!(current.snapshot.root().coverage, Coverage::Partial);
    }

    #[test]
    fn user_token_scan_reports_denied_subdirectory() {
        let root = tempfile::tempdir().unwrap();
        let denied = root.path().join("denied");
        fs::create_dir(&denied).unwrap();
        fs::write(denied.join("inside"), b"secret").unwrap();
        let acl = windows_security::DenyAcl::apply(
            &denied,
            windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY,
        )
        .unwrap();
        let object = native::observe(&denied).unwrap().0.object.unwrap();
        match DirectoryReader::open(&denied, object)
            .and_then(|mut reader| reader.next(&denied).transpose())
        {
            Ok(_) => return, // The effective token can bypass this fixture ACL.
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
        }
        let tree = scan(root.path(), None, |_| ControlFlow::Continue(())).unwrap();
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
}
