//! Pin and validate the parent chain before creating a privileged preview.

use std::{
    fs::{File, OpenOptions},
    io, mem,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
    ptr,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_NO_TOKEN, ERROR_SUCCESS, HANDLE, LocalFree},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
        Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT},
        CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetTokenInformation,
        INHERIT_ONLY_ACE, IsValidAcl, IsValidSid, IsWellKnownSid, OBJECT_INHERIT_ACE,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
        WinBuiltinAdministratorsSid, WinCreatorOwnerRightsSid, WinLocalSystemSid,
    },
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, READ_CONTROL,
    },
    System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken},
};

// Delete, delete-child, write owner/DACL/attributes/data, generic write/all.
const REPLACE_RIGHTS: u32 = 0x500d_0142;

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns a token handle returned by Windows.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

struct Descriptor(PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo allocated this security descriptor.
        unsafe {
            LocalFree(self.0.cast());
        }
    }
}

struct LocalSid(PSID);
impl Drop for LocalSid {
    fn drop(&mut self) {
        // SAFETY: ConvertStringSidToSidW allocated this SID.
        unsafe {
            LocalFree(self.0.cast());
        }
    }
}

struct Identity {
    user: Vec<usize>,
    installer: LocalSid,
    trust_user: bool,
}

impl Identity {
    fn is_user(&self, sid: PSID) -> bool {
        if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
            return false;
        }
        // SAFETY: user is the live, aligned TokenUser response and sid is valid.
        let current = unsafe { (*(self.user.as_ptr().cast::<TOKEN_USER>())).User.Sid };
        unsafe { EqualSid(sid, current) != 0 }
    }

    fn current() -> io::Result<Self> {
        let mut token = ptr::null_mut();
        // SAFETY: pseudo-handles are valid and token is an output pointer.
        // Prefer the effective thread token when impersonating.
        if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NO_TOKEN as i32) {
                return Err(error);
            }
            // SAFETY: the process pseudo-handle and output pointer are valid.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let token = Handle(token);
        let mut size = 0;
        // SAFETY: this call queries the required buffer size.
        unsafe {
            GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut size);
        }
        if size < mem::size_of::<TOKEN_USER>() as u32 || size > 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid preview identity",
            ));
        }
        let mut user = vec![0usize; (size as usize).div_ceil(mem::size_of::<usize>())];
        // SAFETY: user is aligned and has at least the requested byte length.
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                user.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let sid: Vec<u16> = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464\0"
            .encode_utf16()
            .collect();
        let mut installer = ptr::null_mut();
        // SAFETY: the input is NUL-terminated and installer is writable.
        if unsafe { ConvertStringSidToSidW(sid.as_ptr(), &mut installer) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            user,
            installer: LocalSid(installer),
            // An elevated UAC token and its unelevated counterpart share the
            // same user SID. That SID alone is not an elevated trust boundary.
            trust_user: !crate::util::elevation::is_elevated()?,
        })
    }

    fn trusted(&self, sid: PSID, owner_rights: bool) -> bool {
        // SAFETY: caller supplies a bounded SID from the Windows descriptor.
        if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
            return false;
        }
        // SAFETY: user contains the aligned, live TokenUser response.
        let current = unsafe { (*(self.user.as_ptr().cast::<TOKEN_USER>())).User.Sid };
        // SAFETY: each SID is valid and remains alive for these comparisons.
        unsafe {
            (self.trust_user && EqualSid(sid, current) != 0)
                || EqualSid(sid, self.installer.0) != 0
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
                || (owner_rights && IsWellKnownSid(sid, WinCreatorOwnerRightsSid) != 0)
        }
    }
}

/// Holds ancestor handles without delete sharing until the preview is removed.
pub(super) fn pin(parent: &Path) -> io::Result<Vec<File>> {
    let identity = Identity::current()?;
    let ancestors: Vec<_> = parent.ancestors().collect();
    let mut handles = Vec::with_capacity(ancestors.len());
    for path in ancestors.into_iter().rev() {
        let file = OpenOptions::new()
            // Metadata-only opens do not participate in Windows sharing
            // checks. Traversal access makes omitting delete sharing protect
            // this directory against rename while the handle is held.
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|error| parent_error(path, error))?;
        let meta = file.metadata().map_err(|error| parent_error(path, error))?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("preview parent {} contains a reparse point", path.display()),
            ));
        }
        check_acl(&file, &identity).map_err(|error| parent_error(path, error))?;
        handles.push(file);
    }
    Ok(handles)
}

fn parent_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("preview parent {}: {error}", path.display()),
    )
}

fn check_acl(file: &File, identity: &Identity) -> io::Result<()> {
    let mut owner: PSID = ptr::null_mut();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: file is open and all output pointers are writable.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _descriptor = Descriptor(descriptor);
    // SAFETY: dacl is part of the descriptor retained above when non-null.
    if dacl.is_null() || unsafe { IsValidAcl(dacl) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "preview parent has an untrusted owner or ACL",
        ));
    }
    if !identity.trusted(owner, false) && !(identity.is_user(owner) && private_acl(dacl)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "preview parent has an untrusted owner or ACL",
        ));
    }
    // SAFETY: the ACL has been validated and remains owned by descriptor.
    let count = unsafe { (*dacl).AceCount };
    for number in 0..u32::from(count) {
        let mut raw = ptr::null_mut();
        // SAFETY: number is within the validated ACL and raw is writable.
        if unsafe { GetAce(dacl, number, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetAce returned an aligned entry in the validated ACL.
        let header = unsafe { &*(raw.cast::<ACE_HEADER>()) };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        match header.AceType {
            // Standard, object, callback, and callback-object deny ACEs
            // cannot grant a principal replacement rights.
            1 | 6 | 10 | 12 => continue,
            0 => {
                let sid_offset = mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
                let ace_size = usize::from(header.AceSize);
                if ace_size < sid_offset + 8 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid preview parent ACE",
                    ));
                }
                // SAFETY: the ACE size was checked before casting.
                let ace = unsafe { &*(raw.cast::<ACCESS_ALLOWED_ACE>()) };
                let sid = ptr::addr_of!(ace.SidStart).cast_mut().cast();
                // The SID has an eight-byte header followed by 32-bit
                // subauthorities. Check its declared length before passing
                // the pointer to any Windows SID routine.
                // SAFETY: the minimum SID header fits within this ACE.
                let count = unsafe { *ptr::addr_of!(ace.SidStart).cast::<u8>().add(1) } as usize;
                if count > 15 || sid_offset + 8 + count * 4 > ace_size {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid preview parent SID",
                    ));
                }
                if ace.Mask & REPLACE_RIGHTS != 0 && !identity.trusted(sid, true) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "preview parent grants replacement rights to another principal",
                    ));
                }
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsupported preview parent ACE",
                ));
            }
        }
    }
    Ok(())
}

/// Only this exact, inheritable ACL is suitable for creating a child without
/// an explicit security descriptor. In particular, an ordinary account that
/// becomes owner must not retain the implicit right to change the ACL.
fn private_acl(dacl: *mut ACL) -> bool {
    // SAFETY: callers supply a live ACL returned and validated by Windows.
    if dacl.is_null() || unsafe { IsValidAcl(dacl) } == 0 || unsafe { (*dacl).AceCount } != 3 {
        return false;
    }
    let mut owner_deny = false;
    let mut system_allow = false;
    let mut admin_allow = false;
    for number in 0..3 {
        let mut raw = ptr::null_mut();
        // SAFETY: number is inside the validated ACL and raw is writable.
        if unsafe { GetAce(dacl, number, &mut raw) } == 0 {
            return false;
        }
        // SAFETY: GetAce returned an entry within the validated ACL.
        let header = unsafe { &*raw.cast::<ACE_HEADER>() };
        let flags = u32::from(header.AceFlags);
        // 0x10 is INHERITED_ACE; no other flags are safe for this contract.
        if flags & (OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE)
            != OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
            || flags & !(OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE | 0x10) != 0
        {
            return false;
        }
        let sid_offset = mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
        let size = usize::from(header.AceSize);
        if size < sid_offset + 8 {
            return false;
        }
        // SAFETY: both standard allow and deny ACEs have this checked layout.
        let ace = unsafe { &*raw.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = ptr::addr_of!(ace.SidStart).cast_mut().cast();
        // SAFETY: the minimum SID header is contained in the checked ACE.
        let count = unsafe { *ptr::addr_of!(ace.SidStart).cast::<u8>().add(1) } as usize;
        if count > 15 || sid_offset + 8 + count * 4 > size || unsafe { IsValidSid(sid) } == 0 {
            return false;
        }
        if number == 0
            && header.AceType == 1
            && unsafe { IsWellKnownSid(sid, WinCreatorOwnerRightsSid) } != 0
        {
            // WRITE_DAC and WRITE_OWNER, in addition to suppressing the
            // owner's implicit WRITE_DAC through the Owner Rights SID.
            owner_deny = ace.Mask & 0x000c_0000 == 0x000c_0000;
        } else if header.AceType == 0 && ace.Mask & 0x001f_01ff == 0x001f_01ff {
            if unsafe { IsWellKnownSid(sid, WinLocalSystemSid) } != 0 && !system_allow {
                system_allow = true;
            } else if unsafe { IsWellKnownSid(sid, WinBuiltinAdministratorsSid) } != 0
                && !admin_allow
            {
                admin_allow = true;
            } else {
                return false;
            }
        } else {
            return false;
        }
    }
    owner_deny && system_allow && admin_allow
}

pub(super) fn private_inheritance(file: &File) -> io::Result<bool> {
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: file is open and both outputs are writable.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _descriptor = Descriptor(descriptor);
    Ok(private_acl(dacl))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricted_owner_cannot_access_inherited_private_acl() {
        use windows_sys::Win32::Security::{
            AccessCheck,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx, GENERIC_MAPPING,
            LUA_TOKEN, PRIVILEGE_SET, SecurityImpersonation, TOKEN_DUPLICATE, TokenImpersonation,
        };

        if !crate::util::elevation::is_elevated().unwrap() {
            return;
        }
        let identity = Identity::current().unwrap();
        // SAFETY: identity owns a live TokenUser response.
        let user = unsafe { (*(identity.user.as_ptr().cast::<TOKEN_USER>())).User.Sid };
        if unsafe { IsWellKnownSid(user, WinLocalSystemSid) } != 0 {
            return;
        }
        let mut text = ptr::null_mut();
        assert_ne!(unsafe { ConvertSidToStringSidW(user, &mut text) }, 0);
        let length = (0..256)
            .find(|offset| unsafe { *text.add(*offset) } == 0)
            .expect("bounded SID string");
        let user = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) });
        unsafe { LocalFree(text.cast()) };

        let mut primary = ptr::null_mut();
        assert_ne!(
            unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_DUPLICATE | TOKEN_QUERY,
                    &mut primary,
                )
            },
            0
        );
        let primary = Handle(primary);
        let mut restricted = ptr::null_mut();
        assert_ne!(
            unsafe {
                CreateRestrictedToken(
                    primary.0,
                    LUA_TOKEN | DISABLE_MAX_PRIVILEGE,
                    0,
                    ptr::null(),
                    0,
                    ptr::null(),
                    0,
                    ptr::null(),
                    &mut restricted,
                )
            },
            0
        );
        let restricted = Handle(restricted);
        let mut token = ptr::null_mut();
        assert_ne!(
            unsafe {
                DuplicateTokenEx(
                    restricted.0,
                    TOKEN_QUERY,
                    ptr::null(),
                    SecurityImpersonation,
                    TokenImpersonation,
                    &mut token,
                )
            },
            0
        );
        let token = Handle(token);
        let mapping = GENERIC_MAPPING {
            GenericRead: 0,
            GenericWrite: 0,
            GenericExecute: 0,
            GenericAll: 0,
        };
        let can_access = |dacl: &str, desired: u32| {
            let sddl: Vec<u16> = format!("O:{user}G:SY{dacl}\0").encode_utf16().collect();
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
            let descriptor = Descriptor(descriptor);
            let mut privileges = [0usize; 128];
            let mut size = (privileges.len() * mem::size_of::<usize>()) as u32;
            let mut granted = 0;
            let mut allowed = 0;
            assert_ne!(
                unsafe {
                    AccessCheck(
                        descriptor.0,
                        token.0,
                        desired,
                        &mapping,
                        privileges.as_mut_ptr().cast::<PRIVILEGE_SET>(),
                        &mut size,
                        &mut granted,
                        &mut allowed,
                    )
                },
                0
            );
            allowed != 0
        };
        // Prove this token is the owner, but does not retain administrator grants.
        assert!(can_access("D:P(A;;FA;;;BA)", 0x0004_0000));
        assert!(!can_access("D:P(A;;FA;;;BA)", 0x0000_0001));
        let private = "D:P(D;OICI;WDWO;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
        for desired in [
            0x0000_0001,
            0x0000_0002,
            0x0001_0000,
            0x0002_0000,
            0x0004_0000,
            0x0008_0000,
        ] {
            assert!(
                !can_access(private, desired),
                "restricted owner has {desired:#x}"
            );
        }
    }

    #[test]
    fn inherited_private_acl_rejects_untrusted_access_and_weak_owner_denial() {
        use windows_sys::Win32::Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            GetSecurityDescriptorDacl,
        };
        let check = |sddl: &str| {
            let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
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
            let descriptor = Descriptor(descriptor);
            let mut present = 0;
            let mut defaulted = 0;
            let mut dacl: *mut ACL = ptr::null_mut();
            assert_ne!(
                unsafe {
                    GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted)
                },
                0
            );
            assert_ne!(present, 0);
            private_acl(dacl)
        };
        assert!(check(
            "D:P(D;OICI;WDWO;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        ));
        assert!(!check(
            "D:P(D;OICI;WD;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        ));
        assert!(!check(
            "D:P(D;OICI;WDWO;;;OW)(A;OICI;FA;;;SY)(A;OICI;FR;;;WD)"
        ));
        assert!(!check(
            "D:P(D;OICINP;WDWO;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        ));
        assert!(!check("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"));
    }

    #[test]
    fn parent_error_identifies_the_failing_component_and_preserves_kind() {
        let path = Path::new(r"C:\preview-parent");
        let error = parent_error(
            path,
            io::Error::new(io::ErrorKind::PermissionDenied, "untrusted owner"),
        );
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains(&path.display().to_string()));
        assert!(error.to_string().contains("untrusted owner"));
    }

    #[test]
    fn elevated_policy_does_not_trust_the_ordinary_user_sid() {
        let mut identity = Identity::current().unwrap();
        // SAFETY: the token buffer remains alive and contains TOKEN_USER.
        let user = unsafe { (*(identity.user.as_ptr().cast::<TOKEN_USER>())).User.Sid };
        if unsafe { IsWellKnownSid(user, WinLocalSystemSid) } != 0
            || unsafe { IsWellKnownSid(user, WinBuiltinAdministratorsSid) } != 0
            || unsafe { EqualSid(user, identity.installer.0) } != 0
        {
            return;
        }
        identity.trust_user = true;
        assert!(identity.trusted(user, false));
        identity.trust_user = false;
        assert!(!identity.trusted(user, false));
    }
}
