use std::{
    ffi::OsString,
    fs, io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, Prefix},
};

use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;

pub(super) const RELAUNCH: &str = "Choose a readable path, or press Windows+X, then A, approve the Administrator terminal, and rerun if you have permission.";

pub(super) fn is_volume_root(path: &Path, _: &fs::Metadata) -> io::Result<bool> {
    if is_path_root(path) {
        return Ok(true);
    }
    // Native UNC paths are rooted at the share. Mounted local folders below
    // that share are properties of the remote server, not of this client.
    if let Some(Component::Prefix(prefix)) = path.components().next()
        && matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    {
        return Ok(false);
    }

    let native: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut root = vec![0u16; native.len() + 1];
    // SAFETY: native is NUL-terminated and root is writable for its stated length.
    if unsafe { GetVolumePathNameW(native.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = root
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(root.len());
    Ok(path == Path::new(&OsString::from_wide(&root[..end])))
}

fn is_path_root(path: &Path) -> bool {
    path.has_root() && path.parent().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_drive_and_unc_share_roots() {
        for root in [
            r"C:\",
            r"\\?\C:\",
            r"\\server\share",
            r"\\?\UNC\server\share\",
        ] {
            assert!(is_path_root(Path::new(root)), "{root}");
        }
        for child in [
            r"C:\dir",
            r"\\server\share\dir",
            r"\\?\UNC\server\share\dir",
            r"C:",
        ] {
            assert!(!is_path_root(Path::new(child)), "{child}");
        }
    }
}
