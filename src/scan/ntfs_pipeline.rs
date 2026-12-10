//! Verification for owned NTFS discovery jobs before provisional publication.
use std::{io, path::PathBuf};

use ntfs_mft::{FileNameNamespace, RawMft, Volume};

use super::{
    Observation,
    bounded_pipeline::Drive,
    ntfs::MftInspector,
    ntfs_index::{Child, Namespace},
    ntfs_provider,
};

/// One path, not one object: hard-linked paths must be submitted separately.
pub(super) struct Job {
    pub path: PathBuf,
    pub parent_reference: u64,
    pub child: Child,
}

/// Run with a separately opened and verified volume for this worker.
pub(super) fn worker(
    volume: Volume,
    volume_id: u64,
    drive: &mut Drive<'_, Job, Observation>,
) -> io::Result<()> {
    let mft = volume.raw_mft().map_err(io::Error::other)?;
    let mut inspector = MftInspector::new(&mft)?;
    drive(&mut |job, cancelled, discovered| {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"));
        }
        verify_and_size(job, volume_id, &mft, &mut inspector, discovered)
    })
}

/// Verify the full record reference and its parent/name/type before sizing.
/// The caller must verify the worker's volume against the selected root and
/// keep directory coverage partial until journal continuity is established.
pub(super) fn verify_and_size(
    job: Job,
    volume: u64,
    mft: &RawMft<'_>,
    inspector: &mut MftInspector,
    discovered: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<Observation> {
    if job.child.namespace == Namespace::Dos {
        return Err(io::Error::other("DOS-only NTFS alias cannot be published"));
    }
    let entry = inspector.read_reference(mft, job.child.reference)?;
    let name_matches = entry.links.iter().any(|link| {
        link.namespace != FileNameNamespace::Dos
            && link.parent_reference.get() == job.parent_reference
            && link.file_name.as_utf16() == job.child.name
    }) || (entry.namespace != FileNameNamespace::Dos
        && entry.parent_reference.get() == job.parent_reference
        && entry.file_name.as_utf16() == job.child.name);
    if !name_matches || entry.is_directory != job.child.directory {
        return Err(io::Error::other(
            "NTFS index and MFT names changed or disagree",
        ));
    }
    if ntfs_provider::entry_kind(&entry) == crate::snapshot::EntryKind::File {
        discovered()?;
    }
    let evidence = inspector.inspect(&entry);
    if evidence.changed_or_unreadable {
        return Err(io::Error::other("NTFS record changed during verification"));
    }
    Ok(ntfs_provider::observation(
        &job.path, &entry, &evidence, volume,
    ))
}
