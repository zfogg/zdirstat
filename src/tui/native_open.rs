use std::{io, path::Path};

use super::file_target::FileTarget;

pub(super) fn open(target: &FileTarget) -> io::Result<()> {
    open_with(target, platform_open)
}

fn open_with(target: &FileTarget, launch: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    target.revalidate()?;
    launch(target.path())
}

#[cfg(unix)]
fn platform_open(path: &Path) -> io::Result<()> {
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    let launchers: &[(&str, &[&str])] = &[("/usr/bin/open", &[])];
    #[cfg(not(target_os = "macos"))]
    let launchers: &[(&str, &[&str])] = {
        if ["DISPLAY", "WAYLAND_DISPLAY"]
            .into_iter()
            .all(|name| std::env::var_os(name).is_none_or(|value| value.is_empty()))
        {
            return Err(io::Error::other("no graphical desktop is available"));
        }
        &[("gio", &["open"]), ("xdg-open", &[])]
    };

    for &(program, args) in launchers {
        let output = match Command::new(program)
            .args(args)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .output()
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io::Error::new(error.kind(), format!("{program}: {error}"))),
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => output,
        };
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        let diagnostic = diagnostic.lines().find(|line| !line.trim().is_empty());
        return Err(io::Error::other(format!(
            "{program} failed ({}){}",
            output.status,
            diagnostic.map_or_else(String::new, |line| format!(": {line}")),
        )));
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no desktop opener is installed",
    ))
}

#[cfg(windows)]
fn platform_open(path: &Path) -> io::Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::ERROR_NO_ASSOCIATION,
        System::{
            Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
            },
            RemoteDesktop::ProcessIdToSessionId,
        },
        UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW},
    };

    let mut session = 0;
    // The API writes the session of this process to the supplied DWORD.
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if session == 0 {
        return Err(io::Error::other(
            "no interactive Windows desktop is available",
        ));
    }

    let path: Vec<u16> = dunce::simplified(path)
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let verb = [b'o' as u16, b'p' as u16, b'e' as u16, b'n' as u16, 0];
    let mut request = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpFile: path.as_ptr(),
        lpVerb: verb.as_ptr(),
        nShow: 1, // SW_SHOWNORMAL
        ..Default::default()
    };

    // The dedicated launcher thread has no COM apartment yet. Keep the
    // request and its two UTF-16 strings alive for the synchronous call.
    let initialized = unsafe {
        CoInitializeEx(
            ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    if initialized < 0 {
        return Err(io::Error::other(format!(
            "desktop initialization failed ({initialized:#x})"
        )));
    }
    let launched = unsafe { ShellExecuteExW(&mut request) };
    let error = (launched == 0).then(io::Error::last_os_error);
    unsafe { CoUninitialize() };
    match error {
        Some(error) if error.raw_os_error() == Some(ERROR_NO_ASSOCIATION as i32) => Err(
            io::Error::other("no desktop application is associated with the selected path"),
        ),
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{scan::NativeSnapshotProvider, snapshot::LocalSnapshotProvider};

    use super::*;

    #[test]
    fn passes_only_the_verified_focused_path_and_reports_launch_errors() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let directory = root.join("- café folder");
        let file = directory.join("λ file.txt");
        fs::create_dir(&directory).unwrap();
        fs::write(&file, "fixture").unwrap();
        let snapshot = NativeSnapshotProvider.open(&root).unwrap();

        for path in [&directory, &file] {
            let id = snapshot
                .entries()
                .find(|entry| &entry.path == path)
                .unwrap()
                .id;
            let target = FileTarget::from_snapshot(&snapshot, id).unwrap();
            let error = open_with(&target, |argument| {
                assert_eq!(argument, path);
                Err(io::Error::other("launcher fixture"))
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "launcher fixture");
            if path == &file {
                fs::remove_file(path).unwrap();
                assert!(
                    open_with(&target, |_| panic!("a vanished file reached the launcher")).is_err()
                );
            }
        }
    }
}

#[cfg(test)]
mod extensive {
    use std::fs;

    use crate::{scan::NativeSnapshotProvider, snapshot::LocalSnapshotProvider};

    use super::*;

    #[test]
    #[ignore = "extensive"]
    fn configured_desktop_accepts_regular_file_and_directory() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let directory = root.join("- café folder");
        let file = directory.join("λ file.txt");
        fs::create_dir(&directory).unwrap();
        fs::write(
            &file,
            "zdirstat desktop fixture
",
        )
        .unwrap();
        let snapshot = NativeSnapshotProvider.open(&root).unwrap();

        for path in [&directory, &file] {
            let id = snapshot
                .entries()
                .find(|entry| &entry.path == path)
                .unwrap()
                .id;
            let target = FileTarget::from_snapshot(&snapshot, id).unwrap();
            open(&target).unwrap_or_else(|error| panic!("opening {path:?}: {error}"));
        }
    }
}
