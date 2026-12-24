//! Experimental handle-relative creation; not used by the production preview.

use std::{
    fs::File,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle},
    ptr,
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
            FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
        },
    },
    Win32::{
        Foundation::{
            CloseHandle, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError,
            UNICODE_STRING,
        },
        Security::PSECURITY_DESCRIPTOR,
        Storage::FileSystem::{
            DELETE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            FILE_TRAVERSE, SYNCHRONIZE,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

/// Create a new, fixed-format child and retain a share-participating handle.
/// The caller must independently establish parent identity and descriptor safety.
fn create(parent: &File, name: &str, descriptor: PSECURITY_DESCRIPTOR) -> io::Result<File> {
    const PREFIX: &str = ".zdirstat-preview-";
    let nonce = name.strip_prefix(PREFIX).ok_or_else(invalid_name)?;
    if nonce.len() != 32 || !nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid_name());
    }
    let mut wide: Vec<u16> = name.encode_utf16().collect();
    let length = u16::try_from(wide.len() * 2).map_err(|_| invalid_name())?;
    let object_name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: wide.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &object_name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        SecurityDescriptor: descriptor.cast(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut handle = ptr::null_mut();
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: parent and all structures remain alive for the synchronous call;
    // FILE_CREATE ensures no pre-existing object is opened.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE | DELETE,
            &attributes,
            &mut status_block,
            ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_CREATE,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if status != 0 {
        // This test-only prototype cannot safely release any arguments if
        // the synchronous open unexpectedly remains pending. Terminate the
        // test process rather than return with outstanding borrowed buffers.
        const STATUS_PENDING: i32 = 0x103;
        if status == STATUS_PENDING {
            std::process::abort();
        }
        if !handle.is_null() {
            // SAFETY: a non-null output handle is owned by this call.
            unsafe { CloseHandle(handle) };
        }
        if status > 0 {
            return Err(io::Error::other(
                "native directory creation returned an unexpected informational status",
            ));
        }
        // SAFETY: Windows accepts any NTSTATUS and returns a Win32 error.
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ));
    }
    // SAFETY: successful NtCreateFile returned an owned file handle.
    let file = unsafe { File::from_raw_handle(handle) };
    // FILE_CREATED is 2; a different disposition must not be accepted.
    if status_block.Information != 2 {
        return Err(io::Error::other(
            "native directory creation did not create a new object",
        ));
    }
    Ok(file)
}

fn invalid_name() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid preview directory component",
    )
}

#[test]
fn creation_is_exclusive_and_handle_blocks_replacement() {
    use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ADD_SUBDIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL,
    };
    let temporary = tempfile::tempdir().unwrap();
    let parent = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_ADD_SUBDIRECTORY | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(temporary.path())
        .unwrap();
    let name = ".zdirstat-preview-0123456789abcdef0123456789abcdef";
    let path = temporary.path().join(name);
    let moved = temporary.path().join("moved");
    for invalid in [
        "..",
        ".zdirstat-preview-../escape",
        ".zdirstat-preview-0000000000000000000000000000000:",
    ] {
        assert_eq!(
            create(&parent, invalid, ptr::null_mut())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
    let child = create(&parent, name, ptr::null_mut()).unwrap();
    assert!(child.metadata().unwrap().is_dir());
    // The pin requests DELETE, so every subsequent open of this directory
    // must share delete even though the pin itself excludes delete sharing.
    assert!(std::fs::read_dir(&path).is_ok());
    let incompatible = OpenOptions::new()
        .access_mode(FILE_TRAVERSE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&path)
        .unwrap_err();
    assert_eq!(incompatible.raw_os_error(), Some(32));
    assert_eq!(
        create(&parent, name, ptr::null_mut()).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(std::fs::rename(&path, &moved).is_err());
    assert!(std::fs::remove_dir(&path).is_err());
    drop(child);
    std::fs::rename(&path, &moved).unwrap();
    std::fs::remove_dir(&moved).unwrap();
}
