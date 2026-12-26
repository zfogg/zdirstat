//! Disk-backed staged NTFS MFT scanning.
use std::{io, num::NonZeroUsize, ops::ControlFlow, path::Path, time::SystemTime};

use ntfs_mft::{RawMftEntry, Volume};

use super::super::{self as ntfs, mft_io_error};
use super::*;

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
                    if staged.owns_path(&path) || staged.has_path(&path)? {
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

fn stage_expected_names(
    staged: &crate::index::mft_staging::MftStage,
    entry: &RawMftEntry,
) -> io::Result<()> {
    for link in &entry.links {
        if link.namespace != ntfs_mft::FileNameNamespace::Dos {
            staged.insert_expected_link(
                link.parent_reference.get(),
                entry.record_number,
                link.file_name.as_utf16(),
            )?;
        }
    }
    if entry.namespace != ntfs_mft::FileNameNamespace::Dos && !entry.file_name.is_empty() {
        staged.insert_expected_link(
            entry.parent_reference.get(),
            entry.record_number,
            entry.file_name.as_utf16(),
        )?;
    }
    Ok(())
}

/// Traverse only the requested directory indexes while keeping the pending paths on disk.
fn stage_scoped(
    staged: &mut crate::index::mft_staging::MftStage,
    root: &Path,
    root_object: ObjectId,
    volume: &Volume,
    on_event: &mut impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<(bool, Vec<(PathBuf, io::Error)>)> {
    use ntfs::index::{DirectoryIndex, Namespace, Visit};
    use std::path::Component;
    #[cfg(not(windows))]
    let reader = ntfs::volume::open(volume)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let pinned_device = reader.pin_device()?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let pinned_volume = {
        use std::os::fd::AsRawFd;
        let prefix = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        Volume::from_device_path(format!("{prefix}/{}", pinned_device.as_raw_fd()))
            .map_err(io::Error::other)?
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mft = pinned_volume.raw_mft().map_err(io::Error::other)?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let mft = volume.raw_mft().map_err(io::Error::other)?;
    #[cfg(windows)]
    let reader = mft
        .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
        .map_err(io::Error::other)?;
    let number = (root_object.file as u64) & 0x0000_ffff_ffff_ffff;
    let root_entry = mft
        .read_record(number)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("NTFS scan root is missing"))?;
    #[cfg(windows)]
    if u128::from(root_entry.file_reference.get()) != root_object.file {
        return Err(io::Error::other(
            "NTFS scan root identity does not match the MFT",
        ));
    }
    let reference = root_entry.file_reference.get();
    let mut index = DirectoryIndex::new(std::io::BufReader::with_capacity(1024 * 1024, reader))?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    verify_scoped_root(
        &mut index,
        root,
        volume
            .mount_point()
            .ok_or_else(|| io::Error::other("missing NTFS mount root"))?,
        reference,
        root_object,
        || {
            on_event(ScanEvent::MftProgress {
                processed: 0,
                total: 0,
                verifying: false,
            })
        },
    )?;
    let mut inspector = ntfs::MftInspector::new(&mft)?;
    let root_entry = inspector.read_reference(&mft, reference)?;
    if !root_entry.is_directory || root_entry.is_reparse_point {
        return Err(io::Error::other(
            "NTFS scoped root is not a normal directory",
        ));
    }
    let evidence = inspector.inspect(&root_entry);
    if on_event(ScanEvent::MftProgress {
        processed: 0,
        total: 0,
        verifying: true,
    })
    .is_break()
    {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "NTFS scan cancelled",
        ));
    }
    let mut incomplete = evidence.changed_or_unreadable
        || evidence
            .metadata
            .is_none_or(|metadata| !present_complete(metadata.file_names));
    let root_value = observation(Path::new(""), &root_entry, &evidence, root_object.volume);
    staged.insert_record(number, reference, true, false, &root_value)?;
    stage_expected_names(staged, &root_entry)?;
    staged.append_path(i64::try_from(number).map_err(io::Error::other)?, root, None)?;
    staged.visit_directory(reference)?;
    let mut count = 0_u64;
    let mut extended_index = None;
    let mut missing = Vec::new();
    while let Some(parent) = staged.next_path()? {
        let parent_record = staged
            .record(parent.record)?
            .ok_or_else(|| io::Error::other("missing staged MFT directory"))?;
        if parent_record.directory && !parent_record.reparse {
            let mut failure = None;
            let status = index.visit_children_for_mft_verification(
                parent_record.reference,
                || false,
                |child| {
                    let result = (|| -> io::Result<()> {
                        count = count.saturating_add(1);
                        if count.is_multiple_of(256)
                            && on_event(ScanEvent::MftProgress {
                                processed: count,
                                total: 0,
                                verifying: false,
                            })
                            .is_break()
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "NTFS scan cancelled",
                            ));
                        }
                        if child.namespace == Namespace::Dos
                            || (child.reference & 0x0000_ffff_ffff_ffff) < 24
                        {
                            return Ok(());
                        }
                        #[cfg(windows)]
                        let name = {
                            use std::os::windows::ffi::OsStringExt;
                            std::ffi::OsString::from_wide(&child.name)
                        };
                        #[cfg(unix)]
                        let name = std::ffi::OsString::from(
                            String::from_utf16(&child.name).map_err(io::Error::other)?,
                        );
                        let mut parts = Path::new(&name).components();
                        if !matches!(parts.next(), Some(Component::Normal(_)))
                            || parts.next().is_some()
                        {
                            return Err(io::Error::other("invalid NTFS path component"));
                        }
                        let path = parent.path.join(name);
                        if staged.owns_path(&path) {
                            return Ok(());
                        }
                        if staged.has_path(&path)? {
                            incomplete = true;
                            return Ok(());
                        }
                        let entry = match inspector.read_reference(&mft, child.reference) {
                            Ok(entry) => entry,
                            Err(error)
                                if error.kind() == io::ErrorKind::NotFound && !child.directory =>
                            {
                                incomplete = true;
                                if missing.len() < 1024 {
                                    missing.push((path, error));
                                }
                                return Ok(());
                            }
                            Err(error) => return Err(error),
                        };
                        let matched = entry.links.iter().any(|link| {
                            link.namespace != ntfs_mft::FileNameNamespace::Dos
                                && link.parent_reference.get() == parent_record.reference
                                && link.file_name.as_utf16() == child.name
                        }) || (entry.namespace != ntfs_mft::FileNameNamespace::Dos
                            && entry.parent_reference.get() == parent_record.reference
                            && entry.file_name.as_utf16() == child.name);
                        if !matched && extended_index.is_none() {
                            #[cfg(any(target_os = "linux", target_os = "macos"))]
                            let source = &pinned_volume;
                            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                            let source = &volume;
                            #[cfg(not(windows))]
                            let reader = ntfs::volume::open(source)?;
                            #[cfg(windows)]
                            let reader = mft
                                .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                                .map_err(io::Error::other)?;
                            let index = DirectoryIndex::new(reader)?;
                            #[cfg(windows)]
                            index.verify_volume_serial(root_object.volume)?;
                            extended_index = Some(index);
                        }
                        let matched = matched
                            || extended_index
                                .as_mut()
                                .unwrap()
                                .verify_extended_name(parent_record.reference, &child)?;
                        if !matched || child.directory != entry.is_directory {
                            return Err(io::Error::other(
                                "NTFS index and MFT names changed or disagree",
                            ));
                        }
                        let number =
                            i64::try_from(entry.record_number).map_err(io::Error::other)?;
                        let evidence = inspector.inspect(&entry);
                        incomplete |= evidence.changed_or_unreadable
                            || evidence
                                .metadata
                                .is_none_or(|metadata| !present_complete(metadata.file_names));
                        let value =
                            observation(Path::new(""), &entry, &evidence, root_object.volume);
                        if let Some(previous) = staged.record(number)? {
                            let old = &previous.observation;
                            if previous.reference != entry.file_reference.get()
                                || previous.directory != entry.is_directory
                                || previous.reparse != entry.is_reparse_point
                                || old.kind != value.kind
                                || old.object != value.object
                                || old.links != value.links
                                || old.bytes != value.bytes
                                || old.modified_at != value.modified_at
                                || old.created_at != value.created_at
                            {
                                return Err(io::Error::other(
                                    "NTFS hard-link metadata changed during discovery",
                                ));
                            }
                        } else {
                            staged.insert_record(
                                entry.record_number,
                                entry.file_reference.get(),
                                entry.is_directory,
                                entry.is_reparse_point,
                                &value,
                            )?;
                            stage_expected_names(staged, &entry)?;
                        }
                        staged.insert_link(
                            parent_record.reference,
                            entry.record_number,
                            &child.name,
                        )?;
                        if entry.is_directory && !entry.is_reparse_point {
                            staged.visit_directory(entry.file_reference.get())?;
                        }
                        staged.append_path(number, &path, Some(parent.position))?;
                        Ok(())
                    })();
                    match result {
                        Ok(()) => ControlFlow::Continue(()),
                        Err(error) => {
                            failure = Some(error);
                            ControlFlow::Break(())
                        }
                    }
                },
            )?;
            if let Some(error) = failure {
                return Err(error);
            }
            if status != Visit::Complete {
                return Err(io::Error::other("NTFS directory visit stopped early"));
            }
        }
        staged.finish_path(parent.position)?;
    }
    if staged.has_missing_expected_link()? {
        return Err(io::Error::other("NTFS index is missing an MFT name"));
    }
    Ok((incomplete, missing))
}

/// Collect a complete MFT scan into a disk-backed traversal stage.
pub(in crate::scan) fn scan_staged(
    root: &Path,
    worker_limit: usize,
    staging_directory: &Path,
    on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<StagedScan> {
    #[cfg(windows)]
    {
        let normalized = absolute_root(root)?;
        if normalized.parent().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "staged MFT scan is only used for volume roots on Windows",
            ));
        }
    }
    scan_staged_verified(root, worker_limit, staging_directory, on_event)
}

pub(super) fn scan_staged_verified(
    root: &Path,
    worker_limit: usize,
    staging_directory: &Path,
    mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<StagedScan> {
    use crate::index::mft_staging::MftStage;
    use std::cell::Cell;

    let started_at = SystemTime::now();
    let root = absolute_root(root)?;
    #[cfg(windows)]
    let retained_root = native::open_mft_root(&root)?;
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
    let root_number = (root_object.file as u64) & 0x0000_ffff_ffff_ffff;
    let volume = volume_for(&root).map_err(mft_io_error)?;
    #[cfg(windows)]
    verify_windows_root_volume(&volume, &retained_root, root_object)?;
    let mut staged = MftStage::new(staging_directory)?;
    let mut incomplete = false;
    let mut scoped_problem = None;
    let mut missing = Vec::new();
    let scoped = if cfg!(windows) {
        false
    } else if root_number != ntfs::ROOT_DIRECTORY_RECORD {
        match stage_scoped(&mut staged, &root, root_object, &volume, &mut on_event) {
            Ok((value, issues)) => {
                incomplete = value;
                missing = issues;
                true
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(error) => {
                scoped_problem = Some(error.to_string());
                staged = MftStage::new(staging_directory)?;
                false
            }
        }
    } else {
        false
    };
    if !scoped {
        let mft = volume.raw_mft().map_err(mft_io_error)?;
        let total = mft.record_count();
        if cfg!(windows) {
            #[cfg(windows)]
            {
                let source = mft
                    .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                    .map_err(io::Error::other)?;
                let index = ntfs::index::DirectoryIndex::new(source)?;
                if index.volume_serial() != root_object.volume {
                    return Err(io::Error::other("NTFS volume does not match scan root"));
                }
            }
            let (records, evidence) =
                ntfs::bulk::collect(&volume, &mft, root_object.volume, |processed, total| {
                    on_event(ScanEvent::MftProgress {
                        processed,
                        total,
                        verifying: false,
                    })
                })?;
            incomplete |= records.unaccounted_count != 0 || records.unknown_bitmap_slots != 0;
            for (number, (entry, evidence)) in records.entries.iter().zip(&evidence).enumerate() {
                if number % 4096 == 0
                    && on_event(ScanEvent::MftProgress {
                        processed: number as u64,
                        total: records.entries.len() as u64,
                        verifying: true,
                    })
                    .is_break()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "NTFS scan cancelled",
                    ));
                }
                incomplete |= entry.record_number >= 24
                    && evidence
                        .metadata
                        .is_none_or(|metadata| !present_complete(metadata.file_names));
                let value = observation(Path::new(""), entry, evidence, root_object.volume);
                staged.insert_record(
                    entry.record_number,
                    entry.file_reference.get(),
                    entry.is_directory,
                    entry.is_reparse_point,
                    &value,
                )?;
                if entry.record_number >= 24 {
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
                        && entry.namespace != ntfs_mft::FileNameNamespace::Dos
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
            }
        } else {
            let workers = NonZeroUsize::new(
                thread::available_parallelism()
                    .map_or(1, |v| v.get())
                    .min(MAX_WORKERS)
                    .min(worker_limit.max(1)),
            )
            .unwrap();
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
                                    || evidence.metadata.is_none_or(|metadata| {
                                        !present_complete(metadata.file_names)
                                    }));
                            incomplete |= uncertain;
                            let value =
                                observation(Path::new(""), entry, &evidence, root_object.volume);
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
                                    && entry.namespace != ntfs_mft::FileNameNamespace::Dos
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
                        if !staged
                            .has_record(i64::try_from(number).map_err(io::Error::other)?)?
                            && !matches!(mft.read_record(number), Ok(Some(entry)) if entry.is_used && entry.base_reference().is_some()) =>
                    {
                        incomplete = true;
                    }
                    None => incomplete = true,
                    _ => {}
                }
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
        stage_paths(
            &mut staged,
            &root,
            root_number,
            root_record.reference,
            total,
            &mut on_event,
        )?;
    }
    let current_root = native::observe(&root)?.0;
    if current_root.object != Some(root_object) || current_root.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root changed during the scan"));
    }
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
    if let Some(problem) = scoped_problem {
        scan.issue(
            &root,
            &io::Error::other(format!("scoped NTFS discovery failed: {problem}")),
        );
    }
    if incomplete {
        scan.issue(
            &root,
            &io::Error::other("NTFS MFT records changed or could not be inspected completely"),
        );
    }
    for (path, error) in missing {
        scan.issue(&path, &error);
    }
    scan.issue(
        &root,
        &io::Error::new(io::ErrorKind::Unsupported, UNFENCED_NTFS_ISSUE),
    );
    #[cfg(windows)]
    verify_windows_root_path(&retained_root, &root, root_object)?;
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "NTFS scan cancelled",
        ));
    }
    let finished_at = SystemTime::now();
    #[cfg(windows)]
    verify_windows_root_path(&retained_root, &root, root_object)?;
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
pub(crate) mod staged_paths_tests {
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
