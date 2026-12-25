//! Scoped NTFS directory-index traversal.
use std::{io, ops::ControlFlow, path::Path, time::SystemTime};

use ntfs_mft::Volume;

use super::super::self as ntfs;
use crate::scan::*;

#[expect(
    clippy::too_many_arguments,
    reason = "scan context, provider and callback are independent"
)]
pub(super) fn scan_scoped<R, F, V, P>(
    index: super::ntfs::index::DirectoryIndex<R>,
    root: &Path,
    root_reference: u64,
    root_object: ObjectId,
    root_observation: Observation,
    root_issues: Vec<io::Error>,
    previous: Option<&Snapshot>,
    started: SystemTime,
    workers: usize,
    open_verified: F,
    validate_root: V,
    on_event: &mut P,
) -> io::Result<ScanTree>
where
    R: ScopedReader,
    F: Fn() -> io::Result<Volume> + Sync,
    V: FnOnce() -> io::Result<()>,
    P: FnMut(ScanEvent<'_>) -> ControlFlow<()>,
{
    use crate::scan::bounded_pipeline::Event;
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
    let mut publish = |event| {
        match event {
            Event::Discovered => scan.emit(ScanEvent::FileFound),
            Event::DiscoveryFinished => scan.emit(ScanEvent::DiscoveryFinished),
            #[cfg(any(windows, all(test, target_os = "linux")))]
            Event::Processed(ntfs::pipeline::ScanOutput::Progress) => {
                scan.emit(ScanEvent::Discovering)
            }
            Event::Processed(ntfs::pipeline::ScanOutput::Vanished(path, error)) => {
                scan.issue(&path, &error);
            }
            Event::Processed(ntfs::pipeline::ScanOutput::Observation(observation)) => {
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
                let path =
                    (observation.kind == EntryKind::Directory).then(|| observation.path.clone());
                let id = scan.nodes.len();
                scan.add(Some(parent), observation, Vec::new());
                if let Some(path) = path {
                    parents.insert(path, id);
                }
            }
        }
        if scan.cancelled {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    #[cfg(windows)]
    let result = {
        let _ = (workers, &cancelled);
        let volume = open_verified()?;
        ntfs::pipeline::run_scoped_batched(
            index,
            root,
            root_reference,
            &volume,
            root_object.volume,
            workers,
            &open_verified,
            &mut publish,
        )
    };
    #[cfg(not(windows))]
    let result = ntfs::pipeline::run_scoped(
        index,
        root.to_owned(),
        root_reference,
        root_object.volume,
        &cancelled,
        workers.saturating_mul(4).max(1),
        workers,
        open_verified,
        &mut publish,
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
    validate_root()?;
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    scan.finish(previous, started)
}

#[cfg(windows)]
pub(super) trait ScopedReader: io::Read + io::Seek {}
#[cfg(windows)]
impl<T: io::Read + io::Seek> ScopedReader for T {}
#[cfg(not(windows))]
pub(super) trait ScopedReader: io::Read + io::Seek + Send {}
#[cfg(not(windows))]
impl<T: io::Read + io::Seek + Send> ScopedReader for T {}
