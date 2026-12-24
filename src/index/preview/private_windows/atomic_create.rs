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
            DELETE, FILE_DISPOSITION_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FileDispositionInfo, SYNCHRONIZE,
            SetFileInformationByHandle,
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

/// Mark the object named by the retained handle for deletion. This deliberately
/// does not enable POSIX unlink semantics: the name must remain unavailable
/// until the pin is closed. Callers must already have removed all children.
fn mark_delete(directory: &File) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: directory is a live handle opened with DELETE access, and the
    // structure has the layout and lifetime required by this information class.
    if unsafe {
        SetFileInformationByHandle(
            directory.as_raw_handle(),
            FileDispositionInfo,
            ptr::addr_of!(disposition).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
        FILE_ADD_SUBDIRECTORY, FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
        READ_CONTROL,
    };
    let temporary = tempfile::tempdir().unwrap();
    let parent = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_ADD_SUBDIRECTORY | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(temporary.path())
        .unwrap();
    // Keep a separate parent handle with DELETE_CHILD from before creation,
    // as an attacker who retained access to the staging parent could do.
    let attacker_parent = OpenOptions::new()
        .access_mode(FILE_TRAVERSE | FILE_DELETE_CHILD | FILE_ADD_SUBDIRECTORY)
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
    // Use the pre-held parent handle for a relative DELETE open, rather than
    // relying only on path-based operations by the same test process.
    let mut wide: Vec<u16> = name.encode_utf16().collect();
    let name_bytes = (wide.len() * 2) as u16;
    let relative_name = UNICODE_STRING {
        Length: name_bytes,
        MaximumLength: name_bytes,
        Buffer: wide.as_mut_ptr(),
    };
    let relative_attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: attacker_parent.as_raw_handle(),
        ObjectName: &relative_name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut relative_handle = ptr::null_mut();
    let mut relative_status = IO_STATUS_BLOCK::default();
    // SAFETY: the parent, component and output buffers live for this
    // synchronous open. A pending result aborts before they are released.
    let status = unsafe {
        NtCreateFile(
            &mut relative_handle,
            DELETE | FILE_TRAVERSE | SYNCHRONIZE,
            &relative_attributes,
            &mut relative_status,
            ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            windows_sys::Wdk::Storage::FileSystem::FILE_OPEN,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if status == 0x103 {
        std::process::abort();
    }
    if !relative_handle.is_null() {
        // SAFETY: a non-null output handle is owned by the test.
        unsafe { CloseHandle(relative_handle) };
    }
    assert!(
        status < 0,
        "relative delete open unexpectedly succeeded: {status:#x}"
    );
    // SAFETY: Windows maps the returned NTSTATUS to a Win32 error.
    assert_eq!(unsafe { RtlNtStatusToDosError(status) }, 32);
    let attacker_delete = OpenOptions::new()
        .access_mode(DELETE | FILE_TRAVERSE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&path)
        .unwrap_err();
    assert_eq!(attacker_delete.raw_os_error(), Some(32));
    assert!(std::fs::rename(&path, &moved).is_err());
    assert!(std::fs::remove_dir(&path).is_err());
    drop(child);
    std::fs::rename(&path, &moved).unwrap();
    std::fs::remove_dir(&moved).unwrap();
    drop(attacker_parent);
}

#[test]
fn handle_deletion_rejects_nonempty_directory_and_keeps_name_pinned() {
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
    let name = ".zdirstat-preview-fedcba9876543210fedcba9876543210";
    let path = temporary.path().join(name);
    let child = create(&parent, name, ptr::null_mut()).unwrap();
    let content = path.join("sidecar");
    std::fs::write(&content, b"fixture").unwrap();
    assert!(
        mark_delete(&child).is_err(),
        "nonempty directory was marked for deletion"
    );
    assert_eq!(std::fs::read(&content).unwrap(), b"fixture");
    std::fs::remove_file(&content).unwrap();
    mark_delete(&child).unwrap();
    assert!(
        create(&parent, name, ptr::null_mut()).is_err(),
        "name was reusable while pin remained open"
    );
    drop(child);
    assert!(
        !path.exists(),
        "marked directory remained after closing its last handle"
    );
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("replacement"), b"preserved").unwrap();
    assert_eq!(
        std::fs::read(path.join("replacement")).unwrap(),
        b"preserved"
    );
}
