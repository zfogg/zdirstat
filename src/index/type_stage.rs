//! Disk-backed, revision-pinned cohort aggregation for remote type windows.
use super::{
    Error, IndexedEntry, NativePath, Read, Revision,
    generated::{
        FindTypeStageCohort, InsertTypeStageCohort, PageTypeStageCohorts, UpdateTypeStageCohort,
    },
    queries::{self, ReadQuery, WriteQuery},
};
use crate::{
    accounting::sum,
    api::{
        AgeBuckets, TypeCohort, TypeKey,
        type_summary::{self, AgeAccumulator},
    },
    map::{Glyphs, escape_label},
    snapshot::{ByteMetric, ByteSizes, Bytes, Coverage, EntryId, EntryKind},
};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltTypes {
    pub watermark: Revision,
    pub directory: IndexedEntry,
    #[serde(with = "crate::api::codec::time")]
    pub reference_at: SystemTime,
    pub files: u64,
    pub apparent_age: AgeBuckets,
    pub allocated_age: AgeBuckets,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeBuildPage {
    pub watermark: Revision,
    pub next: Option<EntryId>,
    pub complete: bool,
    pub summary: Option<BuiltTypes>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeRankSort {
    Type,
    Count,
    Size,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeRankSpec {
    pub metric: ByteMetric,
    pub sort: TypeRankSort,
    pub search: String,
    pub after: Option<TypeKey>,
    pub before: Option<TypeKey>,
    #[serde(default)]
    pub last: bool,
    pub limit: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedTypes {
    pub cohorts: Vec<TypeCohort>,
    pub next: Option<TypeKey>,
    pub previous: Option<TypeKey>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeRankPage {
    pub watermark: Revision,
    pub next_offset: Option<u64>,
    pub result: Option<RankedTypes>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeLookupRow {
    pub key: TypeKey,
    pub cohort: Option<TypeCohort>,
}
type RankKey = (bool, Reverse<u64>, Reverse<bool>, TypeKey);
struct RankState {
    token: u64,
    spec: TypeRankSpec,
    anchor: Option<RankKey>,
    expected: u64,
    last_offset: Option<u64>,
    last_page: Option<TypeRankPage>,
    retained: BTreeMap<RankKey, TypeCohort>,
    done: bool,
    reverse: bool,
}
pub(crate) struct TypeStage {
    connection: rusqlite::Connection,
    _file: tempfile::TempPath,
    root: PathBuf,
    directory: IndexedEntry,
    watermark: Revision,
    reference: SystemTime,
    count: i64,
    files: u64,
    apparent: AgeAccumulator,
    allocated: AgeAccumulator,
    expected: Option<EntryId>,
    last_input: Option<Option<EntryId>>,
    last_build: Option<TypeBuildPage>,
    built: bool,
    rank_serial: u64,
    rank: Option<RankState>,
}
fn stage_key(key: &TypeKey) -> Vec<u8> {
    match key {
        TypeKey::NoExtension => vec![0],
        TypeKey::Extension(value) => {
            let mut key = vec![1];
            key.extend(NativePath::new(Path::new(value)).0);
            key
        }
    }
}
fn rank_key(cohort: &TypeCohort, spec: &TypeRankSpec) -> RankKey {
    let (unknown, amount, known) = match spec.sort {
        TypeRankSort::Type => (false, 0, false),
        TypeRankSort::Count => (false, cohort.files, false),
        TypeRankSort::Size => match cohort.bytes.get(spec.metric) {
            Bytes::Known(n) => (false, n, true),
            Bytes::Partial(n) => (false, n, false),
            Bytes::Unknown => (true, 0, false),
        },
    };
    (unknown, Reverse(amount), Reverse(known), cohort.key.clone())
}
fn matches_search(key: &TypeKey, search: &str) -> bool {
    if search.is_empty() {
        return true;
    }
    let (label, mime) = match key {
        TypeKey::NoExtension => ("No extension".to_owned(), None),
        TypeKey::Extension(ext) => {
            let label = format!(".{}", escape_label(ext, Glyphs::Utf8));
            let mime = ext.to_str().and_then(|extension| {
                let guess = mime_guess2::from_ext(extension);
                let mut hints = guess.iter_raw();
                let first = hints.next()?;
                hints.all(|other| other == first).then_some(first)
            });
            (label, mime)
        }
    };
    label.to_lowercase().contains(search) || mime.is_some_and(|value| value.contains(search))
}
fn cancelled(cancel: &dyn Fn() -> bool) -> Result<(), Error> {
    if cancel() {
        Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into())
    } else {
        Ok(())
    }
}
impl TypeStage {
    pub(crate) fn new(
        directory: &Path,
        root: PathBuf,
        browse: IndexedEntry,
        watermark: Revision,
        reference: SystemTime,
    ) -> Result<Self, Error> {
        let file = tempfile::Builder::new()
            .prefix("zdirstat-types-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let connection = rusqlite::Connection::open(&file)?;
        queries::batch(
            &connection,
            "CreateTypeStage",
            include_str!("../../sql/type_stage.sql"),
        )?;
        Ok(Self {
            connection,
            _file: file,
            root,
            directory: browse,
            watermark,
            reference,
            count: 0,
            files: 0,
            apparent: AgeAccumulator::default(),
            allocated: AgeAccumulator::default(),
            expected: None,
            last_input: None,
            last_build: None,
            built: false,
            rank_serial: 0,
            rank: None,
        })
    }
    fn check(&self, read: &Read) -> Result<(), Error> {
        if read.watermark() != self.watermark {
            return Err(Error::Conflict {
                expected: self.watermark,
                actual: read.watermark(),
            });
        }
        Ok(())
    }
    fn get(&self, key: &TypeKey) -> Result<Option<TypeCohort>, Error> {
        let key = stage_key(key);
        FindTypeStageCohort::builder()
            .key(&key)
            .build()
            .optional(&self.connection)?
            .map(|row| {
                serde_json::from_slice(&row.cohort)
                    .map_err(|_| Error::Invalid("invalid staged type cohort"))
            })
            .transpose()
    }
    fn effective(&self, mut cohort: TypeCohort) -> TypeCohort {
        if self.apparent.partial {
            cohort.coverage = Coverage::Partial;
        }
        cohort
    }
    pub(crate) fn build(
        &mut self,
        read: &Read,
        after: Option<EntryId>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<TypeBuildPage, Error> {
        self.check(read)?;
        cancelled(cancel)?;
        if self.last_input == Some(after) {
            return Ok(self.last_build.as_ref().expect("cached build page").clone());
        }
        if self.built || after != self.expected {
            return Err(Error::Invalid("invalid type build cursor"));
        }
        let rows = read.entries_after(&self.root, after, 512)?;
        let next = if rows.len() == 512 {
            rows.last().map(|row| row.entry.id)
        } else {
            None
        };
        let mut apparent = self.apparent.clone();
        let mut allocated = self.allocated.clone();
        let mut count = self.count;
        let mut files = self.files;
        queries::batch(&self.connection, "BeginTypeBuild", "BEGIN IMMEDIATE")?;
        let result = (|| {
            for row in rows {
                cancelled(cancel)?;
                if !row.entry.path.starts_with(&self.directory.entry.path) {
                    continue;
                }
                apparent.observe(&row, ByteMetric::Apparent, self.reference);
                allocated.observe(&row, ByteMetric::Allocated, self.reference);
                if row.entry.kind != EntryKind::File {
                    continue;
                }
                files = files
                    .checked_add(1)
                    .ok_or(Error::Invalid("type file count overflow"))?;
                let key = type_summary::key(&row);
                let existing = self.get(&key)?;
                let mut cohort = existing.clone().unwrap_or(TypeCohort {
                    key: key.clone(),
                    files: 0,
                    bytes: ByteSizes {
                        apparent: Bytes::Known(0),
                        allocated: Bytes::Known(0),
                    },
                    coverage: Coverage::Complete,
                });
                cohort.files = cohort
                    .files
                    .checked_add(1)
                    .ok_or(Error::Invalid("type file count overflow"))?;
                cohort.bytes.apparent =
                    sum(cohort.bytes.apparent, row.entry.subtree_bytes.apparent);
                cohort.bytes.allocated =
                    sum(cohort.bytes.allocated, row.entry.subtree_bytes.allocated);
                if row.entry.stale
                    || row.entry.coverage != Coverage::Complete
                    || !matches!(row.entry.subtree_bytes.apparent, Bytes::Known(_))
                    || !matches!(row.entry.subtree_bytes.allocated, Bytes::Known(_))
                {
                    cohort.coverage = Coverage::Partial;
                }
                let native = stage_key(&key);
                let data = serde_json::to_vec(&cohort)
                    .map_err(|_| Error::Invalid("cannot encode type cohort"))?;
                if existing.is_some() {
                    UpdateTypeStageCohort::builder()
                        .key(&native)
                        .cohort(&data)
                        .build()
                        .execute(&self.connection)?;
                } else {
                    count = count
                        .checked_add(1)
                        .ok_or(Error::Invalid("type cohort count overflow"))?;
                    InsertTypeStageCohort::builder()
                        .position(count)
                        .key(&native)
                        .cohort(&data)
                        .build()
                        .execute(&self.connection)?;
                }
            }
            cancelled(cancel)?;
            Ok::<_, Error>(())
        })();
        if let Err(error) = result {
            let _ = queries::batch(&self.connection, "RollbackTypeBuild", "ROLLBACK");
            return Err(error);
        }
        if let Err(error) = queries::batch(&self.connection, "CommitTypeBuild", "COMMIT") {
            let _ = queries::batch(&self.connection, "RollbackTypeBuild", "ROLLBACK");
            return Err(error.into());
        }
        self.apparent = apparent;
        self.allocated = allocated;
        self.count = count;
        self.files = files;
        self.expected = next;
        self.built = next.is_none();
        let summary = self.built.then(|| BuiltTypes {
            watermark: self.watermark,
            directory: self.directory.clone(),
            reference_at: self.reference,
            files: self.files,
            apparent_age: self.apparent.clone().finish(
                ByteMetric::Apparent,
                self.directory.entry.subtree_bytes.apparent,
            ),
            allocated_age: self.allocated.clone().finish(
                ByteMetric::Allocated,
                self.directory.entry.subtree_bytes.allocated,
            ),
        });
        let page = TypeBuildPage {
            watermark: self.watermark,
            next,
            complete: self.built,
            summary,
        };
        self.last_input = Some(after);
        self.last_build = Some(page.clone());
        Ok(page)
    }
    pub(crate) fn lookup(
        &self,
        read: &Read,
        keys: Vec<TypeKey>,
    ) -> Result<Vec<TypeLookupRow>, Error> {
        self.check(read)?;
        if !self.built || keys.len() > 512 {
            return Err(Error::Invalid(
                "type summary is not ready or lookup is too large",
            ));
        }
        keys.into_iter()
            .map(|key| {
                Ok(TypeLookupRow {
                    cohort: self.get(&key)?.map(|cohort| self.effective(cohort)),
                    key,
                })
            })
            .collect()
    }
    pub(crate) fn rank_start(&mut self, read: &Read, mut spec: TypeRankSpec) -> Result<u64, Error> {
        self.check(read)?;
        if !self.built
            || !(1..=512).contains(&spec.limit)
            || (spec.after.is_some() && spec.before.is_some())
            || (spec.last && (spec.after.is_some() || spec.before.is_some()))
        {
            return Err(Error::Invalid(
                "type summary is not ready or invalid rank size",
            ));
        }
        spec.search = spec.search.to_lowercase();
        let anchor = match spec.after.as_ref().or(spec.before.as_ref()) {
            Some(key) => {
                let cohort = self
                    .get(key)?
                    .filter(|_| matches_search(key, &spec.search))
                    .ok_or(Error::Invalid("invalid type rank cursor"))?;
                Some(rank_key(&cohort, &spec))
            }
            None => None,
        };
        self.rank_serial = self
            .rank_serial
            .checked_add(1)
            .ok_or(Error::Invalid("type rank serial overflow"))?;
        let token = self.rank_serial;
        let reverse = spec.before.is_some() || spec.last;
        self.rank = Some(RankState {
            token,
            spec,
            anchor,
            expected: 0,
            last_offset: None,
            last_page: None,
            retained: BTreeMap::new(),
            done: false,
            reverse,
        });
        Ok(token)
    }
    pub(crate) fn has_rank(&self, token: u64) -> bool {
        self.rank.as_ref().is_some_and(|rank| rank.token == token)
    }
    pub(crate) fn rank_step(
        &mut self,
        read: &Read,
        token: u64,
        offset: u64,
        cancel: &dyn Fn() -> bool,
    ) -> Result<TypeRankPage, Error> {
        self.check(read)?;
        cancelled(cancel)?;
        let state = self
            .rank
            .as_ref()
            .filter(|state| state.token == token)
            .ok_or(Error::Invalid("invalid type rank token"))?;
        if state.last_offset == Some(offset) {
            return Ok(state.last_page.as_ref().expect("cached rank page").clone());
        }
        if state.done || state.expected != offset || offset > i64::MAX as u64 {
            return Err(Error::Invalid("invalid type rank offset"));
        }
        let rows = PageTypeStageCohorts::builder()
            .after(offset as i64)
            .limit(512)
            .build()
            .map_bounded(&self.connection, 512, |row| {
                let cohort: TypeCohort = serde_json::from_slice(&row.cohort)
                    .map_err(|_| Error::Invalid("invalid staged type cohort"))?;
                Ok((row.position, cohort))
            })?;
        let mut retained = state.retained.clone();
        for (_, cohort) in &rows {
            cancelled(cancel)?;
            if !matches_search(&cohort.key, &state.spec.search) {
                continue;
            }
            let key = rank_key(cohort, &state.spec);
            if state.anchor.as_ref().is_some_and(|anchor| {
                if state.reverse {
                    key >= *anchor
                } else {
                    key <= *anchor
                }
            }) {
                continue;
            }
            retained.insert(key, cohort.clone());
            if retained.len() > state.spec.limit as usize + 1 {
                if state.reverse {
                    retained.pop_first();
                } else {
                    retained.pop_last();
                }
            }
        }
        cancelled(cancel)?;
        let complete = rows.len() < 512;
        let next_offset = if complete {
            None
        } else {
            rows.last().map(|(position, _)| *position as u64)
        };
        let result = if complete {
            let overflow = retained.len() > state.spec.limit as usize;
            if overflow {
                if state.reverse {
                    retained.pop_first();
                } else {
                    retained.pop_last();
                }
            }
            let cohorts: Vec<_> = retained
                .values()
                .cloned()
                .map(|row| self.effective(row))
                .collect();
            let previous = (state.spec.after.is_some() || (state.reverse && overflow))
                .then(|| cohorts.first().map(|row| row.key.clone()))
                .flatten();
            let next = (state.spec.before.is_some() || (!state.reverse && overflow))
                .then(|| cohorts.last().map(|row| row.key.clone()))
                .flatten();
            Some(RankedTypes {
                cohorts,
                next,
                previous,
            })
        } else {
            None
        };
        let page = TypeRankPage {
            watermark: self.watermark,
            next_offset,
            result,
        };
        let state = self.rank.as_mut().expect("rank remains active");
        state.last_offset = Some(offset);
        state.last_page = Some(page.clone());
        state.done = complete;
        state.expected = next_offset.unwrap_or(offset);
        if !complete {
            state.retained = retained;
        } else {
            state.retained.clear();
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Index;
    use std::{cell::Cell, fs, ops::ControlFlow};

    #[test]
    fn ranking_orders_unknown_and_partial_sizes_consistently() {
        let spec = TypeRankSpec {
            metric: ByteMetric::Apparent,
            sort: TypeRankSort::Size,
            search: String::new(),
            after: None,
            before: None,
            last: false,
            limit: 10,
        };
        let cohort = |name: &str, size| TypeCohort {
            key: TypeKey::Extension(name.into()),
            files: 1,
            bytes: ByteSizes {
                apparent: size,
                allocated: size,
            },
            coverage: Coverage::Complete,
        };
        let known = cohort("z", Bytes::Known(4));
        let partial = cohort("a", Bytes::Partial(4));
        let unknown = cohort("b", Bytes::Unknown);
        assert!(rank_key(&known, &spec) < rank_key(&partial, &spec));
        assert!(rank_key(&partial, &spec) < rank_key(&unknown, &spec));
    }

    #[test]
    fn cancelled_build_and_rank_do_not_advance_or_duplicate_cohorts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        for i in 0..12 {
            fs::write(root.join(format!("f.e{i}")), b"x").unwrap();
        }
        let index = Index::open(temp.path().join("db")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let browse = read.by_path(&root, &root).unwrap().unwrap();
        let mut stage = TypeStage::new(
            temp.path(),
            root.clone(),
            browse,
            read.watermark(),
            read.root_reference(&root).unwrap().unwrap(),
        )
        .unwrap();
        let calls = Cell::new(0usize);
        assert!(
            stage
                .build(&read, None, &|| {
                    calls.set(calls.get() + 1);
                    calls.get() > 4
                })
                .is_err()
        );
        let built = stage.build(&read, None, &|| false).unwrap();
        assert!(built.complete);
        assert_eq!(built.summary.unwrap().files, 12);
        let token = stage
            .rank_start(
                &read,
                TypeRankSpec {
                    metric: ByteMetric::Apparent,
                    sort: TypeRankSort::Type,
                    search: String::new(),
                    after: None,
                    before: None,
                    last: false,
                    limit: 20,
                },
            )
            .unwrap();
        let calls = Cell::new(0usize);
        assert!(
            stage
                .rank_step(&read, token, 0, &|| {
                    calls.set(calls.get() + 1);
                    calls.get() > 4
                })
                .is_err()
        );
        let ranked = stage
            .rank_step(&read, token, 0, &|| false)
            .unwrap()
            .result
            .unwrap();
        assert_eq!(ranked.cohorts.len(), 12);
        assert!(ranked.cohorts.iter().all(|cohort| cohort.files == 1));
    }
}
