use std::{
    env, fs, io,
    ops::ControlFlow,
    path::{Component, Path, PathBuf},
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
    open_input(requested, open_supported_archive, |_| {})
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
        strict_directory_scan(&path, |on_event| {
            NativeSnapshotProvider.scan(&path, None, |event| {
                // The strict reader owns permission failures and cancellation.
                if let ScanEvent::Observed(observation) = &event {
                    observe(observation);
                }
                on_event(event)
            })
        })
    } else if metadata.is_file() {
        open_archive(&path)?.ok_or_else(|| {
            format!("open {path:?}: expected a directory or a supported archive").into()
        })
    } else {
        Err(format!("open {path:?}: expected a directory or a supported archive").into())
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

fn strict_directory_scan(
    path: &Path,
    scan: impl FnOnce(&mut dyn FnMut(ScanEvent<'_>) -> ControlFlow<()>) -> io::Result<Snapshot>,
) -> Result<Snapshot, FrameError> {
    let mut denied = None;
    let result = scan(&mut |event| {
        if let ScanEvent::Issue(issue) = event
            && issue.kind == io::ErrorKind::PermissionDenied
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

    fn open_with_archive(
        requested: &Path,
        open_archive: impl FnOnce(&Path) -> Result<Option<Snapshot>, FrameError>,
    ) -> Result<Snapshot, FrameError> {
        open_input(requested, open_archive, |_| {})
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
        let error = strict_directory_scan(path, |observe| {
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
