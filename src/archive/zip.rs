use std::{
    fs::File,
    io,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rawzip::{ReaderAt, ZipArchive, time::ZipDateTimeKind};

use crate::snapshot::EntryKind;

use super::{
    ArchiveError,
    tree::{Member, Tree},
};

pub(super) fn read(file: File, container_length: u64, tree: &mut Tree) -> Result<(), ArchiveError> {
    let mut buffer = vec![0; rawzip::MAX_CENTRAL_DIRECTORY_RECORD_SIZE];
    let archive = ZipArchive::from_file(file, &mut buffer).map_err(zip_error)?;
    if archive.end_offset() > container_length {
        return Err(ArchiveError::corrupt(
            "ZIP comment extends past end of file",
        ));
    }
    // The disk number and central-directory start disk in the end record must both be zero.
    let mut disks = [0; 4];
    archive
        .get_ref()
        .read_exact_at(&mut disks, archive.eocd_offset() + 4)
        .map_err(zip_io)?;
    if disks != [0; 4] {
        return Err(ArchiveError::Unsupported("split ZIP archive"));
    }
    let directory_offset = archive.directory_offset();
    if archive.eocd_offset() - directory_offset > tree.limits.max_metadata_bytes {
        return Err(ArchiveError::Limit("ZIP central directory size"));
    }
    if archive.entries_hint() > tree.limits.max_entries as u64 {
        return Err(ArchiveError::Limit("archive record count"));
    }
    let mut entries = archive.entries(&mut buffer);
    let mut count = 0;
    while let Some(entry) = entries.next_entry().map_err(zip_error)? {
        tree.record()?;
        count += 1;
        let flags = entry.flags();
        if flags.is_encrypted() || flags.has_strong_encryption() || flags.is_masked() {
            return Err(ArchiveError::Encrypted);
        }
        let length = entry.uncompressed_size_hint();
        tree.member_length(length)?;
        let compressed = entry.compressed_size_hint();
        let local = archive.get_entry(entry.wayfinder()).map_err(zip_error)?;
        let (start, end) = local.compressed_data_range();
        if start > directory_offset || end > directory_offset {
            return Err(ArchiveError::corrupt(
                "ZIP member extends into the central directory",
            ));
        }
        let mode = entry.mode();
        let kind = if mode.is_symlink() {
            EntryKind::Symlink
        } else if entry.is_dir() || mode.value() & 0o170000 == 0o040000 {
            EntryKind::Directory
        } else if matches!(mode.value() & 0o170000, 0 | 0o100000) {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        tree.add(
            entry.file_path().as_ref(),
            Member {
                kind,
                length,
                modified: timestamp(entry.last_modified()),
                compressed: Some(compressed),
            },
        )?;
    }
    if count != archive.entries_hint() {
        return Err(ArchiveError::corrupt(
            "ZIP central directory entry count does not match",
        ));
    }
    Ok(())
}

fn timestamp(time: ZipDateTimeKind) -> Option<SystemTime> {
    // DOS timestamps describe a wall clock without a time zone. Avoid implying UTC.
    let ZipDateTimeKind::Utc(time) = time else {
        return None;
    };
    let seconds = time.to_unix();
    let base = if seconds < 0 {
        UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))
    } else {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))
    }?;
    base.checked_add(Duration::from_nanos(u64::from(time.nanosecond())))
}

fn zip_error(error: rawzip::Error) -> ArchiveError {
    match error.into_kind() {
        rawzip::ErrorKind::IO(error) => zip_io(error),
        kind => ArchiveError::corrupt(format!("ZIP: {kind}")),
    }
}

fn zip_io(error: io::Error) -> ArchiveError {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        ArchiveError::corrupt(format!("ZIP: {error}"))
    } else {
        ArchiveError::Io(error)
    }
}
