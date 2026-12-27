use crate::{
    index::{Error, IndexedEntry, Read, Revision},
    snapshot::{ByteMetric, Bytes, EntryId, EntryKind},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectorySort {
    Name,
    Size,
    /// Treemap order: descending measured weight, then stable entry ID.
    TreemapWeight,
    SizeAscending,
    Modified,
    ModifiedAscending,
    Created,
    CreatedAscending,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SortedDirectoryRequest {
    #[serde(with = "super::codec::path")]
    pub root: PathBuf,
    pub directory: EntryId,
    pub watermark: Revision,
    pub sort: DirectorySort,
    pub metric: ByteMetric,
    pub after: Option<EntryId>,
    pub before: Option<EntryId>,
    /// Start with the last page when no cursor is provided.
    #[serde(default)]
    pub last: bool,
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootSortedDirectoryRequest {
    #[serde(with = "super::codec::path")]
    pub root: PathBuf,
    pub directory: EntryId,
    pub revision: Revision,
    pub sort: DirectorySort,
    pub metric: ByteMetric,
    pub after: Option<EntryId>,
    pub before: Option<EntryId>,
    /// Start with the last page when no cursor is provided.
    #[serde(default)]
    pub last: bool,
    pub limit: u32,
}

impl RootSortedDirectoryRequest {
    pub(crate) fn into_sorted_directory_request(
        self,
        root: PathBuf,
        watermark: Revision,
    ) -> SortedDirectoryRequest {
        SortedDirectoryRequest {
            root,
            directory: self.directory,
            watermark,
            sort: self.sort,
            metric: self.metric,
            after: self.after,
            before: self.before,
            last: self.last,
            limit: self.limit,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SortedDirectoryPage {
    pub watermark: Revision,
    pub directory: IndexedEntry,
    pub children: Vec<IndexedEntry>,
    pub total: u64,
    pub next: Option<EntryId>,
    pub previous: Option<EntryId>,
}

type SortKey = (bool, i128, EntryId, PathBuf, EntryId);

fn timestamp(value: SystemTime) -> i128 {
    match value.duration_since(UNIX_EPOCH) {
        Ok(value) => value.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    }
}

fn sort_key(row: &IndexedEntry, sort: DirectorySort, metric: ByteMetric) -> SortKey {
    let value = match sort {
        DirectorySort::Name => Some(0),
        DirectorySort::Size | DirectorySort::SizeAscending => {
            match row.entry.subtree_bytes.get(metric) {
                Bytes::Known(bytes) | Bytes::Partial(bytes) => Some(i128::from(bytes)),
                Bytes::Unknown => None,
            }
        }
        DirectorySort::TreemapWeight => Some(match row.entry.subtree_bytes.get(metric) {
            Bytes::Known(bytes) | Bytes::Partial(bytes) => i128::from(bytes),
            Bytes::Unknown => 0,
        }),
        DirectorySort::Modified | DirectorySort::ModifiedAscending => {
            row.entry.modified_at.map(timestamp)
        }
        DirectorySort::Created | DirectorySort::CreatedAscending => {
            row.entry.created_at.map(timestamp)
        }
    };
    let descending = matches!(
        sort,
        DirectorySort::Size
            | DirectorySort::TreemapWeight
            | DirectorySort::Modified
            | DirectorySort::Created
    );
    (
        value.is_none(),
        if descending {
            -value.unwrap_or_default()
        } else {
            value.unwrap_or_default()
        },
        if sort == DirectorySort::TreemapWeight {
            row.entry.id
        } else {
            EntryId(0)
        },
        row.entry.path.clone(),
        row.entry.id,
    )
}

pub(crate) fn sorted_directory(
    read: &Read,
    request: &SortedDirectoryRequest,
) -> Result<Option<SortedDirectoryPage>, Error> {
    let Some(directory) = read
        .entry(&request.root, request.directory)?
        .filter(|row| row.entry.kind == EntryKind::Directory)
    else {
        return Ok(None);
    };
    let anchor_id = request.after.or(request.before);
    let anchor = match anchor_id {
        Some(id) => {
            let entry = read
                .entry(&request.root, id)?
                .filter(|row| row.entry.parent == Some(request.directory))
                .ok_or(Error::Invalid("invalid sorted directory cursor"))?;
            Some(sort_key(&entry, request.sort, request.metric))
        }
        None => None,
    };
    let reverse = request.before.is_some() || request.last;
    let capacity = request.limit as usize + 1;
    let mut retained = BTreeMap::<SortKey, IndexedEntry>::new();
    let mut total = 0u64;
    let mut after = None;
    loop {
        let batch = read.children_after(&request.root, request.directory, after, 512)?;
        if batch.is_empty() {
            break;
        }
        after = batch.last().map(|row| row.entry.id);
        for entry in batch {
            total = total
                .checked_add(1)
                .ok_or(Error::Invalid("directory child count overflow"))?;
            let key = sort_key(&entry, request.sort, request.metric);
            if anchor.as_ref().is_some_and(|anchor| {
                if reverse {
                    &key >= anchor
                } else {
                    &key <= anchor
                }
            }) {
                continue;
            }
            retained.insert(key, entry);
            if retained.len() > capacity {
                if reverse {
                    retained.pop_first();
                } else {
                    retained.pop_last();
                }
            }
        }
    }
    let overflow = retained.len() > request.limit as usize;
    if overflow {
        if reverse {
            retained.pop_first();
        } else {
            retained.pop_last();
        }
    }
    let children: Vec<_> = retained.into_values().collect();
    let previous = (request.after.is_some() || (reverse && overflow))
        .then(|| children.first().map(|entry| entry.entry.id))
        .flatten();
    let next = (request.before.is_some() || (!reverse && overflow))
        .then(|| children.last().map(|entry| entry.entry.id))
        .flatten();
    Ok(Some(SortedDirectoryPage {
        watermark: read.watermark(),
        directory,
        children,
        total,
        next,
        previous,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Counts, Coverage, Entry};

    fn row(id: u64, path: &str, value: Bytes) -> IndexedEntry {
        let bytes = ByteSizes {
            apparent: value,
            allocated: value,
        };
        IndexedEntry {
            entry: Entry {
                id: EntryId(id),
                parent: None,
                path: PathBuf::from(path),
                kind: EntryKind::File,
                object: None,
                observed_bytes: bytes,
                subtree_bytes: bytes,
                descendants: Counts::default(),
                observed_at: None,
                modified_at: None,
                created_at: None,
                coverage: Coverage::Complete,
                stale: false,
            },
            links: None,
            direct_coverage: Coverage::Complete,
            newest_file_mtime: None,
            earliest_file_birth: None,
        }
    }

    #[test]
    fn treemap_order_uses_zero_for_unknown_and_id_for_weight_ties() {
        let key = |entry: &IndexedEntry| {
            sort_key(entry, DirectorySort::TreemapWeight, ByteMetric::Apparent)
        };
        let positive = row(9, "z", Bytes::Partial(1));
        let unknown = row(1, "z", Bytes::Unknown);
        let zero = row(2, "a", Bytes::Known(0));
        assert!(key(&positive) < key(&unknown));
        assert!(key(&unknown) < key(&zero));
    }
}
