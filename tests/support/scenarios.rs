use std::{
    io::{self, ErrorKind},
    path::Path,
    time::{Duration, SystemTime},
};

use zdirstat::{
    map::AgeBand,
    snapshot::{
        ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind,
        LocalSnapshotProvider, ObjectId, ScanIssue, Snapshot, SnapshotTimes,
    },
};

use super::{
    disposable_tree::{HOSTILE_NAME, SPARSE_BYTES, WIDE_NAME},
    snapshot::{days_ago, reference_time},
};

pub const ROOT: EntryId = EntryId(1);
pub const MIXED: EntryId = EntryId(2);
pub const OLD: EntryId = EntryId(3);
pub const NEWEST: EntryId = EntryId(4);
pub const DAY: EntryId = EntryId(5);
pub const MONTH: EntryId = EntryId(6);
pub const SPARSE: EntryId = EntryId(7);
pub const ALIAS: EntryId = EntryId(8);
pub const MISSING_TIME: EntryId = EntryId(9);
pub const FUTURE: EntryId = EntryId(10);
pub const ADJACENT: EntryId = EntryId(11);

/// Expected tile age and age-evidence coverage, independent of scan coverage.
pub const AGE_CASES: [(EntryId, AgeBand, Coverage); 9] = [
    (MIXED, AgeBand::Recent, Coverage::Partial),
    (OLD, AgeBand::Old, Coverage::Complete),
    (NEWEST, AgeBand::Recent, Coverage::Complete),
    (DAY, AgeBand::Middle, Coverage::Complete),
    (MONTH, AgeBand::Middle, Coverage::Complete),
    (SPARSE, AgeBand::Old, Coverage::Complete),
    (ALIAS, AgeBand::Old, Coverage::Complete),
    (MISSING_TIME, AgeBand::Unknown, Coverage::Unobserved),
    (FUTURE, AgeBand::Unknown, Coverage::Unobserved),
];
/// Ramps in recent, middle, old, unknown order.
pub const ASCII_RAMP: [char; 4] = ['#', ':', '.', '?'];
pub const UTF8_RAMP: [char; 4] = ['▓', '▒', '░', '·'];

pub const WIDE: (u16, u16) = (120, 40);
pub const STANDARD: (u16, u16) = (80, 24);
pub const SMALL_SPLIT: (u16, u16) = (40, 12);
pub const TOO_SMALL: (u16, u16) = (12, 4);

#[derive(Clone, Copy)]
pub enum MixedRevision {
    Initial,
    NewestRemoved,
}

/// The same relative paths as the real tree, plus observations the host may not support.
/// The synthetic allocated sizes deliberately reverse the apparent ordering of old and sparse.
pub fn mixed_snapshot(root: &Path, revision: MixedRevision) -> Snapshot {
    let mixed = root.join("mixed");
    let adjacent = root.join("adjacent");
    let mut old = file(
        OLD,
        MIXED,
        &mixed,
        "old.dat",
        sizes(4096, 8192),
        Some(days_ago(45)),
    );
    old.object = Some(ObjectId { volume: 1, file: 2 });
    let mut alias = old.clone();
    alias.id = ALIAS;
    alias.parent = Some(ROOT);
    alias.path = root.join("old-link.dat");
    alias.subtree_bytes = sizes(0, 0);

    let newest = file(
        NEWEST,
        MIXED,
        &mixed,
        WIDE_NAME,
        sizes(1, 4096),
        Some(reference_time() - Duration::from_secs(60)),
    );
    let (newest_bytes, newest_allocation, newest_count) = match revision {
        MixedRevision::Initial => (1, 4096, 1),
        MixedRevision::NewestRemoved => (0, 0, 0),
    };

    let mut entries = vec![
        directory(
            ROOT,
            None,
            root,
            partial_sizes(
                SPARSE_BYTES + 4176 + newest_bytes,
                32_768 + newest_allocation,
            ),
            7 + newest_count,
            2,
        ),
        directory(
            MIXED,
            Some(ROOT),
            &mixed,
            partial_sizes(4096 + newest_bytes, 8192 + newest_allocation),
            1 + newest_count,
            0,
        ),
        directory(ADJACENT, Some(ROOT), &adjacent, sizes(64, 8192), 2, 0),
        old,
        file(
            DAY,
            ADJACENT,
            &adjacent,
            "day.txt",
            sizes(32, 4096),
            Some(days_ago(1)),
        ),
        file(
            MONTH,
            ADJACENT,
            &adjacent,
            "month.txt",
            sizes(32, 4096),
            Some(days_ago(30)),
        ),
        file(
            SPARSE,
            ROOT,
            root,
            "sparse.dat",
            sizes(SPARSE_BYTES, 4096),
            Some(days_ago(31)),
        ),
        alias,
        file(MISSING_TIME, ROOT, root, HOSTILE_NAME, sizes(8, 6144), None),
        file(
            FUTURE,
            ROOT,
            root,
            "future.txt",
            sizes(8, 6144),
            Some(reference_time() + Duration::from_secs(1)),
        ),
    ];
    if matches!(revision, MixedRevision::Initial) {
        entries.push(newest);
    }
    freeze(
        entries,
        vec![ScanIssue {
            path: mixed.join("blocked"),
            kind: ErrorKind::PermissionDenied,
            message: "fixture refused discovery".into(),
        }],
    )
}

pub const CROWD_SIZE: u64 = 2048;
pub const CROWDED_BRANCH: EntryId = EntryId(2);
pub const CROWDED_NESTED: EntryId = EntryId(3);

/// Two sibling sets of 2048 tiny files, each with a heavy sibling. Opening the
/// nested directory repeats the same grouping problem at a different root.
pub fn crowded_snapshot(root: &Path) -> Snapshot {
    let branch = root.join("crowd");
    let nested = branch.join("nested");
    let per_directory_bytes = CROWD_SIZE + 16_384;
    let mut entries = vec![
        directory(
            ROOT,
            None,
            root,
            sizes(2 * per_directory_bytes, 2 * per_directory_bytes),
            2 * (CROWD_SIZE + 1),
            2,
        ),
        directory(
            CROWDED_BRANCH,
            Some(ROOT),
            &branch,
            sizes(2 * per_directory_bytes, 2 * per_directory_bytes),
            2 * (CROWD_SIZE + 1),
            1,
        ),
        directory(
            CROWDED_NESTED,
            Some(CROWDED_BRANCH),
            &nested,
            sizes(per_directory_bytes, per_directory_bytes),
            CROWD_SIZE + 1,
            0,
        ),
    ];
    for (parent, path, first_id) in [
        (CROWDED_BRANCH, &branch, 4),
        (CROWDED_NESTED, &nested, 5 + CROWD_SIZE),
    ] {
        entries.push(file(
            EntryId(first_id),
            parent,
            path,
            WIDE_NAME,
            sizes(16_384, 16_384),
            Some(days_ago(31)),
        ));
        for index in 0..CROWD_SIZE {
            entries.push(file(
                EntryId(first_id + 1 + index),
                parent,
                path,
                &format!("tiny-{index:04}"),
                sizes(1, 1),
                Some(days_ago(31)),
            ));
        }
    }
    freeze(entries, Vec::new())
}

pub fn empty_snapshot(root: &Path) -> Snapshot {
    freeze([directory(ROOT, None, root, sizes(0, 0), 0, 0)], Vec::new())
}

/// In-process provider for renderers that need observations unavailable on disk.
pub struct InjectedSnapshot(pub Snapshot);

impl LocalSnapshotProvider for InjectedSnapshot {
    type Error = io::Error;

    fn open(&self, root: &Path) -> io::Result<Snapshot> {
        if root != self.0.root().path {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "fixture root does not match",
            ));
        }
        Ok(self.0.clone())
    }
}

fn sizes(apparent: u64, allocated: u64) -> ByteSizes {
    ByteSizes {
        apparent: Bytes::Known(apparent),
        allocated: Bytes::Known(allocated),
    }
}

fn partial_sizes(apparent: u64, allocated: u64) -> ByteSizes {
    ByteSizes {
        apparent: Bytes::Partial(apparent),
        allocated: Bytes::Partial(allocated),
    }
}

fn file(
    id: EntryId,
    parent: EntryId,
    path: &Path,
    name: &str,
    bytes: ByteSizes,
    modified_at: Option<SystemTime>,
) -> Entry {
    Entry {
        id,
        parent: Some(parent),
        path: path.join(name),
        kind: EntryKind::File,
        object: None,
        observed_bytes: bytes,
        subtree_bytes: bytes,
        descendants: Counts::default(),
        observed_at: Some(reference_time()),
        modified_at,
        created_at: None,
        coverage: Coverage::Complete,
        stale: false,
    }
}

fn directory(
    id: EntryId,
    parent: Option<EntryId>,
    path: &Path,
    subtree_bytes: ByteSizes,
    files: u64,
    directories: u64,
) -> Entry {
    Entry {
        id,
        parent,
        path: path.into(),
        kind: EntryKind::Directory,
        object: None,
        observed_bytes: sizes(0, 0),
        subtree_bytes,
        descendants: Counts { files, directories },
        observed_at: Some(reference_time()),
        modified_at: Some(days_ago(10)),
        created_at: None,
        coverage: if matches!(subtree_bytes.apparent, Bytes::Partial(_)) {
            Coverage::Partial
        } else {
            Coverage::Complete
        },
        stale: false,
    }
}

fn freeze(entries: impl IntoIterator<Item = Entry>, issues: Vec<ScanIssue>) -> Snapshot {
    Snapshot::new(
        ROOT,
        entries,
        SnapshotTimes {
            started_at: reference_time() - Duration::from_secs(1),
            finished_at: reference_time(),
            reference_at: reference_time(),
        },
        ByteAttribution::OncePerObject,
        issues,
    )
    .unwrap()
}
