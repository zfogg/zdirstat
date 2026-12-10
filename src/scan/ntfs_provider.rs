//! Convert raw NTFS records into the same snapshot contract as native scans.
use std::{io, num::NonZeroUsize, ops::ControlFlow, path::Path, time::SystemTime};

use ntfs_mft::{MftError, MftFieldState, RawMftEntry, Volume};

use super::{ntfs, *};

#[cfg(windows)]
fn volume_for(root: &Path) -> Result<Volume, MftError> {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
        path::{Component, Prefix},
    };
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;

    let input: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
    let mut buffer = vec![0u16; 32768];
    // SAFETY: input is NUL terminated and the output buffer is writable.
    if unsafe { GetVolumePathNameW(input.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) } == 0
    {
        return Err(MftError::Io(io::Error::last_os_error()));
    }
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    let mount: PathBuf = PathBuf::from(OsString::from_wide(&buffer[..end]))
        .components()
        .collect();
    if mount.parent().is_none()
        && let Some(Component::Prefix(prefix)) = mount.components().next()
    {
        match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                return Volume::from_drive_letter(char::from(letter));
            }
            _ => {}
        }
    }
    // The crate reports errors for mount points it cannot represent. Do not
    // fall through to an ancestor volume: matching record numbers are not
    // proof that two distinct volumes contain the same filesystem object.
    Volume::from_mount_point(mount)
}

#[cfg(not(windows))]
fn volume_for(root: &Path) -> Result<Volume, MftError> {
    use std::os::unix::fs::MetadataExt;
    let root_device = std::fs::metadata(root)?.dev();
    for candidate in root.ancestors() {
        if std::fs::metadata(candidate)?.dev() != root_device {
            return Err(MftError::InvalidMountPoint(
                "could not open the scan root's own filesystem".into(),
            ));
        }
        match Volume::from_mount_point(candidate) {
            Ok(volume) => return Ok(volume),
            Err(MftError::InvalidMountPoint(_)) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(MftError::InvalidMountPoint(
        "no NTFS mount for scan root".into(),
    ))
}

fn present_complete(state: MftFieldState) -> bool {
    matches!(state, MftFieldState::Present { complete: true })
}

fn object_id(entry: &RawMftEntry, volume: u64) -> ObjectId {
    #[cfg(windows)]
    let file = u128::from(entry.file_reference.get());
    #[cfg(not(windows))]
    let file = u128::from(entry.record_number);
    ObjectId { volume, file }
}

fn entry_kind(entry: &RawMftEntry) -> EntryKind {
    if entry.is_reparse_point && (entry.is_directory || entry.reparse_tag == Some(0xA000_000C)) {
        EntryKind::Symlink
    } else if entry.is_directory {
        EntryKind::Directory
    } else {
        EntryKind::File
    }
}

fn observation(
    path: &Path,
    entry: &RawMftEntry,
    evidence: &ntfs::MftEvidence,
    volume: u64,
) -> Observation {
    let kind = entry_kind(entry);
    let data = evidence.metadata.map(|metadata| metadata.unnamed_data);
    let size =
        if evidence.changed_or_unreadable || (entry.is_reparse_point && kind == EntryKind::File) {
            None
        } else {
            match data {
                Some(MftFieldState::Present { complete: true }) => Some(entry.real_size),
                Some(MftFieldState::Absent) => Some(0),
                _ => None,
            }
        };
    let allocated = if size.is_none() {
        Bytes::Unknown
    } else if entry.is_compressed || entry.is_sparse {
        evidence
            .physical_allocation
            .map_or(Bytes::Unknown, Bytes::Known)
    } else if entry.is_resident {
        resident_allocation(entry.real_size)
    } else {
        Bytes::Known(entry.allocated_size)
    };
    let timestamps_complete = !evidence.changed_or_unreadable
        && evidence
            .metadata
            .is_some_and(|metadata| present_complete(metadata.standard_information));
    let timestamp = |value: ntfs_mft::Filetime| {
        (timestamps_complete && !value.is_zero())
            .then(|| value.to_system_time())
            .flatten()
    };
    Observation {
        path: path.to_owned(),
        kind,
        object: Some(object_id(entry, volume)),
        links: Some(entry.hard_link_count.into()),
        bytes: ByteSizes {
            apparent: size.map_or(Bytes::Unknown, Bytes::Known),
            allocated,
        },
        observed_at: SystemTime::now(),
        modified_at: timestamp(entry.si_modified),
        created_at: timestamp(entry.si_created),
    }
}

fn resident_allocation(size: u64) -> Bytes {
    #[cfg(windows)]
    {
        // NTFS reports resident allocations in 8-byte units. The open file may
        // have reserved more than its current EOF, so only claim a lower bound.
        size.checked_add(7)
            .map_or(Bytes::Unknown, |value| Bytes::Partial(value & !7))
    }
    #[cfg(not(windows))]
    {
        // Drivers differ in how they report resident data as allocated blocks.
        let _ = size;
        Bytes::Unknown
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn resident_lower_bound_agrees_with_windows_allocation_units() {
        let fixture = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(fixture.path(), [0u8; 9]).unwrap();
        let native = native::observe(fixture.path()).unwrap().0;
        assert_eq!(native.bytes.allocated, Bytes::Known(16));
        assert_eq!(resident_allocation(9), Bytes::Partial(16));
        assert_eq!(resident_allocation(u64::MAX), Bytes::Unknown);
    }
}

/// Attempt an MFT snapshot; callers can fall back before any events are emitted.
pub(super) fn scan(
    root: &Path,
    previous: Option<&Snapshot>,
    worker_limit: usize,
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
        return Err(io::Error::other("NTFS scan root is not a directory"));
    }
    let root_object = root_observation
        .object
        .ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
    let root_record = (root_object.file as u64) & 0x0000_ffff_ffff_ffff;
    let volume = volume_for(&root).map_err(io::Error::other)?;
    let mft = volume.raw_mft().map_err(io::Error::other)?;
    let workers = NonZeroUsize::new(
        thread::available_parallelism()
            .map_or(1, |v| v.get())
            .min(MAX_WORKERS)
            .min(worker_limit.max(1)),
    )
    .unwrap();
    let records = ntfs::read_records_cancellable(&mft, workers, |processed, total| {
        on_event(ScanEvent::MftProgress {
            processed,
            total,
            verifying: false,
        })
    })?;
    let evidence = ntfs::inspect_records_cancellable(&mft, &records, |processed, total| {
        on_event(ScanEvent::MftProgress {
            processed,
            total,
            verifying: true,
        })
    })?;
    let paths = ntfs::paths_under(&records.entries, root_record, &root)?;
    #[cfg(windows)]
    if u128::from(records.entries[paths[0].record_index].file_reference.get()) != root_object.file {
        return Err(io::Error::other(
            "NTFS scan root identity does not match the MFT",
        ));
    }
    let current_root = native::observe(&root)?.0;
    if current_root.object != Some(root_object) || current_root.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root changed during the scan"));
    }
    let incomplete = records.unaccounted_count != 0
        || records.unknown_bitmap_slots != 0
        || records
            .entries
            .iter()
            .zip(&evidence)
            .any(|(entry, evidence)| {
                entry.record_number >= 24
                    && (evidence.changed_or_unreadable
                        || evidence
                            .metadata
                            .is_none_or(|metadata| !present_complete(metadata.file_names)))
            });
    let mut scan = Scan::new(&mut on_event);
    scan.emit(ScanEvent::Started(&root));
    scan.add(None, root_observation, root_issues);
    for path in paths.iter().skip(1) {
        if entry_kind(&records.entries[path.record_index]) == EntryKind::File {
            scan.emit(ScanEvent::FileFound);
        }
        if scan.cancelled {
            break;
        }
    }
    scan.emit(ScanEvent::DiscoveryFinished);
    for path in paths.iter().skip(1) {
        if scan.cancelled {
            break;
        }
        let entry = &records.entries[path.record_index];
        let observed = observation(
            &path.path,
            entry,
            &evidence[path.record_index],
            root_object.volume,
        );
        scan.add(path.parent, observed, Vec::new());
        if scan.cancelled {
            break;
        }
    }
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    for node in &mut scan.nodes {
        if node.entry.kind == EntryKind::Directory {
            node.entry.coverage = if incomplete {
                Coverage::Partial
            } else {
                Coverage::Complete
            };
            node.retain_missing = incomplete;
        }
    }
    if incomplete {
        scan.issue(
            &root,
            &io::Error::other("NTFS MFT records changed or could not be inspected completely"),
        );
    }
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    let direct: HashMap<_, _> = scan
        .nodes
        .iter()
        .map(|node| (node.entry.path.clone(), (node.entry.coverage, node.links)))
        .collect();
    let mut tree = scan.finish(previous, started)?;
    tree.observations = tree
        .snapshot
        .entries()
        .filter(|entry| !entry.stale)
        .filter_map(|entry| {
            direct
                .get(&entry.path)
                .copied()
                .map(|value| (entry.id, value))
        })
        .collect();
    Ok(tree)
}

fn stage_paths(
    staged: &mut crate::index::mft_staging::MftStage,
    root: &Path,
    root_number: u64,
    root_reference: u64,
    total: u64,
    on_event: &mut impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<()> {
    use std::path::Component;
    staged.append_path(
        i64::try_from(root_number).map_err(io::Error::other)?,
        root,
        None,
    )?;
    staged.visit_directory(root_reference)?;
    let mut discovered = 0_u64;
    while let Some(parent) = staged.next_path()? {
        discovered += 1;
        if discovered.is_multiple_of(256)
            && on_event(ScanEvent::MftProgress {
                processed: discovered,
                total,
                verifying: true,
            })
            .is_break()
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        let record = staged
            .record(parent.record)?
            .ok_or_else(|| io::Error::other("missing staged MFT record"))?;
        if record.directory && !record.reparse {
            let mut after_record = -1;
            let mut after_name = Vec::new();
            loop {
                let links = staged.links(record.reference, after_record, &after_name)?;
                if links.is_empty() {
                    break;
                }
                for (number, name) in links {
                    after_record = number;
                    after_name = name;
                    if number == i64::try_from(root_number).map_err(io::Error::other)? {
                        continue;
                    }
                    let utf16: Vec<u16> =
                        bincode::deserialize(&after_name).map_err(io::Error::other)?;
                    #[cfg(windows)]
                    let name = {
                        use std::os::windows::ffi::OsStringExt;
                        std::ffi::OsString::from_wide(&utf16)
                    };
                    #[cfg(unix)]
                    let name = std::ffi::OsString::from(
                        String::from_utf16(&utf16).map_err(io::Error::other)?,
                    );
                    let mut parts = Path::new(&name).components();
                    if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some()
                    {
                        return Err(io::Error::other("invalid NTFS path component"));
                    }
                    let path = parent.path.join(name);
                    if staged.owns_path(&path) {
                        continue;
                    }
                    let child = staged
                        .record(number)?
                        .ok_or_else(|| io::Error::other("missing staged MFT child"))?;
                    if child.directory && !child.reparse {
                        staged.visit_directory(child.reference)?;
                    }
                    staged.append_path(number, &path, Some(parent.position))?;
                }
            }
        }
        staged.finish_path(parent.position)?;
    }
    Ok(())
}

/// Collect a complete MFT scan into a disk-backed traversal stage.
pub(super) fn scan_staged(
    root: &Path,
    worker_limit: usize,
    staging_directory: &Path,
    mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<StagedScan> {
    use crate::index::mft_staging::MftStage;
    use std::cell::Cell;

    let started_at = SystemTime::now();
    let root = absolute_root(root)?;
    let (root_observation, root_issues) = native::observe(&root)?;
    if root_observation.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root is not a directory"));
    }
    let root_object = root_observation
        .object
        .ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
    let root_number = (root_object.file as u64) & 0x0000_ffff_ffff_ffff;
    let volume = volume_for(&root).map_err(io::Error::other)?;
    let mft = volume.raw_mft().map_err(io::Error::other)?;
    let total = mft.record_count();
    let workers = NonZeroUsize::new(
        thread::available_parallelism()
            .map_or(1, |v| v.get())
            .min(MAX_WORKERS)
            .min(worker_limit.max(1)),
    )
    .unwrap();
    let mut staged = MftStage::new(staging_directory)?;
    let mut incomplete = false;
    let progress = Cell::new(0);
    let cancelled = Cell::new(false);
    ntfs::visit_record_batches(
        &mft,
        workers,
        |done, _| {
            progress.set(done);
            if cancelled.get() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
        |entries| {
            if on_event(ScanEvent::MftProgress {
                processed: progress.get(),
                total,
                verifying: false,
            })
            .is_break()
            {
                cancelled.set(true);
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "NTFS scan cancelled",
                ));
            }
            let records = ntfs::MftRecords {
                entries,
                unaccounted_slots: Vec::new(),
                unaccounted_count: 0,
                unknown_bitmap_slots: 0,
            };
            ntfs::inspect_records_visit(
                &mft,
                &records,
                |_, _| ControlFlow::Continue(()),
                |entry, evidence| {
                    if entry.record_number >= total {
                        return Err(io::Error::other(
                            "NTFS reader returned an out-of-range record",
                        ));
                    }
                    let uncertain = entry.record_number >= 24
                        && (evidence.changed_or_unreadable
                            || evidence
                                .metadata
                                .is_none_or(|metadata| !present_complete(metadata.file_names)));
                    incomplete |= uncertain;
                    let value = observation(Path::new(""), entry, &evidence, root_object.volume);
                    staged.insert_record(
                        entry.record_number,
                        entry.file_reference.get(),
                        entry.is_used && entry.is_directory,
                        entry.is_reparse_point,
                        &value,
                    )?;
                    if entry.is_used
                        && entry.base_reference().is_none()
                        && entry.record_number >= 24
                    {
                        for link in &entry.links {
                            if link.namespace != ntfs_mft::FileNameNamespace::Dos {
                                staged.insert_link(
                                    link.parent_reference.get(),
                                    entry.record_number,
                                    link.file_name.as_utf16(),
                                )?;
                            }
                        }
                        if !entry.file_name.is_empty()
                            && !entry.links.iter().any(|link| {
                                link.parent_reference == entry.parent_reference
                                    && link.file_name == entry.file_name
                            })
                        {
                            staged.insert_link(
                                entry.parent_reference.get(),
                                entry.record_number,
                                entry.file_name.as_utf16(),
                            )?;
                        }
                    }
                    Ok(())
                },
            )?;
            if on_event(ScanEvent::MftProgress {
                processed: progress.get(),
                total,
                verifying: true,
            })
            .is_break()
            {
                cancelled.set(true);
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "NTFS scan cancelled",
                ));
            }
            Ok(())
        },
    )?;
    for number in 0..total {
        if number % 8192 == 0
            && on_event(ScanEvent::MftProgress {
                processed: number,
                total,
                verifying: true,
            })
            .is_break()
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        match mft.bitmap_usage(number) {
            Some(true)
                if !staged.has_record(i64::try_from(number).map_err(io::Error::other)?)? =>
            {
                if !matches!(mft.read_record(number), Ok(Some(entry)) if entry.is_used && entry.base_reference().is_some())
                {
                    incomplete = true;
                }
            }
            None => incomplete = true,
            _ => {}
        }
    }
    let root_record = staged
        .record(i64::try_from(root_number).map_err(io::Error::other)?)?
        .ok_or_else(|| io::Error::other("scan root is missing from the NTFS MFT"))?;
    if !root_record.directory {
        return Err(io::Error::other("NTFS scan root is not a directory record"));
    }
    #[cfg(windows)]
    if u128::from(root_record.reference) != root_object.file {
        return Err(io::Error::other(
            "NTFS scan root identity does not match the MFT",
        ));
    }
    let current_root = native::observe(&root)?.0;
    if current_root.object != Some(root_object) || current_root.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root changed during the scan"));
    }
    stage_paths(
        &mut staged,
        &root,
        root_number,
        root_record.reference,
        total,
        &mut on_event,
    )?;
    let mut scan = Scan::new(&mut on_event);
    scan.stage = Some(DiskTree::new(staging_directory)?);
    scan.emit(ScanEvent::Started(&root));
    let mut after = -1;
    loop {
        let page = staged.paths(after)?;
        if page.is_empty() {
            break;
        }
        for item in page {
            after = item.position;
            if item.parent.is_some()
                && staged
                    .record(item.record)?
                    .ok_or_else(|| io::Error::other("missing staged MFT record"))?
                    .observation
                    .kind
                    == EntryKind::File
            {
                scan.emit(ScanEvent::FileFound);
            }
        }
        if scan.cancelled {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
    }
    scan.emit(ScanEvent::DiscoveryFinished);
    let mut after = -1;
    loop {
        let page = staged.paths(after)?;
        if page.is_empty() {
            break;
        }
        for item in page {
            after = item.position;
            let record = staged
                .record(item.record)?
                .ok_or_else(|| io::Error::other("missing staged MFT record"))?;
            let mut value = if item.parent.is_none() {
                root_observation.clone()
            } else {
                record.observation
            };
            value.path = item.path;
            let parent = item
                .parent
                .map(usize::try_from)
                .transpose()
                .map_err(io::Error::other)?;
            let issues = if parent.is_none() {
                root_issues
                    .iter()
                    .map(|error| io::Error::new(error.kind(), error.to_string()))
                    .collect()
            } else {
                Vec::new()
            };
            scan.add(parent, value, issues);
            if let Some(error) = scan.stage_error.take() {
                return Err(error);
            }
            if scan.cancelled {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "NTFS scan cancelled",
                ));
            }
            if record.directory && !record.reparse {
                let position = usize::try_from(item.position).map_err(io::Error::other)?;
                let tree = scan.stage.as_mut().expect("MFT disk stage");
                let mut node = tree.get(position)?;
                // Until a journal fence proves continuity, absent names cannot
                // safely delete entries from the previously committed index.
                node.entry.coverage = Coverage::Partial;
                node.retain_missing = true;
                tree.finish_directory(position, &node)?;
            }
        }
    }
    if incomplete {
        scan.issue(
            &root,
            &io::Error::other("NTFS MFT records changed or could not be inspected completely"),
        );
    }
    scan.issue(
        &root,
        &io::Error::new(io::ErrorKind::Unsupported, UNFENCED_NTFS_ISSUE),
    );
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "NTFS scan cancelled",
        ));
    }
    let finished_at = SystemTime::now();
    Ok(StagedScan {
        stage: scan.stage.take().expect("MFT disk stage"),
        issues: scan.issues,
        failed_paths: scan.failed_paths,
        root_error: None,
        times: SnapshotTimes {
            started_at,
            finished_at,
            reference_at: finished_at,
        },
    })
}

#[cfg(test)]
mod staged_paths_tests {
    use super::*;
    use crate::index::mft_staging::MftStage;

    fn value(kind: EntryKind, file: u128) -> Observation {
        Observation {
            path: PathBuf::new(),
            kind,
            object: Some(ObjectId { volume: 1, file }),
            links: Some(1),
            bytes: ByteSizes {
                apparent: Bytes::Known(5),
                allocated: Bytes::Unknown,
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        }
    }

    #[test]
    fn disk_queue_reconstructs_paged_hardlinks_and_rejects_directory_cycles() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let mut stage = MftStage::new(temp.path()).unwrap();
        stage
            .insert_record(5, 100, true, false, &value(EntryKind::Directory, 5))
            .unwrap();
        stage
            .insert_record(25, 200, true, false, &value(EntryKind::Directory, 25))
            .unwrap();
        stage
            .insert_record(26, 300, false, false, &value(EntryKind::File, 26))
            .unwrap();
        stage
            .insert_link(100, 25, &"sub".encode_utf16().collect::<Vec<_>>())
            .unwrap();
        for n in 0..300 {
            stage
                .insert_link(
                    100,
                    26,
                    &format!("file{n:03}").encode_utf16().collect::<Vec<_>>(),
                )
                .unwrap();
        }
        stage
            .insert_link(200, 26, &"alias".encode_utf16().collect::<Vec<_>>())
            .unwrap();
        stage_paths(&mut stage, &root, 5, 100, 400, &mut |_| {
            ControlFlow::Continue(())
        })
        .unwrap();
        let mut cursor = -1;
        let mut paths = Vec::new();
        loop {
            let page = stage.paths(cursor).unwrap();
            if page.is_empty() {
                break;
            }
            cursor = page.last().unwrap().position;
            paths.extend(page.into_iter().map(|entry| entry.path));
        }
        assert_eq!(paths.len(), 303);
        assert!(paths.contains(&root.join("file000")));
        assert!(paths.contains(&root.join("file299")));
        assert!(paths.contains(&root.join("sub/alias")));
        let mut cycle = MftStage::new(temp.path()).unwrap();
        cycle
            .insert_record(5, 100, true, false, &value(EntryKind::Directory, 5))
            .unwrap();
        cycle
            .insert_record(25, 200, true, false, &value(EntryKind::Directory, 25))
            .unwrap();
        cycle
            .insert_link(100, 25, &"sub".encode_utf16().collect::<Vec<_>>())
            .unwrap();
        cycle
            .insert_link(200, 25, &"again".encode_utf16().collect::<Vec<_>>())
            .unwrap();
        assert!(
            stage_paths(&mut cycle, &root, 5, 100, 30, &mut |_| {
                ControlFlow::Continue(())
            })
            .is_err()
        );
    }
}
