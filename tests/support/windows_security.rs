//! Windows test helper for checking whether the process token holds a privilege.

use std::{
    io,
    mem::{offset_of, size_of},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
};

use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, LUID},
    Security::{
        GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, TOKEN_PRIVILEGES,
        TOKEN_QUERY, TokenPrivileges,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

pub fn process_has_backup_privilege() -> io::Result<bool> {
    let mut luid = LUID::default();
    // SAFETY: The privilege name is NUL terminated and luid is writable.
    if unsafe {
        LookupPrivilegeValueW(
            ptr::null(),
            windows_sys::core::w!("SeBackupPrivilege"),
            &mut luid,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut raw = ptr::null_mut();
    // SAFETY: The process pseudo-handle and token output pointer are valid.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: A successful call returns a handle owned by the caller.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut length = 0u32;
    // SAFETY: A null buffer requests the required size without writing a record.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenPrivileges,
            ptr::null_mut(),
            0,
            &mut length,
        )
    } != 0
    {
        return Err(io::Error::other("unexpected empty token privilege result"));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
        return Err(error);
    }
    let offset = offset_of!(TOKEN_PRIVILEGES, Privileges);
    if (length as usize) < offset {
        return Err(io::Error::other("invalid token privilege buffer size"));
    }
    // usize storage provides the alignment required by TOKEN_PRIVILEGES and LUID_AND_ATTRIBUTES.
    let mut buffer = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
    let mut written = 0u32;
    // SAFETY: buffer is aligned, writable for length bytes, and the token remains open.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenPrivileges,
            buffer.as_mut_ptr().cast(),
            length,
            &mut written,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if (written as usize) < offset || written > length {
        return Err(io::Error::other("invalid token privilege response length"));
    }
    // SAFETY: The response contains the fixed header, validated above.
    let count = unsafe { buffer.as_ptr().cast::<u32>().read() as usize };
    if count > (written as usize - offset) / size_of::<LUID_AND_ATTRIBUTES>() {
        return Err(io::Error::other("invalid token privilege count"));
    }
    // SAFETY: The bounded array is aligned and initialized by GetTokenInformation.
    let entries = unsafe {
        std::slice::from_raw_parts(
            buffer
                .as_ptr()
                .cast::<u8>()
                .add(offset)
                .cast::<LUID_AND_ATTRIBUTES>(),
            count,
        )
    };
    Ok(contains_privilege(entries, luid))
}

fn contains_privilege(entries: &[LUID_AND_ATTRIBUTES], luid: LUID) -> bool {
    entries
        .iter()
        .any(|item| item.Luid.LowPart == luid.LowPart && item.Luid.HighPart == luid.HighPart)
}

#[test]
fn token_privilege_matching_includes_disabled_entries() {
    let luid = LUID {
        LowPart: 42,
        HighPart: 1,
    };
    let entries = [LUID_AND_ATTRIBUTES {
        Luid: luid,
        Attributes: 0,
    }];
    assert!(contains_privilege(&entries, luid));
    assert!(!contains_privilege(
        &entries,
        LUID {
            LowPart: 42,
            HighPart: 2
        }
    ));
}

/// A deny ACL on a disposable fixture, with the original DACL retained for restoration.
pub struct DenyAcl {
    path: Vec<u16>,
    descriptor: *mut core::ffi::c_void,
    old_acl: *mut windows_sys::Win32::Security::ACL,
    restored: bool,
}

impl DenyAcl {
    pub fn apply(path: &std::path::Path, access: u32) -> io::Result<Self> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{
                Authorization::{
                    DENY_ACCESS, EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, SE_FILE_OBJECT,
                    SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
                    TRUSTEE_W,
                },
                DACL_SECURITY_INFORMATION, NO_INHERITANCE, TOKEN_USER, TokenUser,
            },
        };
        let mut token = ptr::null_mut();
        // SAFETY: The process pseudo-handle and output pointer are valid.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The successful call returned an owned token handle.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut size = 0u32;
        // SAFETY: This query requests the required size without a data buffer.
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                ptr::null_mut(),
                0,
                &mut size,
            )
        };
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error);
        }
        if (size as usize) < size_of::<TOKEN_USER>() {
            return Err(io::Error::other("invalid token user buffer size"));
        }
        let mut user = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        // SAFETY: The aligned buffer is writable for size bytes.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                user.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The successful TokenUser response contains a TOKEN_USER and its SID.
        let sid = unsafe { (*(user.as_ptr().cast::<TOKEN_USER>())).User.Sid };
        let path = path
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>();
        let mut descriptor = ptr::null_mut();
        let mut old_acl = ptr::null_mut();
        // SAFETY: path is NUL terminated and both returned pointers are writable.
        let status = unsafe {
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut old_acl,
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let mut guard = Self {
            path,
            descriptor,
            old_acl,
            restored: true,
        };
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: access,
            grfAccessMode: DENY_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: sid.cast(),
                ..Default::default()
            },
        };
        let mut new_acl = ptr::null_mut();
        // SAFETY: The SID, old ACL and entry remain live throughout the call.
        let status = unsafe { SetEntriesInAclW(1, &entry, guard.old_acl, &mut new_acl) };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // SAFETY: All pointers are valid and the newly allocated ACL remains live.
        let status = unsafe {
            SetNamedSecurityInfoW(
                guard.path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                new_acl,
                ptr::null_mut(),
            )
        };
        // SAFETY: SetEntriesInAclW allocated new_acl with LocalAlloc.
        unsafe {
            LocalFree(new_acl.cast());
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        guard.restored = false;
        Ok(guard)
    }

    pub fn restore(&mut self) -> io::Result<()> {
        use windows_sys::Win32::Security::{
            Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW},
            DACL_SECURITY_INFORMATION,
        };
        if self.restored {
            return Ok(());
        }
        // SAFETY: The original ACL is owned by the live security descriptor.
        let status = unsafe {
            SetNamedSecurityInfoW(
                self.path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                self.old_acl,
                ptr::null_mut(),
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        self.restored = true;
        Ok(())
    }
}

impl Drop for DenyAcl {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            eprintln!("failed to restore fixture DACL: {error}");
        }
        // SAFETY: GetNamedSecurityInfoW allocated this descriptor with LocalAlloc.
        unsafe {
            windows_sys::Win32::Foundation::LocalFree(self.descriptor);
        }
    }
}

#[test]
fn deny_acl_restores_fixture_after_unwind() {
    use std::{
        fs,
        panic::{AssertUnwindSafe, catch_unwind},
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("restricted");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("file"), b"data").unwrap();
    let acl = DenyAcl::apply(&directory, FILE_LIST_DIRECTORY).unwrap();
    match fs::read_dir(&directory) {
        Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
        Ok(_) => {
            eprintln!("effective token can enumerate the denied fixture; unwind test skipped");
            return;
        }
    }
    let result = catch_unwind(AssertUnwindSafe(move || {
        let _acl = acl;
        panic!("exercise ACL restoration on unwind");
    }));
    assert!(result.is_err());
    assert!(fs::read_dir(&directory).unwrap().next().unwrap().is_ok());
}

/// Configure a private, protected fixture DACL with an explicit null-SID entry.
pub fn configure_config_fixture(path: &std::path::Path) -> io::Result<()> {
    use windows_sys::Win32::{
        Foundation::{GENERIC_ALL, GENERIC_READ},
        Security::{
            Authorization::{GRANT_ACCESS, SET_ACCESS},
            NO_INHERITANCE, WinNullSid,
        },
    };
    let user = current_user_token()?;
    // SAFETY: current_user_token returns a live, aligned TOKEN_USER buffer containing its SID.
    let current_sid = unsafe {
        (*(user
            .as_ptr()
            .cast::<windows_sys::Win32::Security::TOKEN_USER>()))
        .User
        .Sid
    };
    let null_sid = well_known_sid(WinNullSid)?;
    let entries = [
        explicit_access(current_sid, GENERIC_ALL, SET_ACCESS, NO_INHERITANCE),
        explicit_access(
            null_sid.as_ptr().cast_mut().cast(),
            GENERIC_READ,
            GRANT_ACCESS,
            NO_INHERITANCE,
        ),
    ];
    set_fixture_acl(path, &entries, false, true)
}

/// Grant LocalService read and execute on a disposable service fixture and its children.
pub fn grant_local_service_fixture(path: &std::path::Path) -> io::Result<()> {
    use windows_sys::Win32::{
        Foundation::{GENERIC_EXECUTE, GENERIC_READ},
        Security::{
            Authorization::GRANT_ACCESS, CONTAINER_INHERIT_ACE, OBJECT_INHERIT_ACE,
            WinLocalServiceSid,
        },
    };
    let sid = well_known_sid(WinLocalServiceSid)?;
    let entry = explicit_access(
        sid.as_ptr().cast_mut().cast(),
        GENERIC_READ | GENERIC_EXECUTE,
        GRANT_ACCESS,
        CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE,
    );
    set_fixture_acl(path, &[entry], true, false)
}

fn current_user_token() -> io::Result<Vec<usize>> {
    use windows_sys::Win32::Security::{TOKEN_USER, TokenUser};
    let mut raw = ptr::null_mut();
    // SAFETY: The process pseudo-handle and output pointer are valid.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: A successful call returns an owned token handle.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut size = 0;
    // SAFETY: The null buffer requests the size required for TokenUser.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut size,
        )
    };
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
        return Err(error);
    }
    if (size as usize) < size_of::<TOKEN_USER>() {
        return Err(io::Error::other("invalid token user buffer size"));
    }
    let mut user = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: user is aligned and writable for size bytes.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(user)
}

fn well_known_sid(
    kind: windows_sys::Win32::Security::WELL_KNOWN_SID_TYPE,
) -> io::Result<Vec<usize>> {
    use windows_sys::Win32::Security::CreateWellKnownSid;
    let mut size = 0;
    // SAFETY: A null SID buffer requests the required size.
    unsafe { CreateWellKnownSid(kind, ptr::null_mut(), ptr::null_mut(), &mut size) };
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
        return Err(error);
    }
    let mut sid = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: sid is aligned and writable for size bytes.
    if unsafe { CreateWellKnownSid(kind, ptr::null_mut(), sid.as_mut_ptr().cast(), &mut size) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(sid)
}

fn explicit_access(
    sid: windows_sys::Win32::Security::PSID,
    rights: u32,
    mode: windows_sys::Win32::Security::Authorization::ACCESS_MODE,
    inheritance: u32,
) -> windows_sys::Win32::Security::Authorization::EXPLICIT_ACCESS_W {
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    EXPLICIT_ACCESS_W {
        grfAccessPermissions: rights,
        grfAccessMode: mode,
        grfInheritance: inheritance,
        Trustee: TRUSTEE_W {
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: sid.cast(),
            ..Default::default()
        },
    }
}

fn set_fixture_acl(
    path: &std::path::Path,
    entries: &[windows_sys::Win32::Security::Authorization::EXPLICIT_ACCESS_W],
    merge: bool,
    protect: bool,
) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                GetNamedSecurityInfoW, SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW,
            },
            DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        },
    };
    let path = path
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    let mut descriptor = ptr::null_mut();
    let mut old_acl = ptr::null_mut();
    if merge {
        // SAFETY: The name is NUL-terminated and the output pointers are valid.
        let status = unsafe {
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut old_acl,
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    }
    let mut new_acl = ptr::null_mut();
    // SAFETY: entries, the SIDs they refer to, and the optional old descriptor remain live.
    let status = unsafe {
        SetEntriesInAclW(
            entries.len() as u32,
            entries.as_ptr(),
            old_acl,
            &mut new_acl,
        )
    };
    if status != 0 {
        if !descriptor.is_null() {
            unsafe {
                LocalFree(descriptor);
            }
        }
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let flags = DACL_SECURITY_INFORMATION
        | if protect {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            0
        };
    // SAFETY: path and new_acl remain live for the duration of the call.
    let status = unsafe {
        SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            flags,
            ptr::null_mut(),
            ptr::null_mut(),
            new_acl,
            ptr::null_mut(),
        )
    };
    // SAFETY: Both non-null pointers were allocated by the Windows LocalAlloc APIs.
    unsafe {
        LocalFree(new_acl.cast());
        if !descriptor.is_null() {
            LocalFree(descriptor);
        }
    }
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

#[test]
fn local_service_fixture_grant_is_inheritable_and_keeps_current_access() {
    use std::{fs, os::windows::ffi::OsStrExt};
    use windows_sys::Win32::{
        Foundation::{GENERIC_EXECUTE, GENERIC_READ, LocalFree},
        Security::{
            Authorization::{
                GRANT_ACCESS, GetExplicitEntriesFromAclW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
                TRUSTEE_IS_SID,
            },
            CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, OBJECT_INHERIT_ACE,
            WinLocalServiceSid,
        },
        Storage::FileSystem::{FILE_GENERIC_EXECUTE, FILE_GENERIC_READ},
    };
    let temp = tempfile::tempdir().unwrap();
    grant_local_service_fixture(temp.path()).unwrap();
    fs::read_dir(temp.path()).unwrap();
    let path = temp
        .path()
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    let sid = well_known_sid(WinLocalServiceSid).unwrap();
    let mut descriptor = ptr::null_mut();
    let mut acl = ptr::null_mut();
    // SAFETY: The path is NUL-terminated and output pointers are valid.
    let status = unsafe {
        GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    assert_eq!(status, 0);
    let mut count = 0;
    let mut entries = ptr::null_mut();
    // SAFETY: The ACL belongs to the descriptor, which remains live.
    let status = unsafe { GetExplicitEntriesFromAclW(acl, &mut count, &mut entries) };
    assert_eq!(status, 0);
    assert!(count > 0 && !entries.is_null());
    // SAFETY: The API returned count initialized entries in its allocation.
    let found = unsafe { std::slice::from_raw_parts(entries, count as usize) }.iter().any(|entry| {
        entry.Trustee.TrusteeForm == TRUSTEE_IS_SID
            && entry.grfAccessMode == GRANT_ACCESS
            && entry.grfInheritance & (CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE) == (CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE)
            && (entry.grfAccessPermissions & (GENERIC_READ | GENERIC_EXECUTE) == (GENERIC_READ | GENERIC_EXECUTE)
                || entry.grfAccessPermissions & (FILE_GENERIC_READ | FILE_GENERIC_EXECUTE) == (FILE_GENERIC_READ | FILE_GENERIC_EXECUTE))
            // SAFETY: A SID trustee holds a valid SID pointer and sid is a valid well-known SID.
            && unsafe { EqualSid(entry.Trustee.ptstrName.cast(), sid.as_ptr().cast_mut().cast()) != 0 }
    });
    // SAFETY: The API allocated both pointers with LocalAlloc.
    unsafe {
        LocalFree(entries.cast());
        LocalFree(descriptor);
    }
    assert!(found, "LocalService must have an inheritable grant");
}
