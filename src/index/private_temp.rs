//! Private temporary storage for provisional index data.

use std::{io, path::Path};

pub(crate) struct PrivateTempDir {
    // The child must be removed before its private Windows parent.
    directory: tempfile::TempDir,
    #[cfg(windows)]
    _parent: windows::PrivateParent,
}

impl PrivateTempDir {
    pub fn new(prefix: &str) -> io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(prefix);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        #[cfg(windows)]
        {
            let parent = windows::PrivateParent::new()?;
            let directory = builder.tempdir_in(parent.path())?;
            return Ok(Self {
                directory,
                _parent: parent,
            });
        }
        #[cfg(not(windows))]
        Ok(Self {
            directory: builder.tempdir()?,
        })
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        io, mem,
        os::windows::ffi::OsStrExt,
        path::{Path, PathBuf},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::CreateDirectoryW,
    };

    pub(super) struct PrivateParent(PathBuf);
    impl PrivateParent {
        pub fn new() -> io::Result<Self> {
            let elevated = crate::util::elevation::is_elevated()?;
            let sddl = if elevated {
                "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)S:(ML;OICI;NRNW;;;HI)"
            } else {
                "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
            };
            let text: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
            let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
            // SAFETY: text is NUL-terminated and descriptor is a valid output pointer.
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    text.as_ptr(),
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
                    // SAFETY: the descriptor is allocated by the conversion call above.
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
                let mut random = [0u8; 16];
                #[allow(
                    deprecated,
                    reason = "Only the operating-system random source is used here"
                )]
                let provider = rustls::crypto::ring::default_provider();
                provider.secure_random.fill(&mut random).map_err(|_| {
                    io::Error::other("could not create private temporary directory name")
                })?;
                let path =
                    std::env::temp_dir().join(format!("zdirstat-private-{}", hex::encode(random)));
                let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
                // SAFETY: wide is NUL-terminated; attributes and descriptor remain live for the call.
                if unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) } != 0 {
                    return Ok(Self(path));
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate a private temporary directory",
            ))
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for PrivateParent {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(&self.0);
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{
        fs::OpenOptions,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_SUCCESS, LocalFree},
        Security::{
            ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, GetAclInformation, GetSecurityDescriptorControl,
            PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
        },
        Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL},
    };

    #[test]
    fn windows_preview_parent_has_protected_explicit_acl() {
        let directory = PrivateTempDir::new("preview-test-").unwrap();
        let parent = directory._parent.path();
        let handle = OpenOptions::new()
            .read(true)
            .access_mode(READ_CONTROL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(parent)
            .unwrap();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let mut dacl: *mut ACL = ptr::null_mut();
        // SAFETY: handle is open and each output pointer is valid.
        let result = unsafe {
            GetSecurityInfo(
                handle.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut dacl,
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(result, ERROR_SUCCESS);
        assert!(!dacl.is_null());
        let mut control = 0;
        let mut revision = 0;
        // SAFETY: descriptor is valid until it is freed below.
        assert_ne!(
            unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) },
            0
        );
        assert_ne!(control & SE_DACL_PROTECTED, 0);
        let mut info = ACL_SIZE_INFORMATION::default();
        // SAFETY: dacl belongs to descriptor and info is valid writable storage.
        assert_ne!(
            unsafe {
                GetAclInformation(
                    dacl,
                    (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                    std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            },
            0
        );
        assert_eq!(info.AceCount, 3);
        // SAFETY: GetSecurityInfo allocated this descriptor.
        unsafe {
            LocalFree(descriptor);
        }
    }
}
