use std::{fs, os::unix::fs::PermissionsExt, path::Path};

use zdirstat::config::{Change, Scope};

use super::{Fixture, key};

#[test]
fn atomic_save_preserves_an_extended_acl_and_the_file_mode() {
    let fixture = Fixture::new();
    Fixture::write(&fixture.user, "# preserve access\nallowed = false\n");
    let Some(original_acl) = platform::install_acl(&fixture.user) else {
        eprintln!("Extended ACL fixture unavailable on this filesystem");
        return;
    };
    assert!(!original_acl.is_empty());
    let mode = fs::metadata(&fixture.user).unwrap().permissions().mode();
    let mut draft = fixture.config.open(Scope::User).unwrap();
    draft
        .stage(Change::Edit(key("allowed"), true.into()))
        .unwrap();
    draft.save().unwrap();
    assert_eq!(platform::read_acl(&fixture.user), original_acl);
    assert_eq!(
        fs::metadata(&fixture.user).unwrap().permissions().mode(),
        mode
    );
    assert_eq!(
        fs::read_to_string(&fixture.user).unwrap(),
        "# preserve access\nallowed = true\n"
    );
}

#[cfg(target_os = "linux")]
mod platform {
    use super::Path;
    use std::{fs::File, io, os::fd::AsRawFd};

    const ATTR: &std::ffi::CStr = c"system.posix_acl_access";

    pub(super) fn install_acl(path: &Path) -> Option<Vec<u8>> {
        let file = File::open(path).unwrap();
        // Linux POSIX ACL xattr version 2 followed by the base owner/group/other
        // entries, one named-user read grant, and the group class mask.
        let mut bytes = 2_u32.to_le_bytes().to_vec();
        // SAFETY: geteuid does not access application memory.
        let another_user = if unsafe { libc::geteuid() } == 65534 {
            65533
        } else {
            65534
        };
        for (tag, rights, id) in [
            (1_u16, 6_u16, u32::MAX),
            (2, 4, another_user),
            (4, 0, u32::MAX),
            (16, 4, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            bytes.extend(tag.to_le_bytes());
            bytes.extend(rights.to_le_bytes());
            bytes.extend(id.to_le_bytes());
        }
        // SAFETY: file and buffer remain valid through the syscall.
        let result = unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                ATTR.as_ptr(),
                bytes.as_ptr().cast(),
                bytes.len(),
                0,
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EOPNOTSUPP) {
                return None;
            }
            panic!("configure POSIX ACL: {error}");
        }
        Some(read_acl(path))
    }

    pub(super) fn read_acl(path: &Path) -> Vec<u8> {
        let file = File::open(path).unwrap();
        let mut bytes = vec![0_u8; 256];
        // SAFETY: file and writable buffer remain valid through the syscall.
        let len = unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                ATTR.as_ptr(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        assert!(len > 0, "read POSIX ACL: {}", io::Error::last_os_error());
        bytes.truncate(len as usize);
        bytes
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::Path;
    use std::process::Command;

    pub(super) fn install_acl(path: &Path) -> Option<Vec<u8>> {
        let output = Command::new("/bin/chmod")
            .args(["+a", "group:everyone allow readattr"])
            .arg(path)
            .output()
            .unwrap();
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            if error.contains("Operation not supported") {
                return None;
            }
            panic!("configure macOS ACL: {error}");
        }
        Some(read_acl(path))
    }

    pub(super) fn read_acl(path: &Path) -> Vec<u8> {
        let output = Command::new("/bin/ls")
            .arg("-lde")
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        // macOS prints metadata on the first line, followed by ordered ACEs.
        output
            .stdout
            .splitn(2, |byte| *byte == b'\n')
            .nth(1)
            .unwrap_or_default()
            .to_vec()
    }
}
