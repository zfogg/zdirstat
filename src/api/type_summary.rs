use crate::{
    accounting::sum,
    index::{Error, IndexedEntry, Read, Revision},
    snapshot::{ByteMetric, ByteSizes, Bytes, Coverage, EntryId, EntryKind},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    ops::ControlFlow,
    path::PathBuf,
    time::{Duration, SystemTime},
};

/// Native filename suffix identity, using the same classification as the index.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", content = "extension", rename_all = "snake_case")]
pub enum TypeKey {
    NoExtension,
    Extension(#[serde(with = "super::codec::query_text")] OsString),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeSummaryRequest {
    #[serde(with = "super::codec::path")]
    pub root: PathBuf,
    pub browse_id: EntryId,
    pub watermark: Revision,
    pub after: Option<TypeKey>,
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeCohort {
    pub key: TypeKey,
    pub files: u64,
    pub bytes: ByteSizes,
    pub coverage: Coverage,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AgeBuckets {
    pub metric: ByteMetric,
    pub total: Bytes,
    pub coverage: Coverage,
    pub recent: u64,
    pub middle: u64,
    pub old: u64,
    pub unknown_mtime: u64,
    pub other: u64,
    pub files_with_incomplete_sizes: u64,
    pub unattributed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeSummary {
    pub watermark: Revision,
    #[serde(with = "super::codec::time")]
    pub reference_at: SystemTime,
    pub directory: IndexedEntry,
    pub cohorts: Vec<TypeCohort>,
    pub next: Option<TypeKey>,
    pub apparent_age: AgeBuckets,
    pub allocated_age: AgeBuckets,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeMembersRequest {
    #[serde(with = "super::codec::path")]
    pub root: PathBuf,
    pub browse_id: EntryId,
    pub watermark: Revision,
    pub keys: Vec<TypeKey>,
    #[serde(default, with = "super::codec::optional_path")]
    pub after: Option<PathBuf>,
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeMember {
    pub indexed: IndexedEntry,
    /// The selected file followed by its parents up to and including browse_id.
    pub ancestry: Vec<IndexedEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeMembers {
    pub watermark: Revision,
    pub entries: Vec<TypeMember>,
    #[serde(with = "super::codec::optional_path")]
    pub next: Option<PathBuf>,
}

pub(crate) fn key(entry: &IndexedEntry) -> TypeKey {
    crate::file_type::extension(&entry.entry.path).map_or(TypeKey::NoExtension, TypeKey::Extension)
}

#[derive(Default, Clone)]
pub(crate) struct AgeAccumulator {
    recent: u128,
    middle: u128,
    old: u128,
    unknown: u128,
    incomplete: u64,
    pub(crate) partial: bool,
}

impl AgeAccumulator {
    pub(crate) fn observe(
        &mut self,
        entry: &IndexedEntry,
        metric: ByteMetric,
        reference: SystemTime,
    ) {
        self.partial |= entry.entry.coverage != Coverage::Complete || entry.entry.stale;
        if entry.entry.kind != EntryKind::File {
            return;
        }
        let bytes = entry.entry.subtree_bytes.get(metric);
        self.incomplete += u64::from(!matches!(bytes, Bytes::Known(_)));
        let amount = match bytes {
            Bytes::Known(value) | Bytes::Partial(value) => value,
            Bytes::Unknown => 0,
        };
        let bucket = match entry
            .entry
            .modified_at
            .and_then(|time| reference.duration_since(time).ok())
        {
            Some(age) if age < Duration::from_secs(86400) => &mut self.recent,
            Some(age) if age <= Duration::from_secs(30 * 86400) => &mut self.middle,
            Some(_) => &mut self.old,
            None => &mut self.unknown,
        };
        *bucket += u128::from(amount);
    }

    pub(crate) fn finish(self, metric: ByteMetric, total: Bytes) -> AgeBuckets {
        let measured = match total {
            Bytes::Known(value) | Bytes::Partial(value) => value,
            Bytes::Unknown => 0,
        };
        let sum = self.recent + self.middle + self.old + self.unknown;
        let reconciles = sum <= u128::from(measured);
        let coverage = match total {
            Bytes::Unknown => Coverage::Unobserved,
            Bytes::Partial(_) => Coverage::Partial,
            Bytes::Known(_) if self.partial || self.incomplete != 0 || !reconciles => {
                Coverage::Partial
            }
            Bytes::Known(_) => Coverage::Complete,
        };
        let (recent, middle, old, unknown_mtime, other, unattributed) = if reconciles {
            (
                self.recent as u64,
                self.middle as u64,
                self.old as u64,
                self.unknown as u64,
                measured - sum as u64,
                0,
            )
        } else {
            (0, 0, 0, 0, 0, measured)
        };
        AgeBuckets {
            metric,
            total,
            coverage,
            recent,
            middle,
            old,
            unknown_mtime,
            other,
            files_with_incomplete_sizes: self.incomplete,
            unattributed,
        }
    }
}

pub(crate) fn summary(
    read: &Read,
    request: &TypeSummaryRequest,
) -> Result<Option<TypeSummary>, Error> {
    let Some(directory) = read
        .entry(&request.root, request.browse_id)?
        .filter(|entry| entry.entry.kind == EntryKind::Directory)
    else {
        return Ok(None);
    };
    let Some(reference) = read.root_reference(&request.root)? else {
        return Ok(None);
    };
    let scope = directory.entry.path.clone();
    let mut groups = BTreeMap::<TypeKey, TypeCohort>::new();
    let mut apparent = AgeAccumulator::default();
    let mut allocated = AgeAccumulator::default();
    let capacity = request.limit as usize + 1;
    read.visit_query_entries(&request.root, Some(&scope), None, &mut |entry| -> Result<
        _,
        Error,
    > {
        apparent.observe(&entry, ByteMetric::Apparent, reference);
        allocated.observe(&entry, ByteMetric::Allocated, reference);
        if entry.entry.kind != EntryKind::File {
            return Ok(ControlFlow::Continue(()));
        }
        let key = key(&entry);
        if request.after.as_ref().is_some_and(|after| key <= *after) {
            return Ok(ControlFlow::Continue(()));
        }
        if !groups.contains_key(&key) && groups.len() == capacity {
            if groups
                .last_key_value()
                .is_some_and(|(last, _)| key >= *last)
            {
                return Ok(ControlFlow::Continue(()));
            }
            groups.pop_last();
        }
        let cohort = groups.entry(key.clone()).or_insert_with(|| TypeCohort {
            key,
            files: 0,
            bytes: ByteSizes {
                apparent: Bytes::Known(0),
                allocated: Bytes::Known(0),
            },
            coverage: Coverage::Complete,
        });
        cohort.files += 1;
        cohort.bytes.apparent = sum(cohort.bytes.apparent, entry.entry.subtree_bytes.apparent);
        cohort.bytes.allocated = sum(cohort.bytes.allocated, entry.entry.subtree_bytes.allocated);
        if entry.entry.coverage != Coverage::Complete
            || entry.entry.stale
            || !matches!(entry.entry.subtree_bytes.apparent, Bytes::Known(_))
            || !matches!(entry.entry.subtree_bytes.allocated, Bytes::Known(_))
        {
            cohort.coverage = Coverage::Partial;
        }
        Ok(ControlFlow::Continue(()))
    })?;
    let mut cohorts = groups.into_values().collect::<Vec<_>>();
    if apparent.partial {
        for cohort in &mut cohorts {
            cohort.coverage = Coverage::Partial;
        }
    }
    let next = if cohorts.len() > request.limit as usize {
        cohorts.pop();
        cohorts.last().map(|row| row.key.clone())
    } else {
        None
    };
    Ok(Some(TypeSummary {
        watermark: read.watermark(),
        reference_at: reference,
        apparent_age: apparent.finish(ByteMetric::Apparent, directory.entry.subtree_bytes.apparent),
        allocated_age: allocated.finish(
            ByteMetric::Allocated,
            directory.entry.subtree_bytes.allocated,
        ),
        directory,
        cohorts,
        next,
    }))
}

pub(crate) fn members(
    read: &Read,
    request: &TypeMembersRequest,
) -> Result<Option<TypeMembers>, Error> {
    let Some(directory) = read
        .entry(&request.root, request.browse_id)?
        .filter(|entry| entry.entry.kind == EntryKind::Directory)
    else {
        return Ok(None);
    };
    let scope = directory.entry.path.clone();
    if let Some(after) = &request.after {
        let valid = read.by_path(&request.root, after)?.is_some_and(|entry| {
            after.starts_with(&scope)
                && entry.entry.kind == EntryKind::File
                && request.keys.contains(&key(&entry))
        });
        if !valid {
            return Err(Error::Invalid("invalid type-member cursor"));
        }
    }
    let start = request
        .after
        .as_ref()
        .map(|path| crate::index::native_path_key(path));
    let mut entries = Vec::new();
    read.visit_query_entries(
        &request.root,
        Some(&scope),
        start.as_deref(),
        &mut |entry| -> Result<_, Error> {
            if entry.entry.kind != EntryKind::File
                || start
                    .as_ref()
                    .is_some_and(|after| crate::index::native_path_key(&entry.entry.path) <= *after)
                || !request.keys.contains(&key(&entry))
            {
                return Ok(ControlFlow::Continue(()));
            }
            let ancestry = read.ancestry(&request.root, entry.entry.id)?;
            let scope_index = ancestry
                .iter()
                .position(|ancestor| ancestor.entry.id == request.browse_id)
                .ok_or(Error::Invalid(
                    "type member is outside its indexed ancestry",
                ))?;
            let ancestry = ancestry.into_iter().take(scope_index + 1).collect();
            entries.push(TypeMember {
                indexed: entry,
                ancestry,
            });
            Ok(if entries.len() > request.limit as usize {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        },
    )?;
    let next = if entries.len() > request.limit as usize {
        entries.pop();
        entries.last().map(|entry| entry.indexed.entry.path.clone())
    } else {
        None
    };
    Ok(Some(TypeMembers {
        watermark: read.watermark(),
        entries,
        next,
    }))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Index;

    #[test]
    fn complete_scoped_cohorts_and_members_cross_multiple_pages() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        for i in 0..260 {
            std::fs::write(nested.join(format!("item-{i:04}.TXT")), b"x").unwrap();
        }
        std::fs::write(root.join("outside.txt"), b"x").unwrap();
        std::fs::write(nested.join("Makefile"), b"xx").unwrap();
        let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap().unwrap();
        let read = index.read().unwrap();
        let browse = read.by_path(&root, &nested).unwrap().unwrap();
        let request = TypeSummaryRequest {
            root: root.clone(),
            browse_id: browse.entry.id,
            watermark: read.watermark(),
            after: None,
            limit: 1,
        };
        let first = summary(&read, &request).unwrap().unwrap();
        assert_eq!(first.cohorts.len(), 1);
        assert_eq!(first.cohorts[0].key, TypeKey::NoExtension);
        assert_eq!(first.cohorts[0].files, 1);
        assert_eq!(
            first.apparent_age.total,
            browse.entry.subtree_bytes.apparent
        );
        let snapshot = read.snapshot(&root).unwrap().unwrap();
        for (metric, got) in [
            (ByteMetric::Apparent, first.apparent_age),
            (ByteMetric::Allocated, first.allocated_age),
        ] {
            let expected =
                crate::map::ModificationBytes::for_directory(&snapshot, browse.entry.id, metric)
                    .unwrap();
            assert_eq!(got.total, expected.total);
            assert_eq!(got.coverage, expected.coverage);
            assert_eq!(
                (
                    got.recent,
                    got.middle,
                    got.old,
                    got.unknown_mtime,
                    got.other,
                    got.unattributed
                ),
                (
                    expected.recent,
                    expected.middle,
                    expected.old,
                    expected.unknown_mtime,
                    expected.other,
                    expected.unattributed
                )
            );
            assert_eq!(
                got.files_with_incomplete_sizes,
                expected.files_with_incomplete_sizes as u64
            );
        }
        let second = summary(
            &read,
            &TypeSummaryRequest {
                after: first.next,
                ..request
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(second.cohorts[0].key, TypeKey::Extension("txt".into()));
        assert_eq!(second.cohorts[0].files, 260);
        assert_eq!(second.cohorts[0].bytes.apparent, Bytes::Known(260));
        let mut request = TypeMembersRequest {
            root: root.clone(),
            browse_id: browse.entry.id,
            watermark: read.watermark(),
            keys: vec![TypeKey::Extension("txt".into())],
            after: None,
            limit: 64,
        };
        let mut count = 0;
        loop {
            let page = members(&read, &request).unwrap().unwrap();
            for item in &page.entries {
                assert_eq!(
                    item.ancestry.first().unwrap().entry.id,
                    item.indexed.entry.id
                );
                assert_eq!(item.ancestry.last().unwrap().entry.id, browse.entry.id);
            }
            count += page.entries.len();
            match page.next {
                Some(next) => request.after = Some(next),
                None => break,
            }
        }
        assert_eq!(count, 260);
    }
}
