//! Validate privileged paths without spawning a shell during service startup.
use std::{
    ffi::c_void,
    fs, io,
    mem::size_of,
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    ptr,
};

use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        Authorization::{ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT},
        DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, INHERIT_ONLY_ACE, IsValidSid,
        OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PSID,
    },
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
};

const TRUSTED: [&str; 3] = [
    "S-1-5-18",                                                       // LocalSystem
    "S-1-5-32-544",                                                   // Administrators
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464", // TrustedInstaller
];
// Same write/replacement masks as the Windows installer ACL preflight.
const TARGET_WRITE: u32 = 1_343_029_590;
const ANCESTOR_REPLACE: u32 = 269_287_488;

struct LocalAllocation(*mut c_void);
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer was allocated by a Windows security API.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = ptr::null_mut();
    // SAFETY: callers supply a SID returned by the Windows ACL APIs.
    if sid.is_null()
        || unsafe { IsValidSid(sid) } == 0
        || unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let allocation = LocalAllocation(text.cast());
    let mut len = 0usize;
    // SID strings returned by Windows are NUL terminated and bounded.
    unsafe {
        while *text.add(len) != 0 {
            len += 1;
        }
    }
    // SAFETY: the returned allocation contains len initialized UTF-16 units.
    let result = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    drop(allocation);
    Ok(result)
}

fn inspect(path: &Path, target: bool) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("privileged path {} is a reparse point", path.display()),
        ));
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut owner: PSID = ptr::null_mut();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: all output pointers are valid, and wide is NUL terminated.
    let error = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    let _descriptor = LocalAllocation(descriptor);
    let owner = sid_string(owner)?;
    if !TRUSTED.contains(&owner.as_str()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "privileged path {} has untrusted owner {owner}",
                path.display()
            ),
        ));
    }
    if dacl.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "privileged path {} has an unrestricted DACL",
                path.display()
            ),
        ));
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: dacl belongs to the live security descriptor; info is writable.
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    for index in 0..info.AceCount {
        let mut raw: *mut c_void = ptr::null_mut();
        // SAFETY: index is within the count returned by GetAclInformation.
        if unsafe { GetAce(dacl, index, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetAce returned a valid ACE header inside the ACL.
        let header = unsafe { &*raw.cast::<ACE_HEADER>() };
        if header.AceType == 1 {
            continue;
        } // Explicit deny grants no access.
        if header.AceType != 0 || usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("unsupported ACE on privileged path {}", path.display()),
            ));
        }
        let inherit_only = u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0;
        if !target && inherit_only {
            continue;
        }
        if target && inherit_only && u32::from(header.AceFlags) & OBJECT_INHERIT_ACE == 0 {
            continue;
        }
        // SAFETY: this is a validated ACCESS_ALLOWED_ACE and its SID begins at SidStart.
        let ace = unsafe { &*raw.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = sid_string((&ace.SidStart as *const u32).cast_mut().cast())?;
        if TRUSTED.contains(&sid.as_str()) || (sid == "S-1-3-0" && inherit_only) {
            continue;
        }
        if ace.Mask
            & (if target {
                TARGET_WRITE
            } else {
                ANCESTOR_REPLACE
            })
            != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "privileged path {} grants write or replacement access to {sid}",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Require a trusted owner and DACL on the directory and its ancestors.
pub fn validate_privileged_directory(directory: &Path) -> io::Result<()> {
    if !directory.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "privileged path must be absolute",
        ));
    }
    let ancestors: Vec<_> = directory.ancestors().collect();
    for path in ancestors.into_iter().rev() {
        inspect(path, path == directory)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_protected_system_path_and_rejects_user_temp() {
        let program_files = std::env::var_os("ProgramFiles").unwrap();
        validate_privileged_directory(Path::new(&program_files)).unwrap();
        assert!(validate_privileged_directory(&std::env::temp_dir()).is_err());
    }
}
