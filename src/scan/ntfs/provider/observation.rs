//! Convert raw NTFS MFT entries into scan observations and byte measurements.
use std::{path::Path, time::SystemTime};

use ntfs_mft::{MftFieldState, RawMftEntry};

use super::super::self as ntfs;
use crate::scan::*;

pub(super) fn present_complete(state: MftFieldState) -> bool {
    matches!(state, MftFieldState::Present { complete: true })
}

pub(super) fn object_id(entry: &RawMftEntry, volume: u64) -> ObjectId {
    #[cfg(windows)]
    let file = u128::from(entry.file_reference.get());
    #[cfg(not(windows))]
    let file = u128::from(entry.record_number);
    ObjectId { volume, file }
}

pub(in crate::scan::ntfs) fn entry_kind(entry: &RawMftEntry) -> EntryKind {
    if entry.is_reparse_point && (entry.is_directory || entry.reparse_tag == Some(0xA000_000C)) {
        EntryKind::Symlink
    } else if entry.is_directory {
        EntryKind::Directory
    } else {
        EntryKind::File
    }
}

pub(in crate::scan::ntfs) fn observation(
    path: &Path,
    entry: &RawMftEntry,
    evidence: &ntfs::MftEvidence,
    volume: u64,
) -> Observation {
    observation_owned(path.to_owned(), entry, evidence, volume)
}

pub(in crate::scan::ntfs) fn observation_owned(
    path: PathBuf,
    entry: &RawMftEntry,
    evidence: &ntfs::MftEvidence,
    volume: u64,
) -> Observation {
    let (kind, bytes, timestamps_complete) = record_measurements(entry, evidence);
    let timestamp = |value: ntfs_mft::Filetime| {
        (timestamps_complete && !value.is_zero())
            .then(|| value.to_system_time())
            .flatten()
    };
    Observation {
        path,
        kind,
        object: Some(object_id(entry, volume)),
        links: Some(entry.hard_link_count.into()),
        bytes,
        observed_at: SystemTime::now(),
        modified_at: timestamp(entry.si_modified),
        created_at: timestamp(entry.si_created),
    }
}

/// Interpret a parsed record without allocating a path or reading the clock.
pub(in crate::scan::ntfs) fn record_measurements(
    entry: &RawMftEntry,
    evidence: &ntfs::MftEvidence,
) -> (EntryKind, ByteSizes, bool) {
    let kind = entry_kind(entry);
    let data = evidence.metadata.map(|metadata| metadata.unnamed_data);
    // A directory's native size can include its index allocation. An absent
    // unnamed $DATA stream does not prove that its native size is zero.
    let size = if kind == EntryKind::Directory
        || evidence.changed_or_unreadable
        || (entry.is_reparse_point && kind == EntryKind::File)
    {
        None
    } else {
        match data {
            Some(MftFieldState::Present { complete: true }) => Some(entry.real_size),
            Some(MftFieldState::Absent) => Some(0),
            _ => None,
        }
    };
    let allocated = if size.is_none() {
        Bytes::Unknown
    } else if entry.is_compressed || entry.is_sparse {
        evidence
            .physical_allocation
            .map_or(Bytes::Unknown, Bytes::Known)
    } else if entry.is_resident {
        resident_allocation(entry.real_size)
    } else {
        Bytes::Known(entry.allocated_size)
    };
    let timestamps_complete = !evidence.changed_or_unreadable
        && evidence
            .metadata
            .is_some_and(|metadata| present_complete(metadata.standard_information));
    (
        kind,
        ByteSizes {
            apparent: size.map_or(Bytes::Unknown, Bytes::Known),
            allocated,
        },
        timestamps_complete,
    )
}

pub(super) fn resident_allocation(size: u64) -> Bytes {
    #[cfg(windows)]
    {
        // NTFS reports resident allocations in 8-byte units. The open file may
        // have reserved more than its current EOF, so only claim a lower bound.
        size.checked_add(7)
            .map_or(Bytes::Unknown, |value| Bytes::Partial(value & !7))
    }
    #[cfg(not(windows))]
    {
        // Drivers differ in how they report resident data as allocated blocks.
        let _ = size;
        Bytes::Unknown
    }
}
