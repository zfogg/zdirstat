//! Disk-backed staging and exact revision-pinned accounting for marked paths.
use super::{
    Error, IndexedEntry, NativePath, Read, Revision,
    generated::{AppendSelectionMark, FindSelectionMark, ReadSelectionMark},
    queries::{self, ReadQuery, WriteQuery},
};
use crate::{
    accounting::{incomplete, sum},
    snapshot::{ByteSizes, Bytes, Coverage, Entry, EntryKind, ObjectId},
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionMark {
    #[serde(with = "crate::api::codec::path")]
    pub path: PathBuf,
    pub object: Option<ObjectId>,
    pub kind: EntryKind,
    #[serde(with = "crate::api::codec::optional_time")]
    pub created: Option<SystemTime>,
}
impl SelectionMark {
    fn matches(&self, entry: &Entry) -> bool {
        self.path == entry.path
            && self.object.is_some()
            && self.object == entry.object
            && self.kind == entry.kind
            && self.created == entry.created_at
    }
}
#[derive(Debug, Serialize, Deserialize)]
pub struct SelectionResult {
    pub watermark: Revision,
    pub marks: u64,
    pub files: u64,
    pub directories: u64,
    pub other: u64,
    pub unresolved: u64,
    pub sizes: ByteSizes,
    /// This confirms indexed identities only; cleanup still requires its own review and revalidation.
    pub identities_resolved: bool,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct SelectionMember {
    pub mark: SelectionMark,
    pub indexed: Option<IndexedEntry>,
    pub ancestry: Vec<IndexedEntry>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct SelectionPage {
    pub watermark: Revision,
    pub identities_resolved: bool,
    pub members: Vec<SelectionMember>,
    pub next: Option<u64>,
}
/// The backing file is private, deleted on drop, and grows with the marks rather than RAM.
pub struct SelectionStage {
    connection: rusqlite::Connection,
    _file: tempfile::TempPath,
    root: PathBuf,
    root_identity: Option<ObjectId>,
    watermark: Revision,
    count: u64,
    identities_resolved: Option<bool>,
}
impl SelectionStage {
    pub fn new(
        directory: &Path,
        root: PathBuf,
        root_identity: Option<ObjectId>,
        watermark: Revision,
    ) -> Result<Self, Error> {
        let file = tempfile::Builder::new()
            .prefix("zdirstat-selection-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let connection = rusqlite::Connection::open(&file)?;
        queries::batch(
            &connection,
            "CreateSelectionStage",
            include_str!("../../sql/selection_stage.sql"),
        )?;
        Ok(Self {
            connection,
            _file: file,
            root,
            root_identity,
            watermark,
            count: 0,
            identities_resolved: None,
        })
    }
    pub fn check_revision(&self, read: &Read) -> Result<(), Error> {
        if read.watermark() != self.watermark {
            return Err(Error::Conflict {
                expected: self.watermark,
                actual: read.watermark(),
            });
        }
        Ok(())
    }
    pub fn count(&self) -> u64 {
        self.count
    }
    pub fn append(&mut self, offset: u64, marks: &[SelectionMark]) -> Result<(), Error> {
        if self.identities_resolved.is_some() {
            return Err(Error::Invalid("selection is already finalized"));
        }
        if offset != self.count {
            return Err(Error::Invalid("selection batch offset mismatch"));
        }
        let end = self
            .count
            .checked_add(marks.len() as u64)
            .filter(|n| *n <= i64::MAX as u64)
            .ok_or(Error::Invalid("too many selection marks"))?;
        queries::batch(&self.connection, "BeginSelectionBatch", "BEGIN IMMEDIATE")?;
        let result = (|| {
            for (offset, mark) in marks.iter().enumerate() {
                let key = NativePath::new(&mark.path);
                let bytes = serde_json::to_vec(mark)
                    .map_err(|_| Error::Invalid("cannot encode selection mark"))?;
                let result = AppendSelectionMark::builder()
                    .position((self.count + offset as u64) as i64)
                    .path(&key.0)
                    .mark(&bytes)
                    .build()
                    .execute(&self.connection);
                match result {
                    Err(rusqlite::Error::SqliteFailure(code, _))
                        if code.code == rusqlite::ErrorCode::ConstraintViolation =>
                    {
                        return Err(Error::Invalid("duplicate selection path"));
                    }
                    Err(error) => return Err(error.into()),
                    Ok(_) => {}
                }
            }
            Ok::<_, Error>(())
        })();
        match result {
            Ok(()) => {
                if let Err(error) =
                    queries::batch(&self.connection, "CommitSelectionBatch", "COMMIT")
                {
                    let _ = queries::batch(&self.connection, "RollbackSelectionBatch", "ROLLBACK");
                    return Err(error.into());
                }
                self.count = end;
                Ok(())
            }
            Err(error) => {
                let _ = queries::batch(&self.connection, "RollbackSelectionBatch", "ROLLBACK");
                Err(error)
            }
        }
    }
    fn mark(&self, position: u64) -> Result<SelectionMark, Error> {
        let row = ReadSelectionMark::builder()
            .position(position as i64)
            .build()
            .one(&self.connection)?;
        serde_json::from_slice(&row.mark)
            .map_err(|_| Error::Invalid("invalid staged selection mark"))
    }
    fn marked(&self, path: &Path) -> Result<Option<SelectionMark>, Error> {
        let key = NativePath::new(path);
        let row = FindSelectionMark::builder()
            .path(&key.0)
            .build()
            .optional(&self.connection)?;
        row.map(|row| {
            serde_json::from_slice(&row.mark)
                .map_err(|_| Error::Invalid("invalid staged selection mark"))
        })
        .transpose()
    }
    fn entry(
        &self,
        read: &Read,
        mark: &SelectionMark,
        root_valid: bool,
    ) -> Result<Option<Entry>, Error> {
        if !root_valid
            || mark.path == self.root
            || !mark.path.starts_with(&self.root)
            || mark
                .path
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        {
            return Ok(None);
        }
        let entry = read
            .by_path(&self.root, &mark.path)?
            .map(|row| row.entry)
            .filter(|entry| mark.matches(entry));
        let Some(entry) = entry else {
            return Ok(None);
        };
        let ancestry = read.ancestry(&self.root, entry.id)?;
        if ancestry
            .last()
            .is_none_or(|ancestor| ancestor.entry.path != self.root)
        {
            return Ok(None);
        }
        Ok(Some(entry))
    }
    pub fn page(&self, read: &Read, offset: u64, limit: u32) -> Result<SelectionPage, Error> {
        if self.identities_resolved.is_none() || offset > self.count || limit == 0 || limit > 512 {
            return Err(Error::Invalid("invalid selection page"));
        }
        if read.watermark() != self.watermark {
            return Err(Error::Conflict {
                expected: self.watermark,
                actual: read.watermark(),
            });
        }
        let root_valid = self.root_identity.is_some()
            && read.by_path(&self.root, &self.root)?.is_some_and(|row| {
                row.entry.object == self.root_identity && row.entry.kind == EntryKind::Directory
            });
        let end = self.count.min(offset.saturating_add(u64::from(limit)));
        let mut members = Vec::with_capacity((end - offset) as usize);
        for position in offset..end {
            let mark = self.mark(position)?;
            let indexed = match self.entry(read, &mark, root_valid)? {
                Some(entry) => read.entry(&self.root, entry.id)?,
                None => None,
            };
            let ancestry = match &indexed {
                Some(row) => read.ancestry(&self.root, row.entry.id)?,
                None => Vec::new(),
            };
            members.push(SelectionMember {
                mark,
                indexed,
                ancestry,
            });
        }
        Ok(SelectionPage {
            watermark: self.watermark,
            identities_resolved: self.identities_resolved.unwrap_or(false),
            members,
            next: (end < self.count).then_some(end),
        })
    }
    pub fn resolve(&mut self, read: &Read) -> Result<SelectionResult, Error> {
        if read.watermark() != self.watermark {
            return Err(Error::Conflict {
                expected: self.watermark,
                actual: read.watermark(),
            });
        }
        let root_valid = self.root_identity.is_some()
            && read.by_path(&self.root, &self.root)?.is_some_and(|row| {
                row.entry.object == self.root_identity && row.entry.kind == EntryKind::Directory
            });
        let mut unresolved = 0u64;
        let mut files = 0u64;
        let mut directories = 0u64;
        let mut other = 0u64;
        let mut totals: Option<ByteSizes> = None;
        for i in 0..self.count {
            let mark = self.mark(i)?;
            match mark.kind {
                EntryKind::File => files += 1,
                EntryKind::Directory => directories += 1,
                _ => other += 1,
            }
            let Some(entry) = self.entry(read, &mark, root_valid)? else {
                unresolved += 1;
                continue;
            };
            let mut ancestor = entry.path.parent();
            let mut nested = false;
            while let Some(path) =
                ancestor.filter(|path| *path != self.root && path.starts_with(&self.root))
            {
                if let Some(parent_mark) = self.marked(path)?
                    && self
                        .entry(read, &parent_mark, root_valid)?
                        .is_some_and(|parent| parent.kind == EntryKind::Directory)
                {
                    nested = true;
                    break;
                }
                ancestor = path.parent();
            }
            if nested {
                continue;
            }
            let value = if entry.stale || entry.coverage != Coverage::Complete {
                incomplete(entry.subtree_bytes)
            } else {
                entry.subtree_bytes
            };
            totals = Some(match totals {
                Some(old) => ByteSizes {
                    apparent: sum(old.apparent, value.apparent),
                    allocated: sum(old.allocated, value.allocated),
                },
                None => value,
            });
        }
        let mut sizes = totals.unwrap_or(ByteSizes {
            apparent: Bytes::Unknown,
            allocated: Bytes::Unknown,
        });
        if unresolved > 0 {
            sizes = incomplete(sizes);
        }
        self.identities_resolved = Some(self.count > 0 && unresolved == 0);
        Ok(SelectionResult {
            watermark: self.watermark,
            marks: self.count,
            files,
            directories,
            other,
            unresolved,
            sizes,
            identities_resolved: self.count > 0 && unresolved == 0,
        })
    }
}
