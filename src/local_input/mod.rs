use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    ops::ControlFlow,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use zdirstat::{
    archive::{ArchiveError, open_archive},
    scan::{NativeSnapshotProvider, Observation, ScanEvent},
    snapshot::{EntryKind, ScanIssue, Snapshot},
    tui::FrameError,
};

#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

pub(super) fn open(requested: &Path) -> Result<Snapshot, FrameError> {
    open_with_ntfs(requested, cfg!(windows))
}

pub(super) fn open_with_ntfs(requested: &Path, ntfs_mft: bool) -> Result<Snapshot, FrameError> {
    open_input(requested, open_supported_archive, |_| {}, ntfs_mft)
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
        cfg!(windows),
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
fn open_input(
    requested: &Path,
    open_archive: impl FnOnce(&Path) -> Result<Option<Snapshot>, FrameError>,
    mut observe: impl FnMut(&Observation),
    ntfs_mft: bool,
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
        let mut progress = ScanProgress::new(io::stderr().is_terminal());
        directory_scan(&path, cfg!(windows) && volume_root, |on_event| {
            let mut visit = |event: ScanEvent<'_>| {
                progress.observe(&event);
                // The foreground reader owns permission failures and cancellation.
                if let ScanEvent::Observed(observation) = &event {
                    observe(observation);
                }
                on_event(event)
            };
            if ntfs_mft {
                NativeSnapshotProvider.scan_with_ntfs(&path, None, &mut visit)
            } else {
                NativeSnapshotProvider.scan(&path, None, &mut visit)
            }
        })
    } else if metadata.is_file() {
        open_archive(&path)?.ok_or_else(|| {
            format!("open {path:?}: expected a directory or a supported archive").into()
        })
    } else {
        Err(format!("open {path:?}: expected a directory or a supported archive").into())
    }
}

struct ScanProgress {
    enabled: bool,
    found: u64,
    sized: u64,
    finding: bool,
    mft_progress: Option<(u64, u64, bool)>,
    used_mft: bool,
    last_draw: Instant,
    width: usize,
}

impl ScanProgress {
    fn new(enabled: bool) -> Self {
        let mut progress = Self {
            enabled,
            found: 0,
            sized: 0,
            finding: true,
            mft_progress: None,
            used_mft: false,
            last_draw: Instant::now(),
            width: 0,
        };
        progress.draw();
        progress
    }

    fn observe(&mut self, event: &ScanEvent<'_>) {
        if !self.enabled {
            return;
        }
        match event {
            ScanEvent::MftProgress {
                processed,
                total,
                verifying,
            } => self.mft_progress = Some((*processed, *total, *verifying)),
            ScanEvent::Started(_) => self.mft_progress = None,
            ScanEvent::Provider("ntfs-mft") => self.used_mft = true,
            ScanEvent::FileFound => self.found += 1,
            ScanEvent::Observed(observation) if observation.kind == EntryKind::File => {
                self.sized += 1
            }
            ScanEvent::TraversalFinished => {
                self.finding = false;
                self.draw();
            }
            _ => {}
        }
        if self.last_draw.elapsed() >= Duration::from_millis(100) {
            self.draw();
        }
    }

    fn draw(&mut self) {
        if !self.enabled {
            return;
        }
        let columns = crossterm::terminal::size().map_or(80, |(width, _)| width as usize);
        let text = if let Some((processed, total, verifying)) = self.mft_progress {
            let phase = if verifying {
                "Checking MFT"
            } else {
                "Scanning MFT"
            };
            format!(
                "{phase} {processed}/{total} records; {}/{} files sized",
                self.sized, self.found
            )
        } else {
            progress_line(
                self.sized,
                self.found,
                columns.saturating_sub(1),
                self.finding,
            )
        };
        let text: String = text.chars().take(columns.saturating_sub(1)).collect();
        let mut stderr = io::stderr().lock();
        let padding = self.width.saturating_sub(text.len());
        let _ = write!(stderr, "\r{text}{}", " ".repeat(padding));
        let _ = stderr.flush();
        self.width = text.len();
        self.last_draw = Instant::now();
    }
}

impl Drop for ScanProgress {
    fn drop(&mut self) {
        if self.enabled {
            let mut stderr = io::stderr().lock();
            let _ = write!(stderr, "\r{}\r", " ".repeat(self.width));
            if self.used_mft {
                let _ = writeln!(stderr, "Scanned using NTFS MFT");
            }
            let _ = stderr.flush();
        }
    }
}

fn progress_line(sized: u64, found: u64, width: usize, finding: bool) -> String {
    let phase = if finding {
        "finding more"
    } else {
        "preparing map"
    };
    let suffix = format!(" {sized}/{found} files sized ({phase})");
    let prefix = "Scanning [";
    let bar_width = width
        .saturating_sub(prefix.len() + 1 + suffix.len())
        .min(20);
    if bar_width >= 3 {
        let filled = if found == 0 {
            0
        } else {
            ((sized.min(found) as u128 * bar_width as u128) / found as u128) as usize
        };
        return format!(
            "{prefix}{}{}]{suffix}",
            "#".repeat(filled),
            "-".repeat(bar_width - filled)
        );
    }
    let phase = if finding { "finding" } else { "preparing" };
    let compact_suffix = format!(" {sized}/{found} {phase}");
    let compact_width = width.saturating_sub(2 + compact_suffix.len()).min(20);
    if compact_width >= 3 {
        let filled = if found == 0 {
            0
        } else {
            ((sized.min(found) as u128 * compact_width as u128) / found as u128) as usize
        };
        format!(
            "[{}{}]{compact_suffix}",
            "#".repeat(filled),
            "-".repeat(compact_width - filled)
        )
    } else {
        format!("{sized}/{found}")
    }
}

pub(super) fn expand_home(path: &Path) -> io::Result<PathBuf> {
    let mut components = path.components();
    if components.next() == Some(Component::Normal("~".as_ref())) {
        let home = env::home_dir()
            .ok_or_else(|| io::Error::other("could not find the current user's home directory"))?;
        return Ok(home.join(components.as_path()));
    }
    Ok(path.to_owned())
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

fn check_root_access(
    path: &Path,
    volume_root: bool,
    is_elevated: impl FnOnce() -> io::Result<bool>,
) -> Result<(), FrameError> {
    if volume_root {
        let simplified = zdirstat::util::format::simplify_windows_verbatim_path(path);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_progress_labels_a_growing_denominator() {
        assert_eq!(
            progress_line(1, 4, 80, true),
            "Scanning [#####---------------] 1/4 files sized (finding more)"
        );
        assert!(progress_line(0, 0, 80, true).contains("0/0 files sized (finding more)"));
        assert!(progress_line(1, 4, 30, true).len() <= 30);
        assert!(progress_line(1, 4, 30, true).starts_with('['));
        assert!(progress_line(4, 4, 80, false).contains("preparing map"));
    }

    fn open_with_archive(
        requested: &Path,
        open_archive: impl FnOnce(&Path) -> Result<Option<Snapshot>, FrameError>,
    ) -> Result<Snapshot, FrameError> {
        open_input(requested, open_archive, |_| {}, false)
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
        use std::process::Command;
        use zdirstat::snapshot::Coverage;

        let privileges = Command::new("whoami").arg("/priv").output().unwrap();
        assert!(privileges.status.success());
        if String::from_utf8_lossy(&privileges.stdout).contains("SeBackupPrivilege") {
            eprintln!("backup privilege can bypass this ACL; partial-coverage test skipped");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let blocked = root.join("blocked");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("inaccessible"), b"hidden").unwrap();
        fs::write(root.join("visible"), b"visible").unwrap();
        let identity = Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        assert!(identity.status.success());
        let identity = String::from_utf8_lossy(&identity.stdout);
        let sid = format!(
            "*{}",
            identity.split('"').find(|s| s.starts_with("S-1-")).unwrap()
        );
        let deny = format!("{sid}:(RD)");
        let applied = Command::new("icacls")
            .arg(&blocked)
            .args(["/deny", &deny])
            .output()
            .unwrap();
        assert!(applied.status.success(), "{applied:?}");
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
        let removed = Command::new("icacls")
            .arg(&blocked)
            .args(["/remove:d", &sid])
            .output()
            .unwrap();
        assert!(removed.status.success(), "{removed:?}");
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[cfg(windows)]
    #[test]
    fn process_token_applies_the_root_gate_to_the_system_drive() {
        let current = fs::canonicalize(env::current_dir().unwrap()).unwrap();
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
