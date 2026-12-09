use std::{
    fs::{File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
};

use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileDispositionInfo, SetFileInformationByHandle,
};

use crate::scan::file_identity;

use super::{Bytes, EntryKind, Member};

pub(super) fn remove(member: &Member, ancestors: &[&Member]) -> io::Result<()> {
    // Keep verified directories open without FILE_SHARE_DELETE and delete
    // through the same leaf handle that was verified.
    let _ancestors = pin_ancestors(ancestors.iter().copied())?;
    let file = open(member, true)?;
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: file is live, and info is the input record for this class.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn pin_ancestors<'a>(
    ancestors: impl Iterator<Item = &'a Member>,
) -> io::Result<Vec<File>> {
    ancestors.map(|parent| open(parent, false)).collect()
}

fn open(member: &Member, delete: bool) -> io::Result<File> {
    let access = FILE_READ_ATTRIBUTES | if delete { DELETE } else { 0 };
    let file = OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&member.path)?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || file_identity(&file)? != Some(member.object)
        || metadata.is_dir() != (member.kind == EntryKind::Directory)
        || metadata.created().ok() != member.created
        || (member.kind == EntryKind::File
            && (metadata.modified().ok() != member.modified
                || Bytes::Known(metadata.len()) != member.apparent))
    {
        return Err(io::Error::other(format!(
            "identity changed at {:?}",
            member.path
        )));
    }
    Ok(file)
}
