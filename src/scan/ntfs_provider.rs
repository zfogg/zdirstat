//! Convert raw NTFS records into the same snapshot contract as native scans.
use std::{io, num::NonZeroUsize, ops::ControlFlow, path::Path, time::SystemTime};

use ntfs_mft::{MftError, MftFieldState, RawMftEntry, Volume};

use super::{ntfs, *};

fn volume_for(root: &Path) -> Result<Volume, MftError> {
    for candidate in root.ancestors() {
        #[cfg(windows)]
        if candidate.parent().is_none() {
            use std::path::{Component, Prefix};
            if let Some(Component::Prefix(prefix)) = candidate.components().next() {
                match prefix.kind() {
                    Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                        return Volume::from_drive_letter(char::from(letter));
                    }
                    _ => {}
                }
            }
        }
        match Volume::from_mount_point(candidate) {
            Ok(volume) => return Ok(volume),
            Err(MftError::InvalidMountPoint(_)) => continue,
            #[cfg(windows)]
            Err(MftError::WinApi(_)) => continue,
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

fn observation(
    path: &Path,
    entry: &RawMftEntry,
    evidence: &ntfs::MftEvidence,
    volume: u64,
) -> Observation {
    let kind = if entry.is_reparse_point
        && (entry.is_directory || entry.reparse_tag == Some(0xA000_000C))
    {
        EntryKind::Symlink
    } else if entry.is_directory {
        EntryKind::Directory
    } else {
        EntryKind::File
    };
    let data = evidence.metadata.map(|metadata| metadata.unnamed_data);
    let size = if evidence.changed_or_unreadable {
        None
    } else {
        match data {
            Some(MftFieldState::Present { complete: true }) => Some(entry.real_size),
            Some(MftFieldState::Absent) => Some(0),
            _ => None,
        }
    };
    let allocated = if entry.is_compressed || entry.is_sparse || entry.is_resident {
        Bytes::Unknown
    } else if size.is_some() {
        Bytes::Known(entry.allocated_size)
    } else {
        Bytes::Unknown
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
    let incomplete = !records.unaccounted_slots.is_empty()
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
        let entry = &records.entries[path.record_index];
        let observed = observation(
            &path.path,
            entry,
            &evidence[path.record_index],
            root_object.volume,
        );
        if observed.kind == EntryKind::File {
            scan.emit(ScanEvent::FileFound);
        }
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
