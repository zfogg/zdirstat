//! Windows metadata fast path extracted from Dust v1.2.8, commit
//! 09f8f43d21d5706baa62375c966fbe33c29a38f1, src/platform.rs.
//! Copyright 2023 Andrew Boot; licensed under Apache-2.0. The original
//! license is in third-party/dust/LICENSE. Modified: renamed the function
//! and types, and kept only the metadata conversion needed by zdirstat.
//!
//! Dust's `MetadataTuple`, `InodeAndDevice`, and `FileTime` become
//! `DustMetadataTuple`, `DustInodeAndDevice`, and `DustFileTime`;
//! `tuple_from_metadata` and `filetime_to_unix_seconds` gain `dust_` prefixes.
//!
//! A Windows NTFS warm-cache trial on the 20,000-file fixture in
//! docs/scan-performance.md interleaved seven full CLI runs on a loaded host.
//! The old scanner's median was 4.291 s, an experimental integration of this
//! conversion was 3.377 s (21% faster), and Dust 1.2.8 was 2.723 s. This
//! comparison is noisy and is not a cold-cache result. The experimental
//! integration failed hard-link identity and allocation tests. Therefore this
//! extraction is currently test-only; it is not the production scan path.

type DustInodeAndDevice = (u64, u64);
type DustFileTime = (i64, i64, i64);
pub(super) type DustMetadataTuple = (u64, Option<DustInodeAndDevice>, DustFileTime);

fn dust_filetime_to_unix_seconds(filetime: u64) -> i64 {
    const TICKS_PER_SECOND: i128 = 10_000_000;
    const UNIX_EPOCH_FILETIME: i128 = 116_444_736_000_000_000;

    ((i128::from(filetime) - UNIX_EPOCH_FILETIME).div_euclid(TICKS_PER_SECOND)) as i64
}

pub(super) fn dust_tuple_from_metadata(
    md: &std::fs::Metadata,
    use_apparent_size: bool,
) -> Option<DustMetadataTuple> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
    const FILE_ATTRIBUTE_READONLY: u32 = 0x01;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x02;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x04;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x00000200;
    const FILE_ATTRIBUTE_PINNED: u32 = 0x00080000;
    const FILE_ATTRIBUTE_UNPINNED: u32 = 0x00100000;
    const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x00040000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x00400000;
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x00001000;
    // normally FILE_ATTRIBUTE_SPARSE_FILE would be enough, however Windows sometimes likes to mask it out. see: https://stackoverflow.com/q/54560454
    const IS_PROBABLY_ONEDRIVE: u32 = FILE_ATTRIBUTE_SPARSE_FILE
        | FILE_ATTRIBUTE_PINNED
        | FILE_ATTRIBUTE_UNPINNED
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        | FILE_ATTRIBUTE_OFFLINE;
    let attr_filtered = md.file_attributes()
        & !(FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_SYSTEM);
    if ((attr_filtered & FILE_ATTRIBUTE_ARCHIVE) != 0
        || (attr_filtered & FILE_ATTRIBUTE_DIRECTORY) != 0
        || md.file_attributes() == FILE_ATTRIBUTE_NORMAL)
        && !((attr_filtered & IS_PROBABLY_ONEDRIVE != 0) && use_apparent_size)
    {
        Some((
            md.len(),
            None,
            (
                dust_filetime_to_unix_seconds(md.last_write_time()),
                dust_filetime_to_unix_seconds(md.last_access_time()),
                dust_filetime_to_unix_seconds(md.creation_time()),
            ),
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dust_sizing_reports_length_but_not_hard_link_identity() {
        let tree = tempfile::tempdir().unwrap();
        let original = tree.path().join("original");
        let alias = tree.path().join("alias");
        std::fs::write(&original, b"dust sizing").unwrap();
        std::fs::hard_link(&original, &alias).unwrap();
        let first = dust_tuple_from_metadata(&std::fs::metadata(original).unwrap(), true).unwrap();
        let second = dust_tuple_from_metadata(&std::fs::metadata(alias).unwrap(), true).unwrap();
        assert_eq!(first.0, 11);
        assert_eq!(second.0, 11);
        assert_eq!(first.1, None);
        assert_eq!(second.1, None);
    }
}
