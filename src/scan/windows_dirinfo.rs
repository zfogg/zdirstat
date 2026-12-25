//! Batched directory metadata obtained with the caller's Windows token.
//!
//! This reads the directory handle, not the raw volume. Link counts and the
//! physical allocation of compressed/sparse files are not supplied by this
//! information class and must remain unknown.
use std::{
    ffi::{OsString, c_void},
    fs::{self, OpenOptions},
    io,
    mem::{offset_of, size_of},
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr,
    time::SystemTime,
};

use std::os::windows::fs::MetadataExt;
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_TAG_INFO, FileAttributeTagInfo};
use windows_sys::Win32::{
    Foundation::ERROR_NO_MORE_FILES,
    Storage::FileSystem::{
        FILE_ID_EXTD_DIR_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdExtdDirectoryInfo, GetFileInformationByHandleEx,
    },
};

use super::{Observation, native};
use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};

const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const DIRECTORY: u32 = 0x10;
const REPARSE: u32 = 0x400;
const SPARSE_OR_COMPRESSED: u32 = 0x200 | 0x800;
const SYMLINK_TAG: u32 = 0xa000_000c;
// Each worker reuses this buffer across directories; large listings are read
// in multiple calls rather than retaining several MiB per worker.
const DIRECTORY_BUFFER_BYTES: usize = 256 * 1024;

pub(super) struct DirectoryReader {
    file: fs::File,
    volume: u64,
    buffer: Box<[u64]>,
    name_buf: String,
    offset: Option<usize>,
    batch_observed_at: SystemTime,
    finished: bool,
}

impl DirectoryReader {
    /// Recheck the pathname's directory type and full file identity without
    /// fetching file sizes or reopening it for a complete observation.
    pub fn verify_path(path: &Path, expected: ObjectId) -> io::Result<()> {
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(path)?;
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: the handle is live and the output points to a correctly
        // sized writable FILE_ATTRIBUTE_TAG_INFO.
        let attributes = if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileAttributeTagInfo,
                (&mut tag as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        } == 0
        {
            // Some providers lack this information class while still
            // supporting the ordinary metadata query.
            file.metadata()?.file_attributes()
        } else {
            tag.FileAttributes
        };
        if attributes & DIRECTORY == 0
            || attributes & REPARSE != 0
            || native::file_identity(&file)? != Some(expected)
        {
            return Err(io::Error::other("directory changed during scan"));
        }
        Ok(())
    }

    /// Open a directory under the effective caller token and pin its identity.
    pub fn open(path: &Path, expected: ObjectId) -> io::Result<Self> {
        Self::open_reusing(path, expected, None)
    }

    pub fn open_reusing(
        path: &Path,
        expected: ObjectId,
        buffer: Option<Box<[u64]>>,
    ) -> io::Result<Self> {
        let file = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(path)?;
        if native::file_identity(&file)? != Some(expected) {
            return Err(io::Error::other("directory identity changed"));
        }
        Ok(Self {
            file,
            volume: expected.volume,
            buffer: buffer.unwrap_or_else(|| {
                vec![0; DIRECTORY_BUFFER_BYTES / size_of::<u64>()].into_boxed_slice()
            }),
            name_buf: String::with_capacity(256),
            offset: None,
            batch_observed_at: SystemTime::now(),
            finished: false,
        })
    }

    pub fn into_buffer(self) -> Box<[u64]> {
        self.buffer
    }

    /// Read the next owned observation from the directory's current view.
    pub fn next(&mut self, parent: &Path) -> Option<io::Result<Observation>> {
        loop {
            if self.finished {
                return None;
            }
            if self.offset.is_none() {
                // SAFETY: The live handle is a directory and the buffer is
                // eight-byte aligned and writable for its full capacity.
                let ok = unsafe {
                    GetFileInformationByHandleEx(
                        self.file.as_raw_handle(),
                        FileIdExtdDirectoryInfo,
                        self.buffer.as_mut_ptr().cast::<c_void>(),
                        (self.buffer.len() * size_of::<u64>()) as u32,
                    )
                };
                if ok == 0 {
                    self.finished = true;
                    let error = io::Error::last_os_error();
                    return (error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32))
                        .then_some(Err(error));
                }
                // The returned entries were observed together by this call.
                self.batch_observed_at = SystemTime::now();
                self.offset = Some(0);
            }
            let offset = self.offset.unwrap();
            let capacity = self.buffer.len() * size_of::<u64>();
            let name_offset = offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
            if offset % 8 != 0 || offset > capacity - name_offset {
                self.finished = true;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid directory entry offset",
                )));
            }
            // SAFETY: Offset and header bounds are checked above; fields are
            // read unaligned because the API owns the packed buffer layout.
            let base = unsafe { self.buffer.as_ptr().cast::<u8>().add(offset) };
            let read_u32 = |field| unsafe { ptr::read_unaligned(base.add(field).cast::<u32>()) };
            let read_i64 = |field| unsafe { ptr::read_unaligned(base.add(field).cast::<i64>()) };
            let next = read_u32(offset_of!(FILE_ID_EXTD_DIR_INFO, NextEntryOffset)) as usize;
            let name_len = read_u32(offset_of!(FILE_ID_EXTD_DIR_INFO, FileNameLength)) as usize;
            if name_len % 2 != 0
                || name_len > capacity - offset - name_offset
                || (next != 0
                    && (next % 8 != 0 || next < name_offset + name_len || next > capacity - offset))
            {
                self.finished = true;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid directory entry length",
                )));
            }
            let name = unsafe {
                std::slice::from_raw_parts(base.add(name_offset).cast::<u16>(), name_len / 2)
            };
            self.offset = (next != 0).then_some(offset + next);
            if name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16] {
                continue;
            }
            if name.is_empty()
                || name
                    .iter()
                    .any(|&unit| unit == 0 || unit == b'/' as u16 || unit == b'\\' as u16)
            {
                self.finished = true;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid directory name",
                )));
            }
            self.name_buf.clear();
            let wide_fallback = if name.iter().all(|&unit| unit < 0x80) {
                for &unit in name {
                    self.name_buf.push(unit as u8 as char);
                }
                None
            } else if let Ok(utf8) = String::from_utf16(name) {
                self.name_buf.push_str(&utf8);
                None
            } else {
                Some(OsString::from_wide(name))
            };
            let child_path = match wide_fallback.as_deref() {
                Some(wide) => {
                    if name.contains(&(b':' as u16)) {
                        let mut components = Path::new(wide).components();
                        if !matches!(components.next(), Some(std::path::Component::Normal(_)))
                            || components.next().is_some()
                        {
                            self.finished = true;
                            return Some(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid directory name",
                            )));
                        }
                    }
                    parent.join(wide)
                }
                None => {
                    if self.name_buf.as_bytes().contains(&b':') {
                        let mut components = Path::new(&self.name_buf).components();
                        if !matches!(components.next(), Some(std::path::Component::Normal(_)))
                            || components.next().is_some()
                        {
                            self.finished = true;
                            return Some(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid directory name",
                            )));
                        }
                    }
                    parent.join(&self.name_buf)
                }
            };
            let attributes = read_u32(offset_of!(FILE_ID_EXTD_DIR_INFO, FileAttributes));
            let tag = read_u32(offset_of!(FILE_ID_EXTD_DIR_INFO, ReparsePointTag));
            let is_directory = attributes & DIRECTORY != 0;
            let reparse = attributes & REPARSE != 0;
            let kind = if reparse && (is_directory || tag == SYMLINK_TAG) {
                EntryKind::Symlink
            } else if is_directory {
                EntryKind::Directory
            } else {
                EntryKind::File
            };
            let size = read_i64(offset_of!(FILE_ID_EXTD_DIR_INFO, EndOfFile));
            let allocation = read_i64(offset_of!(FILE_ID_EXTD_DIR_INFO, AllocationSize));
            let id = unsafe {
                ptr::read_unaligned(
                    base.add(offset_of!(FILE_ID_EXTD_DIR_INFO, FileId))
                        .cast::<[u8; 16]>(),
                )
            };
            let file = u128::from_le_bytes(id);
            let timestamp = |field| {
                u64::try_from(read_i64(field))
                    .ok()
                    .and_then(|value| ntfs_mft::Filetime::new(value).to_system_time())
            };
            return Some(Ok(Observation {
                path: child_path,
                kind,
                object: (file != 0).then_some(ObjectId {
                    volume: self.volume,
                    file,
                }),
                links: None,
                bytes: ByteSizes {
                    apparent: u64::try_from(size).map_or(Bytes::Unknown, Bytes::Known),
                    allocated: if reparse || attributes & SPARSE_OR_COMPRESSED != 0 {
                        Bytes::Unknown
                    } else if size > 0 && allocation == 0 {
                        // Resident data can have nonzero filesystem allocation
                        // even when directory information reports zero.
                        Bytes::Partial(0)
                    } else {
                        u64::try_from(allocation).map_or(Bytes::Unknown, Bytes::Known)
                    },
                },
                observed_at: self.batch_observed_at,
                modified_at: timestamp(offset_of!(FILE_ID_EXTD_DIR_INFO, LastWriteTime)),
                created_at: timestamp(offset_of!(FILE_ID_EXTD_DIR_INFO, CreationTime)),
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn small_buffer_reads_all_directory_batches() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..40 {
            fs::write(root.path().join(format!("file-{index:03}")), b"x").unwrap();
        }
        let parent = native::observe(root.path()).unwrap().0;
        let buffer = vec![0; 512 / size_of::<u64>()].into_boxed_slice();
        let mut reader =
            DirectoryReader::open_reusing(root.path(), parent.object.unwrap(), Some(buffer))
                .unwrap();
        let mut paths = std::collections::BTreeSet::new();
        while let Some(result) = reader.next(root.path()) {
            assert!(paths.insert(result.unwrap().path));
        }
        assert_eq!(paths.len(), 40);
        for index in 0..40 {
            assert!(paths.contains(&root.path().join(format!("file-{index:03}"))));
        }
    }

    #[test]
    fn verify_path_rejects_replaced_directory_and_file() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("directory");
        fs::create_dir(&directory).unwrap();
        let expected = native::observe(&directory).unwrap().0.object.unwrap();
        DirectoryReader::verify_path(&directory, expected).unwrap();
        fs::rename(&directory, root.path().join("old")).unwrap();
        fs::create_dir(&directory).unwrap();
        assert!(DirectoryReader::verify_path(&directory, expected).is_err());
        fs::remove_dir(&directory).unwrap();
        fs::write(&directory, b"x").unwrap();
        assert!(DirectoryReader::verify_path(&directory, expected).is_err());
    }

    #[test]
    fn caller_directory_batch_matches_native_identity_and_sizes() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("first-長い名前");
        fs::write(&file, [7u8; 8193]).unwrap();
        fs::hard_link(&file, root.path().join("second")).unwrap();
        let resident = root.path().join("resident");
        fs::write(&resident, [2u8; 9]).unwrap();
        fs::create_dir(root.path().join("child")).unwrap();
        let parent = native::observe(root.path()).unwrap().0;
        let mut reader = DirectoryReader::open(root.path(), parent.object.unwrap()).unwrap();
        let mut results = BTreeMap::new();
        let before = SystemTime::now();
        while let Some(result) = reader.next(root.path()) {
            let observation = result.unwrap();
            results.insert(observation.path.clone(), observation);
        }
        let after = SystemTime::now();
        assert_eq!(results.len(), 4);
        let observed_at = results.values().next().unwrap().observed_at;
        assert!(observed_at >= before && observed_at <= after);
        for (path, actual) in &results {
            assert_eq!(actual.observed_at, observed_at);
            let (expected, issues) = native::observe(path).unwrap();
            assert!(issues.is_empty(), "{issues:?}");
            assert_eq!(actual.kind, expected.kind);
            assert_eq!(actual.object, expected.object);
            assert_eq!(actual.bytes.apparent, expected.bytes.apparent);
            if path == &resident && actual.bytes.allocated == Bytes::Partial(0) {
                assert!(matches!(expected.bytes.allocated, Bytes::Known(_)));
            } else {
                assert_eq!(actual.bytes.allocated, expected.bytes.allocated);
            }
            assert_eq!(actual.modified_at, expected.modified_at);
            assert_eq!(actual.created_at, expected.created_at);
            assert_eq!(actual.links, None);
        }
        assert_eq!(
            results[&file].object,
            results[&root.path().join("second")].object
        );
        let child = root.path().join("child");
        let mut reused = DirectoryReader::open_reusing(
            &child,
            results[&child].object.unwrap(),
            Some(reader.into_buffer()),
        )
        .unwrap();
        assert!(reused.next(&child).is_none());
    }
}
