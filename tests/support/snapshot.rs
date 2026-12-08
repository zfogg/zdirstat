use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use zdirstat::snapshot::{
    ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind, ObjectId,
    ScanIssue, Snapshot, SnapshotTimes,
};

pub const ROOT: EntryId = EntryId(1);
pub const DOCS: EntryId = EntryId(2);
pub const RECENT: EntryId = EntryId(3);
pub const OLD: EntryId = EntryId(4);
pub const ARCHIVE: EntryId = EntryId(5);
pub const TINY: EntryId = EntryId(6);
pub const ALIAS: EntryId = EntryId(7);
pub const UNKNOWN: EntryId = EntryId(8);

pub fn reference_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

pub fn days_ago(days: u64) -> SystemTime {
    reference_time() - Duration::from_secs(days * 86_400)
}

fn sizes(apparent: u64, allocated: u64) -> ByteSizes {
    ByteSizes {
        apparent: Bytes::Known(apparent),
        allocated: Bytes::Known(allocated),
    }
}

fn entry(id: EntryId, parent: Option<EntryId>, path: PathBuf, bytes: ByteSizes) -> Entry {
    Entry {
        id,
        parent,
        path,
        kind: EntryKind::File,
        object: None,
        observed_bytes: bytes,
        subtree_bytes: bytes,
        descendants: Counts::default(),
        observed_at: Some(reference_time() - Duration::from_secs(5)),
        modified_at: None,
        created_at: None,
        coverage: Coverage::Complete,
        stale: false,
    }
}

pub fn snapshot(root: &Path) -> Snapshot {
    let docs = root.join("docs");
    let shared_object = ObjectId { volume: 1, file: 9 };
    let entries = [
        Entry {
            kind: EntryKind::Directory,
            subtree_bytes: ByteSizes {
                apparent: Bytes::Partial(156),
                allocated: Bytes::Partial(80),
            },
            descendants: Counts {
                files: 6,
                directories: 1,
            },
            coverage: Coverage::Partial,
            ..entry(ROOT, None, root.into(), sizes(0, 0))
        },
        Entry {
            kind: EntryKind::Directory,
            subtree_bytes: sizes(96, 48),
            descendants: Counts {
                files: 2,
                directories: 0,
            },
            modified_at: Some(days_ago(2)),
            ..entry(DOCS, Some(ROOT), docs.clone(), sizes(0, 0))
        },
        Entry {
            modified_at: Some(days_ago(0)),
            created_at: Some(days_ago(3)),
            ..entry(RECENT, Some(DOCS), docs.join("current.txt"), sizes(32, 8))
        },
        Entry {
            object: Some(shared_object),
            modified_at: Some(days_ago(45)),
            ..entry(OLD, Some(DOCS), docs.join("old.dat"), sizes(64, 40))
        },
        Entry {
            modified_at: Some(days_ago(10)),
            ..entry(ARCHIVE, Some(ROOT), root.join("archive"), sizes(40, 24))
        },
        Entry {
            modified_at: Some(days_ago(31)),
            ..entry(TINY, Some(ROOT), root.join("tiny"), sizes(8, 8))
        },
        Entry {
            object: Some(shared_object),
            subtree_bytes: sizes(0, 0),
            modified_at: Some(days_ago(45)),
            ..entry(ALIAS, Some(ROOT), root.join("alias.dat"), sizes(64, 40))
        },
        Entry {
            coverage: Coverage::Partial,
            ..entry(
                UNKNOWN,
                Some(ROOT),
                root.join("unknown"),
                ByteSizes {
                    apparent: Bytes::Known(12),
                    allocated: Bytes::Unknown,
                },
            )
        },
    ];
    Snapshot::new(
        ROOT,
        entries,
        SnapshotTimes {
            started_at: reference_time() - Duration::from_secs(10),
            finished_at: reference_time(),
            reference_at: reference_time(),
        },
        ByteAttribution::OncePerObject,
        vec![ScanIssue {
            path: root.join("blocked"),
            kind: ErrorKind::PermissionDenied,
            message: "could not inspect entry".into(),
        }],
    )
    .unwrap()
}
