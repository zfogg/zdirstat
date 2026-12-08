use std::{fs, io, os::unix::fs::MetadataExt, path::Path};

pub(super) const RELAUNCH: &str =
    "Choose a readable path, or rerun with sudo if you have permission.";

pub(super) fn is_elevated() -> io::Result<bool> {
    // SAFETY: geteuid takes no parameters and reads the process credentials.
    Ok(unsafe { libc::geteuid() } == 0)
}

pub(super) fn is_volume_root(path: &Path, metadata: &fs::Metadata) -> io::Result<bool> {
    let Some(parent) = path.parent() else {
        return Ok(true);
    };
    Ok(fs::metadata(parent)?.dev() != metadata.dev())
}
