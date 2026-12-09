use std::{
    ffi::c_void,
    mem::{MaybeUninit, size_of},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, RawHandle},
    },
};

use super::*;

const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_ATTRIBUTE_SPARSE_OR_COMPRESSED: u32 = 0x200 | 0x800;
const FILE_STANDARD_INFO: i32 = 1;
const FILE_COMPRESSION_INFO: i32 = 8;
const FILE_ID_INFO: i32 = 18;

#[repr(C)]
struct FileIdInfo {
    volume_serial_number: u64,
    file_id: [u8; 16],
}

#[repr(C)]
struct FileStandardInfo {
    allocation_size: i64,
    end_of_file: i64,
    number_of_links: u32,
    delete_pending: u8,
    directory: u8,
}

#[repr(C)]
struct FileCompressionInfo {
    compressed_file_size: i64,
    compression_format: u16,
    compression_unit_shift: u8,
    chunk_shift: u8,
    cluster_shift: u8,
    reserved: [u8; 3],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandleEx(
        handle: RawHandle,
        class: i32,
        buffer: *mut c_void,
        size: u32,
    ) -> i32;
}

/// The caller must pair the information class with its matching C layout.
unsafe fn query<T>(file: &fs::File, class: i32) -> io::Result<T> {
    let mut buffer = MaybeUninit::<T>::zeroed();
    // SAFETY: The file owns a live handle and the buffer is writable for the supplied size.
    let result = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            buffer.as_mut_ptr().cast(),
            size_of::<T>() as u32,
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: A successful query wrote the requested record into the buffer.
    Ok(unsafe { buffer.assume_init() })
}

pub(super) fn details(path: &Path, metadata: &fs::Metadata) -> io::Result<Details> {
    let mut details = Details {
        metadata: None,
        object: None,
        links: None,
        allocated: Bytes::Unknown,
        reparse: metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0,
        errors: Vec::new(),
    };
    let file = match fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(error),
        Err(error) => {
            details.errors.push(error);
            return Ok(details);
        }
    };
    let metadata = file.metadata()?;
    details.reparse = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    // SAFETY: Each query uses the C layout documented for that Win32 information class.
    let standard = unsafe { query::<FileStandardInfo>(&file, FILE_STANDARD_INFO) };
    match file_identity(&file) {
        Ok(identity) => details.object = identity,
        Err(error) => details.errors.push(error),
    }
    match standard {
        Ok(info) => {
            details.links = Some(info.number_of_links.into());
            if metadata.is_file() && !details.reparse {
                let allocation =
                    if metadata.file_attributes() & FILE_ATTRIBUTE_SPARSE_OR_COMPRESSED == 0 {
                        Ok(info.allocation_size)
                    } else {
                        // SAFETY: FILE_COMPRESSION_INFO writes exactly a FileCompressionInfo.
                        unsafe { query::<FileCompressionInfo>(&file, FILE_COMPRESSION_INFO) }
                            .map(|info| info.compressed_file_size)
                    };
                match allocation {
                    Ok(bytes) => {
                        details.allocated =
                            u64::try_from(bytes).map_or(Bytes::Unknown, Bytes::Known);
                    }
                    Err(error) => details.errors.push(error),
                }
            }
        }
        Err(error) => details.errors.push(error),
    }
    details.metadata = Some(metadata);
    Ok(details)
}

pub(crate) fn file_identity(file: &fs::File) -> io::Result<Option<ObjectId>> {
    // SAFETY: FILE_ID_INFO writes exactly a FileIdInfo.
    let info = unsafe { query::<FileIdInfo>(file, FILE_ID_INFO) }?;
    Ok((info.file_id != [0; 16]).then(|| ObjectId {
        volume: info.volume_serial_number,
        file: u128::from_le_bytes(info.file_id),
    }))
}
