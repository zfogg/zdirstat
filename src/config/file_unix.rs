use std::{
    fs::{File, Metadata},
    io,
    os::unix::fs::{MetadataExt, fchown},
};

pub(super) fn copy_access(
    source: &File,
    metadata: &Metadata,
    replacement: &File,
) -> io::Result<()> {
    let created = replacement.metadata()?;
    if (metadata.uid(), metadata.gid()) != (created.uid(), created.gid()) {
        // Changing ownership can clear mode bits, so do it before chmod.
        fchown(replacement, Some(metadata.uid()), Some(metadata.gid()))?;
    }
    replacement.set_permissions(metadata.permissions())?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    acl::copy(source, replacement)?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = source;
    Ok(())
}

#[cfg(target_os = "linux")]
mod acl {
    use std::{fs::File, io, os::fd::AsRawFd, ptr};

    const POSIX: &std::ffi::CStr = c"system.posix_acl_access";

    pub(super) fn copy(source: &File, replacement: &File) -> io::Result<()> {
        let original = read(source)?;
        let fd = replacement.as_raw_fd();
        let result = if let Some(acl) = &original {
            // SAFETY: the fd and read-only buffer remain valid for this call.
            unsafe { libc::fsetxattr(fd, POSIX.as_ptr(), acl.as_ptr().cast(), acl.len(), 0) }
        } else if read(replacement)?.is_some() {
            // A sibling temporary file may inherit its parent's default ACL.
            // SAFETY: the open fd still refers to the replacement.
            unsafe { libc::fremovexattr(fd, POSIX.as_ptr()) }
        } else {
            0
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if read(replacement)? != original {
            return Err(io::Error::other(
                "could not preserve the destination POSIX ACL",
            ));
        }
        Ok(())
    }

    fn read(file: &File) -> io::Result<Option<Vec<u8>>> {
        let fd = file.as_raw_fd();
        // SAFETY: with length zero, a null pointer asks for the required size.
        let len = unsafe { libc::fgetxattr(fd, POSIX.as_ptr(), ptr::null_mut(), 0) };
        if len < 0 {
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ENODATA | libc::EOPNOTSUPP) => Ok(None),
                _ => Err(error),
            };
        }
        let mut bytes = vec![0_u8; len as usize];
        // SAFETY: bytes is writable for the requested length.
        let read =
            unsafe { libc::fgetxattr(fd, POSIX.as_ptr(), bytes.as_mut_ptr().cast(), bytes.len()) };
        if read < 0 {
            return Err(io::Error::last_os_error());
        }
        bytes.truncate(read as usize);
        Ok(Some(bytes))
    }
}

#[cfg(target_os = "macos")]
mod acl {
    use std::{
        ffi::{c_int, c_void},
        fs::File,
        io,
        os::fd::AsRawFd,
        ptr::NonNull,
    };

    // Darwin's sys/acl.h declares acl_t as an opaque pointer and acl_type_t
    // as an enum with ACL_TYPE_EXTENDED = 0x00000100.
    const EXTENDED: c_int = 0x100;
    unsafe extern "C" {
        fn acl_get_fd_np(fd: c_int, acl_type: c_int) -> *mut c_void;
        fn acl_set_fd_np(fd: c_int, acl: *mut c_void, acl_type: c_int) -> c_int;
        fn acl_init(count: c_int) -> *mut c_void;
        fn acl_free(acl: *mut c_void) -> c_int;
        fn acl_size(acl: *mut c_void) -> isize;
        fn acl_copy_ext(buffer: *mut c_void, acl: *mut c_void, size: isize) -> isize;
    }

    struct Access(NonNull<c_void>);

    impl Access {
        fn read(file: &File) -> io::Result<Option<Self>> {
            // SAFETY: the fd remains open and the result is Darwin-owned ACL data.
            let ptr = unsafe { acl_get_fd_np(file.as_raw_fd(), EXTENDED) };
            if let Some(acl) = NonNull::new(ptr) {
                return Ok(Some(Self(acl)));
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ENOENT | libc::ENOTSUP) => Ok(None),
                _ => Err(error),
            }
        }

        fn empty() -> io::Result<Self> {
            // SAFETY: acl_init allocates an empty ACL for a zero entry count.
            NonNull::new(unsafe { acl_init(0) })
                .map(Self)
                .ok_or_else(io::Error::last_os_error)
        }

        fn bytes(&self) -> io::Result<Vec<u8>> {
            // SAFETY: self owns a valid Darwin ACL.
            let size = unsafe { acl_size(self.0.as_ptr()) };
            if size < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut bytes = vec![0_u8; size as usize];
            // SAFETY: the buffer is writable for the required external ACL size.
            let written = unsafe { acl_copy_ext(bytes.as_mut_ptr().cast(), self.0.as_ptr(), size) };
            if written < 0 {
                return Err(io::Error::last_os_error());
            }
            bytes.truncate(written as usize);
            Ok(bytes)
        }
    }

    impl Drop for Access {
        fn drop(&mut self) {
            // SAFETY: the pointer is owned by this instance and came from Darwin.
            unsafe { acl_free(self.0.as_ptr()) };
        }
    }

    pub(super) fn copy(source: &File, replacement: &File) -> io::Result<()> {
        let acl = match Access::read(source)? {
            Some(acl) => acl,
            None if Access::read(replacement)?.is_none() => return Ok(()),
            None => Access::empty()?,
        };
        // SAFETY: the ACL and the replacement fd are valid during the copy.
        if unsafe { acl_set_fd_np(replacement.as_raw_fd(), acl.0.as_ptr(), EXTENDED) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let actual = Access::read(replacement)?
            .map_or_else(|| Access::empty()?.bytes(), |acl| acl.bytes())?;
        if actual != acl.bytes()? {
            return Err(io::Error::other(
                "could not preserve the destination extended ACL",
            ));
        }
        Ok(())
    }
}
