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
}

/// Drive a scoped scan after the caller has verified the root and source.
/// `open_verified` must independently open and verify the same volume for
/// every invocation. The caller emits the root before processed children and
/// must not commit results on error or mark an unfenced result complete.
#[expect(
    clippy::too_many_arguments,
    reason = "scan source, worker limits and publication are independent"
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
    P: FnMut(Event<Observation>) -> std::ops::ControlFlow<()>,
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

/// Enumerate a verified root. Directory records are checked before descent;
/// each accepted path is checked again by the sizing worker before publication.
pub(super) fn discover<R: Read + Seek>(
    index: &mut DirectoryIndex<R>,
    root: &Path,
    root_reference: u64,
    mft: &RawMft<'_>,
    cancelled: &AtomicBool,
    submit: &mut dyn FnMut(Job) -> io::Result<()>,
) -> io::Result<()> {
    const MAX_DIRECTORIES: usize = 262_144;
    const MAX_NAMES_BYTES: usize = 256 * 1024 * 1024;
    let mut reader = MftInspector::new(mft)?;
    let mut directories = HashSet::from([root_reference]);
    let mut names = HashSet::new();
    let mut paths = HashSet::from([root.to_owned()]);
    let mut names_bytes = 0usize;
    index.walk_for_mft_verification(
        root_reference,
        (root.to_owned(), root_reference),
        MAX_DIRECTORIES,
        || cancelled.load(Ordering::Acquire),
        |(parent_path, parent_reference), child| {
            if child.namespace == Namespace::Dos || child.reference & 0x0000_ffff_ffff_ffff < 24 {
                return Ok(None);
            }
            names_bytes = names_bytes.saturating_add(128 + child.name.len().saturating_mul(2));
            if names_bytes > MAX_NAMES_BYTES {
                return Err(io::Error::other("NTFS discovery exceeds its memory limit"));
            }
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
            let job = Job {
                path: parent_path.join(name),
                parent_reference: *parent_reference,
                child,
            };
            names_bytes = names_bytes.saturating_add(job.path.as_os_str().len().saturating_mul(2));
            if names_bytes > MAX_NAMES_BYTES {
                return Err(io::Error::other(
                    "NTFS discovery paths exceed their memory limit",
                ));
            }
            if !paths.insert(job.path.clone()) {
                return Err(io::Error::other("duplicate NTFS path"));
            }
            let entry = verify_reference(&job, mft, &mut reader)?;
            let descend = entry.is_directory && !entry.is_reparse_point;
            if descend
                && (directories.len() >= MAX_DIRECTORIES
                    || !directories.insert(job.child.reference))
            {
                return Err(io::Error::other("NTFS directory cycle or limit exceeded"));
            }
            let next = descend.then(|| (job.path.clone(), job.child.reference));
            submit(job)?;
            Ok(next)
        },
    )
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
    discovered: &mut dyn FnMut(bool) -> io::Result<()>,
) -> io::Result<Observation> {
    let entry = verify_reference(&job, mft, inspector)?;
    discovered(ntfs_provider::entry_kind(&entry) == crate::snapshot::EntryKind::File)?;
    let evidence = inspector.inspect(&entry);
    if evidence.changed_or_unreadable {
        return Err(io::Error::other("NTFS record changed during verification"));
    }
    Ok(ntfs_provider::observation(
        &job.path, &entry, &evidence, volume,
    ))
}

fn verify_reference(
    job: &Job,
    mft: &RawMft<'_>,
    inspector: &mut MftInspector,
) -> io::Result<RawMftEntry> {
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
    Ok(entry)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::snapshot::EntryKind;
    use std::{ops::ControlFlow, os::unix::fs::MetadataExt};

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
                    Event::Processed(entry) => entries.push(entry),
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
