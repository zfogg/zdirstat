//! Unix local sockets for the indexer bridge.
//!
//! Both ends must run as the same effective user. A system bridge therefore
//! remains restricted to root; a user bridge remains restricted to that user.

use std::{
    fs, io,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
};

fn private_directory(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "bridge socket needs a parent directory",
        )
    })?;
    let metadata = fs::symlink_metadata(parent)?;
    // SAFETY: geteuid has no arguments or memory effects.
    let current = unsafe { libc::geteuid() };
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != current
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "bridge directory must be owned by the current user and private",
        ));
    }
    Ok(())
}

fn verify_peer(stream: &UnixStream) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    let peer = {
        let mut uid = 0;
        let mut gid = 0;
        // SAFETY: stream owns a valid descriptor and uid/gid point to writable values.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        uid
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let peer = {
        // SAFETY: the zeroed ucred is a plain C data structure filled by getsockopt.
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the descriptor and output pointers are valid for the supplied size.
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut length,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if length as usize != std::mem::size_of::<libc::ucred>() {
            return Err(io::Error::other("invalid local peer credentials"));
        }
        credentials.uid
    };
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    )))]
    return Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "local peer credentials are unavailable",
    ));
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    ))]
    {
        // SAFETY: geteuid has no arguments or memory effects.
        if peer != unsafe { libc::geteuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bridge peer has a different user identity",
            ));
        }
        Ok(())
    }
}

/// Bind only in an existing private directory. An existing socket is never
/// removed implicitly; the owner must resolve stale endpoints under its lease.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    private_directory(path)?;
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub fn connect(path: &Path) -> io::Result<UnixStream> {
    private_directory(path)?;
    let stream = UnixStream::connect(path)?;
    verify_peer(&stream)?;
    Ok(stream)
}

pub fn accept(listener: &UnixListener) -> io::Result<UnixStream> {
    let (stream, _) = listener.accept()?;
    verify_peer(&stream)?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_socket_exchanges_bytes_and_rejects_public_directory() {
        use std::io::{Read, Write};
        let temp = tempfile::tempdir().unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = temp.path().join("bridge.sock");
        let listener = bind(&path).unwrap();
        let thread = std::thread::spawn(move || {
            let mut stream = accept(&listener).unwrap();
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            assert_eq!(byte, [42]);
        });
        connect(&path).unwrap().write_all(&[42]).unwrap();
        thread.join().unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            connect(&path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
