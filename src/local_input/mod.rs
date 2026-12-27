use std::{
    fs,
    io::{self, IsTerminal},
    ops::ControlFlow,
    path::{Path, PathBuf},
};

use zdirstat::{
    archive::{ArchiveError, open_archive},
    scan::{DustSnapshotProvider, NativeSnapshotProvider, Observation, ScanEvent},
    snapshot::{EntryKind, LocalSnapshotProvider, ScanIssue, Snapshot},
    tui::FrameError,
};

#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

pub(super) fn open(requested: &Path) -> Result<Snapshot, FrameError> {
    open_with_ntfs_and_glyphs(requested, false, true)
}

pub(super) fn open_with_ntfs_and_glyphs(
    requested: &Path,
    ntfs_mft: bool,
    unicode: bool,
) -> Result<Snapshot, FrameError> {
    open_with_options(requested, ntfs_mft, unicode, false)
}

pub(super) fn open_with_options(
    requested: &Path,
    ntfs_mft: bool,
    unicode: bool,
    apparent_only: bool,
) -> Result<Snapshot, FrameError> {
    open_with_max_depth(requested, ntfs_mft, unicode, apparent_only, None)
}

pub(super) fn open_with_max_depth(
    requested: &Path,
    ntfs_mft: bool,
    unicode: bool,
    apparent_only: bool,
    max_depth: Option<usize>,
) -> Result<Snapshot, FrameError> {
    open_input(
        requested,
        open_supported_archive,
        |_| {},
        false,
        ntfs_mft,
        unicode,
        apparent_only,
        max_depth,
    )
}

/// Render provisional root pages while the same filesystem scan runs.
pub(super) fn open_with_preview(
    requested: &Path,
    ntfs_mft: bool,
    unicode: bool,
    apparent_only: bool,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    expected_directory: bool,
    publish: &mut dyn FnMut(Option<Snapshot>) -> ControlFlow<()>,
) -> Result<Snapshot, FrameError> {
    use zdirstat::loading::SnapshotSource;
    let expanded = expand_home(requested)?;
    let path =
        fs::canonicalize(&expanded).map_err(|error| path_error("resolve", &expanded, error))?;
    let metadata = fs::metadata(&path).map_err(|error| path_error("inspect", &path, error))?;
    if !metadata.is_dir() {
        if expected_directory {
            return Err(format!("scan {path:?}: the resolved root changed before scanning").into());
        }
        return open_with_options(requested, ntfs_mft, unicode, apparent_only);
    }
    if !expected_directory {
        return open_with_options(requested, ntfs_mft, unicode, apparent_only);
    }
    let volume_root = platform::is_volume_root(&path, &metadata)
        .map_err(|error| path_error("check filesystem root for", &path, error))?;
    check_root_access(&path, volume_root, zdirstat::util::elevation::is_elevated)?;
    let tracker = zdirstat::loading::LoadingTracker::with_cancellation(
        zdirstat::loading::LoadingKind::Files,
        cancelled,
    );
    let tracker = std::sync::Arc::new(tracker);
    let _animation = zdirstat::loading::TerminalLoading::start(tracker.clone(), true, unicode);
    let mut source = zdirstat::scan::progressive::LoadingScanSource {
        root: path.clone(),
        ntfs_mft,
        allow_partial_root: cfg!(windows) && volume_root,
        apparent_only,
    };
    let result = source.load_with_invalidation(tracker.as_ref(), publish);
    drop(_animation);
    match result {
        Ok(snapshot) => Ok(snapshot),
        Err(error) => match error.downcast::<io::Error>() {
            Ok(error) => Err(path_error("scan", &path, *error)),
            Err(error) => Err(format!("scan {path:?}: {error}").into()),
        },
    }
}

pub(super) fn open_observed(
    requested: &Path,
    observe: impl FnMut(&Observation),
) -> Result<Snapshot, FrameError> {
    open_input(
        requested,
        |path| {
            Err(format!("open {path:?}: cleanup candidates require a filesystem directory").into())
        },
        observe,
        true,
        // Candidate grouping and reclaim estimates need complete observations
        // when they are available; the Windows fast fallback is provisional.
        false,
        true,
        false,
        None,
    )
}

fn open_supported_archive(path: &Path) -> Result<Option<Snapshot>, FrameError> {
    match open_archive(path) {
        Ok(snapshot) => Ok(snapshot),
        Err(ArchiveError::Io(error)) => Err(path_error("open", path, error)),
        Err(error) => Err(format!("open {path:?}: {error}").into()),
    }
}

/// #40 supplies the regular-file provider. It receives the resolved native
/// path. None identifies an ordinary file; provider errors remain distinct.
#[allow(clippy::too_many_arguments)]
fn open_input(
    requested: &Path,
    open_archive: impl FnOnce(&Path) -> Result<Option<Snapshot>, FrameError>,
    mut observe: impl FnMut(&Observation),
    observed: bool,
    ntfs_mft: bool,
    unicode: bool,
    apparent_only: bool,
    max_depth: Option<usize>,
) -> Result<Snapshot, FrameError> {
    let expanded =
        expand_home(requested).map_err(|error| format!("open {requested:?}: {error}"))?;
    let path =
        fs::canonicalize(&expanded).map_err(|error| path_error("resolve", &expanded, error))?;
    let metadata = fs::metadata(&path).map_err(|error| path_error("inspect", &path, error))?;
    if metadata.is_dir() {
        let volume_root = platform::is_volume_root(&path, &metadata)
            .map_err(|error| path_error("check filesystem root for", &path, error))?;
        check_root_access(&path, volume_root, zdirstat::util::elevation::is_elevated)?;
        let mut progress = ScanProgress::new(io::stderr().is_terminal(), unicode);
        let scan_started = std::time::Instant::now();
        let mut used_dust = false;
        let result = directory_scan(&path, cfg!(windows) && volume_root, |on_event| {
            if !observed && !ntfs_mft && max_depth.is_none() {
                used_dust = true;
                let provider = DustSnapshotProvider;
                let snapshot = if progress.enabled {
                    use zdirstat::loading::LoadingProgressReporter;
                    let counts = std::sync::Mutex::new(zdirstat::loading::ScanCounts::default());
                    let tracker = progress.tracker.clone();
                    provider.dust_open_reporting(&path, apparent_only, &|event| {
                        if let Some(update) = counts
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .observe(&event)
                        {
                            tracker.report(update);
                        }
                    })?
                } else if apparent_only {
                    provider.dust_open_apparent(&path)?
                } else {
                    provider.open(&path)?
                };
                for issue in snapshot.issues() {
                    if on_event(ScanEvent::Issue(issue)).is_break() {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "scan stopped"));
                    }
                }
                return Ok(snapshot);
            }
            let mut visit = |event: ScanEvent<'_>| {
                progress.observe(&event);
                // The foreground reader owns permission failures and cancellation.
                if let ScanEvent::Observed(observation) = &event {
                    observe(observation);
                }
                on_event(event)
            };
            if ntfs_mft && max_depth.is_none() {
                NativeSnapshotProvider.scan_with_ntfs(&path, None, &mut visit)
            } else if max_depth.is_some() {
                NativeSnapshotProvider.scan_with_max_depth(&path, max_depth, &mut visit)
            } else {
                NativeSnapshotProvider.scan(&path, None, &mut visit)
            }
        });
        let scan_ms = scan_started.elapsed().as_secs_f64() * 1000.0;
        if let Ok(snapshot) = &result {
            let used_mft = progress.used_mft;
            let dirs = snapshot.root().descendants.directories + 1;
            let files = snapshot.root().descendants.files;
            zdirstat::profile::update(|p| {
                p.mode = if used_dust {
                    "local_walk_dust".into()
                } else if used_mft {
                    "local_mft".into()
                } else {
                    "local_walk_native".into()
                };
                p.scan_method = if used_mft {
                    "mft".into()
                } else {
                    "walk".into()
                };
                p.db_hit = false;
                p.o1_fast_path = false;
                p.local_scan_ms = scan_ms;
                p.dirs_stat = if used_mft { 0 } else { dirs };
                p.dirs_skipped = 0;
                p.dirs_enumerated = if used_mft { 0 } else { dirs };
                p.files_stat = if used_mft { 0 } else { files };
                p.files_reused = 0;
            });
        }
        result
    } else if metadata.is_file() {
        open_archive(&path)?.ok_or_else(|| {
            format!("open {path:?}: expected a directory or a supported archive").into()
        })
    } else {
        Err(format!("open {path:?}: expected a directory or a supported archive").into())
    }
}

pub(super) struct ScanProgress {
    tracker: std::sync::Arc<zdirstat::loading::LoadingTracker>,
    animation: Option<zdirstat::loading::TerminalLoading>,
    counts: zdirstat::loading::ScanCounts,
    used_mft: bool,
    fallback_reason: Option<&'static str>,
    provider: Option<&'static str>,
    enabled: bool,
}

impl ScanProgress {
    pub(super) fn new(enabled: bool, unicode: bool) -> Self {
        let tracker = std::sync::Arc::new(zdirstat::loading::LoadingTracker::new(
            zdirstat::loading::LoadingKind::Files,
        ));
        let animation =
            zdirstat::loading::TerminalLoading::start(tracker.clone(), enabled, unicode);
        Self {
            tracker,
            animation: Some(animation),
            counts: zdirstat::loading::ScanCounts::default(),
            used_mft: false,
            fallback_reason: None,
            provider: None,
            enabled,
        }
    }

    pub(super) fn observe(&mut self, event: &ScanEvent<'_>) {
        match event {
            ScanEvent::Provider(provider) => {
                self.provider = Some(*provider);
                self.used_mft = *provider == "ntfs-mft";
            }
            ScanEvent::ProviderStarting(provider) => self.provider = Some(*provider),
            ScanEvent::FallbackReason(reason) => self.fallback_reason = Some(reason),
            ScanEvent::Fallback => self.provider = None,
            _ => {}
        }
        if let Some(progress) = self.counts.observe(event) {
            self.tracker
                .update(progress.kind, progress.completed, progress.total);
        }
    }
}

impl Drop for ScanProgress {
    fn drop(&mut self) {
        drop(self.animation.take());
        if let Some(reason) = self.fallback_reason {
            if let Some(provider) = self.provider {
                eprintln!("NTFS MFT fallback: {reason}; scanner: {provider}");
            } else {
                eprintln!("NTFS MFT fallback: {reason}");
            }
        }
        if self.enabled && self.used_mft && io::stderr().is_terminal() {
            eprintln!("Scanned using NTFS MFT");
        }
    }
}

pub(super) fn expand_home(path: &Path) -> io::Result<PathBuf> {
    zdirstat::util::path::normalize_input_path(path)
}

pub(super) fn is_elevated() -> io::Result<bool> {
    zdirstat::util::elevation::is_elevated()
}

pub(super) fn is_filesystem_root(path: &Path) -> io::Result<bool> {
    platform::is_volume_root(path, &fs::metadata(path)?)
}

pub(super) fn resolve_directory(requested: &Path) -> Result<PathBuf, FrameError> {
    let expanded = expand_home(requested)?;
    let path =
        fs::canonicalize(&expanded).map_err(|error| path_error("resolve", &expanded, error))?;
    let metadata = fs::metadata(&path).map_err(|error| path_error("inspect", &path, error))?;
    if !metadata.is_dir() {
        return Err(format!("expected a directory for refresh root {path:?}").into());
    }
    let volume_root = platform::is_volume_root(&path, &metadata)
        .map_err(|error| path_error("check filesystem root for", &path, error))?;
    check_root_access(&path, volume_root, zdirstat::util::elevation::is_elevated)?;
    Ok(path)
}

/// Fail before creating index state when the selected root cannot be scanned.
/// A read-only server that serves an existing index does not need this access.
pub(super) fn check_scan_root(path: &Path) -> Result<(), FrameError> {
    #[cfg(windows)]
    zdirstat::scan::check_directory_access(path)
        .map_err(|error| path_error("read scan root", path, error))?;
    #[cfg(not(windows))]
    {
        let mut entries =
            fs::read_dir(path).map_err(|error| path_error("read scan root", path, error))?;
        check_first_directory_entry(&mut entries)
            .map_err(|error| path_error("read scan root", path, error))?;
        fs::metadata(path.join("."))
            .map_err(|error| path_error("traverse scan root", path, error))?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn check_first_directory_entry<T>(
    entries: &mut impl Iterator<Item = io::Result<T>>,
) -> io::Result<()> {
    entries.next().transpose().map(drop)
}

fn check_root_access(
    path: &Path,
    volume_root: bool,
    is_elevated: impl FnOnce() -> io::Result<bool>,
) -> Result<(), FrameError> {
    if volume_root {
        let simplified = zdirstat::util::path::clean_path(path);
        let path = simplified.display();
        let elevated = is_elevated().map_err(|error| {
            format!("scan \"{path}\": could not check process elevation: {error}")
        })?;
        if !elevated {
            return Err(format!(
                "scan \"{path}\": a filesystem root requires an already elevated process. {}",
                platform::RELAUNCH
            )
            .into());
        }
    }
    Ok(())
}

fn directory_scan(
    path: &Path,
    allow_partial: bool,
    scan: impl FnOnce(&mut dyn FnMut(ScanEvent<'_>) -> ControlFlow<()>) -> io::Result<Snapshot>,
) -> Result<Snapshot, FrameError> {
    let mut denied = None;
    let result = scan(&mut |event| {
        if let ScanEvent::Issue(issue) = event
            && issue.kind == io::ErrorKind::PermissionDenied
            && (!allow_partial || issue.path == path)
        {
            denied = Some(issue.clone());
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    if let Some(ScanIssue { path, message, .. }) = denied {
        return Err(permission_error("scan", &path, &message).into());
    }
    let snapshot = result.map_err(|error| path_error("scan", path, error))?;
    if snapshot.root().kind != EntryKind::Directory {
        return Err(format!("scan {path:?}: the resolved root changed before scanning").into());
    }
    Ok(snapshot)
}

fn path_error(action: &str, path: &Path, error: io::Error) -> FrameError {
    if error.kind() == io::ErrorKind::PermissionDenied {
        permission_error(action, path, &error.to_string()).into()
    } else {
        format!("{action} {path:?}: {error}").into()
    }
}

fn permission_error(action: &str, path: &Path, message: &str) -> String {
    let guidance = match zdirstat::util::elevation::is_elevated() {
        Ok(true) => {
            "The process is already elevated. Check filesystem permissions or choose a readable path."
        }
        Ok(false) => platform::RELAUNCH,
        Err(_) => "Check filesystem permissions or choose a readable path.",
    };
    format!("{action} {path:?}: permission denied ({message}). {guidance}")
}

#[cfg(all(test, windows))]
#[allow(dead_code)]
#[path = "../../tests/support/windows_security.rs"]
mod windows_security;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn scan_root_preflight_surfaces_first_enumeration_error() {
        let mut empty = std::iter::empty::<io::Result<()>>();
        assert!(check_first_directory_entry(&mut empty).is_ok());
        let mut entry = std::iter::once(Ok(()));
        assert!(check_first_directory_entry(&mut entry).is_ok());
        let mut failed = std::iter::once(Err::<(), _>(io::Error::from(
            io::ErrorKind::PermissionDenied,
        )));
        assert_eq!(
            check_first_directory_entry(&mut failed).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn scan_progress_keeps_record_and_file_counts_separate() {
        use zdirstat::loading::{LoadingKind, LoadingSource};
        let mut progress = ScanProgress::new(false, false);
        progress.observe(&ScanEvent::MftProgress {
            processed: 12,
            total: 100,
            verifying: false,
        });
        let records = progress.tracker.progress();
        assert_eq!(
            (records.kind, records.completed, records.total),
            (LoadingKind::Mft, 12, Some(100))
        );
        progress.observe(&ScanEvent::FileFound);
        progress.observe(&ScanEvent::FileFound);
        let files = progress.tracker.progress();
        assert_eq!(
            (files.kind, files.completed, files.total),
            (LoadingKind::Files, 0, Some(2))
        );
        progress.observe(&ScanEvent::Fallback);
        assert_eq!(progress.tracker.progress().total, Some(0));
        // A provider may publish observations before discovery catches up.
        let mut observation = zdirstat::scan::Observation {
            path: PathBuf::from("file"),
            kind: EntryKind::File,
            object: None,
            links: None,
            bytes: zdirstat::snapshot::ByteSizes {
                apparent: zdirstat::snapshot::Bytes::Unknown,
                allocated: zdirstat::snapshot::Bytes::Unknown,
            },
            observed_at: std::time::SystemTime::UNIX_EPOCH,
            modified_at: None,
            created_at: None,
        };
        progress.observe(&ScanEvent::Observed(&observation));
        assert_eq!(progress.tracker.progress().completed, 0);
        observation.bytes.apparent = zdirstat::snapshot::Bytes::Known(4);
        for _ in 0..3 {
            progress.observe(&ScanEvent::Observed(&observation));
        }
        progress.observe(&ScanEvent::FileFound);
        let files = progress.tracker.progress();
        assert_eq!((files.completed, files.total), (3, Some(3)));
    }

    fn open_with_archive(
        requested: &Path,
        open_archive: impl FnOnce(&Path) -> Result<Option<Snapshot>, FrameError>,
    ) -> Result<Snapshot, FrameError> {
        open_input(
            requested,
            open_archive,
            |_| {},
            false,
            false,
            true,
            false,
            None,
        )
    }

    #[test]
    fn only_volume_roots_require_a_successful_elevation_check() {
        let path = Path::new("resolved-root");
        assert!(check_root_access(path, false, || panic!("ordinary directory")).is_ok());
        assert!(check_root_access(path, true, || Ok(true)).is_ok());
        let denied = check_root_access(path, true, || Ok(false))
            .unwrap_err()
            .to_string();
        assert!(denied.contains("resolved-root") && denied.contains(platform::RELAUNCH));
        let failed = check_root_access(path, true, || Err(io::Error::other("token probe failed")))
            .unwrap_err()
            .to_string();
        assert!(
            failed.contains("could not check process elevation")
                && failed.contains("token probe failed")
        );
    }

    #[cfg(windows)]
    #[test]
    fn root_denial_displays_a_normal_windows_path() {
        let message = check_root_access(Path::new(r"\\?\C:\"), true, || Ok(false))
            .unwrap_err()
            .to_string();
        assert!(message.contains(r#"scan "C:\""#), "{message}");
        assert!(!message.contains(r"\\?\"), "{message}");
    }

    #[test]
    fn only_resolved_regular_files_reach_the_archive_provider() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let file = root.join("file");
        fs::write(&file, b"sample").unwrap();
        let snapshot =
            open_with_archive(&root, |_| panic!("directory reached archive provider")).unwrap();
        assert_eq!(snapshot.root().path, root);
        let accepted = open_with_archive(&file, |resolved| {
            assert_eq!(resolved, file);
            Ok(Some(snapshot))
        })
        .unwrap();
        assert_eq!(accepted.root().path, root);
        let ordinary = open_with_archive(&file, |_| Ok(None))
            .unwrap_err()
            .to_string();
        assert!(ordinary.contains("expected a directory or a supported archive"));
        let corrupt = open_with_archive(&file, |_| Err("archive metadata is corrupt".into()))
            .unwrap_err()
            .to_string();
        assert_eq!(corrupt, "archive metadata is corrupt");
    }

    #[test]
    fn strict_scan_preserves_the_first_permission_issue_when_cancelled() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path();
        let inaccessible = path.join("denied metadata");
        let other = ScanIssue {
            kind: io::ErrorKind::Other,
            path: path.join("different filesystem"),
            message: "filesystem boundary".into(),
        };
        let denied = ScanIssue {
            kind: io::ErrorKind::PermissionDenied,
            path: inaccessible,
            message: "native metadata was denied".into(),
        };
        let error = directory_scan(path, false, |observe| {
            assert_eq!(observe(ScanEvent::Issue(&other)), ControlFlow::Continue(()));
            assert_eq!(observe(ScanEvent::Issue(&denied)), ControlFlow::Break(()));
            Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled"))
        })
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("denied metadata") && error.contains(&denied.message),
            "{error}"
        );
    }

    #[test]
    fn partial_scan_keeps_the_snapshot_after_a_descendant_denial() {
        let temp = tempfile::tempdir().unwrap();
        let snapshot = NativeSnapshotProvider
            .scan(temp.path(), None, |_| ControlFlow::Continue(()))
            .unwrap();
        let issue = ScanIssue {
            path: temp.path().join("blocked"),
            kind: io::ErrorKind::PermissionDenied,
            message: "access denied".into(),
        };
        let result = directory_scan(temp.path(), true, |observe| {
            assert_eq!(observe(ScanEvent::Issue(&issue)), ControlFlow::Continue(()));
            Ok(snapshot)
        })
        .unwrap();
        assert_eq!(result.root().kind, EntryKind::Directory);
    }

    #[test]
    fn partial_scan_still_fails_when_the_root_is_denied() {
        let path = Path::new("root");
        let issue = ScanIssue {
            path: path.to_owned(),
            kind: io::ErrorKind::PermissionDenied,
            message: "root denied".into(),
        };
        let error = directory_scan(path, true, |observe| {
            assert_eq!(observe(ScanEvent::Issue(&issue)), ControlFlow::Break(()));
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("root denied"));
    }

    #[cfg(windows)]
    #[test]
    fn partial_scan_retains_accessible_entries_when_a_real_acl_blocks_a_subtree() {
        use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;
        use zdirstat::snapshot::Coverage;

        if super::windows_security::process_has_backup_privilege().unwrap() {
            eprintln!("backup privilege can bypass this ACL; partial-coverage test skipped");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let blocked = root.join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("inaccessible"), b"hidden").unwrap();
        fs::write(root.join("visible"), b"visible").unwrap();
        let mut acl =
            super::windows_security::DenyAcl::apply(&blocked, FILE_LIST_DIRECTORY).unwrap();
        let result = std::panic::catch_unwind(|| {
            assert_eq!(
                fs::read_dir(&blocked).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            let snapshot = directory_scan(&root, true, |on_event| {
                NativeSnapshotProvider.scan(&root, None, on_event)
            })
            .unwrap();
            assert_eq!(snapshot.root().coverage, Coverage::Partial);
            assert!(
                snapshot
                    .entries()
                    .any(|entry| entry.path == root.join("visible"))
            );
            assert!(
                snapshot
                    .entries()
                    .any(|entry| entry.path == blocked && entry.coverage == Coverage::Unobserved)
            );
            assert!(snapshot.issues().iter().any(
                |issue| issue.path == blocked && issue.kind == io::ErrorKind::PermissionDenied
            ));
        });
        acl.restore().unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[cfg(windows)]
    #[test]
    fn process_token_applies_the_root_gate_to_the_system_drive() {
        let current = fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let root = current.ancestors().last().unwrap();
        let metadata = fs::metadata(root).unwrap();
        assert!(platform::is_volume_root(root, &metadata).unwrap());
        let elevated = zdirstat::util::elevation::is_elevated().unwrap();
        assert_eq!(
            check_root_access(root, true, zdirstat::util::elevation::is_elevated).is_ok(),
            elevated
        );
        if !elevated {
            let denial = open(root).unwrap_err().to_string();
            assert!(
                denial.contains("requires an already elevated process"),
                "{denial}"
            );
            assert!(denial.contains("Administrator terminal"), "{denial}");
        }
    }
}
