use std::{
    collections::VecDeque,
    io,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use super::{FilesystemSpace, MountedVolume};

const WORKERS: usize = 4;
pub(super) const BUDGET: Duration = Duration::from_secs(1);
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

struct WorkerSlot;

impl WorkerSlot {
    fn acquire() -> Option<Self> {
        IN_FLIGHT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |workers| {
                (workers < WORKERS).then_some(workers + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The native system call may remain blocked beyond the deadline. Worker slots are process-wide,
/// so repeated inspection cannot accumulate blocked native threads.
pub(super) fn fill_usage(
    mounts: &mut [MountedVolume],
    budget: Duration,
    probe: impl Fn(&Path) -> (io::Result<FilesystemSpace>, Option<String>) + Send + Sync + 'static,
) {
    let deadline = Instant::now() + budget;
    let queue = Arc::new(Mutex::new(
        mounts
            .iter_mut()
            .enumerate()
            .map(|(index, volume)| {
                volume.space = None;
                volume.issue =
                    Some("Mount usage unavailable within the inspection deadline".into());
                (index, volume.mount.clone())
            })
            .collect::<VecDeque<_>>(),
    ));
    let probe = Arc::new(probe);
    let (send, receive) = mpsc::channel();
    for _ in 0..mounts.len().min(WORKERS) {
        let Some(slot) = WorkerSlot::acquire() else {
            break;
        };
        let (queue, probe, send) = (Arc::clone(&queue), Arc::clone(&probe), send.clone());
        let _ = thread::Builder::new().spawn(move || {
            let _slot = slot;
            while Instant::now() < deadline {
                let Some((index, path)) = queue.lock().unwrap().pop_front() else {
                    break;
                };
                let observation = probe(&path);
                if send.send((index, observation)).is_err() {
                    break;
                }
            }
        });
    }
    drop(send);

    while let Ok((index, (result, filesystem))) =
        receive.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        let volume = &mut mounts[index];
        if filesystem.is_some() {
            volume.filesystem = filesystem;
        }
        match result {
            Ok(space) => {
                volume.space = Some(space);
                volume.issue = None;
            }
            Err(error) => volume.issue = Some(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_remote_probe_preserves_its_row_and_other_mount_usage() {
        let mount = |path: &str, filesystem: &str| MountedVolume {
            mount: path.into(),
            source: path.into(),
            filesystem: Some(filesystem.into()),
            space: None,
            issue: None,
        };
        let mut mounts = [mount("/offline", "nfs"), mount("/ready", "ext4")];
        let (entered, observed) = mpsc::channel();
        let (release, blocked) = mpsc::channel::<()>();
        let blocked = Mutex::new(blocked);
        let start = Instant::now();
        fill_usage(&mut mounts, Duration::from_millis(250), move |path| {
            if path == Path::new("/offline") {
                entered.send(()).unwrap();
                let _ = blocked.lock().unwrap().recv();
                return (Err(io::Error::other("Fixture released")), None);
            }
            (
                Ok(FilesystemSpace {
                    capacity: 128,
                    free: 64,
                    available: 48,
                }),
                None,
            )
        });
        drop(release);

        assert_eq!(observed.try_recv(), Ok(()));
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(mounts[0].mount, Path::new("/offline"));
        assert_eq!(mounts[0].filesystem.as_deref(), Some("nfs"));
        assert!(mounts[0].space.is_none());
        assert!(
            mounts[0]
                .issue
                .as_deref()
                .unwrap()
                .contains("inspection deadline")
        );
        assert_eq!(mounts[1].space.unwrap().free, 64);
        assert!(mounts[1].issue.is_none());

        let report = super::super::Report {
            mounts: mounts.into(),
            ..super::super::Report::default()
        };
        let lines = report.lines(crate::map::Glyphs::Ascii).join("\n");
        assert!(
            lines.contains(
                "/offline [/offline, nfs]\n  Filesystem capacity and free bytes: unknown"
            )
        );
        assert!(lines.contains("Filesystem capacity: 128 B | Free: 64 B"));
    }
}
