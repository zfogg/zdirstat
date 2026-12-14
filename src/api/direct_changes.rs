//! Best-effort invalidation for provisional direct filesystem views.
//!
//! This watcher does not establish journal continuity or an atomic snapshot:
//! OS notifications can be delayed or coalesced. It is useful only to revoke
//! provisional views sooner when a change is observed. Consumers must also
//! validate the pinned volume, scope, and whatever stronger continuity proof
//! their API requires. A watcher error or overflow permanently fails the signal.

use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode, MetadataKind, ModifyKind},
};
use std::{
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
};

#[derive(Default)]
struct State {
    generation: AtomicU64,
    failed: AtomicBool,
    // 0: no relevant change, 1: observed change, 2: watcher failure.
    changed: Option<Arc<AtomicU8>>,
}

impl State {
    fn record(&self, event: notify::Result<Event>) {
        let event = match event {
            Ok(event) if !event.need_rescan() => event,
            _ => {
                if let Some(changed) = &self.changed {
                    changed.store(2, Ordering::Release);
                }
                self.failed.store(true, Ordering::Release);
                return;
            }
        };
        // Only directories explicitly registered by this process are
        // excluded. Mixed or pathless events still invalidate the view.
        if !event.paths.is_empty()
            && event
                .paths
                .iter()
                .all(|path| crate::scan::internal_paths::contains(path))
        {
            return;
        }
        // Reading the source itself should not continuously invalidate it.
        // Some backends report every open with an unknown mode, including
        // our own read opens. Ignore those, but not explicit write opens or
        // close-after-write events. This remains only best-effort detection.
        if matches!(
            event.kind,
            EventKind::Access(
                AccessKind::Read
                    | AccessKind::Open(AccessMode::Read)
                    | AccessKind::Open(AccessMode::Any)
                    | AccessKind::Close(AccessMode::Read)
            ) | EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime))
        ) {
            return;
        }
        if let Some(changed) = &self.changed {
            let _ = changed.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
        }
        if self
            .generation
            .try_update(Ordering::AcqRel, Ordering::Acquire, |generation| {
                generation.checked_add(1)
            })
            .is_err()
        {
            if let Some(changed) = &self.changed {
                changed.store(2, Ordering::Release);
            }
            self.failed.store(true, Ordering::Release);
        }
    }
    fn generation(&self) -> io::Result<u64> {
        if self.failed.load(Ordering::Acquire) {
            return Err(io::Error::other(
                "direct MFT change watcher lost continuity",
            ));
        }
        Ok(self.generation.load(Ordering::Acquire))
    }
}

/// A bounded, monotonic indication that a watched scope was observed to
/// change. A returned generation is not evidence that no change occurred.
pub struct ProvisionalChangeWatch {
    state: Arc<State>,
    _watcher: RecommendedWatcher,
}

/// A cloneable signal for a source worker. Dropping the watch invalidates all
/// signals, so a worker cannot silently continue after notifications stop.
#[derive(Clone)]
pub struct ProvisionalChangeSignal(Arc<State>);

impl ProvisionalChangeSignal {
    pub fn generation(&self) -> io::Result<u64> {
        self.0.generation()
    }

    pub fn ensure_unchanged(&self, baseline: u64) -> io::Result<()> {
        if self.generation()? != baseline {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "direct MFT scope changed",
            ));
        }
        Ok(())
    }

    /// Add observed-change checks around an independent continuity proof.
    /// This never upgrades the proof or manufactures one from notifications.
    pub fn check_with<T>(
        &self,
        baseline: u64,
        proof: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        self.ensure_unchanged(baseline)?;
        let value = proof()?;
        self.ensure_unchanged(baseline)?;
        Ok(value)
    }
}

impl Drop for ProvisionalChangeWatch {
    fn drop(&mut self) {
        self.state.failed.store(true, Ordering::Release);
    }
}

impl ProvisionalChangeWatch {
    pub fn open(root: &Path) -> io::Result<Self> {
        Self::open_with_change_flag(root, None)
    }

    pub(super) fn open_with_change_flag(
        root: &Path,
        changed: Option<Arc<AtomicU8>>,
    ) -> io::Result<Self> {
        if !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || crate::scan::internal_paths::contains(root)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "change watch root must be absolute",
            ));
        }
        let state = Arc::new(State {
            changed,
            ..State::default()
        });
        let callback = state.clone();
        let mut watcher = notify::recommended_watcher(move |event| callback.record(event))
            .map_err(io::Error::other)?;
        watcher
            .watch(root, RecursiveMode::Recursive)
            .map_err(io::Error::other)?;
        Ok(Self {
            state,
            _watcher: watcher,
        })
    }

    pub fn generation(&self) -> io::Result<u64> {
        self.state.generation()
    }

    pub fn signal(&self) -> ProvisionalChangeSignal {
        ProvisionalChangeSignal(self.state.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::CreateKind;

    #[test]
    fn change_flag_distinguishes_changes_from_reads_and_watcher_failure() {
        let flag = Arc::new(AtomicU8::new(0));
        let state = State {
            changed: Some(flag.clone()),
            ..State::default()
        };
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Read))));
        assert_eq!(flag.load(Ordering::Acquire), 0);
        state.record(Err(notify::Error::generic("watcher failed")));
        assert_eq!(flag.load(Ordering::Acquire), 2);
        flag.store(0, Ordering::Release);
        let state = State {
            changed: Some(flag.clone()),
            ..State::default()
        };
        state.record(Ok(Event::new(EventKind::Create(CreateKind::File))));
        assert_eq!(flag.load(Ordering::Acquire), 1);
        state.record(Err(notify::Error::generic("watcher failed after change")));
        state.record(Ok(Event::new(EventKind::Create(CreateKind::File))));
        assert_eq!(flag.load(Ordering::Acquire), 2);
    }

    #[test]
    fn errors_and_overflow_fail_closed_but_read_access_does_not_invalidate() {
        let state = State::default();
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Read))));
        assert_eq!(state.generation().unwrap(), 0);
        state.record(Ok(Event::new(EventKind::Create(CreateKind::File))));
        assert_eq!(state.generation().unwrap(), 1);
        state.record(Err(notify::Error::generic("lost events")));
        assert!(state.generation().is_err());
        let overflow = State {
            generation: AtomicU64::new(u64::MAX),
            failed: AtomicBool::new(false),
            changed: None,
        };
        overflow.record(Ok(Event::new(EventKind::Create(CreateKind::File))));
        assert!(overflow.generation().is_err());
        let rescan = State::default();
        rescan.record(Ok(
            Event::new(EventKind::Any).set_flag(notify::event::Flag::Rescan)
        ));
        assert!(rescan.generation().is_err());
    }

    #[test]
    fn explicit_write_open_invalidates_but_read_and_unknown_opens_do_not() {
        let state = State::default();
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Open(
            AccessMode::Read,
        )))));
        assert_eq!(state.generation().unwrap(), 0);
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Open(
            AccessMode::Write,
        )))));
        assert_eq!(state.generation().unwrap(), 1);
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Open(
            AccessMode::Any,
        )))));
        assert_eq!(state.generation().unwrap(), 1);
        state.record(Ok(Event::new(EventKind::Access(AccessKind::Close(
            AccessMode::Write,
        )))));
        assert_eq!(state.generation().unwrap(), 2);
    }

    #[test]
    fn real_watcher_observes_a_disposable_file_creation() {
        let temp = tempfile::tempdir().unwrap();
        let watch = ProvisionalChangeWatch::open(temp.path()).unwrap();
        let signal = watch.signal();
        let before = signal.generation().unwrap();
        std::fs::write(temp.path().join("created"), b"test").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while watch.generation().unwrap() == before {
            assert!(
                std::time::Instant::now() < deadline,
                "watcher did not report creation"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(signal.ensure_unchanged(before).is_err());
        drop(watch);
        assert!(signal.generation().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn watcher_observes_repeated_flushed_writes_before_handle_close() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("open-file");
        let mut file = std::fs::File::create(&path).unwrap();
        let watch = ProvisionalChangeWatch::open(temp.path()).unwrap();
        for byte in *b"ab" {
            let before = watch.generation().unwrap();
            file.write_all(&[byte]).unwrap();
            file.sync_all().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while watch.generation().unwrap() == before {
                assert!(
                    std::time::Instant::now() < deadline,
                    "open-file write was not observed"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn only_registered_internal_paths_are_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let internal = temp.path().join("internal");
        std::fs::create_dir(&internal).unwrap();
        let _registration =
            crate::scan::internal_paths::InternalDirectory::register(&internal).unwrap();
        let state = State::default();
        state.record(Ok(
            Event::new(EventKind::Create(CreateKind::File)).add_path(internal.join("staging"))
        ));
        assert_eq!(state.generation().unwrap(), 0);
        state.record(Ok(Event::new(EventKind::Create(CreateKind::File))
            .add_path(internal.join("staging"))
            .add_path(temp.path().join("user-file"))));
        assert_eq!(state.generation().unwrap(), 1);
    }

    #[test]
    fn observed_events_revoke_but_do_not_replace_the_proof() {
        let state = Arc::new(State::default());
        let signal = ProvisionalChangeSignal(state.clone());
        assert_eq!(signal.check_with(0, || Ok(7)).unwrap(), 7);
        assert_eq!(
            signal
                .check_with::<()>(0, || Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no proof"
                )))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert!(
            signal
                .check_with(0, || {
                    state.record(Ok(Event::new(EventKind::Create(CreateKind::File))));
                    Ok(7)
                })
                .is_err()
        );
    }
}
