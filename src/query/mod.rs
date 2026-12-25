use std::{
    collections::BinaryHeap,
    ffi::OsString,
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    candidates::{Reason, Report, Rules},
    index::{self, IndexedEntry, Revision},
    operation_metrics::{Count, Size, measured_as},
    snapshot::{ByteMetric, Bytes, EntryId, EntryKind, Snapshot},
    telemetry::{self, KeyValue, Outcome},
};

mod display;
mod managed;
pub(crate) mod matcher;
mod options;
pub use display::{bytes, time};
pub use managed::Managed;
pub use options::{Filters, absolute_scope};

pub type SourceError = Box<dyn std::error::Error + Send + Sync>;
pub const MAX_PAGE_SIZE: u32 = 1000;
const READ_SIZE: u32 = 512;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("query cancelled")]
    Cancelled,
    #[error("index revision changed from {} to {}; restart at the first page", .expected.0, .actual.0)]
    Changed {
        expected: Revision,
        actual: Revision,
    },
    #[error("index revision changed; restart at the first page")]
    Restart,
    #[error("no committed index root matches {0:?}")]
    Unindexed(PathBuf),
    #[error("the indexed path is no longer available")]
    MissingEntry,
    #[error("cleanup categories are unavailable from this index source")]
    NoCandidates,
    #[error("{0}")]
    Source(#[source] SourceError),
}

/// One consistent committed read. Remote adapters must check the watermark
/// on every primitive, including candidate membership and map snapshots.
pub trait Source {
    fn revision(&self) -> Revision;
    fn roots(&self) -> Result<Vec<PathBuf>, Error>;
    fn reference(&self, root: &Path) -> Result<SystemTime, Error>;
    fn entries(
        &self,
        root: &Path,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error>;
    fn snapshot(&self, root: &Path) -> Result<Option<Snapshot>, Error>;

    /// A source may seek in path order and stop once a path-ordered page is full.
    fn orders_by_native_path(&self) -> bool {
        false
    }

    /// Return false for an unindexed scope. The default consumes bounded ID
    /// pages, supporting clients that only expose the #7 primitive.
    fn visit(
        &self,
        root: &Path,
        scope: Option<&Path>,
        _start: Option<&[u8]>,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<ControlFlow<()>, Error>,
    ) -> Result<bool, Error> {
        let mut after = None;
        let mut seen = scope.is_none();
        loop {
            cancelled(cancel)?;
            let entries = self.entries(root, after, READ_SIZE)?;
            let length = entries.len();
            for indexed in entries {
                cancelled(cancel)?;
                after = Some(indexed.entry.id);
                if let Some(scope) = scope {
                    seen |= indexed.entry.path == scope;
                    if !indexed.entry.path.starts_with(scope) {
                        continue;
                    }
                }
                if visit(indexed)?.is_break() {
                    return Ok(seen);
                }
            }
            if length < READ_SIZE as usize {
                return Ok(seen);
            }
        }
    }

    fn candidates(
        &self,
        _root: &Path,
        _category: Option<&str>,
        _cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<CandidateMatch>, Error> {
        Err(Error::NoCandidates)
    }
}

/// The report and map operations shared by stdout and the terminal UI.
pub trait Backend: Send {
    /// Optional monotonic change signal for a source that publishes new views.
    fn changes(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicU64>> {
        None
    }

    /// Advances only when previously published views are no longer usable.
    fn invalidations(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicU64>> {
        None
    }

    /// Optional progress for a source still producing queryable results.
    fn live_progress(&self) -> Option<LiveProgress> {
        None
    }

    /// Materialize a bounded map for a live query source, when supported.
    fn live_snapshot(
        &self,
        _root: &Path,
        _cancel: &dyn Fn() -> bool,
    ) -> Result<(Revision, Snapshot), Error> {
        Err(Error::Invalid(
            "live map updates are unavailable for this source",
        ))
    }

    fn page(
        &self,
        query: &Query,
        limit: u32,
        cursor: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Page, Error>;

    fn jump(
        &self,
        hit: &Hit,
        revision: Revision,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Snapshot, Error>;
}

#[derive(Clone)]
pub struct LiveProgress {
    pub tracker: std::sync::Arc<crate::loading::LoadingTracker>,
    pub active: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Query a pinned, non-authoritative refresh publication without reading the
/// older committed index. The owner must discard it when its stream is invalidated.
pub struct Preview(pub crate::index::preview::PreviewHandle);

impl Backend for Preview {
    fn live_snapshot(
        &self,
        root: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(Revision, Snapshot), Error> {
        self.0.with_query_read(|read| {
            cancelled(cancel)?;
            let revision = read.watermark();
            let snapshot = read
                .snapshot_with(root, |_| {
                    if cancel() {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "map refresh cancelled",
                        )
                        .into())
                    } else {
                        Ok(())
                    }
                })
                .map_err(index_error)?
                .ok_or_else(|| Error::Unindexed(root.to_owned()))?;
            cancelled(cancel)?;
            Ok((revision, snapshot))
        })
    }
    fn page(
        &self,
        query: &Query,
        limit: u32,
        cursor: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Page, Error> {
        self.0
            .with_query_read(|read| rank_page(read, query, limit, cursor, cancel))
    }

    fn jump(
        &self,
        hit: &Hit,
        revision: Revision,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Snapshot, Error> {
        self.0.with_query_read(|read| {
            cancelled(cancel)?;
            check_revision(read, revision)?;
            let snapshot = read
                .snapshot_with(&hit.root, |_| {
                    if cancel() {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "map jump cancelled",
                        )
                        .into())
                    } else {
                        Ok(())
                    }
                })
                .map_err(index_error)?;
            cancelled(cancel)?;
            hit.check_snapshot(snapshot)
        })
    }
}

/// Each call opens a fresh, pinned, read-only SQLite transaction.
pub struct Local(pub PathBuf);

impl Local {
    fn open(&self) -> Result<index::Read, Error> {
        index::Index::read_existing(&self.0).map_err(|error| {
            Error::Source(format!("cannot read index {:?}: {error}", self.0).into())
        })
    }
}

impl Backend for Local {
    fn page(
        &self,
        query: &Query,
        limit: u32,
        cursor: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Page, Error> {
        measured_page("local", cursor, || {
            cancelled(cancel)?;
            rank_page(&self.open()?, query, limit, cursor, cancel)
        })
    }

    fn jump(
        &self,
        hit: &Hit,
        revision: Revision,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Snapshot, Error> {
        measured_as(
            "search.jump",
            || {
                cancelled(cancel)?;
                let read = self.open()?;
                check_revision(&read, revision)?;
                let snapshot = read
                    .snapshot_with(&hit.root, |_| {
                        if cancel() {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::Interrupted,
                                "map jump cancelled",
                            )
                            .into())
                        } else {
                            Ok(())
                        }
                    })
                    .map_err(index_error)?;
                cancelled(cancel)?;
                hit.check_snapshot(snapshot)
            },
            query_outcome,
        )
    }
}

#[derive(Debug, Clone)]
pub struct CandidateMatch {
    pub entry: EntryId,
    pub category: Reason,
    pub reason: String,
}

impl From<index::Error> for Error {
    fn from(error: index::Error) -> Self {
        Self::Source(Box::new(error))
    }
}

fn index_error(error: index::Error) -> Error {
    if matches!(&error, index::Error::Scan(error) if error.kind() == std::io::ErrorKind::Interrupted)
    {
        Error::Cancelled
    } else {
        error.into()
    }
}

impl Source for index::Read {
    fn revision(&self) -> Revision {
        self.watermark()
    }

    fn roots(&self) -> Result<Vec<PathBuf>, Error> {
        Ok(self.roots()?)
    }

    fn reference(&self, root: &Path) -> Result<SystemTime, Error> {
        self.reference_at(root)?
            .ok_or_else(|| Error::Unindexed(root.to_path_buf()))
    }

    fn entries(
        &self,
        root: &Path,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        Ok(self.entries_after(root, after, limit)?)
    }

    fn snapshot(&self, root: &Path) -> Result<Option<Snapshot>, Error> {
        Ok(self.snapshot(root)?)
    }

    fn candidates(
        &self,
        root: &Path,
        category: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<CandidateMatch>, Error> {
        let report = Report::from_index_cancellable(self, root, &Rules::default(), cancel)
            .map_err(index_error)?
            .ok_or_else(|| Error::Unindexed(root.to_path_buf()))?;
        Ok(report
            .candidates()
            .iter()
            .filter_map(|item| {
                let reason = item
                    .reasons
                    .iter()
                    .copied()
                    .filter(|reason| category.is_none_or(|category| reason.as_str() == category))
                    .min_by_key(|reason| reason.as_str())?;
                Some(CandidateMatch {
                    entry: item.id,
                    category: reason,
                    reason: reason.description().to_owned(),
                })
            })
            .collect())
    }

    fn orders_by_native_path(&self) -> bool {
        true
    }

    fn visit(
        &self,
        root: &Path,
        scope: Option<&Path>,
        start: Option<&[u8]>,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<ControlFlow<()>, Error>,
    ) -> Result<bool, Error> {
        measured_as(
            "sqlite.read",
            || {
                self.visit_query_entries(root, scope, start, &mut |entry| {
                    cancelled(cancel)?;
                    visit(entry)
                })
            },
            query_outcome,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum View {
    Search,
    Locate,
    List,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    #[default]
    Either,
    Name,
    Path,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Case {
    #[default]
    Platform,
    Sensitive,
    Insensitive,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    #[default]
    Match,
    Path,
    Size,
    Newest,
    Oldest,
    Type,
    Category,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub view: View,
    #[serde(with = "crate::api::codec::query_text")]
    pub text: OsString,
    #[serde(default, with = "crate::api::codec::optional_path")]
    pub scope: Option<PathBuf>,
    pub metric: ByteMetric,
    pub filters: Filters,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Match {
    ExactName,
    ExactPath,
    Name,
    Path,
    PatternName,
    PatternPath,
    Listed,
}

impl Match {
    pub fn label(self) -> &'static str {
        match self {
            Self::ExactName => "exact name",
            Self::ExactPath => "exact path",
            Self::Name => "name contains text",
            Self::Path => "path contains text",
            Self::PatternName => "name matches pattern",
            Self::PatternPath => "path matches pattern",
            Self::Listed => "listed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    #[serde(with = "crate::api::codec::path")]
    pub root: PathBuf,
    pub indexed: IndexedEntry,
    pub matched: Match,
    pub candidate_category: Option<Reason>,
    pub candidate_reason: Option<String>,
}

impl Hit {
    pub fn sizes(&self) -> crate::snapshot::ByteSizes {
        let entry = &self.indexed.entry;
        if entry.kind == EntryKind::Directory {
            entry.subtree_bytes
        } else {
            entry.observed_bytes
        }
    }

    pub fn modified(&self) -> Option<SystemTime> {
        if self.indexed.entry.kind == EntryKind::Directory {
            self.indexed.newest_file_mtime
        } else {
            self.indexed.entry.modified_at
        }
    }

    pub fn map(&self, source: &dyn Source, revision: Revision) -> Result<Snapshot, Error> {
        check_revision(source, revision)?;
        self.check_snapshot(source.snapshot(&self.root)?)
    }

    pub(crate) fn check_snapshot(&self, snapshot: Option<Snapshot>) -> Result<Snapshot, Error> {
        snapshot
            .filter(|snapshot| {
                snapshot
                    .entry(self.indexed.entry.id)
                    .is_some_and(|entry| entry.path == self.indexed.entry.path)
            })
            .ok_or(Error::MissingEntry)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Page {
    pub revision: Revision,
    #[serde(with = "crate::api::codec::time")]
    pub reference_at: SystemTime,
    pub hits: Vec<Hit>,
    pub next: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Key {
    // Unknown values sort last for numeric sorts. The remaining keys always
    // give an ascending total order, including through overlapping roots.
    unknown: bool,
    rank: u128,
    path: Vec<u8>,
    root: Vec<u8>,
    id: EntryId,
}

impl Key {
    pub(crate) fn for_hit(hit: &Hit, query: &Query, reference: SystemTime) -> Self {
        let value = match query.filters.sort {
            Sort::Match => Some(hit.matched as u128),
            Sort::Path => Some(0),
            Sort::Size => {
                measured(hit.sizes().get(query.metric)).map(|bytes| u128::from(u64::MAX - bytes))
            }
            Sort::Newest => age(hit, reference).map(|age| age.as_nanos()),
            Sort::Oldest => age(hit, reference).map(|age| u128::MAX - age.as_nanos()),
            Sort::Type => Some(match hit.indexed.entry.kind {
                EntryKind::Directory => 0,
                EntryKind::File => 1,
                EntryKind::Other => 2,
                EntryKind::Symlink => 3,
            }),
            Sort::Category => hit.candidate_category.map(|category| match category {
                Reason::Build => 0,
                Reason::Cache => 1,
                Reason::Large => 2,
                Reason::Temporary => 3,
            }),
        };
        Self {
            unknown: value.is_none(),
            rank: value.unwrap_or_default(),
            path: index::native_path_key(&hit.indexed.entry.path),
            root: index::native_path_key(&hit.root),
            id: hit.indexed.entry.id,
        }
    }
}

struct Ranked(Key, Hit);
impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    version: u8,
    revision: Revision,
    query: [u8; 32],
    key: Key,
}

pub fn page(
    source: &dyn Source,
    query: &Query,
    limit: u32,
    cursor: Option<&str>,
    cancel: &dyn Fn() -> bool,
) -> Result<Page, Error> {
    measured_page("index", cursor, || {
        rank_page(source, query, limit, cursor, cancel)
    })
}

fn query_outcome<T>(result: &Result<T, Error>) -> Outcome {
    match result {
        Ok(_) => Outcome::Success,
        Err(Error::Cancelled) => Outcome::Cancelled,
        Err(_) => Outcome::Error,
    }
}

fn measured_page(
    source: &'static str,
    cursor: Option<&str>,
    run: impl FnOnce() -> Result<Page, Error>,
) -> Result<Page, Error> {
    static PAGES: Count = Count::new("zdirstat.search.pages", "{page}");
    static RESULTS: Size = Size::new("zdirstat.search.results", "{result}");
    measured_as(
        "search.page",
        || {
            let result = run();
            if telemetry::enabled() {
                let attributes = [
                    KeyValue::new("search.source", source),
                    KeyValue::new(
                        "search.page",
                        if cursor.is_some() {
                            "continuation"
                        } else {
                            "first"
                        },
                    ),
                ];
                if let Ok(page) = &result {
                    PAGES.add(1, &attributes);
                    RESULTS.record(page.hits.len() as u64, &attributes);
                }
            }
            result
        },
        query_outcome,
    )
}

fn rank_page(
    source: &dyn Source,
    query: &Query,
    limit: u32,
    cursor: Option<&str>,
    cancel: &dyn Fn() -> bool,
) -> Result<Page, Error> {
    if !(1..=MAX_PAGE_SIZE).contains(&limit) {
        return Err(Error::Invalid("page size must be 1 through 1000"));
    }
    cancelled(cancel)?;
    if query.scope.as_ref().is_some_and(|scope| {
        !scope.is_absolute()
            || scope
                .components()
                .any(|part| part == std::path::Component::ParentDir)
    }) {
        return Err(Error::Invalid(
            "indexed scope must be absolute and contain no parent components",
        ));
    }
    query.filters.validate()?;
    let revision = source.revision();
    let digest = fingerprint(query);
    let cursor = cursor
        .map(|cursor| decode_cursor(cursor, digest))
        .transpose()?;
    if let Some(cursor) = &cursor {
        check_revision(source, cursor.revision)?;
    }
    let matcher = matcher::Matcher::new(query)?;
    let roots = source.roots()?;
    // If roots overlap, an explicit scope chooses its most specific owner.
    // A whole-index query keeps each independently observed root's identity.
    let (roots, scope) = if let Some(scope) = &query.scope {
        let (root, scope) = roots
            .into_iter()
            .filter_map(|root| scope_in_root(scope, &root).map(|scope| (root, scope)))
            .max_by_key(|(root, _)| root.components().count())
            .ok_or_else(|| Error::Unindexed(scope.clone()))?;
        (vec![root], Some(scope))
    } else {
        (roots, None)
    };
    let scope = scope.as_deref();
    let reference_at = roots
        .iter()
        .try_fold(None, |latest: Option<SystemTime>, root| {
            cancelled(cancel)?;
            let time = source.reference(root)?;
            Ok::<_, Error>(Some(latest.map_or(time, |latest| latest.max(time))))
        })?
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let capacity = limit as usize + 1;
    let mut result = BinaryHeap::with_capacity(capacity);
    let path_order = source.orders_by_native_path()
        && (query.filters.sort == Sort::Path
            || (query.filters.sort == Sort::Match
                && (query.view == View::List
                    || (query.text.is_empty() && !query.filters.pattern))));
    let start = cursor
        .as_ref()
        .filter(|_| path_order)
        .map(|cursor| cursor.key.path.as_slice());
    for root in roots {
        cancelled(cancel)?;
        let category = query.filters.category.as_deref();
        let candidates = (category.is_some() || query.filters.sort == Sort::Category)
            .then(|| {
                source.candidates(&root, category, cancel).map(|rows| {
                    rows.into_iter()
                        .map(|row| (row.entry, row))
                        .collect::<std::collections::HashMap<_, _>>()
                })
            })
            .transpose()?;
        let mut accepted = 0;
        let seen = source.visit(&root, scope, start, cancel, &mut |indexed| {
            let skip = Ok(ControlFlow::Continue(()));
            let entry = &indexed.entry;
            if !query.filters.hidden && hidden(&entry.path, &root) {
                return skip;
            }
            if let Some(kind) = query.filters.kind
                && entry.kind != kind
            {
                return skip;
            }
            let Some(matched) = matcher.matches(&entry.path, &root) else {
                return skip;
            };
            let candidate = candidates.as_ref().and_then(|rows| rows.get(&entry.id));
            if category.is_some() && candidate.is_none() {
                return skip;
            }
            let hit = Hit {
                root: root.clone(),
                indexed,
                matched,
                candidate_category: candidate.map(|row| row.category),
                candidate_reason: candidate.map(|row| row.reason.clone()),
            };
            if !query.filters.includes(&hit, query.metric, reference_at) {
                return skip;
            }
            let key = Key::for_hit(&hit, query, reference_at);
            if cursor.as_ref().is_some_and(|cursor| key <= cursor.key) {
                return skip;
            }
            if result.len() < capacity {
                result.push(Ranked(key, hit));
            } else if let Some(mut worst) = result.peek_mut()
                && key < worst.0
            {
                *worst = Ranked(key, hit);
            }
            accepted += 1;
            if path_order && accepted == capacity {
                return Ok(ControlFlow::Break(()));
            }
            skip
        })?;
        if !seen && let Some(scope) = scope {
            return Err(Error::Unindexed(scope.to_path_buf()));
        }
    }
    cancelled(cancel)?;
    let mut result = result.into_sorted_vec();
    let next = if result.len() == capacity {
        result.pop();
        let last = &result.last().expect("nonempty page").0;
        Some(hex::encode(
            bincode::serialize(&Cursor {
                version: 1,
                revision,
                query: digest,
                key: last.clone(),
            })
            .map_err(|error| Error::Source(Box::new(error)))?,
        ))
    } else {
        None
    };
    Ok(Page {
        revision,
        reference_at,
        hits: result.into_iter().map(|row| row.1).collect(),
        next,
    })
}

fn decode_cursor(text: &str, digest: [u8; 32]) -> Result<Cursor, Error> {
    use bincode::Options;
    let invalid = Error::Invalid("invalid query cursor");
    if text.len() > 256 * 1024 {
        return Err(invalid);
    }
    let bytes = hex::decode(text).map_err(|_| Error::Invalid("invalid query cursor"))?;
    let cursor: Cursor = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(bytes.len() as u64)
        .deserialize(&bytes)
        .map_err(|_| Error::Invalid("invalid query cursor"))?;
    if cursor.version != 1 {
        return Err(invalid);
    }
    if cursor.query != digest {
        return Err(Error::Invalid("cursor belongs to different query options"));
    }
    Ok(cursor)
}

pub(crate) fn fingerprint(query: &Query) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(format!(
        "{:?}/{:?}/{:?}",
        query.view, query.metric, query.filters
    ));
    hash.update(query.text.len().to_le_bytes());
    hash.update(query.text.as_encoded_bytes());
    if let Some(scope) = &query.scope {
        hash.update(scope.as_os_str().as_encoded_bytes());
    }
    hash.finalize().into()
}

fn check_revision(source: &dyn Source, expected: Revision) -> Result<(), Error> {
    let actual = source.revision();
    if actual != expected {
        return Err(Error::Changed { expected, actual });
    }
    Ok(())
}

pub fn cancelled(cancel: &dyn Fn() -> bool) -> Result<(), Error> {
    if cancel() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

pub(crate) fn hidden(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|path| {
        path.iter()
            .any(|part| part.as_encoded_bytes().starts_with(b"."))
    })
}

/// Keep the spelling stored by the index when a conventional Windows path
/// resolves to the same spelling as a verbatim path.
/// Lexically map an equivalent scope spelling into an indexed root's spelling.
/// Callers must validate parent components and resolve symlinks as needed.
pub fn scope_in_root(scope: &Path, root: &Path) -> Option<PathBuf> {
    let relative = scope
        .strip_prefix(root)
        .or_else(|_| dunce::simplified(scope).strip_prefix(dunce::simplified(root)))
        .ok()?;
    Some(root.join(relative).components().collect())
}

pub fn measured(bytes: Bytes) -> Option<u64> {
    match bytes {
        Bytes::Known(n) | Bytes::Partial(n) => Some(n),
        Bytes::Unknown => None,
    }
}

fn age(hit: &Hit, reference: SystemTime) -> Option<Duration> {
    reference.duration_since(hit.modified()?).ok()
}
