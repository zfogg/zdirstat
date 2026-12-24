use std::{
    ffi::{OsString, c_void},
    mem::{MaybeUninit, size_of},
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    },
    ptr,
};

use super::super::DirectoryChild;
use super::*;
use windows_sys::Win32::{
    Foundation::{
        ERROR_NO_MORE_FILES, ERROR_NO_TOKEN, ERROR_NOT_ALL_ASSIGNED, GetLastError, LUID,
        SetLastError,
    },
    Security::{
        AdjustTokenPrivileges, DuplicateTokenEx, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
        SE_PRIVILEGE_ENABLED, SecurityImpersonation, TOKEN_ADJUST_PRIVILEGES, TOKEN_DUPLICATE,
        TOKEN_IMPERSONATE, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenImpersonation,
    },
    Storage::FileSystem::{FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, GetVolumeInformationByHandleW},
    System::Threading::{
        GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken, SetThreadToken,
    },
};

const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_ATTRIBUTE_SPARSE_OR_COMPRESSED: u32 = 0x200 | 0x800;
const FILE_STANDARD_INFO: i32 = 1;
const FILE_COMPRESSION_INFO: i32 = 8;
const FILE_ID_INFO: i32 = 18;
const FILE_FULL_DIRECTORY_INFO: i32 = 14;

// Backup privilege is applied to a duplicated effective token on this thread only.
// It never changes the process token or replaces an existing impersonation identity.
struct BackupToken(Option<OwnedHandle>);

impl BackupToken {
    fn enter() -> io::Result<Self> {
        let mut original = ptr::null_mut();
        let access = TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_IMPERSONATE;
        let had_thread_token =
            unsafe { OpenThreadToken(GetCurrentThread(), access, 1, &mut original) } != 0;
        if !had_thread_token {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NO_TOKEN as i32) {
                return Err(error);
            }
            if unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_DUPLICATE | TOKEN_QUERY,
                    &mut original,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: Both token handles are returned as owned handles on success.
        let original = unsafe { OwnedHandle::from_raw_handle(original) };
        let mut duplicate = ptr::null_mut();
        if unsafe {
            DuplicateTokenEx(
                original.as_raw_handle(),
                TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES | TOKEN_IMPERSONATE,
                ptr::null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut duplicate,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let duplicate = unsafe { OwnedHandle::from_raw_handle(duplicate) };
        let mut luid = LUID::default();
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
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        unsafe { SetLastError(0) };
        if unsafe {
            AdjustTokenPrivileges(
                duplicate.as_raw_handle(),
                0,
                &privileges,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "SeBackupPrivilege is not available in the effective token",
            ));
        }
        if unsafe { SetThreadToken(ptr::null(), duplicate.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(had_thread_token.then_some(original)))
    }
}

impl Drop for BackupToken {
    fn drop(&mut self) {
        let token = self
            .0
            .as_ref()
            .map_or(ptr::null_mut(), |token| token.as_raw_handle());
        // SAFETY: Restore the token previously held by this thread, or stop impersonating.
        if unsafe { SetThreadToken(ptr::null(), token) } == 0 {
            // Continuing with the wrong security context would be unsafe.
            std::process::abort();
        }
    }
}

fn backup_open(path: &Path, access: u32) -> io::Result<fs::File> {
    let _token = BackupToken::enter()?;
    fs::OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn backup_failure(original: io::Error, retry: io::Error) -> io::Error {
    io::Error::new(
        original.kind(),
        format!("{original}; backup access retry failed: {retry}"),
    )
}

pub(super) fn metadata(path: &Path) -> io::Result<fs::Metadata> {
    fs::symlink_metadata(path).or_else(|error| {
        if error.kind() != io::ErrorKind::PermissionDenied {
            return Err(error);
        }
        backup_open(path, FILE_READ_ATTRIBUTES)
            .and_then(|file| file.metadata())
            .map_err(|retry| backup_failure(error, retry))
    })
}

pub(in crate::scan) fn read_dir(
    path: &Path,
) -> io::Result<Box<dyn Iterator<Item = io::Result<DirectoryChild>>>> {
    match fs::read_dir(path) {
        Ok(entries) => Ok(Box::new(
            entries.map(|entry| entry.map(DirectoryChild::from_entry)),
        )),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let file = backup_open(path, FILE_LIST_DIRECTORY)
                .map_err(|retry| backup_failure(error, retry))?;
            Ok(Box::new(BackupDirectory {
                file,
                buffer: Box::new([0; 8192]),
                offset: None,
                finished: false,
            }))
        }
        Err(error) => Err(error),
    }
}

struct BackupDirectory {
    file: fs::File,
    // The API requires an eight-byte aligned buffer.
    buffer: Box<[u64; 8192]>,
    offset: Option<usize>,
    finished: bool,
}

impl Iterator for BackupDirectory {
    type Item = io::Result<DirectoryChild>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.finished {
                return None;
            }
            if self.offset.is_none() {
                let ok = unsafe {
                    GetFileInformationByHandleEx(
                        self.file.as_raw_handle(),
                        FILE_FULL_DIRECTORY_INFO,
                        self.buffer.as_mut_ptr().cast(),
                        size_of::<[u64; 8192]>() as u32,
                    )
                };
                if ok == 0 {
                    self.finished = true;
                    let error = io::Error::last_os_error();
                    return (error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32))
                        .then_some(Err(error));
                }
                self.offset = Some(0);
            }
            let offset = self.offset.unwrap();
            let length = size_of::<[u64; 8192]>();
            let name_offset = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
            if offset % 8 != 0 || offset > length - name_offset {
                self.finished = true;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid directory entry offset",
                )));
            }
            let base = unsafe { self.buffer.as_ptr().cast::<u8>().add(offset) };
            let next = unsafe { ptr::read_unaligned(base.cast::<u32>()) } as usize;
            let name_len = unsafe {
                ptr::read_unaligned(
                    base.add(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileNameLength))
                        .cast::<u32>(),
                )
            } as usize;
            let attributes = unsafe {
                ptr::read_unaligned(
                    base.add(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileAttributes))
                        .cast::<u32>(),
                )
            };
            if name_len % 2 != 0
                || name_len > length - offset - name_offset
                || (next != 0
                    && (next % 8 != 0 || next < name_offset + name_len || next > length - offset))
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
            let name = OsString::from_wide(name);
            self.offset = (next != 0).then_some(offset + next);
            if name != "." && name != ".." {
                let is_file = if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    None
                } else {
                    Some(attributes & 0x10 == 0)
                };
                return Some(Ok(DirectoryChild {
                    name,
                    is_file,
                    metadata: None,
                }));
            }
        }
    }
}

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

pub(super) fn details(
    path: &Path,
    metadata: &fs::Metadata,
    include_allocation: bool,
    ntfs_volume: Option<u64>,
) -> io::Result<Details> {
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
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            match backup_open(path, FILE_READ_ATTRIBUTES) {
                Ok(file) => file,
                Err(retry) => {
                    details.errors.push(backup_failure(error, retry));
                    return Ok(details);
                }
            }
        }
        Err(error) => {
            details.errors.push(error);
            return Ok(details);
        }
    };
    let metadata = file.metadata()?;
    details.reparse = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    // SAFETY: Each query uses the C layout documented for that Win32 information class.
    let standard = if include_allocation || !metadata.is_file() {
        Some(unsafe { query::<FileStandardInfo>(&file, FILE_STANDARD_INFO) })
    } else {
        None
    };
    // NTFS file IDs use the 64-bit file index with a zero high half. The
    // handle metadata already contains that index, avoiding a second ID query.
    // ReFS and other filesystems continue to use the full 128-bit query.
    // https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/d4bc551b-7aaf-4b4f-ba0e-3a75e7c528f0
    let ntfs_identity = if metadata.is_file() && !details.reparse {
        ntfs_volume.and_then(|volume| {
            let index = metadata.file_index()?;
            let serial = metadata.volume_serial_number()?;
            (index != 0 && index != u64::MAX && serial == volume as u32).then_some(ObjectId {
                volume,
                file: u128::from(index),
            })
        })
    } else {
        None
    };
    if let Some(identity) = ntfs_identity {
        details.object = Some(identity);
        details.links = metadata.number_of_links().map(u64::from);
    } else {
        match file_identity(&file) {
            Ok(identity) => details.object = identity,
            Err(error) => details.errors.push(error),
        }
    }
    if let Some(standard) = standard {
        match standard {
            Ok(info) => {
                details.links = Some(info.number_of_links.into());
                if (metadata.is_file() || metadata.is_dir()) && !details.reparse {
                    let allocation = if metadata.is_dir()
                        || metadata.file_attributes() & FILE_ATTRIBUTE_SPARSE_OR_COMPRESSED == 0
                    {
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
    }
    details.metadata = Some(metadata);
    Ok(details)
}

/// Return the already-observed volume ID only when the root is on NTFS.
/// Any unsupported or ambiguous result disables the fast identity path.
pub(in crate::scan) fn dust_ntfs_volume(path: &Path, expected: ObjectId) -> Option<u64> {
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let mut name = [0u16; 32];
    let mut serial = 0u32;
    // SAFETY: The handle is valid and the writable output buffers have the
    // lengths supplied to the API; null pointers omit unused outputs.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            ptr::null_mut(),
            0,
            &mut serial,
            ptr::null_mut(),
            ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    let end = name.iter().position(|&unit| unit == 0)?;
    (ok != 0
        && name[..end] == [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16]
        && serial == expected.volume as u32)
        .then_some(expected.volume)
}

pub(crate) fn file_identity(file: &fs::File) -> io::Result<Option<ObjectId>> {
    // SAFETY: FILE_ID_INFO writes exactly a FileIdInfo.
    let info = unsafe { query::<FileIdInfo>(file, FILE_ID_INFO) }?;
    Ok((info.file_id != [0; 16]).then(|| ObjectId {
        volume: info.volume_serial_number,
        file: u128::from_le_bytes(info.file_id),
    }))
}

/// Read a file's allocation from its already-open handle, including physical
/// sparse and compressed allocation, without resolving its name again.
pub(in crate::scan) fn mft_file_allocation(
    file: &fs::File,
    metadata: &fs::Metadata,
) -> io::Result<u64> {
    let size = if metadata.file_attributes() & FILE_ATTRIBUTE_SPARSE_OR_COMPRESSED != 0 {
        // SAFETY: The information class matches FileCompressionInfo.
        unsafe { query::<FileCompressionInfo>(file, FILE_COMPRESSION_INFO) }?.compressed_file_size
    } else {
        // SAFETY: The information class matches FileStandardInfo.
        unsafe { query::<FileStandardInfo>(file, FILE_STANDARD_INFO) }?.allocation_size
    };
    u64::try_from(size)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative file allocation"))
}

/// Open the requested directory without following a final reparse point.
pub(in crate::scan) fn open_mft_root(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Capture root metadata and identity from the retained directory handle.
pub(in crate::scan) fn observe_mft_root(
    path: &Path,
    file: &fs::File,
) -> io::Result<(Observation, Vec<io::Error>)> {
    let metadata = file.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("NTFS root is not a normal directory"));
    }
    let object =
        file_identity(file)?.ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
    // SAFETY: FILE_STANDARD_INFO writes exactly a FileStandardInfo.
    let standard = unsafe { query::<FileStandardInfo>(file, FILE_STANDARD_INFO) }?;
    let allocated = u64::try_from(standard.allocation_size)
        .map(Bytes::Known)
        .unwrap_or(Bytes::Unknown);
    Ok((
        Observation {
            path: path.to_owned(),
            kind: EntryKind::Directory,
            object: Some(object),
            links: Some(standard.number_of_links.into()),
            bytes: ByteSizes {
                apparent: Bytes::Known(metadata.len()),
                allocated,
            },
            observed_at: SystemTime::now(),
            modified_at: metadata.modified().ok(),
            created_at: metadata.created().ok(),
        },
        Vec::new(),
    ))
}

/// Capture an existing impersonation token instead of silently switching
/// worker threads back to the process identity.
pub(crate) fn worker_token() -> io::Result<Option<std::sync::Arc<OwnedHandle>>> {
    let mut token = ptr::null_mut();
    if unsafe {
        OpenThreadToken(
            GetCurrentThread(),
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_IMPERSONATE,
            1,
            &mut token,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_NO_TOKEN as i32) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // SAFETY: OpenThreadToken returned an owned token handle.
    Ok(Some(std::sync::Arc::new(unsafe {
        OwnedHandle::from_raw_handle(token)
    })))
}

pub(crate) fn apply_worker_token(token: &Option<std::sync::Arc<OwnedHandle>>) -> io::Result<()> {
    if let Some(token) = token
        && unsafe { SetThreadToken(ptr::null(), token.as_raw_handle()) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
use super::super::windows_dirscan::windows_security;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, ops::ControlFlow};
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_STATISTICS, TokenStatistics};

    fn token_id(token: &OwnedHandle) -> (u32, i32) {
        let mut stats = TOKEN_STATISTICS::default();
        let mut written = 0;
        assert_ne!(
            unsafe {
                GetTokenInformation(
                    token.as_raw_handle(),
                    TokenStatistics,
                    (&mut stats as *mut TOKEN_STATISTICS).cast(),
                    size_of::<TOKEN_STATISTICS>() as u32,
                    &mut written,
                )
            },
            0
        );
        (stats.TokenId.LowPart, stats.TokenId.HighPart)
    }

    #[test]
    fn handle_enumeration_reads_multiple_buffers_and_native_names() {
        let directory = tempfile::tempdir().unwrap();
        let mut expected = BTreeSet::new();
        for index in 0..900 {
            let name = format!("item-{index:04}-長い名前");
            fs::write(directory.path().join(&name), b"x").unwrap();
            expected.insert(OsString::from(name));
        }
        let file = fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(directory.path())
            .unwrap();
        let entries = BackupDirectory {
            file,
            buffer: Box::new([0; 8192]),
            offset: None,
            finished: false,
        };
        let actual = entries
            .map(|entry| entry.map(|entry| entry.name))
            .collect::<io::Result<BTreeSet<_>>>()
            .unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn backup_attempt_restores_the_effective_thread_token() {
        let mut before = ptr::null_mut();
        let had_before =
            unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut before) } != 0;
        let before = had_before.then(|| unsafe { OwnedHandle::from_raw_handle(before) });
        drop(BackupToken::enter());
        let mut after = ptr::null_mut();
        let had_after =
            unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut after) } != 0;
        let _after = had_after.then(|| unsafe { OwnedHandle::from_raw_handle(after) });
        assert_eq!(had_before, had_after);
        drop(before);
    }

    #[test]
    fn worker_threads_preserve_the_callers_impersonation_token() {
        let mut process = ptr::null_mut();
        assert_ne!(
            unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_QUERY | TOKEN_DUPLICATE,
                    &mut process,
                )
            },
            0
        );
        let process = unsafe { OwnedHandle::from_raw_handle(process) };
        let mut token = ptr::null_mut();
        assert_ne!(
            unsafe {
                DuplicateTokenEx(
                    process.as_raw_handle(),
                    TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_IMPERSONATE,
                    ptr::null(),
                    SecurityImpersonation,
                    TokenImpersonation,
                    &mut token,
                )
            },
            0
        );
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        assert_ne!(
            unsafe { SetThreadToken(ptr::null(), token.as_raw_handle()) },
            0
        );
        let _restore = BackupToken(None);
        let expected = token_id(&token);
        let captured = worker_token().unwrap();
        let observed = std::thread::spawn(move || {
            apply_worker_token(&captured).unwrap();
            let effective = worker_token().unwrap().expect("worker impersonation token");
            token_id(&effective)
        })
        .join()
        .unwrap();
        assert_eq!(observed, expected);
    }

    #[test]
    fn unelevated_service_reports_denied_directory_without_escalating() {
        if BackupToken::enter().is_ok() {
            eprintln!("backup privilege is available; unelevated denial test skipped");
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        let protected = root.join("protected");
        fs::create_dir_all(&protected).unwrap();
        fs::write(protected.join("inside"), b"fixture").unwrap();
        let mut acl = super::windows_security::DenyAcl::apply(
            &protected,
            windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY,
        )
        .unwrap();
        if fs::read_dir(&protected).is_ok() {
            acl.restore().unwrap();
            eprintln!("effective token bypasses the test ACL; denial test skipped");
            return;
        }
        let result = std::panic::catch_unwind(|| {
            let error = match crate::scan::directory_paths(&protected) {
                Ok(_) => panic!("denied directory unexpectedly opened"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains("backup access retry failed"));
            assert_eq!(
                crate::scan::check_directory_access(&protected)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            let root = dunce::canonicalize(&root).unwrap();
            let index = crate::index::Index::open(directory.path().join("index.sqlite")).unwrap();
            let handle = crate::daemon::RefreshHandle::new(vec![root.clone()]).unwrap();
            let (sender, receiver) = std::sync::mpsc::channel();
            let runtime = crate::daemon::Runtime::start_revisions_with_preview(
                index.clone(),
                crate::daemon::Settings {
                    roots: vec![root.clone()],
                    ntfs_mft: false,
                    resumable_initial_walk: true,
                    observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
                    ..crate::daemon::Settings::default()
                },
                handle,
                |_| Ok(()),
                move |status| {
                    if !status.active {
                        let _ = sender.send(status);
                    }
                },
                |_| {},
            )
            .unwrap();
            let status = receiver
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("initial scan did not report its failure");
            assert!(status.error.is_some());
            assert!(status.issues > 0);
            let entry = index
                .read()
                .unwrap()
                .by_path(&root, &root.join("protected"))
                .unwrap()
                .unwrap();
            assert_ne!(entry.entry.coverage, crate::snapshot::Coverage::Complete);
            drop(runtime);
        });
        acl.restore().unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn backup_privilege_scans_an_explicitly_denied_directory_when_available() {
        if BackupToken::enter().is_err() {
            eprintln!("SeBackupPrivilege unavailable; elevated ACL test skipped");
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let protected = directory.path().join("protected");
        fs::create_dir(&protected).unwrap();
        fs::write(protected.join("inside"), b"1234567").unwrap();
        let mut acl = super::windows_security::DenyAcl::apply(
            &protected,
            windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY
                | windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES,
        )
        .unwrap();
        match fs::read_dir(&protected) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            Ok(_) => {
                acl.restore().unwrap();
                eprintln!("effective token bypasses the test ACL; elevated ACL test skipped");
                return;
            }
            Err(error) => panic!("unexpected ACL fixture error: {error}"),
        }
        let result = std::panic::catch_unwind(|| {
            crate::scan::check_directory_access(&protected).unwrap();
            let names = crate::scan::directory_paths(&protected)
                .unwrap()
                .collect::<io::Result<Vec<_>>>()
                .unwrap();
            assert!(names.iter().any(|path| path.ends_with("inside")));
            let snapshot = crate::scan::NativeSnapshotProvider
                .scan(directory.path(), None, |_| ControlFlow::Continue(()))
                .unwrap();
            assert!(
                snapshot
                    .entries()
                    .any(|entry| entry.path.ends_with("inside")),
                "{:?}",
                snapshot.issues()
            );
            assert!(
                !snapshot
                    .issues()
                    .iter()
                    .any(|issue| issue.path.starts_with(&protected)
                        && issue.kind == io::ErrorKind::PermissionDenied),
                "{:?}",
                snapshot.issues()
            );

            // Exercise the actual resumable service path as well as the
            // foreground scanner. The database is outside the scanned root.
            let state = tempfile::tempdir().unwrap();
            let root = dunce::canonicalize(directory.path()).unwrap();
            let index = crate::index::Index::open(state.path().join("index.sqlite")).unwrap();
            let handle = crate::daemon::RefreshHandle::new(vec![root.clone()]).unwrap();
            let runtime = crate::daemon::Runtime::start_revisions_with_preview(
                index.clone(),
                crate::daemon::Settings {
                    roots: vec![root.clone()],
                    ntfs_mft: false,
                    resumable_initial_walk: true,
                    observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
                    ..crate::daemon::Settings::default()
                },
                handle,
                |_| Ok(()),
                |_| {},
                |_| {},
            )
            .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let inside = root.join("protected").join("inside");
            loop {
                if index
                    .read()
                    .unwrap()
                    .by_path(&root, &inside)
                    .unwrap()
                    .is_some()
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "service did not index the protected child"
                );
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            drop(runtime);
        });
        acl.restore().unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}
