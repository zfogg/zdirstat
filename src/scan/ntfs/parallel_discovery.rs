//! Bounded parallel directory-index discovery for scoped MFT scans.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    ops::ControlFlow,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
};

use ntfs_mft::Volume;

use super::{
    FIRST_USER_RECORD, MftInspector,
    index::{DirectoryIndex, Namespace, Visit},
    pipeline::{Job, verify_reference},
    record_number,
};

struct Task {
    reference: u64,
    path: PathBuf,
}

enum Message {
    Children {
        worker: usize,
        children: Vec<(Job, bool)>,
    },
    Done(usize),
    Failed(io::Error),
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "NTFS discovery cancelled")
}

fn accept_name(
    names: &mut HashMap<Vec<u16>, u64>,
    name: &[u16],
    reference: u64,
) -> io::Result<bool> {
    let key = name.to_vec();
    names.try_reserve(1).map_err(io::Error::other)?;
    match names.entry(key) {
        std::collections::hash_map::Entry::Vacant(slot) => {
            slot.insert(reference);
            Ok(true)
        }
        std::collections::hash_map::Entry::Occupied(slot) if *slot.get() == reference => Ok(false),
        std::collections::hash_map::Entry::Occupied(_) => {
            Err(io::Error::other("duplicate NTFS path"))
        }
    }
}

/// Run workers with independent verified volume handles. Result and work
/// queues are bounded; directory jobs are queued only after their parent job
/// is accepted, so the returned observations remain parent-before-child.
pub(super) fn discover<F>(
    root: &Path,
    root_reference: u64,
    volume_id: u64,
    workers: usize,
    open_verified: &F,
    mut progress: impl FnMut() -> ControlFlow<()>,
) -> io::Result<Vec<Job>>
where
    F: Fn() -> io::Result<Volume> + Sync,
{
    let workers = workers.clamp(1, 16);
    let cancelled = AtomicBool::new(false);
    let token = crate::scan::native::worker_token()?;
    std::thread::scope(|scope| {
        let (messages, received) = mpsc::sync_channel::<Message>(workers * 4);
        let mut senders = Vec::with_capacity(workers);
        for id in 0..workers {
            let (sender, tasks) = mpsc::sync_channel::<Task>(1);
            senders.push(sender);
            let messages = messages.clone();
            let cancelled = &cancelled;
            let token = token.clone();
            scope.spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::scan::native::apply_worker_token(&token)?;
                    worker(id, tasks, &messages, cancelled, volume_id, open_verified)
                }));
                let error = match result {
                    Ok(Ok(())) => return,
                    Ok(Err(error)) => error,
                    Err(_) => io::Error::other("NTFS discovery worker panicked"),
                };
                let _ = messages.send(Message::Failed(error));
            });
        }
        drop(messages);
        let outcome = (|| {
            let mut pending = VecDeque::from([Task {
                reference: root_reference,
                path: root.to_owned(),
            }]);
            let mut idle: Vec<_> = (0..workers).collect();
            let mut active = 0usize;
            let mut jobs = Vec::new();
            let mut directories = HashSet::from([root_reference]);
            // Each worker has at most one directory in flight, and its Done
            // message follows all of that directory's child batches. Directory
            // references are globally unique, so names can be cleared on Done.
            let mut names: Vec<HashMap<Vec<u16>, u64>> =
                (0..workers).map(|_| HashMap::new()).collect();
            loop {
                while !pending.is_empty() && !idle.is_empty() {
                    let id = idle.pop().unwrap();
                    let task = pending.pop_front().unwrap();
                    senders[id]
                        .send(task)
                        .map_err(|_| io::Error::other("NTFS discovery worker stopped"))?;
                    active += 1;
                }
                if active == 0 && pending.is_empty() {
                    break;
                }
                match received
                    .recv()
                    .map_err(|_| io::Error::other("NTFS discovery workers stopped"))?
                {
                    Message::Failed(error) => return Err(error),
                    Message::Done(id) => {
                        active -= 1;
                        names[id].clear();
                        idle.push(id);
                    }
                    Message::Children { worker, children } => {
                        for (job, descend) in children {
                            if !accept_name(
                                &mut names[worker],
                                &job.child.name,
                                job.child.reference,
                            )? {
                                continue;
                            }
                            if descend {
                                directories.try_reserve(1).map_err(io::Error::other)?;
                                if !directories.insert(job.child.reference) {
                                    return Err(io::Error::other("NTFS directory cycle or alias"));
                                }
                                pending.try_reserve(1).map_err(io::Error::other)?;
                                pending.push_back(Task {
                                    reference: job.child.reference,
                                    path: job.path.clone(),
                                });
                            }
                            jobs.try_reserve(1).map_err(io::Error::other)?;
                            jobs.push(job);
                            if jobs.len() % 256 == 0 && progress().is_break() {
                                return Err(interrupted());
                            }
                        }
                    }
                }
            }
            Ok(jobs)
        })();
        cancelled.store(true, Ordering::Release);
        drop(received);
        drop(senders);
        outcome
    })
}

fn worker<F>(
    id: usize,
    tasks: mpsc::Receiver<Task>,
    messages: &SyncSender<Message>,
    cancelled: &AtomicBool,
    volume_id: u64,
    open_verified: &F,
) -> io::Result<()>
where
    F: Fn() -> io::Result<Volume> + Sync,
{
    let volume = open_verified()?;
    let mft = volume.raw_mft().map_err(io::Error::other)?;
    const BUFFER: std::num::NonZeroUsize = std::num::NonZeroUsize::new(16 * 1024).unwrap();
    let mut index = DirectoryIndex::new(super::bulk::BufferedSeeker::new(
        16 * 1024,
        mft.volume_byte_reader(BUFFER).map_err(io::Error::other)?,
    ))?;
    #[cfg(windows)]
    index.verify_volume_serial(volume_id)?;
    #[cfg(windows)]
    let mut inspector = MftInspector::for_discovery(&mft, &volume, volume_id)?;
    #[cfg(not(windows))]
    let mut inspector = {
        let _ = volume_id;
        MftInspector::new(&mft)?
    };
    while let Ok(task) = tasks.recv() {
        if cancelled.load(Ordering::Acquire) {
            return Err(interrupted());
        }
        let mut failure = None;
        const BATCH_SIZE: usize = 64;
        let mut batch = Vec::new();
        batch
            .try_reserve_exact(BATCH_SIZE)
            .map_err(io::Error::other)?;
        let result = index.visit_children_for_mft_verification(
            task.reference,
            || cancelled.load(Ordering::Acquire),
            |child| {
                let result = (|| {
                    if child.namespace == Namespace::Dos
                        || record_number(child.reference) < FIRST_USER_RECORD
                    {
                        return Ok(());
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
                    if !matches!(components.next(), Some(Component::Normal(component)) if component == name)
                        || components.next().is_some()
                    {
                        return Err(io::Error::other("invalid NTFS path component"));
                    }
                    let mut job = Job {
                        path: task.path.join(name),
                        parent_reference: task.reference,
                        child,
                        vanished: false,
                    };
                    let descend = if job.child.directory {
                        match verify_reference(&job, &mft, &mut inspector, &mut |_| Ok(false)) {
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
                    batch.push((job, descend));
                    if batch.len() == BATCH_SIZE {
                        messages.send(Message::Children { worker: id, children: std::mem::take(&mut batch) }).map_err(|_| interrupted())?;
                        batch.try_reserve_exact(BATCH_SIZE).map_err(io::Error::other)?;
                    }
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
        );
        if let Some(error) = failure {
            return Err(error);
        }
        match result {
            Ok(Visit::Complete) => {}
            Ok(Visit::Stopped) => return Err(interrupted()),
            Err(error) => return Err(super::index::directory_context(task.reference, error)),
        }
        if !batch.is_empty() {
            messages
                .send(Message::Children {
                    worker: id,
                    children: batch,
                })
                .map_err(|_| interrupted())?;
        }
        messages
            .send(Message::Done(id))
            .map_err(|_| interrupted())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_names_are_scoped_to_parent_and_verify_reference() {
        let mut names = HashMap::new();
        assert!(accept_name(&mut names, &[120], 7).unwrap());
        assert!(!accept_name(&mut names, &[120], 7).unwrap());
        assert!(accept_name(&mut names, &[120], 8).is_err());
        names.clear();
        assert!(accept_name(&mut names, &[120], 8).unwrap());
        assert!(accept_name(&mut names, &[121], 7).unwrap());
    }
}
