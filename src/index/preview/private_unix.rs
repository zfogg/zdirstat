//! Reject parent paths that other users can replace during an elevated scan.

use std::{
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub(super) fn trusted_parent(parent: &Path) -> io::Result<PathBuf> {
    let parent = std::fs::canonicalize(parent)?;
    // SAFETY: geteuid only reads the effective identity of this process.
    let uid = unsafe { libc::geteuid() };
    let components: Vec<_> = parent.ancestors().collect();
    // Validate from the filesystem root down so no untrusted parent can be
    // swapped after one of its descendants has been checked.
    for component in components.into_iter().rev() {
        let metadata = std::fs::symlink_metadata(component)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "preview parent is not a trusted directory",
            ));
        }
        let owner_trusted = metadata.uid() == 0 || metadata.uid() == uid;
        let mode = metadata.mode();
        let shared_write = mode & 0o022 != 0;
        // MetadataExt::mode returns u32, while libc's constant has
        // platform-specific integer types (u16 on macOS).
        let sticky = mode & 0o1000 != 0;
        // A trusted owner of a sticky directory can remove its entries, but
        // other writers cannot rename or replace a directory owned by us.
        if !owner_trusted || (shared_write && !sticky) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "preview parent {} can be replaced by another user",
                    component.display()
                ),
            ));
        }
    }
    Ok(parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn rejects_shared_writable_parent_without_sticky_bit() {
        let fixture = tempfile::tempdir().unwrap();
        let parent = fixture.path().join("shared");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            trusted_parent(&parent).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(trusted_parent(&parent).is_ok());
    }
}
