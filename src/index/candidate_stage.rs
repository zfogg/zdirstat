//! Disk-backed, revision-pinned filesystem candidate discovery.
use super::{
    Error, IndexedEntry, Read, Revision,
    generated::{
        FindCandidateEstimateSelection, FindCandidateStageIssue, InsertCandidateEstimateObject,
        InsertCandidateEstimateSelection, InsertCandidateStageIssue, InsertCandidateStageNode,
        PageCandidateEstimateObjects, PageCandidateStageNodes, ReadCandidateEstimateObject,
        ReadCandidateStageNode, ReadCandidateStageObject, ReverseCandidateStageNodes,
        UpdateCandidateEstimateObject, UpdateCandidateStageNode, WriteCandidateStageObject,
    },
    queries::{self, ReadQuery, WriteQuery},
};
use crate::{
    candidates::{
        self, Reason, Rules,
        rules::{self, MarkerScope},
    },
    snapshot::{Bytes, Coverage, EntryId, EntryKind, ObjectId},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    io::{Read as _, Seek as _, SeekFrom, Write as _},
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const MARKERS: [(&[&str], EntryKind); 9] = [
    (&["Cargo.toml"], EntryKind::File),
    (&[".rustc_info.json", "CACHEDIR.TAG"], EntryKind::File),
    (
        &["package.json", "pyproject.toml", "CMakeLists.txt"],
        EntryKind::File,
    ),
    (&["CMakeCache.txt"], EntryKind::File),
    (&["CMakeFiles"], EntryKind::Directory),
    (&["*.csproj", "*.fsproj", "*.vbproj"], EntryKind::File),
    (&["package.json"], EntryKind::File),
    (&[".package-lock.json"], EntryKind::File),
    (&[".pnpm"], EntryKind::Directory),
];
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Native(#[serde(with = "crate::api::codec::path")] PathBuf);
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Context {
    reason: Reason,
    entry: EntryId,
    path: Native,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct GroupRule {
    reason: Reason,
    rule: String,
    marker: Option<Native>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateEvidence {
    pub indexed: IndexedEntry,
    pub reasons: Vec<Reason>,
    pub context: Option<EntryId>,
    #[serde(with = "crate::api::codec::optional_path")]
    pub context_path: Option<PathBuf>,
    pub group: Option<EntryId>,
    pub grouping: Option<CandidateGrouping>,
    pub age: Option<Duration>,
    pub coverage: Coverage,
    /// Whether this object's observed hard-link evidence is inconsistent across the root.
    pub inconsistent_links: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateGrouping {
    pub rule: String,
    #[serde(with = "crate::api::codec::optional_path")]
    pub marker: Option<PathBuf>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Node {
    indexed: IndexedEntry,
    child_count: u64,
    markers: Vec<Option<Native>>,
    participating: bool,
    excluded: bool,
    context: Option<Context>,
    directory_rule: Option<GroupRule>,
    file_rule: Option<Reason>,
    large: bool,
    complete: bool,
    explained: bool,
    file_count: u64,
    #[serde(with = "crate::api::codec::optional_time")]
    newest: Option<SystemTime>,
    age_known: bool,
    group: Option<EntryId>,
    is_group: bool,
    candidate: Option<CandidateEvidence>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ObjectEvidence {
    names: u64,
    links: u64,
    bytes: u64,
    inconsistent: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidatePhase {
    Issues,
    Ingest,
    Classify,
    Reduce,
    Emit,
    Complete,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateBuildPage {
    pub watermark: Revision,
    pub next_step: Option<u64>,
    pub phase: CandidatePhase,
    pub complete: bool,
    pub summary: Option<CandidateSummary>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSummary {
    pub watermark: Revision,
    pub root_revision: Revision,
    pub root: IndexedEntry,
    #[serde(with = "crate::api::codec::time")]
    pub reference_at: SystemTime,
    pub coverage: Coverage,
    pub has_scan_issues: bool,
    pub candidates: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateRankSpec {
    pub group: Option<EntryId>,
    #[serde(default, with = "crate::api::codec::optional_path")]
    pub scope: Option<PathBuf>,
    pub after: Option<EntryId>,
    pub before: Option<EntryId>,
    #[serde(default)]
    pub last: bool,
    pub limit: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateRanked {
    pub candidates: Vec<CandidateEvidence>,
    pub next: Option<EntryId>,
    pub previous: Option<EntryId>,
    pub total: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateRankPage {
    pub watermark: Revision,
    pub next_offset: Option<u64>,
    pub result: Option<CandidateRanked>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateLookupRow {
    pub entry: EntryId,
    pub candidate: Option<CandidateEvidence>,
}
type RankKey = (PathBuf, EntryId);
struct CandidateRankState {
    token: u64,
    spec: CandidateRankSpec,
    group_path: Option<PathBuf>,
    anchor: Option<RankKey>,
    reverse: bool,
    expected: u64,
    last_offset: Option<u64>,
    last_page: Option<CandidateRankPage>,
    retained: BTreeMap<RankKey, CandidateEvidence>,
    total: u64,
    done: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSearchSpec {
    pub query: crate::query::Query,
    pub after: Option<EntryId>,
    pub limit: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSearchHit {
    pub hit: crate::query::Hit,
    pub ancestry: Vec<IndexedEntry>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSearchResult {
    pub hits: Vec<CandidateSearchHit>,
    pub next: Option<EntryId>,
    pub total: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSearchPage {
    pub watermark: Revision,
    #[serde(with = "crate::api::codec::time")]
    pub reference_at: SystemTime,
    pub next_offset: Option<u64>,
    pub result: Option<CandidateSearchResult>,
}
#[derive(Debug)]
pub enum CandidateSearchError {
    Index(Error),
    Query(crate::query::Error),
}
impl From<Error> for CandidateSearchError {
    fn from(error: Error) -> Self {
        Self::Index(error)
    }
}
impl From<crate::query::Error> for CandidateSearchError {
    fn from(error: crate::query::Error) -> Self {
        Self::Query(error)
    }
}
struct CandidateSearchState {
    token: u64,
    spec: CandidateSearchSpec,
    scope: Option<PathBuf>,
    anchor: Option<crate::query::Key>,
    expected: u64,
    last_offset: Option<u64>,
    last_page: Option<CandidateSearchPage>,
    retained: BTreeMap<crate::query::Key, crate::query::Hit>,
    total: u64,
    done: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateEstimatePhase {
    Selecting,
    Scanning,
    Folding,
    Complete,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateEstimatePage {
    pub watermark: Revision,
    pub next_step: Option<u64>,
    pub phase: CandidateEstimatePhase,
    pub result: Option<Bytes>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct EstimateObject {
    names: u64,
    evidence: Option<(u64, u64)>,
}
struct CandidateEstimateState {
    token: u64,
    db: rusqlite::Connection,
    _file: tempfile::TempPath,
    phase: CandidateEstimatePhase,
    expected_append: u64,
    last_append: Option<(u64, Vec<EntryId>, u64)>,
    selected: u64,
    objects: i64,
    position: i64,
    step: u64,
    last_step: Option<u64>,
    last_page: Option<CandidateEstimatePage>,
    total: Option<Bytes>,
}
pub struct CandidateStage {
    db: rusqlite::Connection,
    _file: tempfile::TempPath,
    issue_file: std::fs::File,
    _issue_file: tempfile::TempPath,
    issue_offset: u64,
    has_scan_issues: bool,
    root: PathBuf,
    root_entry: IndexedEntry,
    watermark: Revision,
    root_revision: Revision,
    reference: SystemTime,
    rules: Rules,
    exclusions: HashSet<PathBuf>,
    phase: CandidatePhase,
    position: i64,
    source_after: Option<Vec<u8>>,
    nodes: i64,
    count: u64,
    step: u64,
    last_request: Option<u64>,
    last_page: Option<CandidateBuildPage>,
    rank_serial: u64,
    rank: Option<CandidateRankState>,
    search_serial: u64,
    search: Option<CandidateSearchState>,
    estimate_serial: u64,
    estimate: Option<CandidateEstimateState>,
}
fn cancel(stop: &dyn Fn() -> bool) -> Result<(), Error> {
    if stop() {
        Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into())
    } else {
        Ok(())
    }
}
fn encode<T: Serialize>(v: &T) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(v).map_err(|_| Error::Invalid("cannot encode candidate stage"))
}
fn decode<T: serde::de::DeserializeOwned>(v: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(v).map_err(|_| Error::Invalid("invalid candidate stage data"))
}
fn entry_id(id: EntryId) -> Result<i64, Error> {
    i64::try_from(id.0).map_err(|_| Error::Invalid("candidate entry ID overflow"))
}
impl CandidatePhase {
    fn label(self) -> &'static str {
        match self {
            Self::Issues => "issues",
            Self::Ingest => "ingest",
            Self::Classify => "classify",
            Self::Reduce => "reduce",
            Self::Emit => "emit",
            Self::Complete => "complete",
        }
    }
}
impl CandidateEstimatePhase {
    fn label(self) -> &'static str {
        match self {
            Self::Selecting => "selecting",
            Self::Scanning => "scanning",
            Self::Folding => "folding",
            Self::Complete => "complete",
        }
    }
}
impl CandidateStage {
    pub fn new(
        directory: &Path,
        read: &Read,
        root: PathBuf,
        rules: Rules,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, Error> {
        candidates::metrics::measure(
            "candidates.session.start",
            "start",
            "initial",
            || Self::new_inner(directory, read, root, rules, stop),
            |result| match result {
                Ok(Some(_)) => ("success", crate::telemetry::Outcome::Success),
                Ok(None) => ("missing", crate::telemetry::Outcome::Error),
                Err(error) => candidates::metrics::error(error),
            },
        )
    }
    fn new_inner(
        directory: &Path,
        read: &Read,
        root: PathBuf,
        rules: Rules,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, Error> {
        cancel(stop)?;
        let Some(root_entry) = read.by_path(&root, &root)? else {
            return Ok(None);
        };
        if root_entry.entry.kind != EntryKind::Directory {
            return Err(Error::Invalid("candidate root is not a directory"));
        }
        let Some(reference) = read.root_reference(&root)? else {
            return Ok(None);
        };
        let issues = candidates::effective_index_issue_paths(read, &root, stop)?;
        let issue_temp = tempfile::Builder::new()
            .prefix("zdirstat-candidate-issues-")
            .suffix(".bin")
            .tempfile_in(directory)?;
        let (mut issue_file, issue_path) = issue_temp.into_parts();
        {
            let mut writer = std::io::BufWriter::with_capacity(64 * 1024, &mut issue_file);
            for issue in issues {
                cancel(stop)?;
                let bytes = super::native_path_key(&issue);
                let length = u32::try_from(bytes.len())
                    .map_err(|_| Error::Invalid("candidate issue path is too large"))?;
                writer.write_all(&length.to_le_bytes())?;
                writer.write_all(&bytes)?;
            }
            writer.flush()?;
        }
        issue_file.seek(SeekFrom::Start(0))?;
        let exclusions = rules
            .exclusions
            .iter()
            .map(|path| dunce::simplified(&root.join(path)).to_owned())
            .collect();
        let file = tempfile::Builder::new()
            .prefix("zdirstat-candidates-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let db = rusqlite::Connection::open(&file)?;
        queries::batch(
            &db,
            "CreateCandidateStage",
            include_str!("../../sql/candidate_stage.sql"),
        )?;
        Ok(Some(Self {
            db,
            _file: file,
            issue_file,
            _issue_file: issue_path,
            issue_offset: 0,
            has_scan_issues: false,
            root: root.clone(),
            root_entry,
            watermark: read.watermark(),
            root_revision: read.root_revision(&root)?,
            reference,
            rules,
            exclusions,
            phase: CandidatePhase::Issues,
            position: 0,
            source_after: None,
            nodes: 0,
            count: 0,
            step: 0,
            last_request: None,
            last_page: None,
            rank_serial: 0,
            rank: None,
            search_serial: 0,
            search: None,
            estimate_serial: 0,
            estimate: None,
        }))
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
    fn get(&self, id: EntryId) -> Result<Option<Node>, Error> {
        let row = ReadCandidateStageNode::builder()
            .entry(entry_id(id)?)
            .build()
            .optional(&self.db)?;
        row.map(|row| decode(&row.data)).transpose()
    }
    fn save(&self, node: &Node) -> Result<(), Error> {
        let data = encode(node)?;
        UpdateCandidateStageNode::builder()
            .entry(entry_id(node.indexed.entry.id)?)
            .data(&data)
            .build()
            .execute(&self.db)?;
        Ok(())
    }
    fn has_issue(&self, path: &Path) -> Result<bool, Error> {
        let key = super::native_path_key(path);
        Ok(FindCandidateStageIssue::builder()
            .path(&key)
            .build()
            .optional(&self.db)?
            .is_some_and(|row| row.path == key))
    }
    fn object(&self, id: ObjectId) -> Result<Option<ObjectEvidence>, Error> {
        let key = encode(&id)?;
        ReadCandidateStageObject::builder()
            .object(&key)
            .build()
            .optional(&self.db)?
            .map(|row| decode(&row.data))
            .transpose()
    }
    fn save_object(&self, id: ObjectId, value: &ObjectEvidence) -> Result<(), Error> {
        let key = encode(&id)?;
        let data = encode(value)?;
        WriteCandidateStageObject::builder()
            .object(&key)
            .data(&data)
            .build()
            .execute(&self.db)?;
        Ok(())
    }
    fn rows(&self, reverse: bool, position: i64) -> Result<Vec<(i64, Node)>, Error> {
        let decode_row = |position, data: Vec<u8>| Ok((position, decode(&data)?));
        let result = if reverse {
            ReverseCandidateStageNodes::builder()
                .before(position)
                .limit(512)
                .build()
                .map_bounded(&self.db, 512, |row| decode_row(row.position, row.data))
        } else {
            PageCandidateStageNodes::builder()
                .after(position)
                .limit(512)
                .build()
                .map_bounded(&self.db, 512, |row| decode_row(row.position, row.data))
        };
        if let Ok(rows) = &result {
            candidates::metrics::items("stage", "fetched", rows.len());
        }
        result
    }
    fn issue_batch(
        &mut self,
        read: &Read,
        offset: u64,
        stop: &dyn Fn() -> bool,
    ) -> Result<(u64, bool, bool), Error> {
        self.issue_file.seek(SeekFrom::Start(offset))?;
        let mut reader = std::io::BufReader::with_capacity(64 * 1024, &mut self.issue_file);
        let mut position = offset;
        let mut found = false;
        for processed in 0..512 {
            cancel(stop)?;
            let mut length = [0u8; 4];
            let read_bytes = reader.read(&mut length[..1])?;
            if read_bytes == 0 {
                candidates::metrics::items("build", "issues_fetched", processed);
                return Ok((position, false, found));
            }
            reader.read_exact(&mut length[1..])?;
            let length = u32::from_le_bytes(length) as usize;
            if length > super::storage::MAX_PAYLOAD_BYTES as usize {
                return Err(Error::Invalid("candidate issue path is too large"));
            }
            let mut bytes = vec![0u8; length];
            reader.read_exact(&mut bytes)?;
            position = position
                .checked_add(4 + length as u64)
                .ok_or(Error::Invalid("candidate issue offset overflow"))?;
            let issue = super::NativePath(bytes).decode()?;
            for path in issue.ancestors() {
                cancel(stop)?;
                if !path.starts_with(&self.root) {
                    break;
                }
                if !path.is_absolute()
                    || path
                        .components()
                        .any(|part| part == std::path::Component::ParentDir)
                {
                    continue;
                }
                if read
                    .by_path(&self.root, path)?
                    .is_some_and(|row| row.entry.path == path)
                {
                    let path = super::native_path_key(path);
                    found = true;
                    InsertCandidateStageIssue::builder()
                        .path(&path)
                        .build()
                        .execute(&self.db)?;
                    break;
                }
            }
        }
        candidates::metrics::items("build", "issues_fetched", 512);
        Ok((position, true, found))
    }
    fn ingest(
        &self,
        read: &Read,
        after: Option<&[u8]>,
        mut count: i64,
        stop: &dyn Fn() -> bool,
    ) -> Result<(i64, Option<Vec<u8>>, bool), Error> {
        let mut rows = Vec::new();
        read.visit_query_entries(&self.root, None, after, &mut |row| -> Result<_, Error> {
            cancel(stop)?;
            let key = super::native_path_key(&row.entry.path);
            if after.is_some_and(|after| key.as_slice() <= after) {
                return Ok(ControlFlow::Continue(()));
            }
            rows.push(row);
            Ok(if rows.len() == 512 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })?;
        candidates::metrics::items("build", "entries_fetched", rows.len());
        let more = rows.len() == 512;
        let next = rows
            .last()
            .map(|row| super::native_path_key(&row.entry.path));
        for indexed in rows {
            cancel(stop)?;
            let entry = &indexed.entry;
            if entry.kind == EntryKind::File
                && !entry.stale
                && entry.coverage == Coverage::Complete
                && let (Some(object), Some(links), Bytes::Known(bytes)) =
                    (entry.object, indexed.links, entry.observed_bytes.allocated)
            {
                let mut evidence = self.object(object)?.unwrap_or(ObjectEvidence {
                    names: 0,
                    links,
                    bytes,
                    inconsistent: false,
                });
                evidence.names = evidence
                    .names
                    .checked_add(1)
                    .ok_or(Error::Invalid("candidate link count overflow"))?;
                evidence.inconsistent |=
                    evidence.links != links || evidence.bytes != bytes || evidence.names > links;
                self.save_object(object, &evidence)?;
            }
            if let Some(parent_id) = entry.parent {
                let mut parent = self
                    .get(parent_id)?
                    .ok_or(Error::Invalid("candidate parent is missing"))?;
                parent.child_count = parent
                    .child_count
                    .checked_add(1)
                    .ok_or(Error::Invalid("candidate child count overflow"))?;
                let valid = !entry.stale
                    && entry.coverage == Coverage::Complete
                    && entry.observed_at.is_some()
                    && !self.has_issue(&entry.path)?
                    && !self.exclusions.contains(dunce::simplified(&entry.path));
                if valid {
                    for (i, (names, kind)) in MARKERS.iter().enumerate() {
                        if entry.kind == *kind
                            && rules::marker(entry.path.file_name().unwrap_or_default(), names)
                            && parent.markers[i]
                                .as_ref()
                                .is_none_or(|old| entry.path < old.0)
                        {
                            parent.markers[i] = Some(Native(entry.path.clone()));
                        }
                    }
                }
                self.save(&parent)?;
            }
            count = count
                .checked_add(1)
                .ok_or(Error::Invalid("candidate node count overflow"))?;
            let node = Node {
                indexed,
                child_count: 0,
                markers: vec![None; MARKERS.len()],
                participating: false,
                excluded: false,
                context: None,
                directory_rule: None,
                file_rule: None,
                large: false,
                complete: false,
                explained: false,
                file_count: 0,
                newest: None,
                age_known: false,
                group: None,
                is_group: false,
                candidate: None,
            };
            let data = encode(&node)?;
            InsertCandidateStageNode::builder()
                .position(count)
                .entry(entry_id(node.indexed.entry.id)?)
                .data(&data)
                .build()
                .execute(&self.db)?;
        }
        Ok((count, next, more))
    }
    fn classify(&self, mut node: Node) -> Result<(), Error> {
        let entry = &node.indexed.entry;
        let parent = entry
            .parent
            .map(|id| {
                self.get(id)?
                    .ok_or(Error::Invalid("candidate parent is missing"))
            })
            .transpose()?;
        node.participating = parent
            .as_ref()
            .is_none_or(|parent| parent.participating && !parent.excluded);
        if !node.participating {
            return self.save(&node);
        }
        let name = entry.path.file_name().unwrap_or_default();
        node.excluded = self.exclusions.contains(dunce::simplified(&entry.path))
            || (parent.is_some() && entry.kind == EntryKind::Directory && rules::protected(name));
        let inherited = parent.as_ref().and_then(|parent| parent.context.clone());
        let found = if entry.kind == EntryKind::Directory && !node.excluded {
            rules::directory(name, |scope, names| {
                let (markers, kind) = match scope {
                    MarkerScope::ProjectFile => (
                        parent.as_ref().map(|parent| &parent.markers),
                        EntryKind::File,
                    ),
                    MarkerScope::OutputFile => (Some(&node.markers), EntryKind::File),
                    MarkerScope::OutputDirectory => (Some(&node.markers), EntryKind::Directory),
                };
                let index = MARKERS.iter().position(|(expected, expected_kind)| {
                    *expected == names && *expected_kind == kind
                })?;
                markers?.get(index)?.as_ref().map(|path| path.0.as_path())
            })
        } else {
            None
        };
        node.directory_rule = found.map(|found| GroupRule {
            reason: found.reason,
            rule: found.rule.to_owned(),
            marker: found.marker.map(|path| Native(path.to_path_buf())),
        });
        node.context = found
            .map(|found| Context {
                reason: found.reason,
                entry: entry.id,
                path: Native(entry.path.clone()),
            })
            .or(inherited);
        let is_file = entry.kind == EntryKind::File && !node.excluded;
        let age = entry
            .modified_at
            .and_then(|mtime| self.reference.duration_since(mtime).ok());
        node.file_rule = is_file
            .then(|| {
                rules::file(
                    name,
                    node.context.as_ref().map(|context| {
                        (
                            context.reason,
                            context.path.0.file_name().unwrap_or_default(),
                        )
                    }),
                )
            })
            .flatten()
            .filter(|reason| {
                *reason != Reason::Temporary
                    || age.is_none_or(|age| age >= self.rules.temporary_age)
            });
        node.complete = entry.coverage == Coverage::Complete
            && !entry.stale
            && entry.observed_at.is_some()
            && !self.has_issue(&entry.path)?;
        node.explained = !node.excluded
            && node.complete
            && match entry.kind {
                EntryKind::Directory => node.child_count > 0 && node.context.is_some(),
                EntryKind::File => {
                    node.file_rule.is_some()
                        && (node.file_rule != Some(Reason::Temporary) || age.is_some())
                }
                _ => false,
            };
        node.large = is_file
            && matches!(entry.observed_bytes.apparent,Bytes::Known(bytes) if bytes>=self.rules.large_bytes);
        node.file_count = u64::from(is_file);
        node.newest = if is_file { entry.modified_at } else { None };
        node.age_known = !is_file || age.is_some();
        self.save(&node)
    }
    fn reduce(&self, node: &Node) -> Result<(), Error> {
        if !node.participating {
            return Ok(());
        }
        let Some(id) = node.indexed.entry.parent else {
            return Ok(());
        };
        let mut parent = self
            .get(id)?
            .ok_or(Error::Invalid("candidate parent is missing"))?;
        parent.explained &= node.explained;
        parent.file_count = parent
            .file_count
            .checked_add(node.file_count)
            .ok_or(Error::Invalid("candidate file count overflow"))?;
        parent.newest = parent.newest.max(node.newest);
        parent.age_known &= node.age_known;
        self.save(&parent)
    }
    fn emit(&self, mut node: Node) -> Result<bool, Error> {
        if !node.participating {
            return Ok(false);
        }
        let entry = &node.indexed.entry;
        let parent = entry
            .parent
            .map(|id| {
                self.get(id)?
                    .ok_or(Error::Invalid("candidate parent is missing"))
            })
            .transpose()?;
        node.group = parent.as_ref().and_then(|parent| {
            if parent.is_group {
                Some(parent.indexed.entry.id)
            } else {
                parent.group
            }
        });
        let group_rule = node
            .directory_rule
            .as_ref()
            .filter(|_| parent.is_some() && node.explained && node.file_count > 0);
        let mut reasons = Vec::new();
        if let Some(group) = group_rule {
            reasons.push(group.reason)
        }
        if let Some(reason) = node.file_rule {
            reasons.push(reason)
        }
        if node.large {
            reasons.push(Reason::Large)
        }
        node.is_group = group_rule.is_some();
        if !reasons.is_empty() {
            let coverage = if node.complete {
                Coverage::Complete
            } else if entry.stale {
                Coverage::Unobserved
            } else if entry.coverage == Coverage::Complete {
                Coverage::Partial
            } else {
                entry.coverage
            };
            node.candidate = Some(CandidateEvidence {
                indexed: node.indexed.clone(),
                reasons,
                context: node.context.as_ref().map(|context| context.entry),
                context_path: node.context.as_ref().map(|context| context.path.0.clone()),
                group: node.group,
                grouping: group_rule.map(|group| CandidateGrouping {
                    rule: group.rule.clone(),
                    marker: group.marker.as_ref().map(|path| path.0.clone()),
                }),
                age: node
                    .newest
                    .filter(|_| node.age_known)
                    .and_then(|time| self.reference.duration_since(time).ok()),
                coverage,
                inconsistent_links: entry
                    .object
                    .map(|object| self.object(object))
                    .transpose()?
                    .flatten()
                    .is_some_and(|object| object.inconsistent),
            });
        }
        let candidate = node.candidate.is_some();
        self.save(&node)?;
        Ok(candidate)
    }
    fn included(
        &self,
        candidate: &CandidateEvidence,
        spec: &CandidateRankSpec,
        group_path: Option<&Path>,
    ) -> Result<bool, Error> {
        let path = &candidate.indexed.entry.path;
        if spec
            .scope
            .as_ref()
            .is_some_and(|scope| !path.starts_with(scope))
        {
            return Ok(false);
        }
        if let Some(group) = group_path {
            return Ok(path != group && path.starts_with(group));
        }
        match (candidate.group, spec.scope.as_deref()) {
            (None, _) => Ok(true),
            (Some(_), None) => Ok(false),
            (Some(group), Some(scope)) => {
                let owner = self
                    .get(group)?
                    .ok_or(Error::Invalid("candidate group is missing"))?;
                Ok(!owner.indexed.entry.path.starts_with(scope))
            }
        }
    }
    fn normalize_scope(
        &self,
        read: &Read,
        scope: Option<PathBuf>,
    ) -> Result<Option<PathBuf>, Error> {
        let Some(scope) = scope else { return Ok(None) };
        if !scope.is_absolute()
            || scope
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(Error::Invalid("invalid candidate scope"));
        }
        let scope = crate::query::scope_in_root(&scope, &self.root)
            .ok_or(Error::Invalid("candidate scope is outside root"))?;
        if read.by_path(&self.root, &scope)?.is_none() {
            return Err(Error::Invalid("candidate scope is missing"));
        }
        Ok(Some(scope))
    }
    pub fn lookup(
        &self,
        read: &Read,
        entries: Vec<EntryId>,
        scope: Option<PathBuf>,
    ) -> Result<Vec<CandidateLookupRow>, Error> {
        candidates::metrics::items("lookup", "requested", entries.len());
        candidates::metrics::measure(
            "candidates.session.lookup",
            "lookup",
            "complete",
            || {
                let result = self.lookup_inner(read, entries, scope);
                if let Ok(rows) = &result {
                    candidates::metrics::items("lookup", "returned", rows.len());
                }
                result
            },
            |result| {
                result
                    .as_ref()
                    .map_or_else(candidates::metrics::error, |_| {
                        ("success", crate::telemetry::Outcome::Success)
                    })
            },
        )
    }
    pub fn rank_start(&mut self, read: &Read, spec: CandidateRankSpec) -> Result<u64, Error> {
        candidates::metrics::measure(
            "candidates.session.rank_start",
            "rank_start",
            "complete",
            || self.rank_start_inner(read, spec),
            |result| {
                result
                    .as_ref()
                    .map_or_else(candidates::metrics::error, |_| {
                        ("success", crate::telemetry::Outcome::Success)
                    })
            },
        )
    }
    pub fn rank_step(
        &mut self,
        read: &Read,
        token: u64,
        offset: u64,
        stop: &dyn Fn() -> bool,
    ) -> Result<CandidateRankPage, Error> {
        candidates::metrics::measure(
            "candidates.session.rank",
            "rank",
            "complete",
            || {
                let result = self.rank_step_inner(read, token, offset, stop);
                if let Ok(page) = &result
                    && let Some(done) = &page.result
                {
                    candidates::metrics::items("rank", "returned", done.candidates.len());
                }
                result
            },
            |result| match result {
                Ok(page) if page.result.is_none() => {
                    ("progress", crate::telemetry::Outcome::Deferred)
                }
                Ok(_) => ("success", crate::telemetry::Outcome::Success),
                Err(error) => candidates::metrics::error(error),
            },
        )
    }
    pub fn search_start(
        &mut self,
        read: &Read,
        spec: CandidateSearchSpec,
    ) -> Result<u64, CandidateSearchError> {
        candidates::metrics::measure(
            "candidates.session.search_start",
            "search_start",
            "complete",
            || self.search_start_inner(read, spec),
            |result| {
                result
                    .as_ref()
                    .map_or_else(candidates::metrics::search_error, |_| {
                        ("success", crate::telemetry::Outcome::Success)
                    })
            },
        )
    }
    pub fn search_step(
        &mut self,
        read: &Read,
        token: u64,
        offset: u64,
        stop: &dyn Fn() -> bool,
    ) -> Result<CandidateSearchPage, CandidateSearchError> {
        candidates::metrics::measure(
            "candidates.session.search",
            "search",
            "complete",
            || {
                let result = self.search_step_inner(read, token, offset, stop);
                if let Ok(page) = &result
                    && let Some(done) = &page.result
                {
                    candidates::metrics::items("search", "returned", done.hits.len());
                }
                result
            },
            |result| match result {
                Ok(page) if page.result.is_none() => {
                    ("progress", crate::telemetry::Outcome::Deferred)
                }
                Ok(_) => ("success", crate::telemetry::Outcome::Success),
                Err(error) => candidates::metrics::search_error(error),
            },
        )
    }
    pub fn estimate_start(&mut self, read: &Read) -> Result<u64, Error> {
        candidates::metrics::measure(
            "candidates.session.estimate_start",
            "estimate_start",
            "complete",
            || self.estimate_start_inner(read),
            |result| {
                result
                    .as_ref()
                    .map_or_else(candidates::metrics::error, |_| {
                        ("success", crate::telemetry::Outcome::Success)
                    })
            },
        )
    }
    pub fn estimate_append(
        &mut self,
        read: &Read,
        token: u64,
        offset: u64,
        entries: Vec<EntryId>,
    ) -> Result<u64, Error> {
        candidates::metrics::items("estimate_append", "requested", entries.len());
        candidates::metrics::measure(
            "candidates.session.estimate_append",
            "estimate_append",
            "selecting",
            || self.estimate_append_inner(read, token, offset, entries),
            |result| {
                result
                    .as_ref()
                    .map_or_else(candidates::metrics::error, |_| {
                        ("success", crate::telemetry::Outcome::Success)
                    })
            },
        )
    }
    pub fn estimate_step(
        &mut self,
        read: &Read,
        token: u64,
        step: u64,
        stop: &dyn Fn() -> bool,
    ) -> Result<CandidateEstimatePage, Error> {
        let phase = self
            .estimate
            .as_ref()
            .filter(|value| value.token == token)
            .map_or("missing", |value| value.phase.label());
        candidates::metrics::measure(
            "candidates.session.estimate",
            "estimate",
            phase,
            || {
                let result = self.estimate_step_inner(read, token, step, stop);
                if let Ok(page) = &result
                    && page.phase.label() != phase
                {
                    candidates::metrics::phase(page.phase.label());
                }
                result
            },
            |result| match result {
                Ok(page) if page.result.is_none() => {
                    ("progress", crate::telemetry::Outcome::Deferred)
                }
                Ok(_) => ("success", crate::telemetry::Outcome::Success),
                Err(error) => candidates::metrics::error(error),
            },
        )
    }
    pub fn build(
        &mut self,
        read: &Read,
        step: u64,
        stop: &dyn Fn() -> bool,
    ) -> Result<CandidateBuildPage, Error> {
        let phase = self.phase;
        candidates::metrics::measure(
            "candidates.session.build",
            "build",
            phase.label(),
            || {
                let result = self.build_inner(read, step, stop);
                if let Ok(page) = &result {
                    if page.phase != phase {
                        candidates::metrics::phase(page.phase.label());
                    }
                    if let Some(summary) = &page.summary {
                        candidates::metrics::items(
                            "build",
                            "candidates",
                            usize::try_from(summary.candidates).unwrap_or(usize::MAX),
                        );
                    }
                }
                result
            },
            |result| match result {
                Ok(page) if !page.complete => ("progress", crate::telemetry::Outcome::Deferred),
                Ok(_) => ("success", crate::telemetry::Outcome::Success),
                Err(error) => candidates::metrics::error(error),
            },
        )
    }
    fn lookup_inner(
        &self,
        read: &Read,
        entries: Vec<EntryId>,
        scope: Option<PathBuf>,
    ) -> Result<Vec<CandidateLookupRow>, Error> {
        self.check(read)?;
        if self.phase != CandidatePhase::Complete || entries.len() > 512 {
            return Err(Error::Invalid(
                "candidate report is not ready or lookup is too large",
            ));
        }
        let scope = self.normalize_scope(read, scope)?;
        entries
            .into_iter()
            .map(|entry| {
                Ok(CandidateLookupRow {
                    entry,
                    candidate: self
                        .get(entry)?
                        .and_then(|node| node.candidate)
                        .filter(|row| {
                            scope
                                .as_ref()
                                .is_none_or(|scope| row.indexed.entry.path.starts_with(scope))
                        }),
                })
            })
            .collect()
    }
    fn rank_start_inner(&mut self, read: &Read, mut spec: CandidateRankSpec) -> Result<u64, Error> {
        self.check(read)?;
        if self.phase != CandidatePhase::Complete
            || !(1..=512).contains(&spec.limit)
            || (spec.after.is_some() && spec.before.is_some())
            || (spec.last && (spec.after.is_some() || spec.before.is_some()))
        {
            return Err(Error::Invalid(
                "candidate report is not ready or invalid page",
            ));
        }
        spec.scope = self.normalize_scope(read, spec.scope)?;
        let group_path = match spec.group {
            Some(id) => {
                let node = self
                    .get(id)?
                    .filter(|node| node.is_group)
                    .ok_or(Error::Invalid("unknown candidate group"))?;
                Some(node.indexed.entry.path)
            }
            None => None,
        };
        let anchor = match spec.after.or(spec.before) {
            Some(id) => {
                let candidate = self
                    .get(id)?
                    .and_then(|node| node.candidate)
                    .ok_or(Error::Invalid("invalid candidate page cursor"))?;
                if !self.included(&candidate, &spec, group_path.as_deref())? {
                    return Err(Error::Invalid("invalid candidate page cursor"));
                }
                Some((candidate.indexed.entry.path.clone(), id))
            }
            None => None,
        };
        self.rank_serial = self
            .rank_serial
            .checked_add(1)
            .ok_or(Error::Invalid("candidate rank token overflow"))?;
        let token = self.rank_serial;
        let reverse = spec.before.is_some() || spec.last;
        self.rank = Some(CandidateRankState {
            token,
            spec,
            group_path,
            anchor,
            reverse,
            expected: 0,
            last_offset: None,
            last_page: None,
            retained: BTreeMap::new(),
            total: 0,
            done: false,
        });
        Ok(token)
    }
    pub fn has_rank(&self, token: u64) -> bool {
        self.rank.as_ref().is_some_and(|rank| rank.token == token)
    }
    fn rank_step_inner(
        &mut self,
        read: &Read,
        token: u64,
        offset: u64,
        stop: &dyn Fn() -> bool,
    ) -> Result<CandidateRankPage, Error> {
        self.check(read)?;
        cancel(stop)?;
        let state = self
            .rank
            .as_ref()
            .filter(|state| state.token == token)
            .ok_or(Error::Invalid("invalid candidate rank token"))?;
        if state.last_offset == Some(offset) {
            return Ok(state
                .last_page
                .as_ref()
                .expect("cached candidate rank page")
                .clone());
        }
        if state.done || state.expected != offset || offset > i64::MAX as u64 {
            return Err(Error::Invalid("invalid candidate rank offset"));
        }
        let rows = self.rows(false, offset as i64)?;
        let mut retained = state.retained.clone();
        let mut total = state.total;
        for (_, node) in &rows {
            cancel(stop)?;
            let Some(candidate) = &node.candidate else {
                continue;
            };
            if !self.included(candidate, &state.spec, state.group_path.as_deref())? {
                continue;
            }
            total = total
                .checked_add(1)
                .ok_or(Error::Invalid("candidate rank count overflow"))?;
            let key = (
                candidate.indexed.entry.path.clone(),
                candidate.indexed.entry.id,
            );
            if state.anchor.as_ref().is_some_and(|anchor| {
                if state.reverse {
                    key >= *anchor
                } else {
                    key <= *anchor
                }
            }) {
                continue;
            }
            retained.insert(key, candidate.clone());
            if retained.len() > state.spec.limit as usize + 1 {
                if state.reverse {
                    retained.pop_first();
                } else {
                    retained.pop_last();
                }
            }
        }
        cancel(stop)?;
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
            let candidates: Vec<_> = retained.values().cloned().collect();
            let previous = (state.spec.after.is_some() || (state.reverse && overflow))
                .then(|| candidates.first().map(|row| row.indexed.entry.id))
                .flatten();
            let next = (state.spec.before.is_some() || (!state.reverse && overflow))
                .then(|| candidates.last().map(|row| row.indexed.entry.id))
                .flatten();
            Some(CandidateRanked {
                candidates,
                next,
                previous,
                total,
            })
        } else {
            None
        };
        let page = CandidateRankPage {
            watermark: self.watermark,
            next_offset,
            result,
        };
        let state = self.rank.as_mut().expect("candidate rank remains active");
        state.last_offset = Some(offset);
        state.last_page = Some(page.clone());
        state.done = complete;
        state.expected = next_offset.unwrap_or(offset);
        state.total = total;
        if complete {
            state.retained.clear();
        } else {
            state.retained = retained;
        }
        Ok(page)
    }
    fn search_hit(
        &self,
        node: &Node,
        spec: &CandidateSearchSpec,
        scope: Option<&Path>,
        matcher: &crate::query::matcher::Matcher,
    ) -> Option<crate::query::Hit> {
        use crate::query::{Hit, Sort, hidden};
        let entry = &node.indexed.entry;
        if scope.is_some_and(|scope| !entry.path.starts_with(scope))
            || (!spec.query.filters.hidden && hidden(&entry.path, &self.root))
            || spec
                .query
                .filters
                .kind
                .is_some_and(|kind| kind != entry.kind)
        {
            return None;
        }
        let matched = matcher.matches(&entry.path, &self.root)?;
        let category = spec.query.filters.category.as_deref();
        let candidate = (category.is_some() || spec.query.filters.sort == Sort::Category)
            .then_some(node.candidate.as_ref())
            .flatten();
        let reason = candidate.and_then(|candidate| {
            candidate
                .reasons
                .iter()
                .copied()
                .filter(|reason| category.is_none_or(|category| reason.as_str() == category))
                .min_by_key(|reason| reason.as_str())
        });
        if category.is_some() && reason.is_none() {
            return None;
        }
        let hit = Hit {
            root: self.root.clone(),
            indexed: node.indexed.clone(),
            matched,
            candidate_category: reason,
            candidate_reason: reason.map(|reason| reason.description().to_owned()),
        };
        spec.query
            .filters
            .includes(&hit, spec.query.metric, self.reference)
            .then_some(hit)
    }
    fn search_start_inner(
        &mut self,
        read: &Read,
        spec: CandidateSearchSpec,
    ) -> Result<u64, CandidateSearchError> {
        self.check(read)?;
        if self.phase != CandidatePhase::Complete || !(1..=512).contains(&spec.limit) {
            return Err(
                Error::Invalid("candidate report is not ready or invalid search size").into(),
            );
        }
        spec.query.filters.validate()?;
        let matcher = crate::query::matcher::Matcher::new(&spec.query)?;
        let scope = match &spec.query.scope {
            Some(scope) => {
                if !scope.is_absolute()
                    || scope
                        .components()
                        .any(|part| part == std::path::Component::ParentDir)
                {
                    return Err(crate::query::Error::Invalid(
                        "indexed scope must be absolute and contain no parent components",
                    )
                    .into());
                }
                let scope = crate::query::scope_in_root(scope, &self.root)
                    .ok_or_else(|| crate::query::Error::Unindexed(scope.clone()))?;
                if read.by_path(&self.root, &scope)?.is_none() {
                    return Err(crate::query::Error::Unindexed(scope).into());
                }
                Some(scope)
            }
            None => None,
        };
        let anchor = match spec.after {
            Some(id) => {
                let node = self
                    .get(id)?
                    .ok_or(Error::Invalid("invalid candidate search cursor"))?;
                let hit = self
                    .search_hit(&node, &spec, scope.as_deref(), &matcher)
                    .ok_or(Error::Invalid("invalid candidate search cursor"))?;
                Some(crate::query::Key::for_hit(
                    &hit,
                    &spec.query,
                    self.reference,
                ))
            }
            None => None,
        };
        self.search_serial = self
            .search_serial
            .checked_add(1)
            .ok_or(Error::Invalid("candidate search token overflow"))?;
        let token = self.search_serial;
        self.search = Some(CandidateSearchState {
            token,
            spec,
            scope,
            anchor,
            expected: 0,
            last_offset: None,
            last_page: None,
            retained: BTreeMap::new(),
            total: 0,
            done: false,
        });
        Ok(token)
    }
    pub fn has_search(&self, token: u64) -> bool {
        self.search
            .as_ref()
            .is_some_and(|search| search.token == token)
    }
    fn search_step_inner(
        &mut self,
        read: &Read,
        token: u64,
        offset: u64,
        stop: &dyn Fn() -> bool,
    ) -> Result<CandidateSearchPage, CandidateSearchError> {
        self.check(read)?;
        cancel(stop)?;
        let state = self
            .search
            .as_ref()
            .filter(|state| state.token == token)
            .ok_or(Error::Invalid("invalid candidate search token"))?;
        if state.last_offset == Some(offset) {
            return Ok(state
                .last_page
                .as_ref()
                .expect("cached candidate search page")
                .clone());
        }
        if state.done || state.expected != offset || offset > i64::MAX as u64 {
            return Err(Error::Invalid("invalid candidate search offset").into());
        }
        let matcher = crate::query::matcher::Matcher::new(&state.spec.query)?;
        let rows = self.rows(false, offset as i64)?;
        let mut retained = state.retained.clone();
        let mut total = state.total;
        for (_, node) in &rows {
            cancel(stop)?;
            let Some(hit) = self.search_hit(node, &state.spec, state.scope.as_deref(), &matcher)
            else {
                continue;
            };
            total = total
                .checked_add(1)
                .ok_or(Error::Invalid("candidate search count overflow"))?;
            let key = crate::query::Key::for_hit(&hit, &state.spec.query, self.reference);
            if state.anchor.as_ref().is_some_and(|anchor| key <= *anchor) {
                continue;
            }
            retained.insert(key, hit);
            if retained.len() > state.spec.limit as usize + 1 {
                retained.pop_last();
            }
        }
        cancel(stop)?;
        let complete = rows.len() < 512;
        let next_offset = if complete {
            None
        } else {
            rows.last().map(|(position, _)| *position as u64)
        };
        let result = if complete {
            let overflow = retained.len() > state.spec.limit as usize;
            if overflow {
                retained.pop_last();
            }
            let mut hits = Vec::with_capacity(retained.len());
            for hit in retained.values() {
                cancel(stop)?;
                let ancestry = read.ancestry(&self.root, hit.indexed.entry.id)?;
                if ancestry
                    .last()
                    .is_none_or(|ancestor| ancestor.entry.path != self.root)
                {
                    return Err(Error::Invalid("candidate search ancestry is incomplete").into());
                }
                hits.push(CandidateSearchHit {
                    hit: hit.clone(),
                    ancestry,
                });
            }
            let next = overflow
                .then(|| hits.last().map(|hit| hit.hit.indexed.entry.id))
                .flatten();
            Some(CandidateSearchResult { hits, next, total })
        } else {
            None
        };
        let page = CandidateSearchPage {
            watermark: self.watermark,
            reference_at: self.reference,
            next_offset,
            result,
        };
        let state = self
            .search
            .as_mut()
            .expect("candidate search remains active");
        state.last_offset = Some(offset);
        state.last_page = Some(page.clone());
        state.done = complete;
        state.expected = next_offset.unwrap_or(offset);
        state.total = total;
        if complete {
            state.retained.clear();
        } else {
            state.retained = retained;
        }
        Ok(page)
    }
    fn estimate_start_inner(&mut self, read: &Read) -> Result<u64, Error> {
        self.check(read)?;
        if self.phase != CandidatePhase::Complete {
            return Err(Error::Invalid("candidate report is not ready"));
        }
        let directory = self
            ._file
            .parent()
            .ok_or(Error::Invalid("candidate stage has no directory"))?;
        let file = tempfile::Builder::new()
            .prefix("zdirstat-candidate-estimate-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let db = rusqlite::Connection::open(&file)?;
        queries::batch(
            &db,
            "CreateCandidateEstimate",
            include_str!("../../sql/candidate_estimate.sql"),
        )?;
        self.estimate_serial = self
            .estimate_serial
            .checked_add(1)
            .ok_or(Error::Invalid("candidate estimate token overflow"))?;
        let token = self.estimate_serial;
        self.estimate = Some(CandidateEstimateState {
            token,
            db,
            _file: file,
            phase: CandidateEstimatePhase::Selecting,
            expected_append: 0,
            last_append: None,
            selected: 0,
            objects: 0,
            position: 0,
            step: 0,
            last_step: None,
            last_page: None,
            total: None,
        });
        Ok(token)
    }
    pub fn has_estimate(&self, token: u64) -> bool {
        self.estimate
            .as_ref()
            .is_some_and(|estimate| estimate.token == token)
    }
    fn estimate_append_inner(
        &mut self,
        read: &Read,
        token: u64,
        offset: u64,
        entries: Vec<EntryId>,
    ) -> Result<u64, Error> {
        self.check(read)?;
        if entries.is_empty() || entries.len() > 512 {
            return Err(Error::Invalid("invalid candidate selection batch"));
        }
        let estimate = self
            .estimate
            .as_ref()
            .filter(|state| state.token == token)
            .ok_or(Error::Invalid("invalid candidate estimate token"))?;
        if let Some((last_offset, last_entries, next)) = &estimate.last_append
            && *last_offset == offset
            && *last_entries == entries
        {
            return Ok(*next);
        }
        if estimate.phase != CandidateEstimatePhase::Selecting || offset != estimate.expected_append
        {
            return Err(Error::Invalid("invalid candidate selection offset"));
        }
        let next = offset
            .checked_add(entries.len() as u64)
            .ok_or(Error::Invalid("candidate selection count overflow"))?;
        for id in &entries {
            if self.get(*id)?.and_then(|node| node.candidate).is_none() {
                return Err(Error::Invalid("unknown selected candidate"));
            }
        }
        let estimate = self
            .estimate
            .as_mut()
            .expect("candidate estimate remains active");
        queries::batch(
            &estimate.db,
            "BeginCandidateEstimateSelection",
            "BEGIN IMMEDIATE",
        )?;
        let result = (|| {
            for id in &entries {
                InsertCandidateEstimateSelection::builder()
                    .entry(entry_id(*id)?)
                    .build()
                    .execute(&estimate.db)?;
            }
            Ok::<_, Error>(())
        })();
        if let Err(error) = result {
            let _ = queries::batch(
                &estimate.db,
                "RollbackCandidateEstimateSelection",
                "ROLLBACK",
            );
            return Err(error);
        }
        if let Err(error) =
            queries::batch(&estimate.db, "CommitCandidateEstimateSelection", "COMMIT")
        {
            let _ = queries::batch(
                &estimate.db,
                "RollbackCandidateEstimateSelection",
                "ROLLBACK",
            );
            return Err(error.into());
        }
        estimate.selected = next;
        estimate.expected_append = next;
        estimate.last_append = Some((offset, entries, next));
        Ok(next)
    }
    fn estimate_selected(db: &rusqlite::Connection, id: EntryId) -> Result<bool, Error> {
        let entry = entry_id(id)?;
        Ok(FindCandidateEstimateSelection::builder()
            .entry(entry)
            .build()
            .optional(db)?
            .is_some_and(|row| row.entry == entry))
    }
    fn estimate_page(
        &self,
        read: &Read,
        estimate: &mut CandidateEstimateState,
        stop: &dyn Fn() -> bool,
    ) -> Result<CandidateEstimatePage, Error> {
        let mut phase = estimate.phase;
        let mut position = estimate.position;
        let mut objects = estimate.objects;
        let mut total = estimate.total;
        if phase == CandidateEstimatePhase::Selecting {
            phase = if estimate.selected == 0 {
                CandidateEstimatePhase::Complete
            } else {
                CandidateEstimatePhase::Scanning
            };
        }
        queries::batch(
            &estimate.db,
            "BeginCandidateEstimateStep",
            "BEGIN IMMEDIATE",
        )?;
        let result = (|| {
            match phase {
                CandidateEstimatePhase::Scanning => {
                    let rows = self.rows(false, position)?;
                    for (pos, node) in &rows {
                        cancel(stop)?;
                        position = *pos;
                        let Some(candidate) = &node.candidate else {
                            continue;
                        };
                        if candidate.indexed.entry.kind != EntryKind::File {
                            continue;
                        }
                        let ancestry = read.ancestry(&self.root, candidate.indexed.entry.id)?;
                        if ancestry
                            .last()
                            .is_none_or(|ancestor| ancestor.entry.path != self.root)
                        {
                            return Err(Error::Invalid("candidate ancestry is incomplete"));
                        }
                        let mut selected = false;
                        for ancestor in ancestry {
                            cancel(stop)?;
                            if Self::estimate_selected(&estimate.db, ancestor.entry.id)? {
                                selected = true;
                                break;
                            }
                        }
                        if !selected {
                            continue;
                        }
                        let entry = &candidate.indexed.entry;
                        let mut evidence = match (
                            candidate.indexed.links,
                            entry.observed_bytes.allocated,
                            candidate.coverage,
                        ) {
                            (Some(links), Bytes::Known(bytes), Coverage::Complete) if links > 0 => {
                                Some((links, bytes))
                            }
                            _ => None,
                        };
                        if candidate.inconsistent_links {
                            evidence = None;
                        }
                        if let Some(object) = entry.object {
                            let key = encode(&object)?;
                            let old = ReadCandidateEstimateObject::builder()
                                .object(&key)
                                .build()
                                .optional(&estimate.db)?;
                            let mut value = match &old {
                                Some(row) => decode::<EstimateObject>(&row.data)?,
                                None => EstimateObject { names: 0, evidence },
                            };
                            value.names = value.names.checked_add(1).ok_or(Error::Invalid(
                                "candidate selected object count overflow",
                            ))?;
                            if value.evidence != evidence {
                                value.evidence = None;
                            }
                            let data = encode(&value)?;
                            if old.is_some() {
                                UpdateCandidateEstimateObject::builder()
                                    .object(&key)
                                    .data(&data)
                                    .build()
                                    .execute(&estimate.db)?;
                            } else {
                                objects = objects.checked_add(1).ok_or(Error::Invalid(
                                    "candidate estimate object count overflow",
                                ))?;
                                InsertCandidateEstimateObject::builder()
                                    .position(objects)
                                    .object(&key)
                                    .data(&data)
                                    .build()
                                    .execute(&estimate.db)?;
                            }
                        } else {
                            total = Some(total.map_or(Bytes::Unknown, |old| {
                                crate::accounting::sum(old, Bytes::Unknown)
                            }));
                        }
                    }
                    if rows.len() < 512 {
                        phase = CandidateEstimatePhase::Folding;
                        position = 0;
                    }
                }
                CandidateEstimatePhase::Folding => {
                    let rows = PageCandidateEstimateObjects::builder()
                        .after(position)
                        .limit(512)
                        .build()
                        .map_bounded(&estimate.db, 512, |row| {
                            Ok((row.position, decode::<EstimateObject>(&row.data)?))
                        })?;
                    candidates::metrics::items("estimate", "objects_fetched", rows.len());
                    for (pos, object) in &rows {
                        cancel(stop)?;
                        position = *pos;
                        let value = match object.evidence {
                            Some((links, bytes)) if links == object.names => Bytes::Known(bytes),
                            Some((links, _)) if links > object.names => Bytes::Known(0),
                            _ => Bytes::Unknown,
                        };
                        total = Some(total.map_or(value, |old| crate::accounting::sum(old, value)));
                    }
                    if rows.len() < 512 {
                        phase = CandidateEstimatePhase::Complete;
                    }
                }
                CandidateEstimatePhase::Complete => {}
                CandidateEstimatePhase::Selecting => unreachable!(),
            }
            cancel(stop)?;
            Ok::<_, Error>(())
        })();
        if let Err(error) = result {
            let _ = queries::batch(&estimate.db, "RollbackCandidateEstimateStep", "ROLLBACK");
            return Err(error);
        }
        if let Err(error) = queries::batch(&estimate.db, "CommitCandidateEstimateStep", "COMMIT") {
            let _ = queries::batch(&estimate.db, "RollbackCandidateEstimateStep", "ROLLBACK");
            return Err(error.into());
        }
        estimate.phase = phase;
        estimate.position = position;
        estimate.objects = objects;
        estimate.total = total;
        estimate.step = estimate
            .step
            .checked_add(1)
            .ok_or(Error::Invalid("candidate estimate step overflow"))?;
        let complete = phase == CandidateEstimatePhase::Complete;
        Ok(CandidateEstimatePage {
            watermark: self.watermark,
            next_step: (!complete).then_some(estimate.step),
            phase,
            result: complete.then_some(total.unwrap_or(Bytes::Known(0))),
        })
    }
    fn estimate_step_inner(
        &mut self,
        read: &Read,
        token: u64,
        step: u64,
        stop: &dyn Fn() -> bool,
    ) -> Result<CandidateEstimatePage, Error> {
        self.check(read)?;
        cancel(stop)?;
        if !self.has_estimate(token) {
            return Err(Error::Invalid("invalid candidate estimate token"));
        }
        let mut estimate = self
            .estimate
            .take()
            .expect("candidate estimate remains active");
        let result = if estimate.last_step == Some(step) {
            Ok(estimate
                .last_page
                .as_ref()
                .expect("cached candidate estimate page")
                .clone())
        } else if estimate.phase == CandidateEstimatePhase::Complete || estimate.step != step {
            Err(Error::Invalid("invalid candidate estimate step"))
        } else {
            self.estimate_page(read, &mut estimate, stop)
                .inspect(|page| {
                    estimate.last_step = Some(step);
                    estimate.last_page = Some(page.clone());
                })
        };
        self.estimate = Some(estimate);
        result
    }
    fn build_inner(
        &mut self,
        read: &Read,
        step: u64,
        stop: &dyn Fn() -> bool,
    ) -> Result<CandidateBuildPage, Error> {
        self.check(read)?;
        cancel(stop)?;
        if self.last_request == Some(step) {
            return Ok(self
                .last_page
                .as_ref()
                .expect("cached candidate page")
                .clone());
        }
        if self.phase == CandidatePhase::Complete || step != self.step {
            return Err(Error::Invalid("invalid candidate build step"));
        }
        let mut phase = self.phase;
        let mut position = self.position;
        let mut source_after = self.source_after.clone();
        let mut issue_offset = self.issue_offset;
        let mut has_scan_issues = self.has_scan_issues;
        let mut nodes = self.nodes;
        let mut count = self.count;
        queries::batch(&self.db, "BeginCandidateBuild", "BEGIN IMMEDIATE")?;
        let result = (|| {
            match phase {
                CandidatePhase::Issues => {
                    let (next, more, found) = self.issue_batch(read, issue_offset, stop)?;
                    issue_offset = next;
                    has_scan_issues |= found;
                    if !more {
                        phase = CandidatePhase::Ingest;
                    }
                }
                CandidatePhase::Ingest => {
                    let (new_nodes, next, more) =
                        self.ingest(read, source_after.as_deref(), nodes, stop)?;
                    nodes = new_nodes;
                    source_after = next;
                    if !more {
                        phase = CandidatePhase::Classify;
                        position = 0;
                    }
                }
                CandidatePhase::Classify => {
                    let rows = self.rows(false, position)?;
                    for (pos, node) in &rows {
                        cancel(stop)?;
                        self.classify(node.clone())?;
                        position = *pos;
                    }
                    if rows.len() < 512 {
                        phase = CandidatePhase::Reduce;
                        position = nodes.saturating_add(1);
                    }
                }
                CandidatePhase::Reduce => {
                    let rows = self.rows(true, position)?;
                    for (pos, node) in &rows {
                        cancel(stop)?;
                        let current = self
                            .get(node.indexed.entry.id)?
                            .ok_or(Error::Invalid("candidate node is missing"))?;
                        self.reduce(&current)?;
                        position = *pos;
                    }
                    if rows.len() < 512 {
                        phase = CandidatePhase::Emit;
                        position = 0;
                    }
                }
                CandidatePhase::Emit => {
                    let rows = self.rows(false, position)?;
                    for (pos, node) in &rows {
                        cancel(stop)?;
                        if self.emit(node.clone())? {
                            count = count
                                .checked_add(1)
                                .ok_or(Error::Invalid("candidate count overflow"))?;
                        }
                        position = *pos;
                    }
                    if rows.len() < 512 {
                        phase = CandidatePhase::Complete;
                    }
                }
                CandidatePhase::Complete => unreachable!(),
            }
            cancel(stop)?;
            Ok::<_, Error>(())
        })();
        if let Err(error) = result {
            let _ = queries::batch(&self.db, "RollbackCandidateBuild", "ROLLBACK");
            return Err(error);
        }
        if let Err(error) = queries::batch(&self.db, "CommitCandidateBuild", "COMMIT") {
            let _ = queries::batch(&self.db, "RollbackCandidateBuild", "ROLLBACK");
            return Err(error.into());
        }
        self.phase = phase;
        self.position = position;
        self.source_after = source_after;
        self.issue_offset = issue_offset;
        self.has_scan_issues = has_scan_issues;
        self.nodes = nodes;
        self.count = count;
        self.step = self
            .step
            .checked_add(1)
            .ok_or(Error::Invalid("candidate step overflow"))?;
        let complete = phase == CandidatePhase::Complete;
        let summary = complete.then(|| CandidateSummary {
            watermark: self.watermark,
            root_revision: self.root_revision,
            root: self.root_entry.clone(),
            reference_at: self.reference,
            coverage: self.root_entry.entry.coverage,
            has_scan_issues: self.has_scan_issues,
            candidates: self.count,
        });
        let page = CandidateBuildPage {
            watermark: self.watermark,
            next_step: (!complete).then_some(self.step),
            phase,
            complete,
            summary,
        };
        self.last_request = Some(step);
        self.last_page = Some(page.clone());
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{candidates::Report, index::Index};
    use std::{fs, ops::ControlFlow};

    #[test]
    fn staged_candidates_match_snapshot_rules_across_batches() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join(".cache/mixed")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".pytest_cache")).unwrap();
        fs::create_dir_all(root.join("js/node_modules/pkg")).unwrap();
        fs::write(root.join("js/package.json"), b"{}").unwrap();
        fs::write(root.join("js/node_modules/pkg/file.js"), b"code").unwrap();
        fs::create_dir_all(root.join("cmake/build/CMakeFiles")).unwrap();
        fs::write(root.join("cmake/build/CMakeFiles/file.o"), b"object").unwrap();
        fs::create_dir_all(root.join("dotnet/obj")).unwrap();
        fs::write(root.join("dotnet/app.csproj"), b"project").unwrap();
        fs::write(root.join("dotnet/obj/file.dll"), b"build").unwrap();
        fs::create_dir_all(root.join("rust/target")).unwrap();
        fs::write(root.join("rust/target/.rustc_info.json"), b"{}").unwrap();
        fs::write(root.join("rust/target/file.o"), b"object").unwrap();

        for i in 0..300 {
            fs::write(
                root.join(format!(".pytest_cache/item-{i:04}.pyc")),
                b"cache",
            )
            .unwrap();
        }
        fs::write(root.join("Cargo.toml"), b"manifest").unwrap();
        for i in 0..600 {
            fs::write(root.join(format!("target/debug/item-{i:04}.o")), b"object").unwrap();
        }
        fs::write(root.join(".cache/mixed/keep.txt"), b"keep").unwrap();
        fs::write(root.join(".cache/mixed/data.cache"), b"cache").unwrap();
        fs::write(root.join(".git/secret.tmp"), b"protected").unwrap();
        fs::write(root.join("loose.tmp"), b"temporary").unwrap();
        fs::write(root.join("future.tmp"), b"future").unwrap();
        fs::hard_link(root.join("target/debug/item-0000.o"), root.join("alias.o")).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let before = index.read().unwrap();
        let unknown = before
            .by_path(&root, &root.join("loose.tmp"))
            .unwrap()
            .unwrap();
        let future = before
            .by_path(&root, &root.join("future.tmp"))
            .unwrap()
            .unwrap();
        let observation = |row: &IndexedEntry, modified_at| crate::scan::Observation {
            path: row.entry.path.clone(),
            kind: row.entry.kind,
            object: row.entry.object,
            links: row.links,
            bytes: row.entry.observed_bytes,
            observed_at: SystemTime::now(),
            modified_at,
            created_at: row.entry.created_at,
        };
        let revision = before.root_revision(&root).unwrap();
        drop(before);
        index
            .commit(&[crate::index::Update::changes(
                root.clone(),
                revision,
                vec![
                    crate::index::Change::Put {
                        observation: observation(&unknown, None),
                        coverage: Coverage::Complete,
                    },
                    crate::index::Change::Put {
                        observation: observation(
                            &future,
                            Some(SystemTime::now() + Duration::from_secs(86400)),
                        ),
                        coverage: Coverage::Complete,
                    },
                    crate::index::Change::MarkStale {
                        path: root.join(".cache/mixed/data.cache"),
                        at: SystemTime::now(),
                    },
                ],
            )])
            .unwrap();
        let read = index.read().unwrap();
        let rules = Rules {
            large_bytes: 1,
            exclusions: vec![root.join("target/debug/item-0001.o")],
            ..Rules::default()
        };
        let expected = Report::from_index(&read, &root, &rules).unwrap().unwrap();
        let mut stage = CandidateStage::new(temp.path(), &read, root.clone(), rules, &|| false)
            .unwrap()
            .unwrap();
        assert!(stage.build(&read, 0, &|| true).is_err());
        let first = stage.build(&read, 0, &|| false).unwrap();
        assert_eq!(
            stage.build(&read, 0, &|| false).unwrap().next_step,
            first.next_step
        );
        let cancelled_calls = std::cell::Cell::new(0usize);
        assert!(
            stage
                .build(&read, first.next_step.unwrap(), &|| {
                    cancelled_calls.set(cancelled_calls.get() + 1);
                    cancelled_calls.get() > 10
                })
                .is_err()
        );
        let mut page = first;
        let mut build_steps = 1usize;
        while let Some(step) = page.next_step {
            page = stage.build(&read, step, &|| false).unwrap();
            build_steps += 1;
        }
        assert!(build_steps >= 9);
        assert!(page.complete);
        assert_eq!(
            page.summary.unwrap().candidates,
            expected.candidates().len() as u64
        );
        fn ranked(
            stage: &mut CandidateStage,
            read: &Read,
            spec: CandidateRankSpec,
        ) -> CandidateRanked {
            let token = stage.rank_start(read, spec).unwrap();
            let calls = std::cell::Cell::new(0usize);
            assert!(
                stage
                    .rank_step(read, token, 0, &|| {
                        calls.set(calls.get() + 1);
                        calls.get() > 10
                    })
                    .is_err()
            );
            let mut offset = 0;
            loop {
                let page = stage.rank_step(read, token, offset, &|| false).unwrap();
                if let Some(result) = page.result {
                    return result;
                }
                offset = page.next_offset.unwrap();
            }
        }
        let spec = |group| CandidateRankSpec {
            group,
            scope: None,
            after: None,
            before: None,
            last: false,
            limit: 64,
        };
        let group = expected
            .candidates()
            .iter()
            .find(|row| row.path == root.join(".pytest_cache"))
            .unwrap()
            .id;
        for group in [None, Some(group)] {
            let wanted: Vec<_> = match group {
                None => expected
                    .candidates()
                    .iter()
                    .filter(|row| row.group.is_none())
                    .map(|row| row.id)
                    .collect(),
                Some(id) => expected.members(id).iter().map(|row| row.id).collect(),
            };
            let mut request = spec(group);
            let mut actual = Vec::new();
            loop {
                let page = ranked(&mut stage, &read, request.clone());
                actual.extend(page.candidates.iter().map(|row| row.indexed.entry.id));
                match page.next {
                    Some(next) => request.after = Some(next),
                    None => break,
                }
            }
            assert_eq!(actual, wanted);
            let mut last = spec(group);
            last.last = true;
            let page = ranked(&mut stage, &read, last);
            let count = wanted.len().min(64);
            assert_eq!(
                page.candidates
                    .iter()
                    .map(|row| row.indexed.entry.id)
                    .collect::<Vec<_>>(),
                wanted[wanted.len() - count..]
            );
        }
        let filters = crate::query::Filters {
            hidden: true,
            category: Some("cache".into()),
            sort: crate::query::Sort::Path,
            ..Default::default()
        };
        let query = crate::query::Query {
            view: crate::query::View::List,
            text: "".into(),
            scope: Some(root.join(".pytest_cache")),
            metric: crate::snapshot::ByteMetric::Apparent,
            filters,
        };
        let baseline = crate::query::page(&read, &query, 1000, None, &|| false).unwrap();
        let mut spec = CandidateSearchSpec {
            query,
            after: None,
            limit: 64,
        };
        let mut actual = Vec::new();
        loop {
            let token = stage.search_start(&read, spec.clone()).unwrap();
            let calls = std::cell::Cell::new(0usize);
            assert!(
                stage
                    .search_step(&read, token, 0, &|| {
                        calls.set(calls.get() + 1);
                        calls.get() > 10
                    })
                    .is_err()
            );
            let mut offset = 0;
            let result = loop {
                let page = stage.search_step(&read, token, offset, &|| false).unwrap();
                if let Some(result) = page.result {
                    break result;
                }
                let replay = stage.search_step(&read, token, offset, &|| false).unwrap();
                assert_eq!(replay.next_offset, page.next_offset);
                offset = page.next_offset.unwrap();
            };
            actual.extend(
                result
                    .hits
                    .iter()
                    .map(|row| (row.hit.indexed.entry.id, row.hit.candidate_category)),
            );
            match result.next {
                Some(next) => spec.after = Some(next),
                None => break,
            }
        }
        assert_eq!(
            actual,
            baseline
                .hits
                .iter()
                .map(|hit| (hit.indexed.entry.id, hit.candidate_category))
                .collect::<Vec<_>>()
        );
        let group = expected
            .candidates()
            .iter()
            .find(|row| row.path == root.join(".pytest_cache"))
            .unwrap()
            .id;
        let child = expected.members(group)[0].id;
        let alias = expected
            .candidates()
            .iter()
            .find(|row| row.path == root.join("alias.o"))
            .unwrap()
            .id;
        let original = expected
            .candidates()
            .iter()
            .find(|row| row.path == root.join("target/debug/item-0000.o"))
            .unwrap()
            .id;
        for selected in [
            vec![],
            vec![group],
            vec![group, child, group],
            vec![alias],
            vec![alias, original],
        ] {
            let token = stage.estimate_start(&read).unwrap();
            if !selected.is_empty() {
                let next = stage
                    .estimate_append(&read, token, 0, selected.clone())
                    .unwrap();
                assert_eq!(next, selected.len() as u64);
                assert_eq!(
                    stage
                        .estimate_append(&read, token, 0, selected.clone())
                        .unwrap(),
                    next
                );
            }
            assert!(stage.estimate_step(&read, token, 0, &|| true).is_err());
            if !selected.is_empty() {
                let calls = std::cell::Cell::new(0usize);
                assert!(
                    stage
                        .estimate_step(&read, token, 0, &|| {
                            calls.set(calls.get() + 1);
                            calls.get() > 10
                        })
                        .is_err()
                );
            }

            let mut step = 0;
            let value = loop {
                let page = stage.estimate_step(&read, token, step, &|| false).unwrap();
                let replay = stage.estimate_step(&read, token, step, &|| false).unwrap();
                assert_eq!(replay.next_step, page.next_step);
                if let Some(value) = page.result {
                    break value;
                }
                step = page.next_step.unwrap();
            };
            assert_eq!(Some(value), expected.estimate(selected));
        }
        for wanted in expected.candidates() {
            let got = stage.get(wanted.id).unwrap().unwrap().candidate.unwrap();
            assert_eq!(got.indexed.entry.path, wanted.path);
            assert_eq!(got.reasons, wanted.reasons);
            assert_eq!(got.group, wanted.group);
            assert_eq!(got.context, wanted.context);
            assert_eq!(got.context_path, wanted.context_path);
            assert_eq!(got.coverage, wanted.coverage);
            assert_eq!(got.age, wanted.age);
            assert_eq!(got.indexed.links, wanted.links);
            assert_eq!(
                got.grouping
                    .as_ref()
                    .map(|g| (g.rule.as_str(), g.marker.as_ref())),
                wanted
                    .grouping
                    .as_ref()
                    .map(|g| (g.rule, g.marker.as_ref()))
            );
        }
    }
    #[test]
    fn staged_issue_batches_preserve_safe_independent_groups_and_retry_after_cancel() {
        use crate::{
            index::storage::{NativePath, Scan},
            snapshot::ScanIssue,
        };
        use std::cell::Cell;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join(".cache")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join(".cache/file.pyc"), b"cache").unwrap();
        fs::write(root.join("Cargo.toml"), b"manifest").unwrap();
        fs::write(root.join("target/file.o"), b"object").unwrap();
        let database = temp.path().join("db");
        let index = Index::open(&database).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let times = read.completed_scan(&root).unwrap().unwrap().times;
        drop(read);
        let issues = (0..600)
            .map(|i| ScanIssue {
                path: root.join(format!(".cache/missing-{i:04}")),
                kind: std::io::ErrorKind::PermissionDenied,
                message: "blocked".into(),
            })
            .collect::<Vec<_>>();
        let bytes = bincode::serialize(&Scan::new(times, &issues)).unwrap();
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute(
                "UPDATE roots SET scan=?1 WHERE path=?2",
                rusqlite::params![bytes, NativePath::new(&root).0],
            )
            .unwrap();
        let read = index.read().unwrap();
        let expected = Report::from_index(&read, &root, &Rules::default())
            .unwrap()
            .unwrap();
        let mut stage =
            CandidateStage::new(temp.path(), &read, root.clone(), Rules::default(), &|| {
                false
            })
            .unwrap()
            .unwrap();
        let calls = Cell::new(0usize);
        assert!(
            stage
                .build(&read, 0, &|| {
                    calls.set(calls.get() + 1);
                    calls.get() > 12
                })
                .is_err()
        );
        let first = stage.build(&read, 0, &|| false).unwrap();
        assert_eq!(first.phase, CandidatePhase::Issues);
        let mut page = first;
        while let Some(step) = page.next_step {
            page = stage.build(&read, step, &|| false).unwrap();
        }
        let summary = page.summary.unwrap();
        assert!(summary.has_scan_issues);
        assert_eq!(summary.candidates, expected.candidates().len() as u64);
        for wanted in expected.candidates() {
            let got = stage.get(wanted.id).unwrap().unwrap().candidate.unwrap();
            assert_eq!(got.reasons, wanted.reasons);
            assert_eq!(got.group, wanted.group);
            assert_eq!(
                got.grouping.as_ref().map(|g| g.rule.as_str()),
                wanted.grouping.as_ref().map(|g| g.rule)
            );
        }
        assert!(
            !expected
                .candidates()
                .iter()
                .any(|row| row.path == root.join(".cache") && row.grouping.is_some())
        );
        assert!(
            expected
                .candidates()
                .iter()
                .any(|row| row.path == root.join("target") && row.grouping.is_some())
        );
    }
    #[test]
    fn empty_report_and_selection_are_complete_without_fake_candidates() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let index = Index::open(temp.path().join("db")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let mut stage = CandidateStage::new(temp.path(), &read, root, Rules::default(), &|| false)
            .unwrap()
            .unwrap();
        let mut step = 0;
        loop {
            let page = stage.build(&read, step, &|| false).unwrap();
            if let Some(summary) = page.summary {
                assert_eq!(summary.candidates, 0);
                break;
            }
            step = page.next_step.unwrap();
        }
        let rank = stage
            .rank_start(
                &read,
                CandidateRankSpec {
                    group: None,
                    scope: None,
                    after: None,
                    before: None,
                    last: false,
                    limit: 64,
                },
            )
            .unwrap();
        let page = stage.rank_step(&read, rank, 0, &|| false).unwrap();
        let result = page.result.unwrap();
        assert!(result.candidates.is_empty());
        assert_eq!(result.total, 0);
        let estimate = stage.estimate_start(&read).unwrap();
        let page = stage.estimate_step(&read, estimate, 0, &|| false).unwrap();
        assert_eq!(page.result, Some(Bytes::Known(0)));
    }
    #[cfg(unix)]
    #[test]
    fn staged_candidates_preserve_non_unicode_paths() {
        use std::os::unix::ffi::OsStringExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join(".cache")).unwrap();
        let name = std::ffi::OsString::from_vec(b"file-\xff.pyc".to_vec());
        let native = root.join(".cache").join(name);
        match fs::write(&native, b"cache") {
            Ok(()) => {}
            // APFS rejects non-UTF-8 names; keep testing native control characters there.
            #[cfg(target_os = "macos")]
            Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => {
                fs::write(root.join(".cache").join("file-\u{1b}.pyc"), b"cache").unwrap();
            }
            Err(error) => panic!("create native path fixture: {error}"),
        }
        let index = Index::open(temp.path().join("db")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let expected = Report::from_index(&read, &root, &Rules::default())
            .unwrap()
            .unwrap();
        assert!(!expected.candidates().is_empty());
        let mut stage = CandidateStage::new(temp.path(), &read, root, Rules::default(), &|| false)
            .unwrap()
            .unwrap();
        let mut step = 0;
        loop {
            let page = stage.build(&read, step, &|| false).unwrap();
            if page.complete {
                break;
            }
            step = page.next_step.unwrap();
        }
        for wanted in expected.candidates() {
            let got = stage.get(wanted.id).unwrap().unwrap().candidate.unwrap();
            assert_eq!(got.indexed.entry.path, wanted.path);
            assert_eq!(got.reasons, wanted.reasons);
            assert_eq!(got.group, wanted.group);
        }
    }
}
