//! Bounded parallel NTFS discovery, full-MFT, and selected-record workers.

#[cfg(any(windows, all(test, target_os = "linux")))]
pub(in crate::scan::ntfs) mod discovery;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(in crate::scan::ntfs) mod full;
#[cfg(any(windows, test))]
pub(in crate::scan::ntfs) mod records;

#[cfg(any(windows, test))]
use std::io;

#[cfg(any(windows, test))]
pub(super) fn interrupted(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, message)
}

#[cfg(any(windows, test))]
pub(super) fn catch_worker_panic(
    panic_message: &'static str,
    work: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
        Ok(result) => result,
        Err(_) => Err(io::Error::other(panic_message)),
    }
}
