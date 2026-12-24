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

mod parent;

pub(super) fn default_parent() -> io::Result<PathBuf> {
    if crate::util::elevation::is_elevated()? {
        let windows = std::env::var_os("WINDIR").ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "Windows directory is unavailable")
        })?;
        Ok(PathBuf::from(windows).join(r"System32\config\systemprofile\AppData\Local"))
    } else {
        Ok(std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir))
    }
}

pub(super) struct PrivateDirectory {
    path: PathBuf,
    _ancestors: Vec<std::fs::File>,
}

impl PrivateDirectory {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn create(parent: &Path) -> io::Result<Self> {
        let parent =
            dunce::canonicalize(parent).map_err(|error| stage_error("resolve parent", error))?;
        ensure_persistent_acls(&parent)
            .map_err(|error| stage_error("check filesystem ACL support", error))?;
        let ancestors =
            parent::pin(&parent).map_err(|error| stage_error("validate parent", error))?;
        // An elevated user's ordinary SID is also present in its unelevated
        // token. The directory itself has the trusted Administrators owner;
        // deny implicit owner ACL changes on descendants, which may instead
        // be owned by that ordinary SID. The deny is inherit-only so it does
        // not obstruct creation of another protected directory here.
        let sddl = if crate::util::elevation::is_elevated()? {
            "O:BAD:P(D;OICIIO;WDWO;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0"
        } else {
            "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0"
        };
        let sddl: Vec<u16> = sddl.encode_utf16().collect();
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
                return Ok(Self {
                    path,
                    _ancestors: ancestors,
                });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(stage_error("create private directory", error));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a private preview directory",
        ))
    }
}

fn stage_error(stage: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{stage}: {error}"))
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
        let _ = std::fs::remove_dir(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::OpenOptions,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Security::{
        ACCESS_DENIED_ACE, ACE_HEADER, ACL,
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SE_FILE_OBJECT, SetSecurityInfo,
        },
        DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorDacl, IsWellKnownSid,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID,
        WinBuiltinAdministratorsSid, WinCreatorOwnerRightsSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL, WRITE_DAC,
    };

    fn fixture() -> PrivateDirectory {
        let base = default_parent().unwrap();
        // A TempDir created by an elevated runner is owned by its ordinary
        // user SID. That SID must not be trusted for privileged previews.
        // Create the fixture with the same protected owner and ACL as the
        // production preview parent instead.
        PrivateDirectory::create(&base).unwrap()
    }

    #[test]
    fn preview_directory_has_private_inheritable_acl_and_is_removed() {
        let parent = fixture();
        let probe = parent.path().join("inherited-acl-probe");
        let inherited = std::fs::create_dir(&probe);
        eprintln!("nested preview inherited-ACL creation: {inherited:?}");
        if inherited.is_ok() {
            let validation = parent::pin(&probe);
            eprintln!(
                "nested preview inherited-ACL validation: {:?}",
                validation.as_ref().map(|_| ())
            );
            drop(validation);
            std::fs::remove_dir(&probe).unwrap();
        }
        let private = PrivateDirectory::create(parent.path()).unwrap();
        let path = private.path().to_owned();
        let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let mut owner: PSID = ptr::null_mut();
        // SAFETY: name is NUL terminated, unused outputs are null, and descriptor is writable.
        let status = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(status, 0);
        if crate::util::elevation::is_elevated().unwrap() {
            assert_ne!(
                unsafe { IsWellKnownSid(owner, WinBuiltinAdministratorsSid) },
                0
            );
        }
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
        if crate::util::elevation::is_elevated().unwrap() {
            assert!(sddl.contains("(D;OICIIO;"), "{sddl}");
        }
        assert_eq!(sddl.matches("OICI").count(), 3, "{sddl}");
        for sid in ["OW", "SY", "BA"] {
            assert!(sddl.contains(&format!(";;;{sid})")), "{sddl}");
        }
        for sid in ["WD", "AU", "BU"] {
            assert!(!sddl.contains(&format!(";;;{sid})")), "{sddl}");
        }
        let file_path = path.join("probe");
        std::fs::write(&file_path, b"owned").unwrap();
        if crate::util::elevation::is_elevated().unwrap() {
            let name: Vec<u16> = file_path.as_os_str().encode_wide().chain(Some(0)).collect();
            let mut child_descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
            let status = unsafe {
                GetNamedSecurityInfoW(
                    name.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut child_descriptor,
                )
            };
            assert_eq!(status, 0);
            let mut present = 0;
            let mut defaulted = 0;
            let mut child_dacl: *mut ACL = ptr::null_mut();
            // SAFETY: child_descriptor is live and the output pointers are writable.
            assert_ne!(
                unsafe {
                    GetSecurityDescriptorDacl(
                        child_descriptor,
                        &mut present,
                        &mut child_dacl,
                        &mut defaulted,
                    )
                },
                0
            );
            assert_ne!(present, 0);
            assert!(!child_dacl.is_null());
            // SAFETY: child_dacl is owned by child_descriptor and remains live.
            let count = unsafe { (*child_dacl).AceCount };
            let mut denied_owner_rights = false;
            for number in 0..u32::from(count) {
                let mut raw = ptr::null_mut();
                // SAFETY: number is within the returned ACL and raw is writable.
                assert_ne!(unsafe { GetAce(child_dacl, number, &mut raw) }, 0);
                // SAFETY: GetAce returned an entry in the live ACL.
                let header = unsafe { &*(raw.cast::<ACE_HEADER>()) };
                if header.AceType == 1 {
                    // SAFETY: type 1 is ACCESS_DENIED_ACE and its SID begins at SidStart.
                    let ace = unsafe { &*(raw.cast::<ACCESS_DENIED_ACE>()) };
                    let sid = ptr::addr_of!(ace.SidStart).cast_mut().cast();
                    if unsafe { IsWellKnownSid(sid, WinCreatorOwnerRightsSid) } != 0
                        && ace.Mask & 0x000c_0000 == 0x000c_0000
                    {
                        denied_owner_rights = true;
                    }
                }
            }
            assert!(
                denied_owner_rights,
                "descendant must deny WRITE_DAC and WRITE_OWNER to its owner"
            );
            let mut child_text = ptr::null_mut();
            let mut child_length = 0;
            let converted = unsafe {
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    child_descriptor,
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut child_text,
                    &mut child_length,
                )
            };
            assert_ne!(converted, 0);
            let child_sddl = String::from_utf16_lossy(unsafe {
                std::slice::from_raw_parts(child_text, child_length as usize)
            });
            unsafe {
                LocalFree(child_text.cast());
                LocalFree(child_descriptor.cast());
            }
            assert!(child_sddl.contains(";;;OW)"), "{child_sddl}");
            assert!(child_sddl.contains("(D;"), "{child_sddl}");
        }
        std::fs::remove_file(file_path).unwrap();
        drop(private);
        assert!(!path.exists());
    }

    #[test]
    fn parent_guard_rejects_untrusted_delete_child_grant() {
        let fixture = fixture();
        let file = OpenOptions::new()
            .access_mode(READ_CONTROL | WRITE_DAC)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(fixture.path())
            .unwrap();
        let sddl: Vec<u16> = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)(A;;0x00000040;;;WD)\0"
            .encode_utf16()
            .collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        assert_ne!(
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    ptr::null_mut(),
                )
            },
            0
        );
        let mut present = 0;
        let mut defaulted = 0;
        let mut dacl: *mut ACL = ptr::null_mut();
        assert_ne!(
            unsafe {
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted)
            },
            0
        );
        assert_ne!(present, 0);
        let status = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                dacl,
                ptr::null(),
            )
        };
        unsafe {
            LocalFree(descriptor.cast());
        }
        assert_eq!(status, 0);
        drop(file);
        assert_eq!(
            parent::pin(fixture.path()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn parent_guard_prevents_rename_until_released() {
        let fixture = fixture();
        let original = fixture.path().to_owned();
        let moved = original.with_extension("moved");
        let guard = parent::pin(&original).unwrap();
        assert!(std::fs::rename(&original, &moved).is_err());
        drop(guard);
        std::fs::rename(&original, &moved).unwrap();
        std::fs::rename(&moved, &original).unwrap();
    }
}
