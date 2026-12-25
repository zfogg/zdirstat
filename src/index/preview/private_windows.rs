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

#[cfg(test)]
mod atomic_create;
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
        let parent = dunce::canonicalize(parent).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("canonicalize preview parent: {error}"),
            )
        })?;
        ensure_persistent_acls(&parent).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("verify preview filesystem ACLs: {error}"),
            )
        })?;
        let ancestors = parent::pin(&parent).map_err(|error| {
            io::Error::new(error.kind(), format!("pin preview parent: {error}"))
        })?;
        // An elevated user's ordinary SID is also present in its unelevated
        // token. Use the Administrators owner and restrict OWNER RIGHTS (OW)
        // to READ_CONTROL only, while allowing System and Administrators full
        // access (including creating protected nested preview directories).
        let sddl = if crate::util::elevation::is_elevated()? {
            "O:BAD:P(A;OICI;RC;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0"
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
                return Err(io::Error::new(
                    error.kind(),
                    format!("create private preview directory: {error}"),
                ));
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
        ACL,
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SE_FILE_OBJECT, SetSecurityInfo,
        },
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, IsWellKnownSid,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID,
        WinBuiltinAdministratorsSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL, WRITE_DAC,
    };

    fn fixture() -> PrivateDirectory {
        let base = default_parent().unwrap();
        PrivateDirectory::create(&base).unwrap()
    }

    // Only exercise candidate descriptors inside the disposable hosted runner's
    // already protected test parent. These are diagnostics, not production ACLs.
    fn diagnose_nested_creation(parent: &Path) {
        if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
            || std::env::var("RUNNER_ENVIRONMENT").as_deref() != Ok("github-hosted")
            || std::env::var("RUNNER_OS").as_deref() != Ok("Windows")
        {
            return;
        }
        let inherited = parent.join("diagnostic-inherited-child");
        match std::fs::create_dir(&inherited) {
            Ok(()) => {
                let name: Vec<u16> = inherited.as_os_str().encode_wide().chain(Some(0)).collect();
                let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
                let status = unsafe {
                    GetNamedSecurityInfoW(
                        name.as_ptr(),
                        SE_FILE_OBJECT,
                        OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                        &mut descriptor,
                    )
                };
                if status == 0 {
                    let mut text = ptr::null_mut();
                    let mut length = 0u32;
                    let converted = unsafe {
                        ConvertSecurityDescriptorToStringSecurityDescriptorW(
                            descriptor,
                            SDDL_REVISION_1,
                            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                            &mut text,
                            &mut length,
                        )
                    };
                    if converted != 0 {
                        let value = String::from_utf16_lossy(unsafe {
                            std::slice::from_raw_parts(text, length as usize)
                        });
                        eprintln!("nested preview ACL diagnostic inherited descriptor: {value}");
                        unsafe { LocalFree(text.cast()) };
                    } else {
                        eprintln!(
                            "nested preview ACL diagnostic inherited conversion: {}",
                            io::Error::last_os_error()
                        );
                    }
                    unsafe { LocalFree(descriptor.cast()) };
                } else {
                    eprintln!("nested preview ACL diagnostic inherited query: {status}");
                }
                match parent::pin(&inherited) {
                    Ok(guard) => {
                        eprintln!("nested preview ACL diagnostic inherited guard: accepted");
                        drop(guard);
                    }
                    Err(error) => {
                        eprintln!("nested preview ACL diagnostic inherited guard: {error}")
                    }
                }
                if let Err(error) = std::fs::remove_dir(&inherited) {
                    eprintln!("nested preview ACL diagnostic inherited cleanup: {error}");
                }
            }
            Err(error) => eprintln!("nested preview ACL diagnostic inherited creation: {error}"),
        }
        for (label, sddl) in [
            (
                "administrator owner without owner-rights deny",
                "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0",
            ),
            (
                "administrator owner with inherit-only owner-rights deny",
                "O:BAD:P(D;OICIIO;WDWO;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0",
            ),
            (
                "default owner with owner-rights deny",
                "D:P(D;OICI;WDWO;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0",
            ),
        ] {
            let sddl: Vec<u16> = sddl.encode_utf16().collect();
            let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
            let converted = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    ptr::null_mut(),
                )
            };
            if converted == 0 {
                eprintln!(
                    "nested preview ACL diagnostic {label}: descriptor conversion failed: {}",
                    io::Error::last_os_error()
                );
                continue;
            }
            let attributes = SECURITY_ATTRIBUTES {
                nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let path = parent.join(format!("diagnostic-{}", label.len()));
            let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let created = unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } != 0;
            let error = (!created).then(io::Error::last_os_error);
            unsafe {
                LocalFree(descriptor.cast());
            }
            if created {
                match std::fs::remove_dir(&path) {
                    Ok(()) => {
                        eprintln!("nested preview ACL diagnostic {label}: created and removed")
                    }
                    Err(error) => {
                        eprintln!("nested preview ACL diagnostic {label}: cleanup failed: {error}")
                    }
                }
            } else {
                eprintln!("nested preview ACL diagnostic {label}: {}", error.unwrap());
            }
        }
    }

    #[test]
    fn preview_directory_has_private_inheritable_acl_and_is_removed() {
        let parent = fixture();
        // Distinguish inability to add any child from failure to create one
        // with the explicit protected security descriptor below.
        let control = parent.path().join("ordinary-child-control");
        let guard = parent::pin(parent.path()).unwrap();
        std::fs::create_dir(&control).expect("ordinary child creation in protected parent");
        std::fs::remove_dir(&control).unwrap();
        drop(guard);
        let private = PrivateDirectory::create(parent.path()).unwrap_or_else(|error| {
            diagnose_nested_creation(parent.path());
            panic!("nested private preview creation failed: {error}")
        });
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
            assert!(sddl.contains("(A;OICI;RC;;;OW)"), "{sddl}");
        }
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
