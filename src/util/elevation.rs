//! Effective process or thread elevation for user-facing safety indicators.
use std::io;

#[cfg(unix)]
pub fn is_elevated() -> io::Result<bool> {
    // SAFETY: geteuid reads the effective credentials of this process.
    Ok(unsafe { libc::geteuid() } == 0)
}

#[cfg(windows)]
use std::{
    mem::{MaybeUninit, size_of},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::ERROR_NO_TOKEN,
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken},
};

#[cfg(windows)]
pub fn is_elevated() -> io::Result<bool> {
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
