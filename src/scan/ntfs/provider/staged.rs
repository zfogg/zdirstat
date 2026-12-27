//! Disk-backed staged and resumable NTFS MFT scanning.
#[cfg(windows)]
use std::num::NonZeroUsize;
use std::{io, ops::ControlFlow, path::Path, time::SystemTime};

use ntfs_mft::{RawMftEntry, Volume};

use super::super::{self as ntfs, mft_io_error};
use super::*;
use crate::index::mft_staging::{
    MftCheckpoint, MftCheckpointIdentity, RecordChunk, StagedBaseRecord, StagedExtensionRecord,
};
pub(crate) use crate::index::mft_staging::{MftEmittedEntry, MftScanPhase};

const DEFAULT_RECORD_CHUNK: u64 = 32_768;
const DEFAULT_STITCH_CHUNK: usize = 4_096;
const DEFAULT_PATH_CHUNK: usize = 4_096;
const DEFAULT_EMIT_BATCH: usize = 512;

/// Progress snapshot reported by one bounded `ResumableMftScan::step` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code, reason = "consumed by resumable daemon initial scan")]
pub(crate) struct MftStepProgress {
    pub phase: MftScanPhase,
    pub processed: u64,
    pub total: u64,
    pub verifying: bool,
}

/// Final summary returned when all MFT phases finish and root identity is re-verified.
#[derive(Debug, Clone)]
#[allow(dead_code, reason = "consumed by resumable daemon initial scan")]
pub(crate) struct MftCompletion {
    pub root: PathBuf,
    pub root_object: ObjectId,
    pub started_at: SystemTime,
    pub finished_at: SystemTime,
    pub incomplete: bool,
    pub issues: Vec<ScanIssue>,
}

/// Outcome of one bounded, cancellable step of `ResumableMftScan`.
#[derive(Debug)]
#[allow(dead_code, reason = "consumed by resumable daemon initial scan")]
pub(crate) enum MftStep {
    /// Durable progress made in record scanning, extension stitching, or path resolution.
    Progress(MftStepProgress),
    /// Parent-before-child batch ready to commit to `index.sqlite3`.
    /// Call `ack_emitted(cursor)` only AFTER committing the batch.
    Batch {
        entries: Vec<MftEmittedEntry>,
        cursor: i64,
        progress: MftStepProgress,
    },
    /// All phases completed and root identity re-verified.
    /// Checkpoint remains on disk until `cleanup()` is called explicitly.
    Complete(MftCompletion),
}

/// Persistent, chunked, resumable NTFS MFT initial scan engine.
///
/// Backed by a per-root SQLite checkpoint inside `checkpoint_dir` (outside `staging/`).
/// Dropping or cancelling leaves the checkpoint intact for restart; only explicit
/// `cleanup()` deletes the checkpoint file.
#[allow(dead_code, reason = "consumed by resumable daemon initial scan")]
pub(crate) struct ResumableMftScan {
    root: PathBuf,
    root_object: ObjectId,
    root_number: u64,
    root_observation: Observation,
    root_issues: Vec<io::Error>,
    volume_serial: u64,
    #[cfg(windows)]
    retained_root: std::fs::File,
    volume: Volume,
    bulk_stream: Option<ntfs::bulk::BulkChunkStream>,
    checkpoint: MftCheckpoint,
    record_chunk_size: u64,
    stitch_chunk_size: usize,
    path_chunk_size: usize,
    emit_batch_size: usize,
}

#[allow(dead_code, reason = "consumed by resumable daemon initial scan")]
impl ResumableMftScan {
    /// Open or resume a durable MFT scan for `root` storing its checkpoint inside `checkpoint_dir`.
    ///
    /// Verifies volume root eligibility, raw MFT permissions, and volume/root identity
    /// BEFORE creating or opening any checkpoint file so fallback to walk leaves no artifacts.
    pub(crate) fn open(root: &Path, checkpoint_dir: &Path) -> io::Result<Self> {
        let root = absolute_root(root)?;
        #[cfg(windows)]
        if root.parent().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "resumable MFT scan is only used for volume roots on Windows",
            ));
        }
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
        let root_number = (root_object.file as u64) & ntfs::RECORD_MASK;
        #[cfg(not(windows))]
        if root_number != ntfs::ROOT_DIRECTORY_RECORD {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "resumable MFT scan is only used for NTFS volume roots",
            ));
        }
        let volume = volume_for(&root).map_err(mft_io_error)?;
        #[cfg(windows)]
        verify_windows_root_volume(&volume, &retained_root, root_object)?;
        let (volume_serial, total_records, checkpoint, bulk_stream) = {
            let mft = volume.raw_mft().map_err(mft_io_error)?;
            #[cfg(windows)]
            let volume_serial = {
                let source = mft
                    .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                    .map_err(io::Error::other)?;
                let index = ntfs::index::DirectoryIndex::new(source)?;
                if mft.volume_serial() != root_object.volume
                    || index.volume_serial() != root_object.volume
                {
                    return Err(io::Error::other("NTFS volume does not match scan root"));
                }
                mft.volume_serial()
            };
            #[cfg(not(windows))]
            let volume_serial = mft.volume_serial();
            let file_record_size =
                u64::try_from(mft.file_record_size()).map_err(io::Error::other)?;
            if file_record_size == 0 {
                return Err(io::Error::other("invalid NTFS file record size"));
            }
            let stream_bytes = mft.byte_reader().map_err(mft_io_error)?.len();
            let total_records = stream_bytes / file_record_size;
            let identity = MftCheckpointIdentity {
                root: root.clone(),
                root_object,
                volume_serial,
                total_records,
            };
            let checkpoint = MftCheckpoint::open_or_create(checkpoint_dir, identity)?;
            let bulk_stream = if checkpoint.state().phase == MftScanPhase::ScanningRecords {
                let stream = ntfs::bulk::BulkChunkStream::open(&mft, volume_serial)?;
                if stream.total_records() != total_records {
                    return Err(io::Error::other("NTFS MFT stream record count changed"));
                }
                Some(stream)
            } else {
                None
            };
            (volume_serial, total_records, checkpoint, bulk_stream)
        };
        let _ = total_records;
        Ok(Self {
            root,
            root_object,
            root_number,
            root_observation,
            root_issues,
            volume_serial,
            #[cfg(windows)]
            retained_root,
            volume,
            bulk_stream,
            checkpoint,
            record_chunk_size: DEFAULT_RECORD_CHUNK,
            stitch_chunk_size: DEFAULT_STITCH_CHUNK,
            path_chunk_size: DEFAULT_PATH_CHUNK,
            emit_batch_size: DEFAULT_EMIT_BATCH,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn root_object(&self) -> ObjectId {
        self.root_object
    }

    pub(crate) fn phase(&self) -> MftScanPhase {
        self.checkpoint.state().phase
    }

    pub(crate) fn is_resumed(&self) -> bool {
        self.checkpoint.is_resumed()
    }

    pub(crate) fn checkpoint_path(&self) -> &Path {
        self.checkpoint.path()
    }

    pub(crate) fn progress(&self) -> MftStepProgress {
        let state = self.checkpoint.state();
        let total_records = self.checkpoint.identity().total_records;
        match state.phase {
            MftScanPhase::ScanningRecords => MftStepProgress {
                phase: state.phase,
                processed: state.next_record,
                total: total_records,
                verifying: false,
            },
            MftScanPhase::StitchingExtensions => MftStepProgress {
                phase: state.phase,
                processed: state.stitched_extensions,
                total: state.total_extensions,
                verifying: true,
            },
            MftScanPhase::ResolvingPaths => MftStepProgress {
                phase: state.phase,
                processed: state.expanded_paths,
                total: state.next_path_position.max(total_records),
                verifying: true,
            },
            MftScanPhase::EmittingBatches => MftStepProgress {
                phase: state.phase,
                processed: state.emitted_count,
                total: state.next_path_position,
                verifying: true,
            },
            MftScanPhase::Complete => MftStepProgress {
                phase: state.phase,
                processed: state.next_path_position,
                total: state.next_path_position,
                verifying: true,
            },
        }
    }

    /// Execute one bounded, cancellable step of the current durable phase.
    pub(crate) fn step(&mut self, cancel: &dyn Fn() -> bool) -> io::Result<MftStep> {
        if cancel() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        match self.checkpoint.state().phase {
            MftScanPhase::ScanningRecords => self.step_scanning_records(cancel),
            MftScanPhase::StitchingExtensions => self.step_stitching_extensions(cancel),
            MftScanPhase::ResolvingPaths => self.step_resolving_paths(cancel),
            MftScanPhase::EmittingBatches => self.step_emitting_batches(),
            MftScanPhase::Complete => Ok(MftStep::Complete(self.build_completion())),
        }
    }

    fn step_scanning_records(&mut self, cancel: &dyn Fn() -> bool) -> io::Result<MftStep> {
        if self.bulk_stream.is_none() {
            let mft = self.volume.raw_mft().map_err(mft_io_error)?;
            let stream = ntfs::bulk::BulkChunkStream::open(&mft, self.volume_serial)?;
            if stream.total_records() != self.checkpoint.identity().total_records {
                return Err(io::Error::other("NTFS MFT stream record count changed"));
            }
            self.bulk_stream = Some(stream);
        }
        let start = self.checkpoint.state().next_record;
        let raw_chunk = self
            .bulk_stream
            .as_mut()
            .expect("bulk stream initialized")
            .read_chunk(&self.volume, start, self.record_chunk_size, cancel)?;
        let chunk = convert_bulk_chunk(raw_chunk, self.root_object.volume);
        let state = self.checkpoint.commit_record_chunk(&chunk)?;
        if state.phase != MftScanPhase::ScanningRecords {
            self.bulk_stream = None;
        }
        Ok(MftStep::Progress(self.progress()))
    }

    fn step_stitching_extensions(&mut self, cancel: &dyn Fn() -> bool) -> io::Result<MftStep> {
        #[cfg(windows)]
        let expected_root_ref =
            Some(u64::try_from(self.root_object.file).map_err(io::Error::other)?);
        #[cfg(not(windows))]
        let expected_root_ref = None;
        self.checkpoint.stitch_extensions_chunk(
            self.stitch_chunk_size,
            self.root_number,
            expected_root_ref,
            cancel,
        )?;
        Ok(MftStep::Progress(self.progress()))
    }

    fn step_resolving_paths(&mut self, cancel: &dyn Fn() -> bool) -> io::Result<MftStep> {
        self.checkpoint
            .expand_paths_chunk(self.path_chunk_size, self.root_number, cancel)?;
        Ok(MftStep::Progress(self.progress()))
    }

    fn step_emitting_batches(&mut self) -> io::Result<MftStep> {
        match self
            .checkpoint
            .read_emit_batch(self.emit_batch_size, &self.root_observation)?
        {
            Some((entries, cursor)) => {
                let total = self.checkpoint.state().next_path_position;
                let progress = MftStepProgress {
                    phase: MftScanPhase::EmittingBatches,
                    processed: u64::try_from(cursor + 1).unwrap_or(total),
                    total,
                    verifying: true,
                };
                Ok(MftStep::Batch {
                    entries,
                    cursor,
                    progress,
                })
            }
            None => {
                let current_root = native::observe(&self.root)?.0;
                if current_root.object != Some(self.root_object)
                    || current_root.kind != EntryKind::Directory
                {
                    return Err(io::Error::other("NTFS scan root changed during the scan"));
                }
                #[cfg(windows)]
                verify_windows_root_path(&self.retained_root, &self.root, self.root_object)?;
                self.checkpoint.mark_complete()?;
                Ok(MftStep::Complete(self.build_completion()))
            }
        }
    }

    /// Durably acknowledge a committed `MftStep::Batch` cursor.
    pub(crate) fn ack_emitted(&mut self, cursor: i64) -> io::Result<()> {
        self.checkpoint.ack_emitted(cursor)?;
        Ok(())
    }

    /// Close the checkpoint database and remove the per-root checkpoint file + sidecars.
    /// Call ONLY after finalizing the root scan in `index.sqlite3`.
    pub(crate) fn cleanup(self) -> io::Result<()> {
        self.checkpoint.cleanup()
    }

    fn build_completion(&self) -> MftCompletion {
        let state = self.checkpoint.state();
        let finished_at = SystemTime::now();
        let mut issues = Vec::new();
        for error in &self.root_issues {
            issues.push(ScanIssue {
                path: self.root.clone(),
                kind: error.kind(),
                message: error.to_string(),
            });
        }
        if state.incomplete {
            issues.push(ScanIssue {
                path: self.root.clone(),
                kind: io::ErrorKind::Other,
                message: "NTFS MFT records changed or could not be inspected completely".to_owned(),
            });
        }
        issues.push(ScanIssue {
            path: self.root.clone(),
            kind: io::ErrorKind::Unsupported,
            message: UNFENCED_NTFS_ISSUE.to_owned(),
        });
        MftCompletion {
            root: self.root.clone(),
            root_object: self.root_object,
            started_at: state.started_at,
            finished_at,
            incomplete: state.incomplete,
            issues,
        }
    }
}

fn convert_bulk_chunk(raw: ntfs::bulk::BulkRecordChunk, volume: u64) -> RecordChunk {
    let mut bases = Vec::with_capacity(raw.bases.len());
    let mut incomplete_flag = false;
    for ntfs::bulk::BulkBaseRecord { entry, evidence } in raw.bases {
        let names_complete = evidence
            .metadata
            .is_some_and(|metadata| present_complete(metadata.file_names));
        incomplete_flag |= entry.record_number >= ntfs::FIRST_USER_RECORD
            && (evidence.changed_or_unreadable || !names_complete);
        let value = observation(Path::new(""), &entry, &evidence, volume);
        let mut links = Vec::new();
        if entry.record_number >= ntfs::FIRST_USER_RECORD {
            for link in &entry.links {
                if link.namespace != ntfs_mft::FileNameNamespace::Dos {
                    links.push((
                        link.parent_reference.get(),
                        link.file_name.as_utf16().to_vec(),
                    ));
                }
            }
            if !entry.file_name.is_empty()
                && entry.namespace != ntfs_mft::FileNameNamespace::Dos
                && !entry.links.iter().any(|link| {
                    link.parent_reference == entry.parent_reference
                        && link.file_name == entry.file_name
                })
            {
                links.push((
                    entry.parent_reference.get(),
                    entry.file_name.as_utf16().to_vec(),
                ));
            }
        }
        bases.push(StagedBaseRecord {
            number: entry.record_number,
            reference: entry.file_reference.get(),
            directory: entry.is_directory,
            reparse: entry.is_reparse_point,
            has_unnamed_data: entry.has_unnamed_data,
            names_complete,
            observation: value,
            links,
        });
    }
    let mut extensions = Vec::with_capacity(raw.extensions.len());
    for ext in raw.extensions {
        let links = ext
            .links
            .iter()
            .filter(|link| link.namespace != ntfs_mft::FileNameNamespace::Dos)
            .map(|link| {
                (
                    link.parent_reference.get(),
                    link.file_name.as_utf16().to_vec(),
                )
            })
            .collect();
        extensions.push(StagedExtensionRecord {
            ext_record: ext.ext_record,
            base_reference: ext.base_reference,
            links,
        });
    }
    RecordChunk {
        bases,
        extensions,
        next_record: raw.next_record,
        unaccounted_delta: raw.unaccounted_count,
        unknown_bitmap_delta: raw.unknown_bitmap_slots,
        incomplete_flag,
    }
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
    _worker_limit: usize,
    staging_directory: &Path,
    mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<StagedScan> {
    use crate::index::mft_staging::MftStage;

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
        #[cfg(windows)]
        let serial = root_object.volume;
        #[cfg(not(windows))]
        let serial = mft.volume_serial();
        let (records, evidence) =
            ntfs::bulk::collect(&volume, &mft, serial, |processed, total| {
                on_event(ScanEvent::MftProgress {
                    processed,
                    total,
                    verifying: false,
                })
            })?;
        incomplete |= records.unaccounted_count != 0 || records.unknown_bitmap_slots != 0;
        for (number, (entry, evidence)) in records.entries.iter().zip(&evidence).enumerate() {
            if number.is_multiple_of(4096)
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
                && (evidence.changed_or_unreadable
                    || evidence
                        .metadata
                        .is_none_or(|metadata| !present_complete(metadata.file_names)));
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

    #[test]
    fn resumable_mft_open_rejects_non_volume_subdir_without_creating_checkpoint() {
        let temp = tempfile::tempdir().unwrap();
        let subdir = temp.path().join("subdir");
        let checkpoint_dir = temp.path().join("checkpoints");
        std::fs::create_dir(&subdir).unwrap();
        let err = ResumableMftScan::open(&subdir, &checkpoint_dir)
            .err()
            .expect("subdirectory should not open raw MFT");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(
            !checkpoint_dir.exists(),
            "failed open must not create checkpoint directory or file"
        );
    }

    #[test]
    fn resumable_checkpoint_rejects_directory_cycles_and_skips_own_checkpoint_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("vol");
        let checkpoint_dir = root.clone();
        let root_ref = (1_u64 << 48) | 5;
        let dir_ref = (1_u64 << 48) | 25;
        let identity = MftCheckpointIdentity {
            root: root.clone(),
            root_object: ObjectId {
                volume: 1,
                file: u128::from(root_ref),
            },
            volume_serial: 1,
            total_records: 30,
        };
        let cp_path = MftCheckpoint::checkpoint_path(&checkpoint_dir, &root);
        let cp_name = cp_path.file_name().unwrap().to_str().unwrap().to_owned();
        let cp_wal_name = format!("{cp_name}-wal");

        // Verify checkpoint file and WAL sidecar are skipped during path resolution.
        let mut cp = MftCheckpoint::open_or_create(&checkpoint_dir, identity.clone()).unwrap();
        let root_obs = value(EntryKind::Directory, u128::from(root_ref));
        cp.commit_record_chunk(&RecordChunk {
            bases: vec![
                StagedBaseRecord {
                    number: 5,
                    reference: root_ref,
                    directory: true,
                    reparse: false,
                    has_unnamed_data: false,
                    names_complete: true,
                    observation: root_obs.clone(),
                    links: vec![],
                },
                StagedBaseRecord {
                    number: 25,
                    reference: dir_ref,
                    directory: false,
                    reparse: false,
                    has_unnamed_data: true,
                    names_complete: true,
                    observation: value(EntryKind::File, u128::from(dir_ref)),
                    links: vec![
                        (root_ref, cp_name.encode_utf16().collect()),
                        (root_ref, cp_wal_name.encode_utf16().collect()),
                        (root_ref, "keep.txt".encode_utf16().collect()),
                    ],
                },
            ],
            extensions: vec![],
            next_record: 30,
            unaccounted_delta: 0,
            unknown_bitmap_delta: 0,
            incomplete_flag: false,
        })
        .unwrap();
        cp.stitch_extensions_chunk(16, 5, Some(root_ref), &|| false)
            .unwrap();
        while cp.state().phase == MftScanPhase::ResolvingPaths {
            cp.expand_paths_chunk(16, 5, &|| false).unwrap();
        }
        let (batch, cursor) = cp.read_emit_batch(32, &root_obs).unwrap().unwrap();
        cp.ack_emitted(cursor).unwrap();
        let paths: Vec<PathBuf> = batch.into_iter().map(|e| e.observation.path).collect();
        assert_eq!(paths, vec![root.clone(), root.join("keep.txt")]);
        cp.cleanup().unwrap();

        // Verify directory cycle is rejected.
        let mut cycle = MftCheckpoint::open_or_create(&checkpoint_dir, identity).unwrap();
        cycle
            .commit_record_chunk(&RecordChunk {
                bases: vec![
                    StagedBaseRecord {
                        number: 5,
                        reference: root_ref,
                        directory: true,
                        reparse: false,
                        has_unnamed_data: false,
                        names_complete: true,
                        observation: root_obs,
                        links: vec![],
                    },
                    StagedBaseRecord {
                        number: 25,
                        reference: dir_ref,
                        directory: true,
                        reparse: false,
                        has_unnamed_data: false,
                        names_complete: true,
                        observation: value(EntryKind::Directory, u128::from(dir_ref)),
                        links: vec![
                            (root_ref, "sub".encode_utf16().collect()),
                            (dir_ref, "loop".encode_utf16().collect()),
                        ],
                    },
                ],
                extensions: vec![],
                next_record: 30,
                unaccounted_delta: 0,
                unknown_bitmap_delta: 0,
                incomplete_flag: false,
            })
            .unwrap();
        cycle
            .stitch_extensions_chunk(16, 5, Some(root_ref), &|| false)
            .unwrap();
        assert!(cycle.expand_paths_chunk(16, 5, &|| false).is_err());
        cycle.cleanup().unwrap();
    }
}
