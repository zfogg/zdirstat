use std::{
    ffi::OsString,
    fs, io,
    mem::{MaybeUninit, size_of},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, Prefix},
    ptr,
};

use windows_sys::Win32::{
    Foundation::ERROR_NO_TOKEN,
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    Storage::FileSystem::GetVolumePathNameW,
    System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken},
};

pub(super) const RELAUNCH: &str =
    "Choose a readable path, or rerun from an Administrator terminal if you have permission.";

pub(super) fn is_elevated() -> io::Result<bool> {
    let mut token = ptr::null_mut();
    // SAFETY: The pseudo-handle is valid for the current thread. token is
    // writable for the handle returned by OpenThreadToken.
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NO_TOKEN as i32) {
            return Err(error);
        }
        // SAFETY: The process pseudo-handle and output pointer are valid.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: A successful call returns an owned, closable token handle.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut elevation = MaybeUninit::<TOKEN_ELEVATION>::uninit();
    let mut written = 0;
    // SAFETY: The token is live and the output buffer matches TokenElevation.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            elevation.as_mut_ptr().cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut written,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The successful call initialized the elevation record.
    Ok(unsafe { elevation.assume_init() }.TokenIsElevated != 0)
}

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
