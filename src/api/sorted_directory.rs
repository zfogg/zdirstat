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
pub struct SortedDirectoryPage {
    pub watermark: Revision,
    pub directory: IndexedEntry,
    pub children: Vec<IndexedEntry>,
    pub total: u64,
    pub next: Option<EntryId>,
    pub previous: Option<EntryId>,
}

type SortKey = (bool, i128, PathBuf, EntryId);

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
        DirectorySort::Modified | DirectorySort::ModifiedAscending => {
            row.entry.modified_at.map(timestamp)
        }
        DirectorySort::Created | DirectorySort::CreatedAscending => {
            row.entry.created_at.map(timestamp)
        }
    };
    let descending = matches!(
        sort,
        DirectorySort::Size | DirectorySort::Modified | DirectorySort::Created
    );
    (
        value.is_none(),
        if descending {
            -value.unwrap_or_default()
        } else {
            value.unwrap_or_default()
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
