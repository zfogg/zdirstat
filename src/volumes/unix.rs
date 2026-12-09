use std::{ffi::CString, io, mem::MaybeUninit, os::unix::ffi::OsStrExt, path::Path};

use super::FilesystemSpace;

pub(super) fn space(path: &Path) -> io::Result<FilesystemSpace> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut info = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: The path is NUL terminated and the output points to a writable statvfs.
    if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statvfs initialized the output on success.
    let info = unsafe { info.assume_init() };
    fn count(value: impl Into<u64>) -> u64 {
        value.into()
    }
    FilesystemSpace::from_counts(
        count(info.f_blocks),
        count(info.f_bfree),
        count(info.f_bavail),
        count(info.f_frsize),
    )
    .ok_or_else(|| io::Error::other("Filesystem reported inconsistent or overflowing counters"))
}
