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
    // The volume root benefits from the parallel whole-MFT path. For a
    // subtree, enumerate its directory indexes so unrelated volume records do
    // not dominate latency or memory. Any unsafe observation falls back to
    // native traversal before snapshot observations have been emitted.
    let scoped = root_record != 5;
    let mut scoped_files = 0usize;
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
        let reader = super::ntfs_volume::open(&volume)?;
        let mut index = super::ntfs_index::DirectoryIndex::new(std::io::BufReader::with_capacity(
            1024 * 1024,
            reader,
        ))?;
        #[cfg(windows)]
        if index.volume_serial() != root_object.volume {
            return Err(io::Error::other(
                "NTFS index volume does not match scan root",
            ));
        }
        ntfs::read_scoped_records(
            &mut index,
            &mft,
            root_entry.file_reference.get(),
            |_, found_file| {
                if found_file {
                    scoped_files = scoped_files.saturating_add(1);
                }
                on_event(if found_file {
                    ScanEvent::FileFound
                } else {
                    ScanEvent::Discovering
                })
            },
        )?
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
    if scoped
        && paths
            .iter()
            .skip(1)
            .filter(|path| entry_kind(&records.entries[path.record_index]) == EntryKind::File)
            .count()
            != scoped_files
    {
        return Err(io::Error::other(
            "NTFS scoped discovery and reconstructed paths disagree",
        ));
    }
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
