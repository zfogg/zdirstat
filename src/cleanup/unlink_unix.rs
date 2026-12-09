use std::{
    ffi::CString,
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

use super::{EntryKind, Member};

pub(super) fn remove(member: &Member, ancestors: &[&Member]) -> io::Result<()> {
    let mut parent: Option<OwnedFd> = None;
    for ancestor in ancestors {
        let (dir, path) = location(&ancestor.path, parent.as_ref())?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: dir is live or AT_FDCWD, and path is NUL-terminated.
        let fd = unsafe { libc::openat(dir, path.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned an exclusively owned descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fd is live and stat points to writable storage.
        if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful fstat filled stat.
        verify(ancestor, unsafe { stat.assume_init() })?;
        parent = Some(fd);
    }
    let (dir, path) = location(&member.path, parent.as_ref())?;
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: dir is live, path is NUL-terminated and stat is writable.
    if unsafe {
        libc::fstatat(
            dir,
            path.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful fstatat filled stat.
    verify(member, unsafe { stat.assume_init() })?;
    let flags = if member.kind == EntryKind::Directory {
        libc::AT_REMOVEDIR
    } else {
        0
    };
    // SAFETY: dir is live and path is a single NUL-terminated child name.
    if unsafe { libc::unlinkat(dir, path.as_ptr(), flags) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn location(path: &Path, parent: Option<&OwnedFd>) -> io::Result<(libc::c_int, CString)> {
    let (dir, name) = match parent {
        Some(parent) => (
            parent.as_raw_fd(),
            path.file_name()
                .ok_or_else(|| io::Error::other("expected a child name"))?,
        ),
        None => (libc::AT_FDCWD, path.as_os_str()),
    };
    Ok((dir, CString::new(name.as_bytes())?))
}

fn verify(member: &Member, stat: libc::stat) -> io::Result<()> {
    let expected = match member.kind {
        EntryKind::Directory => libc::S_IFDIR,
        EntryKind::File => libc::S_IFREG,
        _ => unreachable!("review admits only files and directories"),
    };
    if stat.st_mode & libc::S_IFMT != expected
        || i128::from(stat.st_dev) != i128::from(member.object.volume)
        || u128::from(stat.st_ino) != member.object.file
    {
        return Err(io::Error::other(format!(
            "identity changed at {:?}",
            member.path
        )));
    }
    Ok(())
}
