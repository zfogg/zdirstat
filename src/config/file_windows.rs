use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr, slice,
};

use windows_sys::Win32::{
    Foundation::{ERROR_SUCCESS, LocalFree},
    Security::{
        ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo},
        DACL_SECURITY_INFORMATION, GetAclInformation, GetSecurityDescriptorControl,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
    },
    Storage::FileSystem::{READ_CONTROL, WRITE_DAC},
};

struct Access {
    descriptor: PSECURITY_DESCRIPTOR,
    dacl: *mut ACL,
}

impl Access {
    fn read(file: &File) -> io::Result<Self> {
        let mut descriptor = ptr::null_mut();
        let mut dacl = ptr::null_mut();
        // SAFETY: file remains open and GetSecurityInfo allocates descriptor.
        let result = unsafe {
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
        check(result)?;
        Ok(Self { descriptor, dacl })
    }

    fn protected(&self) -> io::Result<bool> {
        let mut control = 0;
        let mut revision = 0;
        // SAFETY: descriptor is valid until the Access instance is dropped.
        let result =
            unsafe { GetSecurityDescriptorControl(self.descriptor, &mut control, &mut revision) };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(control & SE_DACL_PROTECTED as u16 != 0)
    }

    fn bytes(&self) -> io::Result<Option<&[u8]>> {
        if self.dacl.is_null() {
            return Ok(None);
        }
        let mut info = ACL_SIZE_INFORMATION::default();
        // SAFETY: the descriptor contains the non-null ACL. GetAclInformation
        // writes the initialized byte count, excluding extra allocation space.
        let result = unsafe {
            GetAclInformation(
                self.dacl,
                (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the reported bytes are in use in the ACL we own.
        Ok(Some(unsafe {
            slice::from_raw_parts(self.dacl.cast(), info.AclBytesInUse as usize)
        }))
    }
}

impl Drop for Access {
    fn drop(&mut self) {
        // SAFETY: ownership of this allocation came from GetSecurityInfo.
        unsafe { LocalFree(self.descriptor) };
    }
}

pub(super) fn copy_access(source: &Path, replacement: &Path) -> io::Result<()> {
    let source = OpenOptions::new().access_mode(READ_CONTROL).open(source)?;
    let expected = Access::read(&source)?;
    let protected = expected.protected()?;
    let replacement = OpenOptions::new()
        .access_mode(READ_CONTROL | WRITE_DAC)
        .open(replacement)?;
    let protection = if protected {
        PROTECTED_DACL_SECURITY_INFORMATION
    } else {
        UNPROTECTED_DACL_SECURITY_INFORMATION
    };
    // SAFETY: expected owns the descriptor containing the DACL and both
    // handles stay open during the copy.
    let result = unsafe {
        SetSecurityInfo(
            replacement.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | protection,
            ptr::null_mut(),
            ptr::null_mut(),
            expected.dacl,
            ptr::null(),
        )
    };
    check(result)?;
    let actual = Access::read(&replacement)?;
    if actual.protected()? != protected || actual.bytes()? != expected.bytes()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "could not preserve the destination access control list",
        ));
    }
    Ok(())
}

fn check(status: u32) -> io::Result<()> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status as i32))
    }
}
