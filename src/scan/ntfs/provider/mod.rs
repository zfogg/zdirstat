//! Convert raw NTFS records into the same snapshot contract as native scans.

use std::{io, num::NonZeroUsize, ops::ControlFlow, path::Path, time::SystemTime};

use ntfs_mft::Volume;

use super::super::*;
use super::{self as ntfs, mft_io_error};

mod identity;
mod observation;
mod scoped;
mod staged;
#[cfg(test)]
mod tests;

pub(crate) use identity::PinnedScopedIndex;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use identity::should_use_bulk_for_scoped;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use identity::verify_scoped_root;
use identity::volume_for;
#[cfg(windows)]
pub(crate) use identity::{DirectRootSelection, full_volume_record_capacity};
#[cfg(all(windows, feature = "ntfs-root-proof-tests"))]
pub use identity::{probe_windows_retained_root_path, probe_windows_root_volume_binding};
#[cfg(windows)]
use identity::{verify_windows_root_path, verify_windows_root_volume};
pub(in crate::scan::ntfs) use observation::*;
use scoped::*;
pub(in crate::scan) use staged::scan_staged;
pub(crate) use staged::{
    MftCompletion, MftEmittedEntry, MftScanPhase, MftStep, MftStepProgress, ResumableMftScan,
};

/// Convert compact bulk records into the ordinary scan and accounting model.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[expect(
    clippy::too_many_arguments,
    reason = "scan context and event callback are independent"
)]
fn scan_bulk_compact(
    root: &Path,
    #[cfg(windows)] retained_root: &std::fs::File,
    root_object: ObjectId,
    root_reference: u64,
    root_observation: Observation,
    root_issues: Vec<io::Error>,
    volume: &Volume,
    mft: &ntfs_mft::RawMft<'_>,
    workers: usize,
    previous: Option<&Snapshot>,
    started: SystemTime,
    on_event: &mut impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<ScanTree> {
    let mut progress = |processed, total| {
        on_event(ScanEvent::MftProgress {
            processed,
            total,
            verifying: false,
        })
    };
    let serial = mft.volume_serial();
    #[cfg(windows)]
    let records = if workers > 1 && super::volume::has_no_seek_penalty(volume) {
        let source = volume.pinned_source().map_err(io::Error::other)?;
        super::compact::collect_parallel(
            mft,
            serial,
            workers,
            &|| source.open().map_err(io::Error::other),
            &mut progress,
        )?
    } else {
        super::compact::collect(volume, mft, serial, &mut progress)?
    };
    #[cfg(not(windows))]
    let records = if workers > 1
        && let Ok(source) = volume.pinned_source()
    {
        super::compact::collect_parallel(
            mft,
            serial,
            workers,
            &|| source.open().map_err(io::Error::other),
            &mut progress,
        )?
    } else {
        super::compact::collect(volume, mft, serial, &mut progress)?
    };
    let mut verification_total = 0u64;
    let paths = records.paths_under_with(root_reference, root, |processed, total| {
        verification_total = total;
        on_event(ScanEvent::MftProgress {
            processed,
            total,
            verifying: true,
        })
    })?;
    if on_event(ScanEvent::MftProgress {
        processed: verification_total,
        total: verification_total,
        verifying: true,
    })
    .is_break()
    {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    let (bases, unaccounted, unknown_bitmap) = records.into_bases();
    let current_root = native::observe(root)?.0;
    if current_root.object != Some(root_object) || current_root.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root changed during the scan"));
    }
    let incomplete_evidence = unaccounted != 0
        || unknown_bitmap != 0
        || bases
            .iter()
            .any(|entry| entry.reference & 0x0000_ffff_ffff_ffff >= 24 && !entry.names_complete());
    let mut scan = Scan::new(on_event);
    scan.nodes
        .try_reserve(paths.len())
        .map_err(io::Error::other)?;
    scan.add(None, root_observation, root_issues);
    for path in paths.iter().skip(1) {
        if bases[path.record_index].kind() == EntryKind::File {
            scan.emit(ScanEvent::FileFound);
        }
        if scan.cancelled {
            break;
        }
    }
    scan.emit(ScanEvent::DiscoveryFinished);
    for path in paths.into_iter().skip(1) {
        if scan.cancelled {
            break;
        }
        let observation = bases[path.record_index].observation_owned(path.path, root_object.volume);
        scan.add(path.parent, observation, Vec::new());
    }
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    mark_unfenced_ntfs_partial(&mut scan, root, incomplete_evidence);
    #[cfg(windows)]
    verify_windows_root_path(retained_root, root, root_object)?;
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    scan.finish(previous, started)
}

/// Live MFT enumeration is not atomic. Without verified journal continuity,
/// mark directories partial so omissions are never treated as confirmed
/// deletions, and record the provisional journal-continuity diagnostic.
pub(super) fn mark_unfenced_ntfs_partial<F: FnMut(ScanEvent<'_>) -> ControlFlow<()>>(
    scan: &mut Scan<'_, F>,
    root: &Path,
    incomplete_evidence: bool,
) {
    for node in &mut scan.nodes {
        if node.entry.kind == EntryKind::Directory {
            node.entry.coverage = Coverage::Partial;
            node.retain_missing = true;
        }
    }
    if incomplete_evidence {
        scan.issue(
            root,
            &io::Error::other("NTFS MFT records changed or could not be inspected completely"),
        );
    }
    scan.issue(
        root,
        &io::Error::new(io::ErrorKind::Unsupported, UNFENCED_NTFS_ISSUE),
    );
}

/// Attempt a foreground MFT snapshot; callers can fall back before any events
/// are emitted. The foreground caller consumes only the snapshot; staged
/// indexing uses `scan_staged` and maintains its own observation metadata.
pub(in crate::scan) fn scan(
    root: &Path,
    previous: Option<&Snapshot>,
    worker_limit: usize,
    on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<ScanTree> {
    scan_with_selection(root, previous, worker_limit, on_event)
}

fn scan_with_selection(
    root: &Path,
    previous: Option<&Snapshot>,
    worker_limit: usize,
    on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<ScanTree> {
    #[cfg(windows)]
    let selection = DirectRootSelection::capture(root)?;
    let result = scan_verified(
        root,
        previous,
        worker_limit,
        on_event,
        #[cfg(windows)]
        Some(&selection),
    )?;
    #[cfg(windows)]
    selection.verify_current()?;
    Ok(result)
}

// The production entry point retains the Windows safety gate. Unit tests on
// disposable mounted volumes can exercise the identical verified scan body.
fn scan_verified(
    root: &Path,
    previous: Option<&Snapshot>,
    worker_limit: usize,
    mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    #[cfg(windows)] selection: Option<&DirectRootSelection>,
) -> io::Result<ScanTree> {
    let started = SystemTime::now();
    let root = absolute_root(root)?;
    if previous.is_some_and(|snapshot| snapshot.root().path != root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "previous snapshot is for a different scan root",
        ));
    }
    #[cfg(windows)]
    let retained_root = native::open_mft_root(&root)?;
    #[cfg(windows)]
    if let Some(selection) = selection {
        selection.verify_open_root(&retained_root)?;
    }
    #[cfg(windows)]
    let (root_observation, root_issues) = native::observe_mft_root(&root, &retained_root)?;
    #[cfg(not(windows))]
    let (root_observation, root_issues) = native::observe(&root)?;
    if root_observation.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root is not a directory"));
    }
    let root_object = root_observation
        .object
        .ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
    let root_record = (root_object.file as u64) & 0x0000_ffff_ffff_ffff;
    let volume = volume_for(&root).map_err(mft_io_error)?;
    #[cfg(windows)]
    verify_windows_root_volume(&volume, &retained_root, root_object)?;
    let scoped = root_record != 5;
    #[cfg(not(windows))]
    let mut scoped_reader = if scoped {
        Some(super::volume::open(&volume)?)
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
    let mft = mft_volume.raw_mft().map_err(mft_io_error)?;
    #[cfg(windows)]
    if mft.volume_serial() != root_object.volume {
        return Err(io::Error::other("NTFS MFT volume does not match scan root"));
    }
    let workers = NonZeroUsize::new(
        thread::available_parallelism()
            .map_or(1, |v| v.get())
            .min(MAX_WORKERS)
            .min(worker_limit.max(1)),
    )
    .unwrap();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let bulk_root_reference = if scoped {
        Some(
            mft.read_record(root_record)
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("NTFS scan root is missing"))?
                .file_reference
                .get(),
        )
    } else {
        None
    };
    // Volume roots and non-trivial subdirectories use the parallel whole-MFT
    // path (`scan_bulk_compact`). Small flat leaf directories on large volumes
    // stay on the scoped DirectoryIndex path to avoid reading the whole MFT for
    // a handful of files.
    let use_bulk = {
        #[cfg(windows)]
        {
            !scoped
                || should_use_bulk_for_scoped(
                    &mft,
                    u64::try_from(root_object.file).map_err(io::Error::other)?,
                    root_object.volume,
                )
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            match bulk_root_reference {
                None => true,
                Some(reference) => should_use_bulk_for_scoped(&mft, reference, mft.volume_serial()),
            }
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            false
        }
    };
    #[cfg(windows)]
    let mut scoped_reader = if !use_bulk && scoped {
        Some(
            mft.volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                .map_err(io::Error::other)?,
        )
    } else {
        None
    };
    let (records, evidence) = if use_bulk {
        if on_event(ScanEvent::Started(&root)).is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "filesystem scan cancelled",
            ));
        }
        #[cfg(windows)]
        {
            let reader = mft
                .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                .map_err(io::Error::other)?;
            let index = super::index::DirectoryIndex::new(reader)?;
            if index.volume_serial() != root_object.volume {
                return Err(io::Error::other("NTFS volume does not match scan root"));
            }
            let reference = u64::try_from(root_object.file).map_err(io::Error::other)?;
            let tree = scan_bulk_compact(
                &root,
                &retained_root,
                root_object,
                reference,
                root_observation,
                root_issues,
                mft_volume,
                &mft,
                workers.get(),
                previous,
                started,
                &mut on_event,
            )?;
            verify_windows_root_path(&retained_root, &root, root_object)?;
            return Ok(tree);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let reference = match bulk_root_reference {
                Some(reference) => {
                    let reader = scoped_reader.take().expect("scoped volume reader");
                    let mut index = super::index::DirectoryIndex::new(
                        super::bulk::BufferedSeeker::new(16 * 1024, reader),
                    )?;
                    verify_scoped_root(
                        &mut index,
                        &root,
                        volume
                            .mount_point()
                            .ok_or_else(|| io::Error::other("missing NTFS mount root"))?,
                        reference,
                        root_object,
                        || on_event(ScanEvent::Discovering),
                    )?;
                    reference
                }
                None => mft
                    .read_record(root_record)
                    .map_err(io::Error::other)?
                    .ok_or_else(|| io::Error::other("NTFS scan root is missing"))?
                    .file_reference
                    .get(),
            };
            let tree = scan_bulk_compact(
                &root,
                root_object,
                reference,
                root_observation,
                root_issues,
                mft_volume,
                &mft,
                workers.get(),
                previous,
                started,
                &mut on_event,
            )?;
            return Ok(tree);
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        unreachable!("bulk MFT scanning is only selected on Windows, Linux, and macOS");
    } else if scoped {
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
        let mut index =
            super::index::DirectoryIndex::new(super::bulk::BufferedSeeker::new(16 * 1024, reader))?;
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
        #[cfg(windows)]
        let pinned_source = volume.pinned_source().map_err(io::Error::other)?;
        let open_verified = || -> io::Result<Volume> {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let candidate = Volume::from_device_path(&source).map_err(io::Error::other)?;
            #[cfg(windows)]
            let candidate = pinned_source.open().map_err(io::Error::other)?;
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            let candidate = volume_for(&root).map_err(io::Error::other)?;
            let raw = candidate.raw_mft().map_err(io::Error::other)?;
            #[cfg(windows)]
            {
                if raw.volume_serial() != root_object.volume {
                    return Err(io::Error::other("NTFS worker MFT volume changed"));
                }
                let reader = raw
                    .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                    .map_err(io::Error::other)?;
                let index = super::index::DirectoryIndex::new(reader)?;
                if index.volume_serial() != root_object.volume {
                    return Err(io::Error::other("NTFS worker volume changed"));
                }
            }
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
        let tree = scan_scoped(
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
            || {
                #[cfg(windows)]
                verify_windows_root_path(&retained_root, &root, root_object)?;
                Ok(())
            },
            &mut on_event,
        )?;
        #[cfg(windows)]
        verify_windows_root_path(&retained_root, &root, root_object)?;
        return Ok(tree);
    } else {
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
        (records, evidence)
    };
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
    if !scoped && !use_bulk {
        scan.emit(ScanEvent::Started(&root));
    }
    scan.add(None, root_observation, root_issues);
    for path in paths.iter().skip(1) {
        if (!scoped || use_bulk)
            && entry_kind(&records.entries[path.record_index]) == EntryKind::File
        {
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
    mark_unfenced_ntfs_partial(&mut scan, &root, incomplete_evidence);
    #[cfg(windows)]
    verify_windows_root_path(&retained_root, &root, root_object)?;
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    scan.finish(previous, started)
}
