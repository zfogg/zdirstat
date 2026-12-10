//! Unix local sockets for the indexer bridge.
//!
//! Both ends must run as the same effective user. A system bridge therefore
//! remains restricted to root; a user bridge remains restricted to that user.

use std::{
    fs, io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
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

/// A socket endpoint owned by the current writer. The caller must hold the
/// index writer lease throughout this value's lifetime, including recovery.
pub struct OwnedListener {
    listener: tokio::net::UnixListener,
    path: PathBuf,
    device: u64,
    inode: u64,
    _lease: std::sync::Arc<super::super::WriterLease>,
}

impl OwnedListener {
    pub fn bind_under_writer_lease(
        path: &Path,
        lease: std::sync::Arc<super::super::WriterLease>,
    ) -> io::Result<Self> {
        private_directory(path)?;
        if let Ok(existing) = fs::symlink_metadata(path) {
            // SAFETY: geteuid has no arguments or memory effects.
            if !existing.file_type().is_socket() || existing.uid() != unsafe { libc::geteuid() } {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "existing bridge endpoint is not an owned socket",
                ));
            }
            match UnixStream::connect(path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "bridge endpoint is already active",
                    ));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) => {}
                Err(error) => return Err(error),
            }
            let current = fs::symlink_metadata(path)?;
            if current.dev() != existing.dev() || current.ino() != existing.ino() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "bridge endpoint changed during recovery",
                ));
            }
            fs::remove_file(path)?;
        }
        let listener = bind(path)?;
        let metadata = fs::symlink_metadata(path)?;
        Ok(Self {
            listener: into_async_listener(listener)?,
            path: path.into(),
            device: metadata.dev(),
            inode: metadata.ino(),
            _lease: lease,
        })
    }

    pub async fn accept(&self) -> io::Result<tokio::net::UnixStream> {
        accept_async(&self.listener).await
    }
}

impl Drop for OwnedListener {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|metadata| metadata.dev() == self.device && metadata.ino() == self.inode)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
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

/// Convert a verified listener for use by an asynchronous bridge actor.
pub fn into_async_listener(listener: UnixListener) -> io::Result<tokio::net::UnixListener> {
    listener.set_nonblocking(true)?;
    tokio::net::UnixListener::from_std(listener)
}

pub async fn connect_async(path: &Path) -> io::Result<tokio::net::UnixStream> {
    private_directory(path)?;
    let stream = tokio::net::UnixStream::connect(path).await?.into_std()?;
    verify_peer(&stream)?;
    tokio::net::UnixStream::from_std(stream)
}

pub async fn accept_async(
    listener: &tokio::net::UnixListener,
) -> io::Result<tokio::net::UnixStream> {
    let (stream, _) = listener.accept().await?;
    let stream = stream.into_std()?;
    verify_peer(&stream)?;
    tokio::net::UnixStream::from_std(stream)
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

    #[tokio::test]
    async fn async_socket_exchanges_bounded_frames() {
        use crate::api::bridge::{Request, read_frame_async, write_frame_async};
        let temp = tempfile::tempdir().unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = temp.path().join("async.sock");
        let listener = into_async_listener(bind(&path).unwrap()).unwrap();
        let server = tokio::spawn(async move {
            let mut stream = accept_async(&listener).await.unwrap();
            let frame = read_frame_async::<Request>(&mut stream).await.unwrap();
            assert_eq!(frame.id, 17);
        });
        let mut client = connect_async(&path).await.unwrap();
        write_frame_async(&mut client, 17, Request::Roots)
            .await
            .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn leased_listener_recovers_stale_socket_and_preserves_active_one() {
        let temp = tempfile::tempdir().unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let lease = std::sync::Arc::new(crate::api::WriterLease::acquire(temp.path()).unwrap());
        let path = temp.path().join("recovery.sock");
        drop(UnixListener::bind(&path).unwrap());
        let listener = OwnedListener::bind_under_writer_lease(&path, lease.clone()).unwrap();
        assert_eq!(
            OwnedListener::bind_under_writer_lease(&path, lease)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::AddrInUse
        );
        assert!(path.exists());
        drop(listener);
        assert!(!path.exists());
    }
}
