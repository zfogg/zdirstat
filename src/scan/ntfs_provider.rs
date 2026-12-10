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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn verify_scoped_root<R: io::Read + io::Seek>(
    index: &mut super::ntfs_index::DirectoryIndex<R>,
    root: &Path,
    mount: &Path,
    expected: u64,
    root_object: ObjectId,
    mut progress: impl FnMut() -> ControlFlow<()>,
) -> io::Result<()> {
    use super::ntfs_index::{Namespace, Visit};
    use std::{os::unix::fs::MetadataExt, path::Component};
    let canonical_root = std::fs::canonicalize(root)?;
    let mount = std::fs::canonicalize(mount)?;
    let metadata = std::fs::metadata(&mount)?;
    if metadata.dev() != root_object.volume {
        return Err(io::Error::other("scan root and NTFS mount differ"));
    }
    let relative = canonical_root
        .strip_prefix(&mount)
        .map_err(|_| io::Error::other("scan root is outside its NTFS mount"))?;
    let mut reference = index.root_reference()?;
    if metadata.ino() != (reference & 0x0000_ffff_ffff_ffff) {
        return Err(io::Error::other(
            "native mount identity does not match NTFS root",
        ));
    }
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::other("invalid scoped root component"));
        };
        let name: Vec<u16> = name
            .to_str()
            .ok_or_else(|| {
                io::Error::other("scoped root name is not representable as NTFS UTF-16")
            })?
            .encode_utf16()
            .collect();
        let mut matched = None;
        let mut ambiguous = false;
        let mut cancelled = false;
        let status = index.visit_children(
            reference,
            || false,
            |child| {
                if progress().is_break() {
                    cancelled = true;
                    return ControlFlow::Break(());
                }
                if child.namespace != Namespace::Dos && child.directory && child.name == name {
                    if matched.is_some_and(|previous| previous != child.reference) {
                        ambiguous = true;
                    }
                    matched = Some(child.reference);
                }
                ControlFlow::Continue(())
            },
        )?;
        if cancelled {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS root verification cancelled",
            ));
        }
        if status != Visit::Complete || ambiguous {
            return Err(io::Error::other("ambiguous NTFS scoped root"));
        }
        reference = matched
            .ok_or_else(|| io::Error::other("native scoped root is missing from NTFS index"))?;
    }
    if reference != expected || (reference & 0x0000_ffff_ffff_ffff) != root_object.file as u64 {
        return Err(io::Error::other(
            "native scoped root does not match its NTFS reference",
        ));
    }
    Ok(())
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

pub(super) fn entry_kind(entry: &RawMftEntry) -> EntryKind {
    if entry.is_reparse_point && (entry.is_directory || entry.reparse_tag == Some(0xA000_000C)) {
        EntryKind::Symlink
    } else if entry.is_directory {
        EntryKind::Directory
    } else {
        EntryKind::File
    }
}

pub(super) fn observation(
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

#[expect(
    clippy::too_many_arguments,
    reason = "scan context, provider and callback are independent"
)]
fn scan_scoped<R, F, P>(
    index: super::ntfs_index::DirectoryIndex<R>,
    root: &Path,
    root_reference: u64,
    root_object: ObjectId,
    root_observation: Observation,
    root_issues: Vec<io::Error>,
    previous: Option<&Snapshot>,
    started: SystemTime,
    workers: usize,
    open_verified: F,
    on_event: &mut P,
) -> io::Result<ScanTree>
where
    R: io::Read + io::Seek + Send,
    F: Fn() -> io::Result<Volume> + Sync,
    P: FnMut(ScanEvent<'_>) -> ControlFlow<()>,
{
    use super::bounded_pipeline::Event;
    use std::sync::atomic::AtomicBool;
    let mut scan = Scan::new(on_event);
    scan.add(None, root_observation, root_issues);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    let mut parents = HashMap::from([(root.to_owned(), 0usize)]);
    let mut publication_error = None;
    let cancelled = AtomicBool::new(false);
    let result = super::ntfs_pipeline::run_scoped(
        index,
        root.to_owned(),
        root_reference,
        root_object.volume,
        &cancelled,
        workers.saturating_mul(4).max(1),
        workers,
        open_verified,
        |event| {
            match event {
                Event::Discovered => scan.emit(ScanEvent::FileFound),
                Event::DiscoveryFinished => scan.emit(ScanEvent::DiscoveryFinished),
                Event::Processed(observation) => {
                    let parent = observation
                        .path
                        .parent()
                        .and_then(|path| parents.get(path).copied());
                    let Some(parent) = parent else {
                        publication_error = Some(io::Error::other(
                            "NTFS observation arrived before its parent",
                        ));
                        return ControlFlow::Break(());
                    };
                    let path = observation.path.clone();
                    let directory = observation.kind == EntryKind::Directory;
                    let id = scan.nodes.len();
                    scan.add(Some(parent), observation, Vec::new());
                    if directory {
                        parents.insert(path, id);
                    }
                }
            }
            if scan.cancelled {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    );
    if let Some(error) = publication_error {
        return Err(error);
    }
    result?;
    let current = native::observe(root)?.0;
    if current.object != Some(root_object) || current.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root changed during the scan"));
    }
    for node in &mut scan.nodes {
        if node.entry.kind == EntryKind::Directory {
            node.entry.coverage = Coverage::Partial;
            node.retain_missing = true;
        }
    }
    scan.issue(
        root,
        &io::Error::new(io::ErrorKind::Unsupported, UNFENCED_NTFS_ISSUE),
    );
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

#[cfg(all(test, target_os = "linux"))]
mod scoped_identity_tests {
    use super::*;
    use std::{io::BufReader, os::unix::fs::MetadataExt};

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn rejects_scoped_root_identity_or_sequence_mismatch() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = mount.join("sample");
        let metadata = std::fs::metadata(&root).unwrap();
        let object = ObjectId {
            volume: metadata.dev(),
            file: u128::from(metadata.ino()),
        };
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(metadata.ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let reader = super::super::ntfs_volume::open(&volume).unwrap();
        let mut index =
            super::super::ntfs_index::DirectoryIndex::new(BufReader::new(reader)).unwrap();
        verify_scoped_root(&mut index, &root, &mount, reference, object, || {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(
            verify_scoped_root(
                &mut index,
                &root,
                &mount,
                reference ^ (1 << 48),
                object,
                || ControlFlow::Continue(())
            )
            .is_err()
        );
        let wrong_volume = ObjectId {
            volume: object.volume.wrapping_add(1),
            ..object
        };
        assert!(
            verify_scoped_root(&mut index, &root, &mount, reference, wrong_volume, || {
                ControlFlow::Continue(())
            })
            .is_err()
        );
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
    let scoped = root_record != 5;
    let mut scoped_reader = if scoped {
        Some(super::ntfs_volume::open(&volume)?)
    } else {
        None
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let pinned_device = scoped_reader
        .as_ref()
        .map(|reader| reader.pin_device())
        .transpose()?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let pinned_volume = {
        use std::os::fd::AsRawFd;
        let prefix = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        pinned_device
            .as_ref()
            .map(|file| {
                Volume::from_device_path(format!("{prefix}/{}", file.as_raw_fd()))
                    .map_err(io::Error::other)
            })
            .transpose()?
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mft_volume = pinned_volume.as_ref().unwrap_or(&volume);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let mft_volume = &volume;
    let mft = mft_volume.raw_mft().map_err(io::Error::other)?;
    let workers = NonZeroUsize::new(
        thread::available_parallelism()
            .map_or(1, |v| v.get())
            .min(MAX_WORKERS)
            .min(worker_limit.max(1)),
    )
    .unwrap();
    // The volume root benefits from the parallel whole-MFT path. For a
    // subtree, enumerate its directory indexes so unrelated volume records do
    // not dominate latency or memory. Any unsafe observation falls back to
    // native traversal before snapshot observations have been emitted.
    let records = if scoped {
        if on_event(ScanEvent::Started(&root)).is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "filesystem scan cancelled",
            ));
        }
        let root_entry = mft
            .read_record(root_record)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("NTFS scan root is missing"))?;
        #[cfg(windows)]
        if u128::from(root_entry.file_reference.get()) != root_object.file {
            return Err(io::Error::other(
                "NTFS scan root identity does not match the MFT",
            ));
        }
        let reader = scoped_reader.take().expect("scoped volume reader");
        #[cfg_attr(windows, allow(unused_mut))]
        let mut index = super::ntfs_index::DirectoryIndex::new(std::io::BufReader::with_capacity(
            1024 * 1024,
            reader,
        ))?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        verify_scoped_root(
            &mut index,
            &root,
            volume
                .mount_point()
                .ok_or_else(|| io::Error::other("missing NTFS mount root"))?,
            root_entry.file_reference.get(),
            root_object,
            || on_event(ScanEvent::Discovering),
        )?;
        #[cfg(windows)]
        if index.volume_serial() != root_object.volume {
            return Err(io::Error::other(
                "NTFS index volume does not match scan root",
            ));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let source = {
            use std::os::fd::AsRawFd;
            let fd = pinned_device
                .as_ref()
                .expect("pinned scoped device")
                .as_raw_fd();
            let prefix = if cfg!(target_os = "linux") {
                "/proc/self/fd"
            } else {
                "/dev/fd"
            };
            format!("{prefix}/{fd}")
        };
        let expected_reference = root_entry.file_reference.get();
        let open_verified = || -> io::Result<Volume> {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let candidate = Volume::from_device_path(&source).map_err(io::Error::other)?;
            #[cfg(windows)]
            let candidate = volume_for(&root).map_err(io::Error::other)?;
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            let candidate = volume_for(&root).map_err(io::Error::other)?;
            #[cfg(windows)]
            {
                let reader = super::ntfs_volume::open(&candidate)?;
                let index = super::ntfs_index::DirectoryIndex::new(reader)?;
                if index.volume_serial() != root_object.volume {
                    return Err(io::Error::other("NTFS worker volume changed"));
                }
            }
            let raw = candidate.raw_mft().map_err(io::Error::other)?;
            let entry = raw
                .read_record(root_record)
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("NTFS worker root is unavailable"))?;
            if entry.file_reference.get() != expected_reference
                || native::observe(&root)?.0.object != Some(root_object)
            {
                return Err(io::Error::other("NTFS worker root changed"));
            }
            Ok(candidate)
        };
        return scan_scoped(
            index,
            &root,
            expected_reference,
            root_object,
            root_observation,
            root_issues,
            previous,
            started,
            workers.get(),
            open_verified,
            &mut on_event,
        );
    } else {
        ntfs::read_records_cancellable(&mft, workers, |processed, total| {
            on_event(ScanEvent::MftProgress {
                processed,
                total,
                verifying: false,
            })
        })?
    };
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
    let incomplete_evidence = records.unaccounted_count != 0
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
    if !scoped {
        scan.emit(ScanEvent::Started(&root));
    }
    scan.add(None, root_observation, root_issues);
    for path in paths.iter().skip(1) {
        if !scoped && entry_kind(&records.entries[path.record_index]) == EntryKind::File {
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
    // Live MFT enumeration is not atomic. Without journal continuity or a
    // stable snapshot, omissions must not be committed as confirmed deletions.
    for node in &mut scan.nodes {
        if node.entry.kind == EntryKind::Directory {
            node.entry.coverage = Coverage::Partial;
            node.retain_missing = true;
        }
    }
    if incomplete_evidence {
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
