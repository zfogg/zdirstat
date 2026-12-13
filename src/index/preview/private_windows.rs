//! Create the preview's parent with a private ACL at creation time.

use std::{
    io, mem,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr,
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{CreateDirectoryW, GetVolumeInformationW, GetVolumePathNameW},
};

pub(super) struct PrivateDirectory(PathBuf);

impl PrivateDirectory {
    pub(super) fn path(&self) -> &Path {
        &self.0
    }

    pub(super) fn create(parent: &Path) -> io::Result<Self> {
        let parent = dunce::canonicalize(parent)?;
        ensure_persistent_acls(&parent)?;
        // Owner, LocalSystem and administrators may access the directory and
        // its descendants. Do not inherit potentially permissive parent ACLs.
        let sddl: Vec<u16> = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0"
            .encode_utf16()
            .collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: sddl is NUL terminated and descriptor is an out pointer.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        struct Descriptor(PSECURITY_DESCRIPTOR);
        impl Drop for Descriptor {
            fn drop(&mut self) {
                // SAFETY: the descriptor came from the Windows conversion API.
                unsafe {
                    LocalFree(self.0.cast());
                }
            }
        }
        let descriptor = Descriptor(descriptor);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        for _ in 0..16 {
            let mut nonce = [0u8; 16];
            #[allow(
                deprecated,
                reason = "Use the same operating-system entropy provider as the API"
            )]
            let random = rustls::crypto::ring::default_provider().secure_random;
            random.fill(&mut nonce).map_err(|_| {
                io::Error::other("could not generate a private preview directory name")
            })?;
            let path = parent.join(format!(".zdirstat-preview-{}", hex::encode(nonce)));
            let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: name and attributes remain valid throughout the call.
            if unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } != 0 {
                return Ok(Self(path));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a private preview directory",
        ))
    }
}

fn ensure_persistent_acls(parent: &Path) -> io::Result<()> {
    // FILE_PERSISTENT_ACLS from the Windows filesystem feature flags.
    const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;
    let path: Vec<u16> = parent.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut volume = vec![0u16; 32_768];
    // SAFETY: both buffers are valid and the output size is expressed in u16s.
    if unsafe { GetVolumePathNameW(path.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut flags = 0u32;
    // SAFETY: volume is NUL terminated by GetVolumePathNameW; unused outputs are null.
    if unsafe {
        GetVolumeInformationW(
            volume.as_ptr(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut flags,
            ptr::null_mut(),
            0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if flags & FILE_PERSISTENT_ACLS == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "preview storage requires a filesystem with persistent access controls",
        ));
    }
    Ok(())
}

impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION,
    };

    #[test]
    fn preview_directory_has_private_inheritable_acl_and_is_removed() {
        let parent = tempfile::tempdir().unwrap();
        let private = PrivateDirectory::create(parent.path()).unwrap();
        let path = private.path().to_owned();
        let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: name is NUL terminated, unused outputs are null, and descriptor is writable.
        let status = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(status, 0);
        let mut text = ptr::null_mut();
        let mut length = 0u32;
        // SAFETY: descriptor is returned by Windows and the output pointers are writable.
        let converted = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                &mut length,
            )
        };
        assert_ne!(converted, 0);
        // SAFETY: Windows returned a string containing length UTF-16 units.
        let sddl =
            String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length as usize) });
        // SAFETY: both allocations were returned by Windows security APIs.
        unsafe {
            LocalFree(text.cast());
            LocalFree(descriptor.cast());
        }
        assert!(sddl.starts_with("D:P"), "{sddl}");
        assert_eq!(sddl.matches("OICI").count(), 3, "{sddl}");
        for sid in ["OW", "SY", "BA"] {
            assert!(sddl.contains(&format!(";;;{sid})")), "{sddl}");
        }
        for sid in ["WD", "AU", "BU"] {
            assert!(!sddl.contains(&format!(";;;{sid})")), "{sddl}");
        }
        std::fs::write(path.join("probe"), b"owned").unwrap();
        std::fs::remove_file(path.join("probe")).unwrap();
        drop(private);
        assert!(!path.exists());
    }
}
