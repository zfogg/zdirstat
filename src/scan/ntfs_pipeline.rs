//! Verification for owned NTFS discovery jobs before provisional publication.
use std::{
    collections::HashSet,
    io::{self, Read, Seek},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use ntfs_mft::{FileNameNamespace, RawMft, RawMftEntry, Volume};

use super::{
    Observation,
    bounded_pipeline::{self, Drive, Event},
    ntfs::MftInspector,
    ntfs_index::{Child, DirectoryIndex, Namespace},
    ntfs_provider,
};

/// One path, not one object: hard-linked paths must be submitted separately.
pub(super) struct Job {
    pub path: PathBuf,
    pub parent_reference: u64,
    pub child: Child,
    pub(super) vanished: bool,
}

/// Verify one path against the exact MFT reference and parent/name pair.
/// The caller must pin or validate both readers against the same mounted
/// volume and root; the returned evidence may still be incomplete.
#[allow(
    dead_code,
    reason = "direct-MFT service integration consumes this seam"
)]
pub(crate) fn verified_mft_link_observation<R: Read + Seek>(
    path: PathBuf,
    parent_reference: u64,
    child: Child,
    volume: u64,
    mft: &RawMft<'_>,
    inspector: &mut MftInspector,
    index: &mut DirectoryIndex<R>,
) -> io::Result<(Observation, super::ntfs::MftEvidence)> {
    #[cfg(windows)]
    index.verify_volume_serial(volume)?;
    let job = Job {
        path,
        parent_reference,
        child,
        vanished: false,
    };
    let entry = verify_reference(&job, mft, inspector, &mut |job| {
        index.verify_extended_name(job.parent_reference, &job.child)
    })?;
    let evidence = inspector.inspect(&entry);
    if evidence.changed_or_unreadable {
        return Err(io::Error::other("NTFS record changed during verification"));
    }
    let observation = ntfs_provider::observation(&job.path, &entry, &evidence, volume);
    Ok((observation, evidence))
}

pub(super) enum ScanOutput {
    Observation(Observation),
    Vanished(PathBuf, io::Error),
    #[cfg(any(windows, all(test, target_os = "linux")))]
    Progress,
}

#[cfg(any(windows, test))]
fn ordered_slots(ordered: &mut [(u64, usize)]) -> io::Result<(Vec<u64>, Vec<usize>)> {
    const RECORD_MASK: u64 = 0x0000_ffff_ffff_ffff;
    ordered.sort_unstable_by_key(|(reference, _)| reference & RECORD_MASK);
    let mut references = Vec::new();
    let mut offsets = Vec::new();
    references
        .try_reserve(ordered.len())
        .map_err(io::Error::other)?;
    offsets
        .try_reserve(ordered.len().saturating_add(1))
        .map_err(io::Error::other)?;
    for (index, &(reference, _)) in ordered.iter().enumerate() {
        if index > 0 && ordered[index - 1].0 & RECORD_MASK == reference & RECORD_MASK {
            if ordered[index - 1].0 != reference {
                return Err(io::Error::other(
                    "NTFS slot changed during directory discovery",
                ));
            }
        } else {
            references.push(reference);
            offsets.push(index);
        }
    }
    offsets.push(ordered.len());
    Ok((references, offsets))
}

/// Discover a scoped tree first, then read its distinct MFT slots in order.
/// Directory verification occurs before descent and each discovered link is
/// checked again against the selected record before any result is published.
#[cfg(any(windows, all(test, target_os = "linux")))]
#[expect(
    clippy::too_many_arguments,
    reason = "source identity, concurrency and publication are independent"
)]
pub(super) fn run_scoped_batched<R: Read + Seek, F: Fn() -> io::Result<Volume> + Sync>(
    index: DirectoryIndex<R>,
    root: &Path,
    root_reference: u64,
    volume: &Volume,
    volume_id: u64,
    workers: usize,
    open_verified: &F,
    publish: impl FnMut(Event<ScanOutput>) -> std::ops::ControlFlow<()>,
) -> io::Result<()> {
    run_scoped_batched_with(
        index,
        root,
        root_reference,
        volume,
        volume_id,
        workers,
        open_verified,
        publish,
        || Ok(()),
        #[cfg(windows)]
        |observation| ntfs_provider::verify_windows_file_freshness(volume, observation),
    )
}

#[cfg(any(windows, all(test, target_os = "linux")))]
#[expect(
    clippy::too_many_arguments,
    reason = "source identity, concurrency, publication and test hooks are independent"
)]
fn run_scoped_batched_with<R: Read + Seek, F: Fn() -> io::Result<Volume> + Sync>(
    index: DirectoryIndex<R>,
    root: &Path,
    root_reference: u64,
    volume: &Volume,
    volume_id: u64,
    workers: usize,
    open_verified: &F,
    mut publish: impl FnMut(Event<ScanOutput>) -> std::ops::ControlFlow<()>,
    before_records: impl FnOnce() -> io::Result<()>,
    #[cfg(windows)] mut verify_native: impl FnMut(&Observation) -> io::Result<()>,
) -> io::Result<()> {
    drop(index);
    let mut jobs = super::ntfs_parallel_discovery::discover(
        root,
        root_reference,
        volume_id,
        workers,
        open_verified,
        || publish(Event::Processed(ScanOutput::Progress)),
    )?;
    before_records()?;
    let mut observations: Vec<Option<ScanOutput>> =
        std::iter::repeat_with(|| None).take(jobs.len()).collect();
    #[cfg(windows)]
    let mut needs_native = vec![false; jobs.len()];
    let mut ordered = Vec::new();
    ordered
        .try_reserve_exact(jobs.len())
        .map_err(io::Error::other)?;
    for (position, job) in jobs.iter_mut().enumerate() {
        if job.vanished {
            job.child.name = Vec::new();
            observations[position] = Some(ScanOutput::Vanished(
                std::mem::take(&mut job.path),
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "NTFS directory vanished during discovery",
                ),
            ));
            continue;
        }
        ordered.push((job.child.reference, position));
    }
    let (references, offsets) = ordered_slots(&mut ordered)?;
    let mut processed = 0usize;
    let mut extended_index = None;
    let extended_mft = volume.raw_mft().map_err(io::Error::other)?;
    let mut allocation_inspector = None;
    const INDEX_BUFFER: std::num::NonZeroUsize = std::num::NonZeroUsize::new(16 * 1024).unwrap();
    super::ntfs_parallel_records::visit(
        &references,
        volume_id,
        workers,
        open_verified,
        |ordinal, reference, record| {
            let first = offsets[ordinal];
            let end = offsets[ordinal + 1];
            if first == end || ordered[first].0 != reference {
                return Err(io::Error::other(
                    "NTFS record order changed during verification",
                ));
            }
            let group = &ordered[first..end];
            processed += 1;
            if processed % 256 == 0 && publish(Event::Processed(ScanOutput::Progress)).is_break() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"));
            }
            let record = match record {
                Ok(record) => record,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    for &(_, position) in group {
                        let job = &mut jobs[position];
                        job.child.name = Vec::new();
                        observations[position] = Some(ScanOutput::Vanished(
                            std::mem::take(&mut job.path),
                            io::Error::new(error.kind(), error.to_string()),
                        ));
                    }
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            let entry = &record.entry;
            let evidence = super::ntfs::batched_evidence(
                &extended_mft,
                entry,
                record.metadata,
                &mut allocation_inspector,
            )?;
            for &(_, position) in group {
                let job = &mut jobs[position];
                let matched = entry.links.iter().any(|link| {
                    link.namespace != FileNameNamespace::Dos
                        && link.parent_reference.get() == job.parent_reference
                        && link.file_name.as_utf16() == job.child.name
                }) || (entry.namespace != FileNameNamespace::Dos
                    && entry.parent_reference.get() == job.parent_reference
                    && entry.file_name.as_utf16() == job.child.name);
                let extended_match = if matched {
                    true
                } else {
                    if extended_index.is_none() {
                        let candidate = DirectoryIndex::new(
                            extended_mft
                                .volume_byte_reader(INDEX_BUFFER)
                                .map_err(io::Error::other)?,
                        )?;
                        #[cfg(windows)]
                        candidate.verify_volume_serial(volume_id)?;
                        extended_index = Some(candidate);
                    }
                    extended_index
                        .as_mut()
                        .unwrap()
                        .verify_extended_name(job.parent_reference, &job.child)?
                };
                // Only the directory bit is needed for later subtree suppression.
                // Release this potentially long UTF-16 name once verified.
                job.child.name = Vec::new();
                if entry.is_directory != job.child.directory || !extended_match {
                    let error = io::Error::other("NTFS index and MFT names changed or disagree");
                    observations[position] =
                        Some(ScanOutput::Vanished(std::mem::take(&mut job.path), error));
                    continue;
                }
                #[cfg(windows)]
                {
                    needs_native[position] =
                        !entry.is_directory && (entry.is_sparse || entry.is_compressed);
                }
                observations[position] =
                    Some(ScanOutput::Observation(ntfs_provider::observation_owned(
                        std::mem::take(&mut job.path),
                        entry,
                        &evidence,
                        volume_id,
                    )));
            }
            Ok(())
        },
    )?;
    if processed != references.len() {
        return Err(io::Error::other("missing NTFS record verification"));
    }
    // Discovery can race with deletion or replacement of a directory. Its
    // descendants are provisional and must not be published without their
    // verified parent. Keep the directory issue and suppress its subtree;
    // the caller retains prior entries under partial coverage.
    suppress_changed_subtrees(&jobs, &mut observations)?;
    #[cfg(windows)]
    verify_scoped_observations(
        &observations,
        &needs_native,
        &mut verify_native,
        &mut || {
            if publish(Event::Processed(ScanOutput::Progress)).is_break() {
                Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"))
            } else {
                Ok(())
            }
        },
    )?;
    for observation in &observations {
        let Some(observation) = observation.as_ref() else {
            continue;
        };
        if matches!(observation, ScanOutput::Observation(entry) if entry.kind == crate::snapshot::EntryKind::File)
            && publish(Event::Discovered).is_break()
        {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"));
        }
    }
    if publish(Event::DiscoveryFinished).is_break() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"));
    }
    for observation in observations.into_iter().flatten() {
        if publish(Event::Processed(observation)).is_break() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"));
        }
    }
    Ok(())
}

/// Only recheck records whose selected parent chain survived verification.
#[cfg(any(windows, test))]
fn verify_scoped_observations(
    observations: &[Option<ScanOutput>],
    needs_native: &[bool],
    verify: &mut impl FnMut(&Observation) -> io::Result<()>,
    progress: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    if observations.len() != needs_native.len() {
        return Err(io::Error::other(
            "NTFS observation verification plan changed",
        ));
    }
    for (position, (observation, needed)) in observations.iter().zip(needs_native).enumerate() {
        if position % 256 == 0 {
            progress()?;
        }
        if *needed && let Some(ScanOutput::Observation(observation)) = observation {
            verify(observation)?;
        }
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn suppress_changed_subtrees(
    jobs: &[Job],
    observations: &mut [Option<ScanOutput>],
) -> io::Result<()> {
    if jobs.len() != observations.len() {
        return Err(io::Error::other("missing NTFS observations"));
    }
    let mut suppressed_directories = HashSet::new();
    for (job, observation) in jobs.iter().zip(observations) {
        if observation.is_none() {
            return Err(io::Error::other("missing NTFS observation"));
        }
        let path = match observation.as_ref().unwrap() {
            ScanOutput::Observation(entry) => &entry.path,
            ScanOutput::Vanished(path, _) => path,
            #[cfg(any(windows, all(test, target_os = "linux")))]
            ScanOutput::Progress => {
                return Err(io::Error::other("unexpected NTFS progress observation"));
            }
        };
        let parent_suppressed = path
            .parent()
            .is_some_and(|path| suppressed_directories.contains(path));
        if parent_suppressed {
            if job.child.directory {
                suppressed_directories
                    .try_reserve(1)
                    .map_err(io::Error::other)?;
                suppressed_directories.insert(path.clone());
            }
            *observation = None;
        } else if job.child.directory && matches!(observation, Some(ScanOutput::Vanished(..))) {
            suppressed_directories
                .try_reserve(1)
                .map_err(io::Error::other)?;
            suppressed_directories.insert(path.clone());
        }
    }
    Ok(())
}

/// Drive a scoped scan after the caller has verified the root and source.
/// `open_verified` must independently open and verify the same volume for
/// every invocation. The caller emits the root before processed children and
/// must not commit results on error or mark an unfenced result complete.
#[expect(
    clippy::too_many_arguments,
    reason = "scan source, worker limits and publication are independent"
)]
#[cfg_attr(
    windows,
    allow(dead_code, reason = "non-Windows scoped scans use the worker pipeline")
)]
pub(super) fn run_scoped<R, F, P>(
    mut index: DirectoryIndex<R>,
    root: PathBuf,
    root_reference: u64,
    volume_id: u64,
    cancelled: &AtomicBool,
    capacity: usize,
    workers: usize,
    open_verified: F,
    publish: P,
) -> io::Result<()>
where
    R: Read + Seek + Send,
    F: Fn() -> io::Result<Volume> + Sync,
    P: FnMut(Event<ScanOutput>) -> std::ops::ControlFlow<()>,
{
    bounded_pipeline::run(
        cancelled,
        capacity,
        workers,
        |submit, stop| {
            let volume = open_verified()?;
            let mft = volume.raw_mft().map_err(io::Error::other)?;
            discover(&mut index, &root, root_reference, &mft, stop, submit)
        },
        |drive, _| worker(open_verified()?, volume_id, drive),
        publish,
    )
}

/// Enumerate a verified root. Directories are checked before descent; every
/// path is checked by a sizing worker before any observation is published.
pub(super) fn discover<R: Read + Seek>(
    index: &mut DirectoryIndex<R>,
    root: &Path,
    root_reference: u64,
    mft: &RawMft<'_>,
    cancelled: &AtomicBool,
    submit: &mut dyn FnMut(Job) -> io::Result<()>,
) -> io::Result<()> {
    let mut inspector = MftInspector::new(mft)?;
    discover_with(
        index,
        root,
        root_reference,
        mft,
        &mut inspector,
        cancelled,
        submit,
        &mut |_| Ok(()),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the inspector and hook support source identity and race tests"
)]
fn discover_with<R: Read + Seek>(
    index: &mut DirectoryIndex<R>,
    root: &Path,
    root_reference: u64,
    mft: &RawMft<'_>,
    reader: &mut MftInspector,
    cancelled: &AtomicBool,
    submit: &mut dyn FnMut(Job) -> io::Result<()>,
    before_directory: &mut dyn FnMut(&Job) -> io::Result<()>,
) -> io::Result<()> {
    let mut directories = HashSet::from([root_reference]);
    let mut names = HashSet::new();
    let mut paths = HashSet::from([root.to_owned()]);
    index.walk_for_mft_verification(
        root_reference,
        (root.to_owned(), root_reference),
        usize::MAX,
        || cancelled.load(Ordering::Acquire),
        |(parent_path, parent_reference), child| {
            if child.namespace == Namespace::Dos || child.reference & 0x0000_ffff_ffff_ffff < 24 {
                return Ok(None);
            }
            names.try_reserve(1).map_err(io::Error::other)?;
            if !names.insert((*parent_reference, child.reference, child.name.clone())) {
                return Ok(None);
            }
            #[cfg(windows)]
            let name = {
                use std::os::windows::ffi::OsStringExt;
                std::ffi::OsString::from_wide(&child.name)
            };
            #[cfg(not(windows))]
            let name = std::ffi::OsString::from(
                String::from_utf16(&child.name).map_err(io::Error::other)?,
            );
            let mut components = Path::new(&name).components();
            if !matches!(components.next(), Some(Component::Normal(_)))
                || components.next().is_some()
            {
                return Err(io::Error::other("invalid NTFS path component"));
            }
            let mut job = Job {
                path: parent_path.join(name),
                parent_reference: *parent_reference,
                child,
                vanished: false,
            };
            paths.try_reserve(1).map_err(io::Error::other)?;
            if !paths.insert(job.path.clone()) {
                return Err(io::Error::other("duplicate NTFS path"));
            }
            // Only directories must be verified before returning a descent
            // token. File jobs remain provisional in the bounded queue; the
            // worker verifies their full reference, parent, name and kind
            // before emitting any discovery or observation event.
            let descend = if job.child.directory {
                before_directory(&job)?;
                match verify_reference(&job, mft, reader, &mut |_| Ok(false)) {
                    Ok(entry) => !entry.is_reparse_point,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        job.vanished = true;
                        false
                    }
                    Err(error) => return Err(error),
                }
            } else {
                false
            };
            if descend {
                directories.try_reserve(1).map_err(io::Error::other)?;
                if !directories.insert(job.child.reference) {
                    return Err(io::Error::other("NTFS directory cycle or alias"));
                }
            }
            let next = descend.then(|| (job.path.clone(), job.child.reference));
            submit(job)?;
            Ok(next)
        },
    )
}

/// Run with a separately opened and verified volume for this worker.
#[cfg_attr(
    windows,
    allow(dead_code, reason = "non-Windows scoped scans use the worker pipeline")
)]
pub(super) fn worker(
    volume: Volume,
    volume_id: u64,
    drive: &mut Drive<'_, Job, ScanOutput>,
) -> io::Result<()> {
    let mft = volume.raw_mft().map_err(io::Error::other)?;
    let mut inspector = MftInspector::new(&mft)?;
    let mut extended_index = None;
    const INDEX_BUFFER: std::num::NonZeroUsize = std::num::NonZeroUsize::new(16 * 1024).unwrap();
    drive(&mut |job, cancelled, discovered| {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"));
        }
        let path = job.path.clone();
        if job.vanished {
            discovered(false)?;
            return Ok(ScanOutput::Vanished(
                path,
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "NTFS directory vanished during discovery",
                ),
            ));
        }
        let directory = job.child.directory;
        let result = verify_and_size(
            job,
            volume_id,
            &mft,
            &mut inspector,
            discovered,
            &mut |job| {
                if extended_index.is_none() {
                    let index = DirectoryIndex::new(
                        mft.volume_byte_reader(INDEX_BUFFER)
                            .map_err(io::Error::other)?,
                    )?;
                    #[cfg(windows)]
                    index.verify_volume_serial(volume_id)?;
                    extended_index = Some(index);
                }
                extended_index
                    .as_mut()
                    .unwrap()
                    .verify_extended_name(job.parent_reference, &job.child)
            },
        );
        match result {
            Ok(observation) => Ok(ScanOutput::Observation(observation)),
            Err(error) if error.kind() == io::ErrorKind::NotFound && !directory => {
                discovered(false)?;
                Ok(ScanOutput::Vanished(path, error))
            }
            Err(error) => Err(error),
        }
    })
}

/// Verify the full record reference and its parent/name/type before sizing.
/// The caller must verify the worker's volume against the selected root and
/// keep directory coverage partial until journal continuity is established.
#[cfg_attr(
    windows,
    allow(dead_code, reason = "non-Windows scoped scans use the worker pipeline")
)]
pub(super) fn verify_and_size(
    job: Job,
    volume: u64,
    mft: &RawMft<'_>,
    inspector: &mut MftInspector,
    discovered: &mut dyn FnMut(bool) -> io::Result<()>,
    extended_name: &mut dyn FnMut(&Job) -> io::Result<bool>,
) -> io::Result<Observation> {
    let entry = verify_reference(&job, mft, inspector, extended_name)?;
    discovered(ntfs_provider::entry_kind(&entry) == crate::snapshot::EntryKind::File)?;
    let evidence = inspector.inspect(&entry);
    if evidence.changed_or_unreadable {
        return Err(io::Error::other("NTFS record changed during verification"));
    }
    Ok(ntfs_provider::observation(
        &job.path, &entry, &evidence, volume,
    ))
}

pub(super) fn verify_reference(
    job: &Job,
    mft: &RawMft<'_>,
    inspector: &mut MftInspector,
    extended_name: &mut dyn FnMut(&Job) -> io::Result<bool>,
) -> io::Result<RawMftEntry> {
    if job.child.namespace == Namespace::Dos {
        return Err(io::Error::other("DOS-only NTFS alias cannot be published"));
    }
    let entry = inspector
        .read_reference(mft, job.child.reference)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "{error}: {:?} (reference {:#x})",
                    job.path, job.child.reference
                ),
            )
        })?;
    let name_matches = entry.links.iter().any(|link| {
        link.namespace != FileNameNamespace::Dos
            && link.parent_reference.get() == job.parent_reference
            && link.file_name.as_utf16() == job.child.name
    }) || (entry.namespace != FileNameNamespace::Dos
        && entry.parent_reference.get() == job.parent_reference
        && entry.file_name.as_utf16() == job.child.name);
    if entry.is_directory != job.child.directory || (!name_matches && !extended_name(job)?) {
        return Err(io::Error::other(
            "NTFS index and MFT names changed or disagree",
        ));
    }
    Ok(entry)
}

#[cfg(test)]
mod suppression_tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Bytes, EntryKind};

    #[test]
    fn ordered_slots_group_hard_links_and_reject_reused_slots() {
        let a = (2u64 << 48) | 30;
        let b = (3u64 << 48) | 25;
        let mut ordered = vec![(a, 0), (b, 1), (a, 2)];
        assert_eq!(
            ordered_slots(&mut ordered).unwrap(),
            (vec![b, a], vec![0, 1, 3])
        );
        assert_eq!(ordered[0], (b, 1));
        assert!(ordered[1..].iter().all(|item| item.0 == a));
        let mut changed = vec![(a, 0), ((4u64 << 48) | 30, 1)];
        assert!(ordered_slots(&mut changed).is_err());
    }

    fn job(path: &str, directory: bool) -> Job {
        Job {
            path: PathBuf::from(path),
            parent_reference: 1,
            child: Child {
                reference: 2,
                name: Vec::new(),
                namespace: Namespace::Win32,
                directory,
            },
            vanished: false,
        }
    }

    fn observed(path: &str) -> Option<ScanOutput> {
        Some(ScanOutput::Observation(Observation {
            path: PathBuf::from(path),
            kind: EntryKind::File,
            object: None,
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Known(1),
                allocated: Bytes::Unknown,
            },
            observed_at: std::time::SystemTime::now(),
            modified_at: None,
            created_at: None,
        }))
    }

    #[test]
    fn vanished_parent_suppresses_its_descendants_but_not_siblings() {
        let mut jobs = [
            job("root/gone", true),
            job("root/gone/sub", true),
            job("root/gone/sub/file", false),
            job("root/keep", false),
        ];
        let mut output = [
            Some(ScanOutput::Vanished(
                PathBuf::from("root/gone"),
                io::Error::other("changed"),
            )),
            observed("root/gone/sub"),
            observed("root/gone/sub/file"),
            observed("root/keep"),
        ];
        // Production transfers paths out of the jobs before suppression.
        for job in &mut jobs {
            job.path.clear();
        }
        suppress_changed_subtrees(&jobs, &mut output).unwrap();
        assert!(matches!(output[0].as_ref(), Some(ScanOutput::Vanished(..))));
        assert!(output[1].is_none());
        assert!(output[2].is_none());
        assert!(matches!(
            output[3].as_ref(),
            Some(ScanOutput::Observation(_))
        ));
        let mut verified = Vec::new();
        verify_scoped_observations(
            &output,
            &[true, true, true, true],
            &mut |entry| {
                verified.push(entry.path.clone());
                Ok(())
            },
            &mut || Ok(()),
        )
        .unwrap();
        assert_eq!(verified, [PathBuf::from("root/keep")]);
        assert!(
            verify_scoped_observations(&output, &[true], &mut |_| Ok(()), &mut || Ok(())).is_err()
        );
        assert!(
            verify_scoped_observations(
                &output,
                &[true, true, true, true],
                &mut |_| { Err(io::Error::other("live metadata changed")) },
                &mut || Ok(())
            )
            .is_err()
        );
        let mut checked = false;
        let error = verify_scoped_observations(
            &output,
            &[true, true, true, true],
            &mut |_| {
                checked = true;
                Ok(())
            },
            &mut || Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled")),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(!checked);
    }

    #[test]
    fn scoped_native_verification_checks_cancellation_between_batches() {
        let output: Vec<_> = (0..300).map(|_| observed("root/file")).collect();
        let needed = vec![true; output.len()];
        let mut checked = 0;
        let mut pulses = 0;
        let error = verify_scoped_observations(
            &output,
            &needed,
            &mut |_| {
                checked += 1;
                Ok(())
            },
            &mut || {
                pulses += 1;
                if pulses == 2 {
                    Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(checked, 256);
    }
}

#[cfg(all(test, windows))]
mod windows_image_tests {
    use super::*;
    use std::{collections::HashSet, num::NonZeroUsize, ops::ControlFlow};

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with a sample directory"]
    fn scoped_windows_image_matches_single_worker() {
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let volume = Volume::from_fixture_image(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let volume_id = mft.volume_serial();
        let source = volume.pinned_source().unwrap();
        let mut index = DirectoryIndex::new(
            mft.volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                .unwrap(),
        )
        .unwrap();
        let volume_root = index.root_reference().unwrap();
        let mut root_reference = None;
        index
            .visit_children(
                volume_root,
                || false,
                |child| {
                    if child.directory && child.name == "sample".encode_utf16().collect::<Vec<_>>()
                    {
                        root_reference = Some(child.reference);
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        let root_reference = root_reference.expect("sample fixture directory");
        let root = PathBuf::from(r"C:\zdirstat-image-fixture");
        let scan = |workers| {
            let index = DirectoryIndex::new(
                mft.volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                    .unwrap(),
            )
            .unwrap();
            let mut found = Vec::new();
            let mut parents = HashSet::from([root.clone()]);
            let started = std::time::Instant::now();
            let discovery = std::cell::Cell::new(std::time::Duration::ZERO);
            run_scoped_batched_with(
                index,
                &root,
                root_reference,
                &volume,
                volume_id,
                workers,
                &|| source.open().map_err(io::Error::other),
                |event| {
                    match event {
                        Event::Processed(ScanOutput::Observation(entry)) => {
                            assert!(parents.contains(entry.path.parent().unwrap()));
                            if entry.kind == crate::snapshot::EntryKind::Directory {
                                parents.insert(entry.path.clone());
                            }
                            found.push((entry.path, entry.kind, entry.object, entry.bytes));
                        }
                        Event::Processed(ScanOutput::Vanished(path, error)) => {
                            panic!("{path:?}: {error}")
                        }
                        _ => {}
                    }
                    ControlFlow::Continue(())
                },
                || {
                    discovery.set(started.elapsed());
                    Ok(())
                },
                // An image has no corresponding live filesystem handles.
                |_| Ok(()),
            )
            .unwrap();
            let elapsed = started.elapsed();
            found.sort_by(|a, b| a.0.cmp(&b.0));
            (found, elapsed, discovery.get())
        };
        let (single, single_time, single_discovery) = scan(1);
        let (parallel, parallel_time, parallel_discovery) = scan(8);
        assert!(!single.is_empty());
        if let Some(expected) = std::env::var_os("ZDIRSTAT_NTFS_EXPECTED_ENTRIES") {
            let expected: usize = expected.to_string_lossy().parse().unwrap();
            assert_eq!(single.len(), expected);
        }
        if std::env::var_os("ZDIRSTAT_NTFS_CHECK_SAMPLE_HARDLINK").is_some() {
            let first = single
                .iter()
                .find(|entry| entry.0 == root.join("hello.txt"))
                .unwrap();
            let alias = single
                .iter()
                .find(|entry| entry.0 == root.join("sub/hardlink.txt"))
                .unwrap();
            assert!(first.2.is_some());
            assert_eq!(first.2, alias.2);
            assert_eq!(first.3.apparent, crate::snapshot::Bytes::Known(5));
            assert_eq!(alias.3.apparent, crate::snapshot::Bytes::Known(5));
        }
        assert_eq!(single, parallel);
        let started = std::time::Instant::now();
        let records = super::super::ntfs_compact::collect_parallel(
            &mft,
            volume_id,
            8,
            &|| source.open().map_err(io::Error::other),
            |_, _| ControlFlow::Continue(()),
        )
        .unwrap();
        let paths = records.paths_under(root_reference, &root).unwrap();
        let mut bulk = Vec::new();
        for path in paths.into_iter().skip(1) {
            let entry = records.bases[path.record_index].observation_owned(path.path, volume_id);
            bulk.push((entry.path, entry.kind, entry.object, entry.bytes));
        }
        let bulk_time = started.elapsed();
        bulk.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(single, bulk);
        eprintln!(
            "{} scoped entries: one worker {single_time:?} (discovery {single_discovery:?}), eight workers {parallel_time:?} (discovery {parallel_discovery:?}), eight-worker bulk {bulk_time:?}",
            single.len()
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::snapshot::EntryKind;
    use std::{ops::ControlFlow, os::unix::fs::MetadataExt};

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn parallel_batched_image_preserves_hard_links() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let first = root.path().join("first");
        std::fs::write(&first, b"contents").unwrap();
        let second = root.path().join("second");
        std::fs::hard_link(&first, &second).unwrap();
        for index in 0..32 {
            std::fs::write(root.path().join(format!("file-{index:02}")), b"x").unwrap();
        }
        assert!(
            std::process::Command::new("sync")
                .arg("-f")
                .arg(root.path())
                .status()
                .unwrap()
                .success()
        );
        let volume = Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut found = Vec::new();
        run_scoped_batched(
            index,
            root.path(),
            reference,
            &volume,
            0,
            4,
            &|| Volume::from_device_path(&image).map_err(io::Error::other),
            |event| {
                if let Event::Processed(ScanOutput::Observation(observation)) = event {
                    found.push((observation.path, observation.object));
                }
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(found.len(), 34);
        let first_object = found.iter().find(|item| item.0 == first).unwrap().1;
        let second_object = found.iter().find(|item| item.0 == second).unwrap().1;
        assert_eq!(first_object, second_object);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn parallel_batched_image_matches_single_worker() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        for index in 0..8192 {
            std::fs::write(root.path().join(format!("file-{index:04}")), b"x").unwrap();
        }
        assert!(
            std::process::Command::new("sync")
                .arg("-f")
                .arg(root.path())
                .status()
                .unwrap()
                .success()
        );
        let volume = Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let scan = |workers| {
            let index =
                DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
            let mut found = Vec::new();
            let start = std::time::Instant::now();
            let discovery = std::cell::Cell::new(std::time::Duration::ZERO);
            run_scoped_batched_with(
                index,
                root.path(),
                reference,
                &volume,
                0,
                workers,
                &|| Volume::from_device_path(&image).map_err(io::Error::other),
                |event| {
                    if let Event::Processed(ScanOutput::Observation(observation)) = event {
                        found.push((observation.path, observation.object, observation.bytes));
                    }
                    ControlFlow::Continue(())
                },
                || {
                    discovery.set(start.elapsed());
                    Ok(())
                },
            )
            .unwrap();
            let elapsed = start.elapsed();
            found.sort_by(|a, b| a.0.cmp(&b.0));
            (found, elapsed, discovery.get())
        };
        let (single, single_time, single_discovery) = scan(1);
        let (parallel, parallel_time, parallel_discovery) = scan(8);
        assert_eq!(single.len(), 8192);
        assert_eq!(single, parallel);
        eprintln!(
            "8192 image files: one worker {single_time:?} (discovery {single_discovery:?}), eight workers {parallel_time:?} (discovery {parallel_discovery:?})"
        );
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_ROOT and ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn parallel_batched_existing_image_matches_single_worker() {
        let root = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_ROOT").unwrap());
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        assert!(
            std::process::Command::new("sync")
                .arg("-f")
                .arg(&root)
                .status()
                .unwrap()
                .success()
        );
        let volume = Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(std::fs::metadata(&root).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let scan = |workers| {
            let index =
                DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
            let mut found = Vec::new();
            let start = std::time::Instant::now();
            let discovery = std::cell::Cell::new(std::time::Duration::ZERO);
            run_scoped_batched_with(
                index,
                &root,
                reference,
                &volume,
                0,
                workers,
                &|| Volume::from_device_path(&image).map_err(io::Error::other),
                |event| {
                    if let Event::Processed(ScanOutput::Observation(observation)) = event {
                        found.push((observation.path, observation.object, observation.bytes));
                    }
                    ControlFlow::Continue(())
                },
                || {
                    discovery.set(start.elapsed());
                    Ok(())
                },
            )
            .unwrap();
            let elapsed = start.elapsed();
            found.sort_by(|a, b| a.0.cmp(&b.0));
            (found, elapsed, discovery.get())
        };
        let (single, single_time, single_discovery) = scan(1);
        let (parallel, parallel_time, parallel_discovery) = scan(8);
        assert!(single.len() >= 100_000);
        assert_eq!(single, parallel);
        let bulk_start = std::time::Instant::now();
        let records =
            super::super::ntfs_compact::collect(&volume, &mft, 0, |_, _| ControlFlow::Continue(()))
                .unwrap();
        let paths = records.paths_under(reference, &root).unwrap();
        let mut bulk = Vec::new();
        for path in paths.into_iter().skip(1) {
            let observation = records.bases[path.record_index].observation_owned(path.path, 0);
            bulk.push((observation.path, observation.object, observation.bytes));
        }
        let bulk_time = bulk_start.elapsed();
        bulk.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(single, bulk);
        let parallel_bulk_start = std::time::Instant::now();
        let records = super::super::ntfs_compact::collect_parallel(
            &mft,
            mft.volume_serial(),
            8,
            &|| Volume::from_device_path(&image).map_err(io::Error::other),
            |_, _| ControlFlow::Continue(()),
        )
        .unwrap();
        let paths = records.paths_under(reference, &root).unwrap();
        let mut parallel_bulk = Vec::new();
        for path in paths.into_iter().skip(1) {
            let observation = records.bases[path.record_index].observation_owned(path.path, 0);
            parallel_bulk.push((observation.path, observation.object, observation.bytes));
        }
        let parallel_bulk_time = parallel_bulk_start.elapsed();
        parallel_bulk.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(single, parallel_bulk);
        eprintln!(
            "{} image entries: one worker {single_time:?} (discovery {single_discovery:?}), eight workers {parallel_time:?} (discovery {parallel_discovery:?}), bulk {bulk_time:?}, parallel bulk {parallel_bulk_time:?}",
            single.len()
        );
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_ROOT and ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn parallel_batched_existing_image_snapshot_matches_walk() {
        let root = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_ROOT").unwrap());
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let (entries, _) = compare_image_snapshots(&root, &image);
        assert!(entries >= 100_000);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn parallel_batched_image_snapshot_accounts_nonempty_hard_links() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let first = root.path().join("first");
        std::fs::write(&first, vec![1u8; 8193]).unwrap();
        std::fs::hard_link(&first, root.path().join("alias")).unwrap();
        std::fs::write(root.path().join("second"), vec![2u8; 512]).unwrap();
        let (entries, apparent) = compare_image_snapshots(root.path(), &image);
        assert_eq!(entries, 4);
        assert_eq!(apparent, 8705);
    }

    fn compare_image_snapshots(root: &std::path::Path, image: &std::path::Path) -> (usize, u64) {
        use super::super::{NativeSnapshotProvider, Scan, native};
        use crate::snapshot::{Coverage, ObjectId};
        assert!(
            std::process::Command::new("sync")
                .arg("-f")
                .arg(root)
                .status()
                .unwrap()
                .success()
        );
        let volume = Volume::from_device_path(image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let inode = std::fs::metadata(root).unwrap().ino();
        let reference = mft
            .read_record(inode)
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let (mut root_observation, issues) = native::observe(root).unwrap();
        root_observation.object = Some(ObjectId {
            volume: 0,
            file: inode.into(),
        });
        let started = std::time::SystemTime::now();
        let timer = std::time::Instant::now();
        let mut callback = |_: super::super::ScanEvent<'_>| ControlFlow::Continue(());
        let mut scan = Scan::new(&mut callback);
        scan.add(None, root_observation, issues);
        let mut parents = std::collections::HashMap::from([(root.to_owned(), 0usize)]);
        run_scoped_batched(
            index,
            root,
            reference,
            &volume,
            0,
            8,
            &|| Volume::from_device_path(image).map_err(io::Error::other),
            |event| {
                if let Event::Processed(ScanOutput::Vanished(path, error)) = &event {
                    panic!("unexpected vanished entry {path:?}: {error}");
                }
                if let Event::Processed(ScanOutput::Observation(observation)) = event {
                    let parent = *parents.get(observation.path.parent().unwrap()).unwrap();
                    let directory = observation.kind == EntryKind::Directory;
                    let path = observation.path.clone();
                    let id = scan.nodes.len();
                    scan.add(Some(parent), observation, Vec::new());
                    if directory {
                        parents.insert(path, id);
                    }
                }
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        for node in &mut scan.nodes {
            if node.entry.kind == EntryKind::Directory {
                node.entry.coverage = Coverage::Partial;
                node.retain_missing = true;
            }
        }
        let mft_snapshot = scan.finish(None, started).unwrap().snapshot;
        let mft_time = timer.elapsed();
        let timer = std::time::Instant::now();
        let walk_snapshot = NativeSnapshotProvider
            .scan(root, None, |_| ControlFlow::Continue(()))
            .unwrap();
        let walk_time = timer.elapsed();
        assert_eq!(mft_snapshot.entries().len(), walk_snapshot.entries().len());
        assert_eq!(
            mft_snapshot.root().descendants,
            walk_snapshot.root().descendants
        );
        let value = |bytes| match bytes {
            crate::snapshot::Bytes::Known(value) | crate::snapshot::Bytes::Partial(value) => {
                Some(value)
            }
            _ => None,
        };
        let mft_apparent = value(mft_snapshot.root().subtree_bytes.apparent)
            .expect("MFT apparent total must be available");
        let walk_apparent = value(walk_snapshot.root().subtree_bytes.apparent)
            .expect("walk apparent total must be available");
        assert_eq!(mft_apparent, walk_apparent);
        assert_eq!(mft_snapshot.root().coverage, Coverage::Partial);
        assert_eq!(walk_snapshot.root().coverage, Coverage::Complete);
        eprintln!(
            "{} entries, {mft_apparent} apparent file bytes: scoped MFT snapshot {mft_time:?}, native walk snapshot {walk_time:?}; MFT coverage partial",
            mft_snapshot.entries().len(),
        );
        (mft_snapshot.entries().len(), mft_apparent)
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn parallel_batched_image_failure_publishes_no_observations() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        std::fs::write(root.path().join("file"), b"x").unwrap();
        assert!(
            std::process::Command::new("sync")
                .arg("-f")
                .arg(root.path())
                .status()
                .unwrap()
                .success()
        );
        let volume = Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut published = 0;
        let error = run_scoped_batched_with(
            index,
            root.path(),
            reference,
            &volume,
            0,
            4,
            &|| Volume::from_device_path(&image).map_err(io::Error::other),
            |event| {
                if matches!(event, Event::Processed(ScanOutput::Observation(_))) {
                    published += 1;
                }
                ControlFlow::Continue(())
            },
            || Err(io::Error::other("injected failure")),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "injected failure");
        assert_eq!(published, 0);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn parallel_batched_image_cancellation_discards_staged_observations() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        for index in 0..512 {
            std::fs::write(root.path().join(format!("file-{index:04}")), b"x").unwrap();
        }
        assert!(
            std::process::Command::new("sync")
                .arg("-f")
                .arg(root.path())
                .status()
                .unwrap()
                .success()
        );
        let volume = Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let verifying = std::cell::Cell::new(false);
        let mut published = 0;
        let error = run_scoped_batched_with(
            index,
            root.path(),
            reference,
            &volume,
            0,
            4,
            &|| Volume::from_device_path(&image).map_err(io::Error::other),
            |event| {
                if matches!(&event, Event::Processed(ScanOutput::Observation(_))) {
                    published += 1;
                }
                if verifying.get() && matches!(&event, Event::Processed(ScanOutput::Progress)) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
            || {
                verifying.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(published, 0);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn parallel_batched_image_cancel_during_discovery() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        for index in 0..512 {
            std::fs::write(root.path().join(format!("file-{index:04}")), b"x").unwrap();
        }
        assert!(
            std::process::Command::new("sync")
                .arg("-f")
                .arg(root.path())
                .status()
                .unwrap()
                .success()
        );
        let volume = Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut published = 0;
        let mut reached_verification = false;
        let error = run_scoped_batched_with(
            index,
            root.path(),
            reference,
            &volume,
            0,
            8,
            &|| Volume::from_device_path(&image).map_err(io::Error::other),
            |event| {
                if matches!(&event, Event::Processed(ScanOutput::Observation(_))) {
                    published += 1;
                }
                if matches!(&event, Event::Processed(ScanOutput::Progress)) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
            || {
                reached_verification = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(published, 0);
        assert!(!reached_verification);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn vanished_directory_is_reported_without_descending() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let missing = root.path().join("vanishing");
        std::fs::create_dir(&missing).unwrap();
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let root_reference = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let mut index =
            DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut jobs = Vec::new();
        discover_with(
            &mut index,
            root.path(),
            root_reference,
            &mft,
            &mut MftInspector::new(&mft).unwrap(),
            &AtomicBool::new(false),
            &mut |job| {
                jobs.push(job);
                Ok(())
            },
            &mut |job| {
                assert_eq!(job.path, missing);
                std::fs::remove_dir(&missing)
            },
        )
        .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].path, missing);
        assert!(jobs[0].vanished);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn batched_scan_reports_file_vanishing_after_discovery() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let missing = root.path().join("vanishing-file");
        std::fs::write(&missing, b"data").unwrap();
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let root_reference = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut vanished = Vec::new();
        run_scoped_batched_with(
            index,
            root.path(),
            root_reference,
            &volume,
            0,
            4,
            &|| Volume::from_mount_point(&mount).map_err(io::Error::other),
            |event| {
                match event {
                    Event::Processed(ScanOutput::Vanished(path, error)) => {
                        assert_eq!(error.kind(), io::ErrorKind::NotFound);
                        vanished.push(path);
                    }
                    Event::Processed(ScanOutput::Observation(_)) => {
                        panic!("vanished file was published")
                    }
                    _ => {}
                }
                ControlFlow::Continue(())
            },
            || std::fs::remove_file(&missing),
        )
        .unwrap();
        assert_eq!(vanished, [missing]);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn batched_scan_suppresses_descendants_of_a_vanished_directory() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let missing = root.path().join("vanished");
        std::fs::create_dir_all(missing.join("nested")).unwrap();
        std::fs::write(missing.join("nested/file"), b"data").unwrap();
        let keep = root.path().join("keep");
        std::fs::write(&keep, b"kept").unwrap();
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let root_reference = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut vanished = Vec::new();
        let mut observed = Vec::new();
        let mut found = 0;
        run_scoped_batched_with(
            index,
            root.path(),
            root_reference,
            &volume,
            0,
            2,
            &|| Volume::from_mount_point(&mount).map_err(io::Error::other),
            |event| {
                match event {
                    Event::Discovered => found += 1,
                    Event::Processed(ScanOutput::Vanished(path, _)) => vanished.push(path),
                    Event::Processed(ScanOutput::Observation(value)) => observed.push(value.path),
                    _ => {}
                }
                ControlFlow::Continue(())
            },
            || std::fs::remove_dir_all(&missing),
        )
        .unwrap();
        assert_eq!(vanished, [missing]);
        assert_eq!(observed, [keep]);
        assert_eq!(found, 1);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn batched_scan_rejects_renamed_file_after_discovery() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let original = root.path().join("original");
        let renamed = root.path().join("renamed");
        std::fs::write(&original, b"data").unwrap();
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let root_reference = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut changed = Vec::new();
        run_scoped_batched_with(
            index,
            root.path(),
            root_reference,
            &volume,
            0,
            4,
            &|| Volume::from_mount_point(&mount).map_err(io::Error::other),
            |event| {
                match event {
                    Event::Processed(ScanOutput::Vanished(path, _)) => changed.push(path),
                    Event::Processed(ScanOutput::Observation(_)) => {
                        panic!("stale name was published")
                    }
                    _ => {}
                }
                ControlFlow::Continue(())
            },
            || std::fs::rename(&original, &renamed),
        )
        .unwrap();
        assert_eq!(changed, [original]);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn batched_scoped_scan_preserves_hard_links_and_cancels() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let first = root.path().join("first");
        std::fs::write(&first, b"data").unwrap();
        for number in 0..20 {
            std::fs::hard_link(&first, root.path().join(format!("hardlink-{number:02}"))).unwrap();
        }
        let sub = root.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("child"), b"nested").unwrap();
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let root_reference = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut paths = Vec::new();
        let mut discovery_finished = false;
        run_scoped_batched(
            index,
            root.path(),
            root_reference,
            &volume,
            0,
            4,
            &|| Volume::from_mount_point(&mount).map_err(io::Error::other),
            |event| {
                match event {
                    Event::DiscoveryFinished => discovery_finished = true,
                    Event::Processed(ScanOutput::Observation(entry)) => {
                        assert!(discovery_finished);
                        paths.push((entry.path, entry.object));
                    }
                    _ => {}
                }
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        assert_eq!(paths.len(), 23);
        let file_objects: Vec<_> = paths
            .iter()
            .filter(|(path, _)| path.parent() == Some(root.path()) && path != &sub)
            .map(|(_, object)| *object)
            .collect();
        assert_eq!(file_objects.len(), 21);
        assert!(file_objects.iter().all(|object| *object == file_objects[0]));
        assert!(paths.iter().any(|(path, _)| *path == first));
        assert!(
            paths.iter().position(|(path, _)| *path == sub).unwrap()
                < paths
                    .iter()
                    .position(|(path, _)| *path == sub.join("child"))
                    .unwrap()
        );
        for number in 0..260 {
            std::fs::write(root.path().join(format!("cancel-{number:03}")), b"").unwrap();
        }
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut saw_progress = false;
        let error = run_scoped_batched(
            index,
            root.path(),
            root_reference,
            &volume,
            0,
            4,
            &|| Volume::from_mount_point(&mount).map_err(io::Error::other),
            |event| {
                if matches!(event, Event::Processed(ScanOutput::Progress)) {
                    saw_progress = true;
                    ControlFlow::Break(())
                } else {
                    panic!("cancelled discovery published an observation")
                }
            },
        )
        .unwrap_err();
        assert!(saw_progress);
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn mounted_pipeline_verifies_many_hard_links() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let volume = Volume::from_mount_point(&mount).unwrap();
        let source =
            DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        source.verify_volume_serial(source.volume_serial()).unwrap();
        assert!(
            source
                .verify_volume_serial(source.volume_serial() ^ 1)
                .is_err()
        );
        let first = root.path().join("first");
        std::fs::write(&first, b"hello").unwrap();
        for number in 0..20 {
            std::fs::hard_link(&first, root.path().join(format!("hardlink-{number:02}"))).unwrap();
        }
        let mft = volume.raw_mft().unwrap();
        let parent = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let mut index =
            DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut selected = None;
        index
            .visit_children(
                parent,
                || false,
                |child| {
                    if child.name == "hardlink-19".encode_utf16().collect::<Vec<_>>() {
                        selected = Some(child);
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        let mut inspector = MftInspector::new(&mft).unwrap();
        let path = root.path().join("hardlink-19");
        let (observed, _) = verified_mft_link_observation(
            path.clone(),
            parent,
            selected.unwrap(),
            0,
            &mft,
            &mut inspector,
            &mut index,
        )
        .unwrap();
        assert_eq!(observed.path, path);
        let mut used_mft = false;
        let snapshot = crate::scan::NativeSnapshotProvider
            .scan_with_ntfs(root.path(), None, |event| {
                used_mft |= matches!(event, crate::scan::ScanEvent::Provider("ntfs-mft"));
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(used_mft);
        assert_eq!(
            snapshot
                .entries()
                .filter(|entry| entry.kind == EntryKind::File)
                .count(),
            21
        );
        let database = tempfile::tempdir().unwrap();
        let index = crate::index::Index::open(database.path().join("index.sqlite3")).unwrap();
        let mut staged_mft = false;
        let update = index
            .scan_with_method(root.path(), true, |event| {
                staged_mft |= matches!(event, crate::scan::ScanEvent::Provider("ntfs-mft"));
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(staged_mft);
        index.commit(&[update]).unwrap();
        for number in 0..20 {
            assert!(
                index
                    .read()
                    .unwrap()
                    .by_path(
                        root.path(),
                        &root.path().join(format!("hardlink-{number:02}"))
                    )
                    .unwrap()
                    .is_some()
            );
        }
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn vanished_file_becomes_an_issue_without_discovery() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let path = root.path().join("removed");
        std::fs::write(&path, b"gone").unwrap();
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let parent = mft
            .read_record(std::fs::metadata(root.path()).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let mut index =
            DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut child = None;
        index
            .visit_children(
                parent,
                || false,
                |entry| {
                    child = Some(entry);
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        let job = Job {
            path: path.clone(),
            parent_reference: parent,
            child: child.unwrap(),
            vanished: false,
        };
        std::fs::remove_file(&path).unwrap();
        let mut job = Some(job);
        worker(volume, 0, &mut |process| {
            let mut classified = None;
            let result = process(
                job.take().unwrap(),
                &AtomicBool::new(false),
                &mut |is_file| {
                    classified = Some(is_file);
                    Ok(())
                },
            )?;
            assert_eq!(classified, Some(false));
            assert!(matches!(result, ScanOutput::Vanished(ref missing, _) if missing == &path));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn stale_file_job_is_rejected_before_discovery() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = mount.join("sample");
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let parent = mft
            .read_record(std::fs::metadata(&root).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let mut index =
            DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut file = None;
        index
            .visit_children(
                parent,
                || false,
                |child| {
                    if child.name == "hello.txt".encode_utf16().collect::<Vec<_>>() {
                        file = Some(child);
                    }
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        let mut child = file.unwrap();
        child.reference ^= 1u64 << 48;
        let job = Job {
            path: root.join("hello.txt"),
            parent_reference: parent,
            child,
            vanished: false,
        };
        let mut inspector = MftInspector::new(&mft).unwrap();
        let mut discovered = false;
        assert!(
            verify_and_size(
                job,
                0,
                &mft,
                &mut inspector,
                &mut |_| {
                    discovered = true;
                    Ok(())
                },
                &mut |_| Ok(false)
            )
            .is_err()
        );
        assert!(!discovered);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn mounted_scoped_pipeline_preserves_hard_link_paths() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = mount.join("sample");
        let root_metadata = std::fs::metadata(&root).unwrap();
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(root_metadata.ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let index = DirectoryIndex::new(super::super::ntfs_volume::open(&volume).unwrap()).unwrap();
        let mut found = 0;
        let mut entries = Vec::new();
        run_scoped(
            index,
            root.clone(),
            reference,
            root_metadata.dev(),
            &AtomicBool::new(false),
            2,
            2,
            || Volume::from_mount_point(&mount).map_err(io::Error::other),
            |event| {
                match event {
                    Event::Discovered => found += 1,
                    Event::DiscoveryFinished => {}
                    Event::Processed(ScanOutput::Observation(entry)) => entries.push(entry),
                    Event::Processed(ScanOutput::Vanished(path, error)) => {
                        panic!("unexpected missing {path:?}: {error}")
                    }
                    Event::Processed(ScanOutput::Progress) => {}
                }
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        let files: Vec<_> = entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .collect();
        assert_eq!(found, 2);
        assert_eq!(files.len(), 2);
        assert!(
            files
                .iter()
                .any(|entry| entry.path == root.join("hello.txt"))
        );
        assert!(
            files
                .iter()
                .any(|entry| entry.path == root.join("sub/hardlink.txt"))
        );
        assert_eq!(files[0].object, files[1].object);
    }
}
