use std::{
    collections::{BTreeMap, VecDeque},
    io,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use bincode::Options;
use opentelemetry::trace::FutureExt;
use sha2::{Digest, Sha256};
use tokio::{runtime::Builder, sync::watch, time};

use crate::{
    api::{
        Client, DirectoryPage, DirectoryRequest, DirectorySort, Progress, Query, QueryRequest,
        RefreshReply, ScopedSearchRequest, SemanticReplayRequest, SortedDirectoryRequest,
        StreamEvent, Subscription,
    },
    index::{IndexedEntry, Revision},
    operation_metrics::{Count, Distribution, Level, Size},
    snapshot::{ByteAttribution, EntryId, IndexedAge, Snapshot, SnapshotTimes},
    telemetry::{self, KeyValue},
};

#[cfg(test)]
use crate::api::{SelectionAppend, SelectionPageRequest, SelectionStart};

use super::{
    FrameError,
    paged_interest::{
        InterestFence, InterestSnapshot, InterestToken, StageReceiver, StageSender, StagedRevision,
        stage_channel,
    },
    tree::remote::{DirectoryFetch, DirectoryResult, SearchFetch, SearchPosition, SearchResult},
};

static PAGE_REQUESTS: Count = Count::new("zdirstat.tui.live.page.requests", "{request}");
static PAGE_DURATION: Distribution = Distribution::seconds("zdirstat.tui.live.page.duration");
static PAGE_ENTRIES: Size = Size::new("zdirstat.tui.live.page.entries", "{entry}");
static RECEIVED_REVISION: Level =
    Level::new("zdirstat.tui.live.page.revision.received", "{revision}");
static DISPLAY_LAG: Level = Level::new("zdirstat.tui.live.page.revision.lag", "{revision}");

type PreviewKey = (u64, Revision, u64, Revision);

fn same_preview_epoch(left: PreviewKey, right: PreviewKey) -> bool {
    (left.0, left.1, left.2) == (right.0, right.1, right.2)
}

fn preview_result_eligible(latest: Option<PreviewKey>, request: PreviewKey) -> bool {
    latest.is_some_and(|latest| same_preview_epoch(latest, request) && request.3 <= latest.3)
}

pub(super) fn validate_paged_commit(
    previous: Revision,
    root: &std::path::Path,
    commit: &crate::index::Commit,
) -> Result<(), &'static str> {
    if previous.0.checked_add(1) != Some(commit.revision.0) {
        return Err("Nonconsecutive index revision");
    }
    if commit
        .roots
        .iter()
        .filter(|delta| delta.root == root)
        .count()
        > 1
    {
        return Err("Duplicate root delta in index revision");
    }
    Ok(())
}

fn stage_commit<'a>(
    reducer: &'a mut super::paged_projection::PagedProjection,
    commit: &crate::index::Commit,
) -> io::Result<super::paged_projection::ProjectionTransaction<'a>> {
    let mut transaction = reducer.begin(commit.revision)?;
    for root in &commit.roots {
        transaction.begin_root(&root.root)?;
        for change in &root.entries {
            transaction.push(change)?;
        }
        transaction.end_root()?;
    }
    Ok(transaction)
}

/// Apply a complete semantic revision atomically. Empty progress pages do not
/// complete a revision; only the explicit end event paired with a final cursor
/// may commit the private reducer transaction.
struct IssueFragment {
    length: u64,
    offset: u64,
    utf8_tail: Vec<u8>,
}

fn valid_fragment_length(length: u64) -> bool {
    (64 * 1024 + 1..32 * 1024 * 1024).contains(&length)
}

impl IssueFragment {
    fn chunk(&mut self, offset: u64, data_hex: &str) -> Result<(), &'static str> {
        if offset != self.offset || data_hex.is_empty() || data_hex.len() > 128 * 1024 {
            return Err("Invalid scan issue fragment");
        }
        let bytes = hex::decode(data_hex).map_err(|_| "Invalid scan issue fragment encoding")?;
        self.offset = self
            .offset
            .checked_add(bytes.len() as u64)
            .ok_or("Scan issue length overflow")?;
        if self.offset > self.length {
            return Err("Scan issue exceeds declared length");
        }
        self.utf8_tail.extend_from_slice(&bytes);
        match std::str::from_utf8(&self.utf8_tail) {
            Ok(_) => self.utf8_tail.clear(),
            Err(error)
                if error.error_len().is_none()
                    && self.utf8_tail.len() - error.valid_up_to() <= 3 =>
            {
                self.utf8_tail.drain(..error.valid_up_to());
            }
            Err(_) => return Err("Invalid scan issue UTF-8"),
        }
        Ok(())
    }
}

async fn apply_semantic_revision(
    client: &Client,
    stream: &mut Subscription,
    reducer: &mut super::paged_projection::PagedProjection,
    revision: Revision,
    staged: StagedRevision,
    stages: &StageSender,
    fence: &InterestFence,
) -> Result<(), (bool, String)> {
    use crate::index::SemanticEvent;
    let invalid = |message: &str| (false, message.to_owned());
    let retry = |error: crate::api::Error| {
        let retryable = matches!(
            error,
            crate::api::Error::Transport(_)
                | crate::api::Error::Timeout
                | crate::api::Error::Disconnected
                | crate::api::Error::Response {
                    status: 400 | 500..=599,
                    ..
                }
        );
        (retryable, error.to_string())
    };
    let mut transaction = reducer
        .begin(revision)
        .map_err(|error| (false, error.to_string()))?;
    let mut ordinal = 0u64;
    let mut cursor = None;
    let mut in_root = false;
    let mut in_scan = false;
    let mut reference = false;
    let mut root_scan = false;
    let mut subtree_scan = false;
    let mut issue = None::<IssueFragment>;
    loop {
        let previous_cursor = cursor.clone();
        let continuation = cursor.is_some();
        let page = client
            .semantic_replay_v2(&SemanticReplayRequest {
                revision,
                ordinal,
                cursor,
            })
            .await
            .map_err(|error| {
                if !continuation && matches!(error, crate::api::Error::Response { status: 400, .. })
                {
                    (false, error.to_string())
                } else {
                    retry(error)
                }
            })?;
        if page.revision != revision || page.ordinal != ordinal {
            return Err(invalid("Invalid semantic replay page"));
        }
        let mut ended = false;
        for event in page.events {
            if ended {
                return Err(invalid("Events after semantic revision end"));
            }
            match event {
                SemanticEvent::Root { path } if !in_root && !in_scan => {
                    transaction
                        .begin_root(&path)
                        .map_err(|error| (false, error.to_string()))?;
                    in_root = true;
                    reference = false;
                    root_scan = false;
                    subtree_scan = false;
                }
                SemanticEvent::Entry(delta) if in_root && !reference => transaction
                    .push(&delta)
                    .map_err(|error| (false, error.to_string()))?,
                SemanticEvent::Reference { .. } if in_root && !reference => reference = true,
                SemanticEvent::ScanBegin { subtree, .. } if in_root && reference && !in_scan => {
                    if subtree.is_none() {
                        if root_scan || subtree_scan {
                            return Err(invalid("Invalid root scan order"));
                        }
                        root_scan = true;
                    } else {
                        subtree_scan = true;
                    }
                    in_scan = true;
                }
                SemanticEvent::ScanIssue(_) if in_root && in_scan && issue.is_none() => {}
                SemanticEvent::ScanIssueBegin { message_bytes, .. }
                    if in_root
                        && in_scan
                        && issue.is_none()
                        && valid_fragment_length(message_bytes) =>
                {
                    issue = Some(IssueFragment {
                        length: message_bytes,
                        offset: 0,
                        utf8_tail: Vec::new(),
                    });
                }
                SemanticEvent::ScanIssueChunk { offset, data_hex }
                    if in_root && in_scan && issue.is_some() =>
                {
                    issue
                        .as_mut()
                        .unwrap()
                        .chunk(offset, &data_hex)
                        .map_err(invalid)?;
                }
                SemanticEvent::ScanIssueEnd if in_root && in_scan && issue.is_some() => {
                    let finished = issue.take().unwrap();
                    if finished.offset != finished.length || !finished.utf8_tail.is_empty() {
                        return Err(invalid("Incomplete scan issue fragment"));
                    }
                }
                SemanticEvent::ScanEnd if in_root && in_scan && issue.is_none() => in_scan = false,
                SemanticEvent::RootEnd if in_root && reference && !in_scan => {
                    transaction
                        .end_root()
                        .map_err(|error| (false, error.to_string()))?;
                    in_root = false;
                }
                SemanticEvent::End if !in_root && !in_scan => ended = true,
                _ => return Err(invalid("Invalid semantic replay event order")),
            }
        }
        if ended {
            if page.next.is_some() {
                return Err(invalid("Semantic revision ended before final page"));
            }
            if !stages.approve(staged, fence).await {
                return Err((true, "Displayed interests changed during replay".into()));
            }
            return transaction
                .finish()
                .map_err(|error| (false, error.to_string()));
        }
        cursor = Some(
            page.next
                .ok_or_else(|| invalid("Semantic revision missing end event"))?,
        );
        if cursor == previous_cursor {
            return Err(invalid("Semantic replay cursor did not advance"));
        }
        ordinal = ordinal
            .checked_add(1)
            .ok_or_else(|| invalid("Semantic replay ordinal overflow"))?;
        stream
            .replay_progress(revision, ordinal)
            .await
            .map_err(retry)?;
    }
}

/// Search result pages use the shared backend, while jumps resolve only the
/// selected directory page at the result's original watermark.
/// Global managed search keeps the shared search API but resolves map jumps
/// through a bounded, revision-pinned directory page.
pub(super) struct GlobalPagedSearchBackend {
    managed: crate::query::Managed,
    client: Client,
    runtime: tokio::runtime::Runtime,
}

impl GlobalPagedSearchBackend {
    pub fn new(client: Client, existing: bool) -> Result<Self, crate::query::Error> {
        let managed = if existing {
            crate::query::Managed::existing(client.clone())?
        } else {
            crate::query::Managed::new(client.clone())?
        };
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| crate::query::Error::Source(Box::new(error)))?;
        Ok(Self {
            managed,
            client,
            runtime,
        })
    }
}

impl crate::query::Backend for GlobalPagedSearchBackend {
    fn page(
        &self,
        query: &crate::query::Query,
        limit: u32,
        cursor: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<crate::query::Page, crate::query::Error> {
        crate::query::Backend::page(&self.managed, query, limit, cursor, cancel)
    }

    fn jump(
        &self,
        hit: &crate::query::Hit,
        revision: Revision,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Snapshot, crate::query::Error> {
        if cancel() {
            return Err(crate::query::Error::Cancelled);
        }
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = async { while !cancel() { time::sleep(Duration::from_millis(12)).await; } } => Err(crate::query::Error::Cancelled),
                result = paged_search_jump(&self.client, hit, revision) => result,
            }
        })
    }
}

pub(super) struct PagedSearchBackend {
    client: Client,
    runtime: tokio::runtime::Runtime,
    scope: super::candidates::CandidateScope,
    candidate_worker: std::sync::Mutex<Option<super::candidates::CandidateWorker>>,
    revision: Revision,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CandidateCursor {
    version: u8,
    revision: Revision,
    query: [u8; 32],
    after: EntryId,
}

fn candidate_fingerprint(
    query: &crate::query::Query,
    scope: &super::candidates::CandidateScope,
) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(crate::query::fingerprint(query));
    for entry in [scope.source(), scope.browse()] {
        let path = entry.path.as_os_str().as_encoded_bytes();
        hash.update(path.len().to_le_bytes());
        hash.update(path);
        hash.update(entry.id.0.to_le_bytes());
        let identity = format!("{:?}/{:?}/{:?}", entry.kind, entry.object, entry.created_at);
        hash.update(identity.len().to_le_bytes());
        hash.update(identity);
    }
    hash.finalize().into()
}

fn decode_candidate_cursor(
    cursor: &str,
    revision: Revision,
    query: [u8; 32],
) -> Result<EntryId, crate::query::Error> {
    let text = cursor
        .strip_prefix("candidate:")
        .ok_or(crate::query::Error::Invalid(
            "invalid candidate search cursor",
        ))?;
    if text.len() > 512 {
        return Err(crate::query::Error::Invalid(
            "invalid candidate search cursor",
        ));
    }
    let bytes = hex::decode(text)
        .map_err(|_| crate::query::Error::Invalid("invalid candidate search cursor"))?;
    let cursor: CandidateCursor = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(bytes.len() as u64)
        .reject_trailing_bytes()
        .deserialize(&bytes)
        .map_err(|_| crate::query::Error::Invalid("invalid candidate search cursor"))?;
    if cursor.version != 1 {
        return Err(crate::query::Error::Invalid(
            "invalid candidate search cursor",
        ));
    }
    if cursor.revision != revision || cursor.query != query {
        return Err(crate::query::Error::Restart);
    }
    Ok(cursor.after)
}

fn encode_candidate_cursor(
    after: EntryId,
    revision: Revision,
    query: [u8; 32],
) -> Result<String, crate::query::Error> {
    let cursor = CandidateCursor {
        version: 1,
        revision,
        query,
        after,
    };
    let bytes = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .serialize(&cursor)
        .map_err(|error| crate::query::Error::Source(Box::new(error)))?;
    Ok(format!("candidate:{}", hex::encode(bytes)))
}

impl PagedSearchBackend {
    pub fn new(
        client: Client,
        source: &crate::snapshot::Entry,
        browse: &crate::snapshot::Entry,
        revision: Revision,
    ) -> Result<Self, crate::query::Error> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| crate::query::Error::Source(Box::new(error)))?;
        let scope = super::candidates::CandidateScope::new(source, browse, revision)
            .map_err(|error| crate::query::Error::Source(Box::new(error)))?;
        Ok(Self {
            client,
            runtime,
            scope,
            candidate_worker: std::sync::Mutex::new(None),
            revision,
        })
    }

    fn candidate_page(
        &self,
        query: &crate::query::Query,
        limit: u32,
        cursor: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<crate::query::Page, crate::query::Error> {
        let fingerprint = candidate_fingerprint(query, &self.scope);
        let after = cursor
            .map(|cursor| decode_candidate_cursor(cursor, self.revision, fingerprint))
            .transpose()?;
        let mut worker = self
            .candidate_worker
            .lock()
            .map_err(|_| crate::query::Error::Source("candidate search worker stopped".into()))?;
        if worker.is_none() {
            *worker = Some(
                super::candidates::CandidateWorker::start(self.client.clone())
                    .map_err(|error| crate::query::Error::Source(Box::new(error)))?,
            );
        }
        let worker = worker.as_mut().expect("candidate worker initialized");
        let generation = worker.request_search(super::candidates::CandidateSearchRequest {
            scope: self.scope.clone(),
            rules: Default::default(),
            search: crate::index::candidate_stage::CandidateSearchSpec {
                query: query.clone(),
                after,
                limit,
            },
        });
        loop {
            if cancel() {
                worker.close();
                return Err(crate::query::Error::Cancelled);
            }
            if let Some(event) = worker.try_result()
                && event.generation == generation
            {
                if !event
                    .scope
                    .as_ref()
                    .is_some_and(|scope| scope.matches(&self.scope))
                {
                    return Err(crate::query::Error::Source(
                        "candidate search returned another scope".into(),
                    ));
                }
                return match event.outcome {
                    super::candidates::CandidateOutcome::Search(Ok(window)) => {
                        Ok(crate::query::Page {
                            revision: self.revision,
                            reference_at: window.reference_at,
                            hits: window.page.hits.into_iter().map(|row| row.hit).collect(),
                            next: window
                                .page
                                .next
                                .map(|id| encode_candidate_cursor(id, self.revision, fingerprint))
                                .transpose()?,
                        })
                    }
                    super::candidates::CandidateOutcome::Search(Err(
                        super::candidates::CandidateError::Changed,
                    )) => Err(crate::query::Error::Restart),
                    super::candidates::CandidateOutcome::Search(Err(error)) => {
                        Err(crate::query::Error::Source(Box::new(error)))
                    }
                    _ => Err(crate::query::Error::Source(
                        "unexpected candidate search response".into(),
                    )),
                };
            }
            if worker.is_finished() {
                return Err(crate::query::Error::Source(
                    "candidate search worker stopped".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl crate::query::Backend for PagedSearchBackend {
    fn page(
        &self,
        query: &crate::query::Query,
        limit: u32,
        cursor: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<crate::query::Page, crate::query::Error> {
        if cancel() {
            return Err(crate::query::Error::Cancelled);
        }
        if query.filters.category.is_some() || query.filters.sort == crate::query::Sort::Category {
            return self.candidate_page(query, limit, cursor, cancel);
        }
        let mut query = query.clone();
        query.scope = None;
        let request = ScopedSearchRequest {
            root: self.scope.source().path.clone(),
            browse_id: self.scope.browse().id,
            watermark: self.revision,
            query,
            cursor: cursor.map(str::to_owned),
            limit,
        };
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = async { while !cancel() { time::sleep(Duration::from_millis(12)).await; } } => Err(crate::query::Error::Cancelled),
                result = self.client.scoped_search(&request) => {
                    let result = result.map_err(|error| if error.watermark_changed() { crate::query::Error::Restart } else { crate::query::Error::Source(Box::new(error)) })?;
                    if result.revision != self.revision { return Err(crate::query::Error::Changed { expected: self.revision, actual: result.revision }); }
                    let mut seen = std::collections::HashSet::new();
                    if result.hits.len() > limit as usize || result.hits.iter().any(|item| {
                        let entry = &item.hit.indexed.entry;
                        item.hit.root != self.scope.source().path || !seen.insert(entry.id)
                            || !item.ancestry.first().is_some_and(|first| {
                                first.entry.id == entry.id && first.entry.path == entry.path
                                    && first.entry.kind == entry.kind && first.entry.object == entry.object
                            })
                            || !item.ancestry.last().is_some_and(|last| last.entry.id == self.scope.browse().id)
                            || item.ancestry.windows(2).any(|pair| pair[0].entry.parent != Some(pair[1].entry.id))
                    }) {
                        return Err(crate::query::Error::Source("inconsistent scoped search evidence".into()));
                    }
                    Ok(crate::query::Page { revision: result.revision, reference_at: result.reference_at, hits: result.hits.into_iter().map(|hit| hit.hit).collect(), next: result.next })
                }
            }
        })
    }

    fn jump(
        &self,
        hit: &crate::query::Hit,
        revision: Revision,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Snapshot, crate::query::Error> {
        if cancel() {
            return Err(crate::query::Error::Cancelled);
        }
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = async { while !cancel() { time::sleep(Duration::from_millis(12)).await; } } => Err(crate::query::Error::Cancelled),
                result = paged_search_jump(&self.client, hit, revision) => result,
            }
        })
    }
}

pub(super) async fn paged_search_jump(
    client: &Client,
    hit: &crate::query::Hit,
    revision: Revision,
) -> Result<Snapshot, crate::query::Error> {
    let entry = &hit.indexed.entry;
    let mut request = if let Some(parent) = entry.parent {
        match seek_child(client, &hit.root, parent, entry.id, revision)
            .await
            .map_err(crate::query::Error::Source)?
        {
            SeekResult::Found(request) => request,
            SeekResult::Missing | SeekResult::Moved => {
                return Err(crate::query::Error::MissingEntry);
            }
        }
    } else {
        DirectoryRequest {
            root: hit.root.clone(),
            directory: Some(entry.id),
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        }
    };
    request.watermark = Some(revision);
    let frame = fetch(client, request)
        .await
        .map_err(crate::query::Error::Source)?;
    if frame.page.watermark != revision {
        return Err(crate::query::Error::Changed {
            expected: revision,
            actual: frame.page.watermark,
        });
    }
    let found = frame
        .snapshot
        .entry(entry.id)
        .ok_or(crate::query::Error::MissingEntry)?;
    if found.path != entry.path
        || found.kind != entry.kind
        || found.object != entry.object
        || found.created_at != entry.created_at
    {
        return Err(crate::query::Error::MissingEntry);
    }
    Ok(frame.snapshot)
}

/// Stage the exact frozen marks for summary accounting. This result is not a
/// cleanup plan; its identities must be resolved again during review.
#[cfg(test)]
pub(super) async fn selection_summary(
    client: &Client,
    root: &crate::snapshot::Entry,
    revision: Revision,
    marks: &[crate::cleanup::FilesystemMark],
) -> Result<crate::index::selection::SelectionResult, FrameError> {
    let session = client
        .selection_start(&SelectionStart {
            root: root.path.clone(),
            root_identity: root.object,
            watermark: revision,
        })
        .await?;
    let result = async {
        let mut offset = 0;
        for chunk in marks.chunks(512) {
            let evidence = chunk
                .iter()
                .map(|mark| {
                    mark.indexed_evidence(root)
                        .ok_or("selection belongs to a different indexed root")
                })
                .collect::<Result<Vec<_>, _>>()?;
            let result = client
                .selection_append(&SelectionAppend {
                    session: session.session.clone(),
                    offset,
                    marks: evidence,
                })
                .await?;
            let expected = offset + chunk.len() as u64;
            if result.next != expected {
                return Err("selection staging returned an inconsistent offset".into());
            }
            offset = result.next;
        }
        let mut finish_offset = 0;
        let result = loop {
            let page = client
                .selection_finish_page(&SelectionPageRequest {
                    session: session.session.clone(),
                    offset: finish_offset,
                    limit: 512,
                })
                .await?;
            if page.watermark != revision {
                return Err("selection finish revision changed".into());
            }
            match (page.next, page.result) {
                (None, Some(result)) => break result,
                (Some(next), None) if next > finish_offset && next <= marks.len() as u64 => {
                    finish_offset = next
                }
                _ => return Err("selection finish returned inconsistent progress".into()),
            }
        };
        if result.watermark != revision || result.marks != marks.len() as u64 {
            return Err("selection staging returned an inconsistent summary".into());
        }
        Ok(result)
    }
    .await;
    let _ = client.selection_close(&session).await;
    result
}

/// Resolve a tree page without accepting a response from another generation.
/// The tree checks generation and directory identity when it installs it.
pub(super) async fn tree_directory(
    client: &Client,
    request: &DirectoryFetch,
) -> Result<DirectoryResult, FrameError> {
    let sort = DirectorySort::from(request.sort);
    let page = client
        .sorted_directory(&SortedDirectoryRequest {
            root: request.root.clone(),
            directory: request.directory,
            watermark: request.revision,
            sort,
            metric: request.metric,
            after: request.after,
            before: request.before,
            last: request.last,
            limit: request.limit,
        })
        .await?;
    if page.watermark != request.revision {
        return Err("tree page revision changed".into());
    }
    Ok(DirectoryResult {
        revision: page.watermark,
        directory: page.directory.entry,
        children: page.children.into_iter().map(|item| item.entry).collect(),
        next: page.next,
        previous: page.previous,
        total: page.total,
    })
}

/// Find a page starting at a still-existing direct child without assuming an
/// unloaded page means that the child was deleted.
#[derive(Debug)]
pub(super) enum SeekResult {
    Found(DirectoryRequest),
    Missing,
    Moved,
}

pub(super) struct RefreshProbe {
    pub entry: Option<crate::snapshot::Entry>,
    pub request: Option<DirectoryRequest>,
}

/// Resolve a displayed selection at one watermark before seeking its page.
pub(super) async fn refresh_probe(
    client: &Client,
    root: &std::path::Path,
    directory: EntryId,
    selection: EntryId,
    revision: Revision,
) -> Result<RefreshProbe, FrameError> {
    let result = client
        .query(&QueryRequest {
            root: root.to_path_buf(),
            watermark: Some(revision),
            query: Query::Entry { id: selection },
        })
        .await?;
    let entry = result
        .entries
        .into_iter()
        .find(|item| item.entry.id == selection)
        .map(|item| item.entry);
    let request = if entry
        .as_ref()
        .is_some_and(|entry| entry.parent == Some(directory))
    {
        match seek_child(client, root, directory, selection, revision).await? {
            SeekResult::Found(request) => Some(request),
            SeekResult::Missing | SeekResult::Moved => {
                return Err("selection changed during pinned lookup".into());
            }
        }
    } else {
        None
    };
    Ok(RefreshProbe { entry, request })
}

pub(super) async fn seek_child(
    client: &Client,
    root: &std::path::Path,
    directory: EntryId,
    selected: EntryId,
    revision: Revision,
) -> Result<SeekResult, FrameError> {
    let result = client
        .query(&QueryRequest {
            root: root.to_path_buf(),
            watermark: Some(revision),
            query: Query::Entry { id: selected },
        })
        .await?;
    let Some(entry) = result
        .entries
        .into_iter()
        .find(|item| item.entry.id == selected)
    else {
        return Ok(SeekResult::Missing);
    };
    if entry.entry.parent != Some(directory) {
        return Ok(SeekResult::Moved);
    }
    let preceding = client
        .directory(&DirectoryRequest {
            root: root.to_path_buf(),
            directory: Some(directory),
            after: None,
            before: Some(selected),
            limit: 1,
            watermark: Some(revision),
        })
        .await?;
    let after = preceding.children.last().map(|item| item.entry.id);
    Ok(SeekResult::Found(DirectoryRequest {
        root: root.to_path_buf(),
        directory: Some(directory),
        after,
        before: None,
        limit: 256,
        watermark: None,
    }))
}

/// Fetch the page containing a search result at the result watermark.
/// Never treat a retry at a newer watermark as proof of identity continuity.
pub(super) async fn prepare_source_jump(
    client: &Client,
    source: &crate::snapshot::Entry,
    entry: &crate::snapshot::Entry,
    revision: Revision,
) -> Result<PagedSnapshot, FrameError> {
    use crate::snapshot::EntryKind;
    if source.object.is_none() || entry.object.is_none() || !entry.path.starts_with(&source.path) {
        return Err("search result has unresolved source identity".into());
    }
    let mut request = if entry.kind == EntryKind::Directory {
        DirectoryRequest {
            root: source.path.clone(),
            directory: Some(entry.id),
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        }
    } else {
        let directory = entry
            .parent
            .ok_or("search result has no parent directory")?;
        match seek_child(client, &source.path, directory, entry.id, revision).await? {
            SeekResult::Found(request) => request,
            SeekResult::Missing | SeekResult::Moved => {
                return Err("search result changed; search again".into());
            }
        }
    };
    request.watermark = Some(revision);
    let frame = fetch(client, request).await?;
    if frame.page.watermark != revision {
        return Err("search result revision changed; search again".into());
    }
    let same = |before: &crate::snapshot::Entry, after: &crate::snapshot::Entry| {
        before.id == after.id
            && before.path == after.path
            && before.kind == after.kind
            && before.object.is_some()
            && before.object == after.object
            && !before
                .created_at
                .zip(after.created_at)
                .is_some_and(|(a, b)| a != b)
    };
    if !same(source, frame.snapshot.root())
        || !frame
            .snapshot
            .entry(entry.id)
            .is_some_and(|current| same(entry, current))
    {
        return Err("search result identity changed; search again".into());
    }
    Ok(frame)
}

/// Resolve a bounded result window, replaying cursor pages when needed.
pub(super) async fn tree_search(
    client: &Client,
    request: &SearchFetch,
    cancelled: &dyn Fn() -> bool,
) -> Result<SearchResult, FrameError> {
    let filters = crate::query::Filters {
        pattern: request.query.pattern,
        ..Default::default()
    };
    let mut query = ScopedSearchRequest {
        root: request.root.clone(),
        browse_id: request.browse,
        watermark: request.revision,
        query: crate::query::Query {
            view: crate::query::View::Search,
            text: request.query.text.clone(),
            scope: None,
            metric: crate::snapshot::ByteMetric::Apparent,
            filters,
        },
        cursor: match &request.position {
            SearchPosition::After(cursor) => Some(cursor.clone()),
            _ => None,
        },
        limit: request.limit,
    };
    // Bound cursor replay as well as retained rows, including a malformed
    // server that cycles through more than one cursor.
    for _ in 0..4096 {
        if cancelled() {
            return Err("tree search cancelled".into());
        }
        let page = client.scoped_search(&query).await?;
        if cancelled() {
            return Err("tree search cancelled".into());
        }
        if page.revision != request.revision {
            return Err("tree search revision changed".into());
        }
        if page.hits.len() > request.limit as usize {
            return Err("tree search page exceeded its limit".into());
        }
        let done = match &request.position {
            SearchPosition::First | SearchPosition::After(_) => true,
            SearchPosition::Before(cursor) => page.next.as_ref() == Some(cursor),
            SearchPosition::Last => page.next.is_none(),
        };
        let mut paths = Vec::new();
        for hit in page.hits {
            let mut ancestry: Vec<_> = hit.ancestry.into_iter().map(|item| item.entry).collect();
            ancestry.reverse();
            paths.push(ancestry);
        }
        if done {
            return Ok(SearchResult {
                revision: page.revision,
                start_cursor: query.cursor,
                next: page.next,
                chains: paths,
            });
        }
        match page.next {
            None => return Err("tree search cursor is no longer reachable".into()),
            Some(next) if query.cursor.as_ref() != Some(&next) => query.cursor = Some(next),
            Some(_) => return Err("tree search repeated its cursor".into()),
        }
    }
    Err("tree search exceeded its page limit".into())
}

/// One directory page and its ancestry, read at the same global watermark.
pub(super) struct PagedSnapshot {
    pub snapshot: Snapshot,
    pub page: DirectoryPage,
    pub ancestors: Vec<IndexedEntry>,
    pub request: DirectoryRequest,
    pub effective_request: DirectoryRequest,
}

#[derive(Clone, Default)]
pub(super) struct PagedView {
    pub frame: Option<Arc<PagedSnapshot>>,
    /// Uncommitted scan data; never used by the committed identity reducer.
    pub preview: Option<(u64, Arc<Snapshot>)>,
    /// Generation of an explicitly requested fresh-root baseline.
    pub fresh_root_generation: Option<u64>,
    /// Last ordered stream revision received; the displayed frame may lag.
    pub observed: Option<Revision>,
    pub transition_revision: Option<Revision>,
    pub transition_epoch: u64,
    pub identity_changes: Vec<super::paged_projection::IdentityChange>,
    /// Exact post-images of interests after ordered application, never a
    /// latest-only lookup. The terminal only consumes these at this revision.
    pub interest_evidence: Option<(Revision, Vec<crate::snapshot::Entry>)>,
    /// The displayed interest generation for which ordered replay caught up.
    pub interest_ready: Option<InterestToken>,
    pub connected: bool,
    /// Sticky epoch prevents a disconnect/reconnect from disappearing when
    /// watch-channel views are coalesced.
    pub connection_epoch: u64,
    pub refreshing: bool,
    pub problem: Option<String>,
    pub refresh_problem: Option<String>,
    pub progress: Option<Progress>,
}

/// A received revision/gap invalidates a fixed-revision cleanup proof before
/// any staged I/O, reducer application, or later PagedView publication.
pub(super) fn fence_received_event(
    gate: &super::paged_proof::PagedProofGate,
    event: &Result<StreamEvent, crate::api::Error>,
) {
    if matches!(
        event,
        Ok(StreamEvent::Ready { .. }
            | StreamEvent::Commit { .. }
            | StreamEvent::CommitPaged { .. }
            | StreamEvent::Resnapshot { .. })
            | Err(_)
    ) {
        gate.begin_transition();
    }
}

fn mark_disconnected(view: &mut PagedView) {
    if view.connected {
        view.connection_epoch = view.connection_epoch.saturating_add(1);
    }
    view.connected = false;
    view.preview = None;
}

fn update_catchup(view: &mut PagedView, observed: Revision, replay_to: Revision, admitted: bool) {
    view.refreshing = !admitted
        || observed.0 < replay_to.0
        || view
            .frame
            .as_ref()
            .is_none_or(|frame| frame.page.watermark != observed);
    RECEIVED_REVISION.record(observed.0, &[]);
    DISPLAY_LAG.record(
        observed.0.saturating_sub(
            view.frame
                .as_ref()
                .map_or(observed.0, |frame| frame.page.watermark.0),
        ),
        &[],
    );
}

pub(super) fn projection_reducer(
    frame: &PagedSnapshot,
) -> io::Result<super::paged_projection::PagedProjection> {
    let mut identities = frame.ancestors.clone();
    if !identities
        .iter()
        .any(|item| item.entry.id == frame.page.directory.entry.id)
    {
        identities.push(frame.page.directory.clone());
    }
    super::paged_projection::PagedProjection::new(
        frame.snapshot.root().path.clone(),
        frame.page.watermark,
        frame.page.directory.entry.id,
        frame.page.children.clone(),
        identities,
    )
}

/// Build a same-page replacement from an already applied revision. Every
/// auxiliary identity comes from the current reducer, never a fresh lookup.
pub(super) fn rebase_same_page(
    frame: &PagedSnapshot,
    current: &super::paged_projection::PagedProjection,
    interest: &InterestSnapshot,
    view: &PagedView,
    observed: Revision,
    fence: &InterestFence,
) -> Option<super::paged_projection::PagedProjection> {
    if frame.page.watermark != observed
        || current.revision() != observed
        || frame.snapshot.root().path != interest.source
        || frame.request != interest.page
        || view.transition_revision.is_some()
        || !view.identity_changes.is_empty()
        || !fence.current(interest.token)
    {
        return None;
    }
    let postimages = if observed == interest.displayed {
        &interest.entries
    } else {
        &view
            .interest_evidence
            .as_ref()
            .filter(|(revision, _)| *revision == observed)?
            .1
    };
    if postimages.len() != interest.entries.len()
        || interest.entries.iter().any(|old| {
            let mut matches = postimages.iter().filter(|entry| entry.id == old.id);
            let Some(entry) = matches.next() else {
                return true;
            };
            matches.next().is_some() || current.identity_entry(old.id) != Some(entry)
        })
    {
        return None;
    }
    let mut candidate = projection_reducer(frame).ok()?;
    candidate
        .replace_identity_interests(observed, postimages.to_vec())
        .ok()?;
    fence.current(interest.token).then_some(candidate)
}

#[expect(
    clippy::too_many_arguments,
    reason = "The rebase is fenced by all live page and interest inputs"
)]
pub(super) fn page_reducer(
    frame: &PagedSnapshot,
    current: &super::paged_projection::PagedProjection,
    interest: &InterestSnapshot,
    view: &PagedView,
    observed: Revision,
    fence: &InterestFence,
    requests: &watch::Receiver<DirectoryRequest>,
    interests: &watch::Receiver<Option<InterestSnapshot>>,
) -> io::Result<(super::paged_projection::PagedProjection, bool)> {
    if let Some(candidate) = rebase_same_page(frame, current, interest, view, observed, fence)
        && !requests.has_changed().unwrap_or(true)
        && !interests.has_changed().unwrap_or(true)
        && *requests.borrow() == interest.page
        && interests.borrow().as_ref() == Some(interest)
        && fence.current(interest.token)
    {
        return Ok((candidate, true));
    }
    projection_reducer(frame).map(|candidate| (candidate, false))
}

fn remember_baseline(baselines: &mut VecDeque<Arc<PagedSnapshot>>, frame: Arc<PagedSnapshot>) {
    baselines.retain(|old| {
        old.page.watermark != frame.page.watermark
            || old.snapshot.root().path != frame.snapshot.root().path
            || old.request != frame.request
    });
    baselines.push_back(frame);
    while baselines.len() > 16 {
        baselines.pop_front();
    }
}

/// Accept an offered host-held frame only for the exact captured source,
/// request and watermark. A failed offer is never substituted with latest data.
pub(super) fn retain_offered_baseline(
    baselines: &mut VecDeque<Arc<PagedSnapshot>>,
    offered: Option<Arc<PagedSnapshot>>,
    interest: &InterestSnapshot,
) -> bool {
    let Some(frame) = offered else {
        return false;
    };
    if frame.snapshot.root().path != interest.source
        || frame.page.watermark != interest.displayed
        || frame.request != interest.page
        || projection_reducer(&frame).is_err()
    {
        return false;
    }
    remember_baseline(baselines, frame);
    true
}

pub(super) struct PagedFeed {
    pub view: watch::Receiver<PagedView>,
    follow_previews: bool,
    pub(super) proof_gate: Arc<super::paged_proof::PagedProofGate>,
    request: watch::Sender<DirectoryRequest>,
    fresh_root_generation: Arc<AtomicU64>,
    fresh_root_lock: Arc<Mutex<()>>,
    identity_ack: watch::Sender<Option<(Revision, u64)>>,
    interest: watch::Sender<Option<InterestSnapshot>>,
    baseline_offer: watch::Sender<Option<Arc<PagedSnapshot>>>,
    fence: InterestFence,
    stages: StageReceiver,
    stop: Option<watch::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
    #[cfg(test)]
    test_updates: watch::Sender<PagedView>,
}

#[cfg(test)]
pub(super) struct TestTerminal {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

#[cfg(test)]
impl Drop for TestTerminal {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl PagedFeed {
    /// Simulate the terminal acknowledgement loop for older feed-only tests.
    /// Tests of the ordering contract use explicit approvals instead.
    #[cfg(test)]
    pub fn drive_test_terminal(&mut self) -> TestTerminal {
        let (_, replacement) = stage_channel();
        let mut stages = std::mem::replace(&mut self.stages, replacement);
        let interest = self.interest.clone();
        let fence = self.fence.clone();
        let view = self.view.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::spawn(move || {
            while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                let unresolved = view
                    .borrow()
                    .identity_changes
                    .iter()
                    .any(|change| change.unresolved);
                if unresolved {
                    let active = interest.borrow().is_some();
                    if active && fence.advance().is_some() {
                        interest.send_replace(None);
                    }
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let frame = { view.borrow().frame.clone() };
                if let Some(frame) = frame {
                    let source = frame.snapshot.root().path.clone();
                    let displayed = frame.page.watermark;
                    let page = frame.request.clone();
                    let changed = {
                        let old = interest.borrow();
                        old.as_ref().is_none_or(|old| {
                            old.source != source || old.displayed != displayed || old.page != page
                        })
                    };
                    if changed && let Some(token) = fence.advance() {
                        interest.send_replace(Some(InterestSnapshot {
                            source,
                            displayed,
                            page,
                            token,
                            entries: Vec::new(),
                            unresolved_marks: 0,
                            unresolved_quarantined: true,
                        }));
                    }
                }
                let snapshot = { interest.borrow().clone() };
                if let Some(snapshot) = snapshot.as_ref() {
                    stages.resolve_next(snapshot, &fence);
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        TestTerminal {
            stop,
            thread: Some(thread),
        }
    }
    #[cfg(test)]
    pub(super) fn fixture(
        request: DirectoryRequest,
    ) -> (
        Self,
        watch::Receiver<DirectoryRequest>,
        watch::Sender<PagedView>,
    ) {
        let (request, requests) = watch::channel(request);
        let (identity_ack, _) = watch::channel(None);
        let (interest, _) = watch::channel(None);
        let (baseline_offer, _) = watch::channel(None);
        let (_, stages) = stage_channel();
        let (updates, view) = watch::channel(PagedView::default());
        (
            Self {
                view,
                follow_previews: false,
                proof_gate: Arc::new(super::paged_proof::PagedProofGate::default()),
                request,
                fresh_root_generation: Arc::new(AtomicU64::new(0)),
                fresh_root_lock: Arc::new(Mutex::new(())),
                identity_ack,
                interest,
                baseline_offer,
                fence: InterestFence::default(),
                stages,
                stop: None,
                worker: None,
                test_updates: updates.clone(),
            },
            requests,
            updates,
        )
    }

    #[cfg(test)]
    pub fn start(
        client: Client,
        request: DirectoryRequest,
        interval: Duration,
    ) -> io::Result<Self> {
        Self::start_with_canonical(client, request, None, interval)
    }

    #[cfg(test)]
    pub fn start_with_canonical(
        client: Client,
        request: DirectoryRequest,
        canonical: Option<PathBuf>,
        interval: Duration,
    ) -> io::Result<Self> {
        Self::start_mode(client, request, canonical, interval, true, true, None)
    }

    pub fn start_read_only(
        client: Client,
        request: DirectoryRequest,
        canonical: Option<PathBuf>,
        interval: Duration,
    ) -> io::Result<Self> {
        Self::start_mode(client, request, canonical, interval, false, false, None)
    }

    /// Admit a first scan when a live server root has no committed page.
    pub fn start_live(
        client: Client,
        request: DirectoryRequest,
        canonical: Option<PathBuf>,
        interval: Duration,
    ) -> io::Result<Self> {
        Self::start_mode(client, request, canonical, interval, true, true, None)
    }

    /// Follow scans already in progress without requesting another refresh.
    pub fn start_observing(
        client: Client,
        request: DirectoryRequest,
        canonical: Option<PathBuf>,
        interval: Duration,
    ) -> io::Result<Self> {
        Self::start_mode(client, request, canonical, interval, false, true, None)
    }

    pub fn follows_previews(&self) -> bool {
        self.follow_previews
    }

    pub fn start_read_only_pinned(
        client: Client,
        request: DirectoryRequest,
        canonical: Option<PathBuf>,
        interval: Duration,
        expected: Revision,
    ) -> io::Result<Self> {
        Self::start_mode(
            client,
            request,
            canonical,
            interval,
            false,
            false,
            Some(expected),
        )
    }

    fn start_mode(
        client: Client,
        request: DirectoryRequest,
        canonical: Option<PathBuf>,
        interval: Duration,
        request_refresh: bool,
        follow_previews: bool,
        expected_initial: Option<Revision>,
    ) -> io::Result<Self> {
        let interval = crate::flow::presentation_batch_interval(interval);
        let (request, requests) = watch::channel(request);
        let fresh_root_generation = Arc::new(AtomicU64::new(0));
        let worker_generation = Arc::clone(&fresh_root_generation);
        let fresh_root_lock = Arc::new(Mutex::new(()));
        let worker_root_lock = Arc::clone(&fresh_root_lock);
        let (identity_ack, acknowledgements) = watch::channel(None);
        let (interest, interests) = watch::channel(None);
        let (baseline_offer, baseline_offers) = watch::channel(None);
        let fence = InterestFence::default();
        let worker_fence = fence.clone();
        let (stage_sender, stages) = stage_channel();
        let (updates, view) = watch::channel(PagedView::default());
        let proof_gate = Arc::new(super::paged_proof::PagedProofGate::default());
        let worker_gate = Arc::clone(&proof_gate);
        #[cfg(test)]
        let test_updates = updates.clone();
        let (stop, mut stopped) = watch::channel(());
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let parent = telemetry::Context::current();
        let worker = thread::Builder::new()
            .name("zdirstat-paged-live".into())
            .spawn(move || {
                struct InvalidateOnExit(Arc<super::paged_proof::PagedProofGate>);
                impl Drop for InvalidateOnExit {
                    fn drop(&mut self) { self.0.invalidate(); }
                }
                let _exit = InvalidateOnExit(Arc::clone(&worker_gate));
                let operation = telemetry::operation_with_parent("tui.live.follow", &parent);
                runtime.block_on(
                    async {
                        tokio::select! {
                            _ = stopped.changed() => {}
                            _ = follow(client, requests, acknowledgements, interests, baseline_offers, worker_fence, stage_sender, updates, &worker_gate, canonical, interval, request_refresh, follow_previews, worker_generation, worker_root_lock, expected_initial) => {}
                        }
                    }
                    .with_context(operation.context().clone()),
                );
                operation.finish(telemetry::Outcome::Success);
            })?;
        Ok(Self {
            view,
            follow_previews,
            proof_gate,
            request,
            fresh_root_generation,
            fresh_root_lock,
            identity_ack,
            interest,
            baseline_offer,
            fence,
            stages,
            stop: Some(stop),
            worker: Some(worker),
            #[cfg(test)]
            test_updates,
        })
    }

    #[cfg(test)]
    pub(super) fn test_updates(&self) -> watch::Sender<PagedView> {
        self.test_updates.clone()
    }

    pub fn navigate(&self, request: DirectoryRequest) {
        self.proof_gate.invalidate_if_armed();
        self.request.send_replace(request);
    }

    /// Drop unverified directory and page cursors after an irrecoverable gap.
    pub fn reset_to_root(&self) -> DirectoryRequest {
        self.proof_gate.invalidate_if_armed();
        let mut request = self.request.borrow().clone();
        request.directory = None;
        request.after = None;
        request.before = None;
        request.watermark = None;
        self.request.send_replace(request.clone());
        request
    }

    /// Request a new root baseline after the host has quarantined every old
    /// identity. Only a frame carrying the returned generation is eligible.
    pub fn fresh_root_after_quarantine(&self) -> Option<(DirectoryRequest, u64)> {
        self.fresh_root_after_quarantine_inner(|| {})
    }

    fn fresh_root_after_quarantine_inner(
        &self,
        after_increment: impl FnOnce(),
    ) -> Option<(DirectoryRequest, u64)> {
        let _guard = self
            .fresh_root_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let old = self
            .fresh_root_generation
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                value.checked_add(1)
            })
            .ok()?;
        let generation = old + 1;
        after_increment();
        Some((self.reset_to_root(), generation))
    }

    #[cfg(test)]
    pub(super) fn fresh_root_with_test_hook(
        &self,
        after_increment: impl FnOnce(),
    ) -> Option<(DirectoryRequest, u64)> {
        self.fresh_root_after_quarantine_inner(after_increment)
    }

    pub fn refresh(&self) {
        self.proof_gate.invalidate_if_armed();
        self.request.send_modify(|_| {});
    }

    pub fn acknowledge_identities(&self, revision: Revision, epoch: u64) {
        self.identity_ack.send_replace(Some((revision, epoch)));
    }

    /// Publish exactly what the terminal currently displays. Changing any
    /// interest immediately cancels an older worker proposal.
    pub fn update_interest(
        &self,
        source: PathBuf,
        displayed: Revision,
        page: DirectoryRequest,
        entries: Vec<crate::snapshot::Entry>,
        unresolved_marks: usize,
        unresolved_quarantined: bool,
    ) -> bool {
        if self.interest.borrow().as_ref().is_some_and(|old| {
            old.source == source
                && old.displayed == displayed
                && old.page == page
                && old.entries == entries
                && old.unresolved_marks == unresolved_marks
                && old.unresolved_quarantined == unresolved_quarantined
        }) {
            return true;
        }
        self.proof_gate.invalidate_if_armed();
        let Some(token) = self.fence.advance() else {
            return false;
        };
        self.interest.send_replace(Some(InterestSnapshot {
            source,
            displayed,
            page,
            token,
            entries,
            unresolved_marks,
            unresolved_quarantined,
        }));
        true
    }

    /// Offer the exact host-retained page and its captured interests together.
    /// The worker validates the baseline and otherwise enters unresolved recovery.
    pub fn offer_saved_baseline(
        &self,
        frame: Arc<PagedSnapshot>,
        entries: Vec<crate::snapshot::Entry>,
        unresolved_marks: usize,
        unresolved_quarantined: bool,
    ) -> Option<InterestToken> {
        self.proof_gate.invalidate_if_armed();
        let token = self.fence.advance()?;
        let source = frame.snapshot.root().path.clone();
        let displayed = frame.page.watermark;
        let page = frame.request.clone();
        self.baseline_offer.send_replace(Some(frame));
        self.interest.send_replace(Some(InterestSnapshot {
            source,
            displayed,
            page,
            token,
            entries,
            unresolved_marks,
            unresolved_quarantined,
        }));
        Some(token)
    }

    pub fn poll_stage(&mut self) -> bool {
        self.interest
            .borrow()
            .as_ref()
            .is_some_and(|snapshot| self.stages.resolve_next(snapshot, &self.fence))
    }
    pub fn interest_ready(&self, view: &PagedView) -> bool {
        self.interest.borrow().as_ref().is_some_and(|interest| {
            view.interest_ready == Some(interest.token) && self.fence.current(interest.token)
        })
    }
    pub(super) fn proof_interest(&self) -> Option<(InterestSnapshot, InterestFence)> {
        let interest = self.interest.borrow().clone()?;
        self.fence
            .current(interest.token)
            .then(|| (interest, self.fence.clone()))
    }
    pub fn invalidate_interest(&self) {
        self.proof_gate.invalidate_if_armed();
        if self.fence.advance().is_some() {
            self.interest.send_replace(None);
        }
    }
    #[cfg(test)]
    pub fn interest_token(&self) -> Option<InterestToken> {
        self.interest
            .borrow()
            .as_ref()
            .map(|interest| interest.token)
    }
    #[cfg(test)]
    pub fn stage_pending(&self) -> bool {
        self.stages.pending()
    }

    #[cfg(test)]
    pub(super) fn acknowledged_identities(&self) -> Option<(Revision, u64)> {
        *self.identity_ack.borrow()
    }
}

impl Drop for PagedFeed {
    fn drop(&mut self) {
        self.proof_gate.invalidate();
        drop(self.stop.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

async fn unresolved_barrier(
    view: &mut PagedView,
    reducer: &mut super::paged_projection::PagedProjection,
    observed: Revision,
    updates: &watch::Sender<PagedView>,
    proof_gate: &super::paged_proof::PagedProofGate,
    acknowledgements: &mut watch::Receiver<Option<(Revision, u64)>>,
) -> bool {
    mark_disconnected(view);
    view.refreshing = true;
    view.interest_ready = None;
    view.problem =
        Some("Index history requires resnapshot; retained identities are unresolved".into());
    reducer.invalidate_all();
    for change in reducer.identity_changes() {
        if let Some(existing) = view
            .identity_changes
            .iter_mut()
            .find(|old| old.id == change.id)
        {
            existing.disappeared |= change.disappeared;
            existing.replaced |= change.replaced;
            existing.moved |= change.moved;
            existing.unresolved |= change.unresolved;
        } else {
            view.identity_changes.push(change);
        }
    }
    view.transition_revision = Some(observed);
    view.transition_epoch = view.transition_epoch.wrapping_add(1);
    proof_gate.publish(updates, view.clone());
    loop {
        if acknowledgements.changed().await.is_err() {
            return false;
        }
        if *acknowledgements.borrow_and_update() == Some((observed, view.transition_epoch)) {
            break;
        }
    }
    view.identity_changes.clear();
    view.transition_revision = None;
    true
}

#[expect(
    clippy::too_many_arguments,
    reason = "Paged worker owns independent request, approval, and shutdown channels"
)]
pub(super) async fn follow(
    client: Client,
    mut requests: watch::Receiver<DirectoryRequest>,
    mut acknowledgements: watch::Receiver<Option<(Revision, u64)>>,
    mut interests: watch::Receiver<Option<InterestSnapshot>>,
    baseline_offers: watch::Receiver<Option<Arc<PagedSnapshot>>>,
    fence: InterestFence,
    stages: StageSender,
    updates: watch::Sender<PagedView>,
    proof_gate: &Arc<super::paged_proof::PagedProofGate>,
    canonical: Option<PathBuf>,
    interval: Duration,
    request_refresh: bool,
    follow_previews: bool,
    fresh_root_generation: Arc<AtomicU64>,
    fresh_root_lock: Arc<Mutex<()>>,
    mut expected_initial: Option<Revision>,
) {
    let mut view = PagedView::default();
    let mut next_load = time::Instant::now();
    let mut canonical_alias = None::<(PathBuf, PathBuf)>;
    let mut admitted_root = None::<PathBuf>;
    let mut retained = None::<(
        super::paged_projection::PagedProjection,
        Revision,
        PathBuf,
        DirectoryRequest,
    )>;
    let mut baselines = VecDeque::<Arc<PagedSnapshot>>::new();
    let mut reducer_interest = None::<InterestSnapshot>;
    let mut replay_failures = 0u8;
    let mut accepted_generation = 0;
    'reconnect: loop {
        let (generation, mut request) = {
            let _guard = fresh_root_lock
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (
                fresh_root_generation.load(Ordering::SeqCst),
                requests.borrow_and_update().clone(),
            )
        };
        if generation != accepted_generation {
            retained = None;
            baselines.clear();
            reducer_interest = None;
            view.identity_changes.clear();
            view.transition_revision = None;
            accepted_generation = generation;
        }
        #[cfg(test)]
        proof_gate.set_test_phase(1);
        if let Some((alias, resolved)) = &canonical_alias
            && request.root == *alias
        {
            request.root = resolved.clone();
        }
        request.watermark = None;
        let admission_root = canonical.as_ref().unwrap_or(&request.root).clone();
        view.refreshing = true;
        proof_gate.publish(&updates, view.clone());
        let saved = retained.take();
        #[cfg(test)]
        if saved.is_none() {
            proof_gate.set_test_phase(2);
        }
        let result = if saved.is_none() {
            Some(tokio::select! {
                changed = requests.changed() => {
                    if changed.is_err() { return; }
                    continue;
                }
                result = async {
                    time::sleep_until(next_load).await;
                    match fetch_for_feed(&client, request.clone(), proof_gate).await {
                        Err(error) if request.directory.is_none()
                            && error.downcast_ref::<crate::api::Error>().is_some_and(|error| matches!(error, crate::api::Error::Response { status, code, .. } if *status == 404 || code == "invalid_request"))
                            && canonical.as_ref().is_some_and(|path| path != &request.root) => {
                                let mut fallback = request.clone();
                                fallback.root = canonical.clone().unwrap();
                                fetch_for_feed(&client, fallback, proof_gate).await.map(|frame| (frame, Some((request.root.clone(), canonical.clone().unwrap()))))
                            }
                        result => result.map(|frame| (frame, None)),
                    }
                } => result,
            })
        } else {
            None
        };
        let frame = match result {
            None => None,
            Some(Ok((frame, alias))) => {
                if expected_initial.is_some_and(|expected| frame.page.watermark != expected) {
                    view.problem = Some(
                        "The index changed after the refresh; retry the refreshed view".into(),
                    );
                    mark_disconnected(&mut view);
                    proof_gate.publish(&updates, view.clone());
                    return;
                }
                if fresh_root_generation.load(Ordering::SeqCst) != generation
                    || requests.has_changed().unwrap_or(true)
                {
                    retained = None;
                    baselines.clear();
                    continue 'reconnect;
                }
                expected_initial = None;
                if alias.is_some() {
                    canonical_alias = alias;
                }
                Some(Arc::new(frame))
            }
            Some(Err(error)) => {
                // A configured root with no committed first page needs an
                // initial scan before the normal follow loop can subscribe.
                let mut page_problem = error.to_string();
                let first_scan = error.downcast_ref::<crate::api::Error>().is_some_and(|error| {
                    matches!(error, crate::api::Error::Response { status, code, .. } if *status == 404 || code == "first_scan")
                });
                if first_scan && request_refresh && admitted_root.as_ref() != Some(&admission_root)
                {
                    let result = tokio::select! {
                        changed = requests.changed() => {
                            if changed.is_err() { return; }
                            continue 'reconnect;
                        }
                        result = client.refresh(&admission_root) => result,
                    };
                    match result {
                        Ok(
                            RefreshReply::Queued
                            | RefreshReply::AlreadyPending
                            | RefreshReply::Fresh,
                        ) => {
                            admitted_root = Some(admission_root.clone());
                            view.refresh_problem = None;
                        }
                        Ok(RefreshReply::Busy) => {}
                        Err(error) => {
                            page_problem = format!("Could not request the first scan: {error}");
                            view.refresh_problem = Some(error.to_string());
                        }
                    }
                }
                mark_disconnected(&mut view);
                view.problem = Some(page_problem);
                proof_gate.publish(&updates, view.clone());
                tokio::select! {
                    changed = requests.changed() => if changed.is_err() { return; },
                    _ = time::sleep(Duration::from_millis(500)) => {}
                }
                continue;
            }
        };
        let (mut reducer, mut revision, mut refresh_root, mut baseline_request) =
            if let Some(saved) = saved {
                saved
            } else {
                let frame = frame.expect("initial frame");
                let revision = frame.page.watermark;
                let refresh_root = frame.snapshot.root().path.clone();
                let reducer = match projection_reducer(&frame) {
                    Ok(reducer) => reducer,
                    Err(error) => {
                        view.problem = Some(format!(
                            "Could not initialize paged revision state: {error}"
                        ));
                        mark_disconnected(&mut view);
                        proof_gate.publish(&updates, view.clone());
                        time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                };
                let baseline_request = frame.request.clone();
                remember_baseline(&mut baselines, frame.clone());
                view.frame = Some(frame);
                view.fresh_root_generation =
                    (generation != 0 && request.directory.is_none()).then_some(generation);
                view.observed = Some(revision);
                mark_disconnected(&mut view);
                view.refreshing = true;
                view.problem = None;
                proof_gate.publish(&updates, view.clone());
                next_load = time::Instant::now() + interval;
                (reducer, revision, refresh_root, baseline_request)
            };
        // The terminal is the authority on what is actually displayed. Do not
        // consume a revision until it has supplied identity evidence for that
        // frame. In particular, a newer worker page cannot supply evidence for
        // an older cursor.
        #[cfg(test)]
        proof_gate.set_test_phase(3);
        let interest = loop {
            let current = interests.borrow_and_update().clone();
            if let Some(ref current) = current
                && fence.current(current.token)
            {
                retain_offered_baseline(&mut baselines, baseline_offers.borrow().clone(), current);
            }
            if let Some(current) = current
                && fence.current(current.token)
                && (current.unresolved_marks == 0 || current.unresolved_quarantined)
            {
                if !baselines.iter().any(|frame| {
                    current.source == frame.snapshot.root().path
                        && current.displayed == frame.page.watermark
                        && current.page == frame.request
                }) {
                    #[cfg(test)]
                    proof_gate.set_test_phase(9);
                    if !unresolved_barrier(
                        &mut view,
                        &mut reducer,
                        revision,
                        &updates,
                        proof_gate,
                        &mut acknowledgements,
                    )
                    .await
                    {
                        return;
                    }
                    baselines.clear();
                    reducer_interest = None;
                    continue 'reconnect;
                }
                break current;
            }
            tokio::select! {
                changed = interests.changed() => if changed.is_err() { return; },
                changed = requests.changed() => {
                    if changed.is_err() { return; }
                    if fresh_root_generation.load(Ordering::SeqCst) != generation {
                        baselines.clear();
                        retained = None;
                        reducer_interest = None;
                        view.identity_changes.clear();
                        view.transition_revision = None;
                        continue 'reconnect;
                    }
                },
            }
        };
        #[cfg(test)]
        proof_gate.set_test_phase(4);
        if reducer_interest.as_ref() != Some(&interest) {
            view.interest_ready = None;
            proof_gate.publish(&updates, view.clone());
            let frame = baselines
                .iter()
                .find(|frame| {
                    interest.source == frame.snapshot.root().path
                        && interest.displayed == frame.page.watermark
                        && interest.page == frame.request
                })
                .expect("matched baseline");
            reducer = match projection_reducer(frame) {
                Ok(next) => next,
                Err(error) => {
                    view.problem = Some(format!("Cannot replay displayed identities: {error}"));
                    mark_disconnected(&mut view);
                    proof_gate.publish(&updates, view.clone());
                    if interests.changed().await.is_err() {
                        return;
                    }
                    continue;
                }
            };
            revision = interest.displayed;
            refresh_root = interest.source.clone();
            baseline_request = interest.page.clone();
        }
        if reducer_interest.as_ref() != Some(&interest)
            && let Err(error) =
                reducer.replace_identity_interests(revision, interest.entries.clone())
        {
            view.problem = Some(format!("Cannot track displayed identities: {error}"));
            mark_disconnected(&mut view);
            proof_gate.publish(&updates, view.clone());
            retained = Some((reducer, revision, refresh_root, baseline_request));
            if interests.changed().await.is_err() {
                return;
            }
            continue;
        }
        reducer_interest = Some(interest.clone());
        #[cfg(test)]
        proof_gate.set_test_phase(5);
        let subscription = if follow_previews {
            client.subscribe_preview_semantic(revision).await
        } else {
            client.subscribe_semantic(revision).await
        };
        let mut stream = match subscription {
            Ok(stream) => stream,
            Err(error) => {
                mark_disconnected(&mut view);
                view.problem = Some(error.to_string());
                proof_gate.publish(&updates, view.clone());
                retained = Some((reducer, revision, refresh_root, baseline_request));
                time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        let mut observed = revision;
        let mut replay_to = revision;
        let refresh_client = client.clone();
        let refresh_target = refresh_root.clone();
        let refresh = async move {
            loop {
                match refresh_client.refresh(&refresh_target).await? {
                    RefreshReply::Busy => time::sleep(Duration::from_millis(500)).await,
                    _ => return Ok::<(), crate::api::Error>(()),
                }
            }
        };
        tokio::pin!(refresh);
        let mut admitted = !request_refresh || admitted_root.as_ref() == Some(&refresh_root);
        let mut dirty = view.frame.as_ref().is_none_or(|frame| {
            frame.request != resolved_request(&requests, canonical_alias.as_ref())
                || frame.page.watermark.0 < revision.0
        });
        let mut resnapshot_required = false;
        let mut loading = None::<tokio::task::JoinHandle<Result<PagedSnapshot, FrameError>>>;
        let mut future_frame = None::<PagedSnapshot>;
        let mut reconnect_after_frame = false;
        let mut restart_after_frame = false;
        let mut replay_interests = false;
        let mut preview_latest = None::<PreviewKey>;
        let mut preview_generation_seen = None::<u64>;
        let mut preview_closed = None::<u64>;
        let mut preview_template = None::<crate::api::PreviewDirectoryRequest>;
        let mut preview_pending = None::<crate::api::PreviewDirectoryRequest>;
        let mut preview_task = None::<
            tokio::task::JoinHandle<(
                crate::api::PreviewDirectoryRequest,
                PathBuf,
                Result<Option<crate::api::PreviewDirectoryPage>, crate::api::Error>,
            )>,
        >;
        let mut preview_next = time::Instant::now();
        loop {
            #[cfg(test)]
            proof_gate.set_test_phase(if loading.is_some() { 8 } else { 6 });
            let event = tokio::select! {
                _ = time::sleep_until(preview_next), if preview_pending.is_some() && preview_task.is_none() && !dirty => {
                    let request = preview_pending.take().expect("pending preview");
                    let Some(scope) = view.frame.as_ref().and_then(|frame| crate::query::scope_in_root(&frame.page.directory.entry.path, &request.root)) else {
                        view.preview = None;
                        view.refresh_problem = Some("Scan preview scope is unavailable".into());
                        proof_gate.publish(&updates, view.clone());
                        continue;
                    };
                    let client = client.clone();
                    #[cfg(test)]
                    let fetch_gate = Arc::clone(proof_gate);
                    preview_task = Some(tokio::spawn(async move {
                        let (request, result) = crate::api::bounded_preview_page(&client, request, Some(&scope)).await;
                        #[cfg(test)]
                        fetch_gate.wait_preview_for_test(request.revision).await;
                        (request, scope, result)
                    }));
                    preview_next = time::Instant::now() + interval;
                    continue;
                }
                result = async {
                    match &mut preview_task {
                        Some(task) => Some(task.await),
                        None => std::future::pending().await,
                    }
                } => {
                    preview_task = None;
                    if let Some(Ok((request, scope, result))) = result
                        && preview_result_eligible(preview_latest, (request.generation, observed, request.epoch, request.revision))
                        && !dirty
                        && !requests.has_changed().unwrap_or(true)
                        && !interests.has_changed().unwrap_or(true)
                        && view.frame.as_ref().is_some_and(|frame| crate::query::scope_in_root(&frame.page.directory.entry.path, &request.root).as_ref() == Some(&scope))
                    {
                        // An older in-flight request may finish after a newer
                        // frame arrived. Its successful page is still useful,
                        // but its failure says nothing about the newest page.
                        let latest_result = preview_latest == Some((request.generation, observed, request.epoch, request.revision));
                        if !latest_result && !matches!(&result, Ok(Some(_))) {
                            continue;
                        }
                        match result {
                            Ok(Some(page)) if crate::api::valid_preview_batch(&request, &page)
                                && page.page.directory.entry.path == scope => {
                                let directory = page.page.directory.entry.id;
                                if let Ok(snapshot) = super::local_scan::provisional_page_snapshot(page)
                                    && let Some(snapshot) = snapshot.subtree(directory)
                                {
                                    view.preview = Some((request.generation, Arc::new(snapshot)));
                                    view.refresh_problem = None;
                                    proof_gate.publish(&updates, view.clone());
                                } else {
                                    preview_closed = Some(request.generation);
                                    preview_latest = None;
                                    preview_template = None;
                                    preview_pending = None;
                                    view.preview = None;
                                    view.refresh_problem = Some("Invalid scan preview page".into());
                                    proof_gate.publish(&updates, view.clone());
                                }
                            }
                            Ok(None) => {
                                view.preview = None;
                                preview_pending = preview_template.clone();
                                preview_next = preview_next.max(time::Instant::now() + Duration::from_millis(500));
                                proof_gate.publish(&updates, view.clone());
                            }
                            Err(error) if super::live::retry_preview_page(&error) => {
                                if preview_pending.is_none() {
                                    preview_pending = Some(request);
                                    preview_next = preview_next.max(time::Instant::now() + Duration::from_millis(500));
                                }
                                view.refresh_problem = Some(format!("Scan preview unavailable: {error}"));
                                proof_gate.publish(&updates, view.clone());
                            }
                            _ => {
                                preview_closed = Some(request.generation);
                                preview_latest = None;
                                preview_template = None;
                                preview_pending = None;
                                view.preview = None;
                                view.refresh_problem = Some("Scan preview unavailable or invalid".into());
                                proof_gate.publish(&updates, view.clone());
                            }
                        }
                    }
                    continue;
                }
                changed = interests.changed() => {
                    if changed.is_err() { return; }
                    replay_interests = true;
                    break;
                }
                changed = acknowledgements.changed() => {
                    if changed.is_err() { return; }
                    let acknowledged = *acknowledgements.borrow_and_update();
                    if acknowledged == view.transition_revision.map(|revision| (revision, view.transition_epoch)) {
                        view.identity_changes.clear();
                        if let Some((revision, _)) = acknowledged { reducer.acknowledge_identity_changes_at(revision); }
                        view.transition_revision = None;
                        if let Some(frame) = future_frame.take() {
                            if requests.has_changed().unwrap_or(true)
                                || frame.request
                                    != resolved_request(&requests, canonical_alias.as_ref())
                            {
                                dirty = true;
                            } else if frame.page.watermark == observed {
                                match page_reducer(&frame, &reducer, &interest, &view, observed, &fence, &requests, &interests) {
                                    Ok((next, preserved)) => { let root = frame.snapshot.root().path.clone(); reconnect_after_frame = root != refresh_root; refresh_root = root; reducer = next; reducer_interest = preserved.then(|| interest.clone()); baseline_request = frame.request.clone(); let frame = Arc::new(frame); remember_baseline(&mut baselines, frame.clone()); view.frame = Some(frame); view.fresh_root_generation = None; dirty = false; restart_after_frame = !preserved; }
                                    Err(error) => { view.problem = Some(error.to_string()); dirty = true; }
                                }
                            } else if frame.page.watermark.0 > observed.0 {
                                future_frame = Some(frame);
                            } else { dirty = true; }
                        }
                        update_catchup(&mut view, observed, replay_to, admitted);
                        proof_gate.publish(&updates, view.clone());
                        if restart_after_frame { if reconnect_after_frame { admitted_root = None; } break; }
                    }
                    continue;
                }
                result = &mut refresh, if !admitted => {
                    admitted = true;
                    if result.is_ok() { admitted_root = Some(refresh_root.clone()); }
                    view.refresh_problem = result.err().map(|error| error.to_string());
                    update_catchup(&mut view, observed, replay_to, admitted);
                    proof_gate.publish(&updates, view.clone());
                    continue;
                }
                changed = requests.changed() => {
                    if changed.is_err() { return; }
                    if let Some(task) = loading.take() { task.abort(); }
                    if let Some(task) = preview_task.take() { task.abort(); }
                    preview_pending = preview_template.clone();
                    view.preview = None;
                    proof_gate.publish(&updates, view.clone());
                    if fresh_root_generation.load(Ordering::SeqCst) != generation {
                        break;
                    }
                    future_frame = None;
                    dirty = true;
                    next_load = time::Instant::now();
                    continue;
                }
                _ = time::sleep_until(next_load), if dirty && loading.is_none() && future_frame.is_none() => {
                    let request = resolved_request(&requests, canonical_alias.as_ref());
                    let client = client.clone();
                    let context = telemetry::Context::current();
                    let fetch_gate = Arc::clone(proof_gate);
                    loading = Some(tokio::spawn(async move { fetch_for_feed(&client, request, &fetch_gate).with_context(context).await }));
                    continue;
                }
                result = async {
                    match &mut loading {
                        Some(task) => Some(task.await),
                        None => std::future::pending().await,
                    }
                } => {
                    loading = None;
                    // A newer navigation always wins over an in-flight result.
                    if requests.has_changed().unwrap_or(true) {
                        dirty = true;
                        continue;
                    }
                    match result.expect("a loading task produced the result") {
                        Ok(Ok(frame)) => {
                            if frame.request != resolved_request(&requests, canonical_alias.as_ref())
                            {
                                dirty = true;
                                continue;
                            }
                            if acknowledgements.has_changed().unwrap_or(false) {
                                let acknowledged = *acknowledgements.borrow_and_update();
                                if acknowledged
                                    == view
                                        .transition_revision
                                        .map(|revision| (revision, view.transition_epoch))
                                {
                                    view.identity_changes.clear();
                                    if let Some((revision, _)) = acknowledged {
                                        reducer.acknowledge_identity_changes_at(revision);
                                    }
                                    view.transition_revision = None;
                                }
                            }
                            let displayed = frame.page.watermark;
                            view.problem = None;
                            if displayed == observed && view.identity_changes.is_empty() {
                                match page_reducer(&frame, &reducer, &interest, &view, observed, &fence, &requests, &interests) {
                                    Ok((next, preserved)) => { let root = frame.snapshot.root().path.clone(); reconnect_after_frame = root != refresh_root; refresh_root = root; reducer = next; reducer_interest = preserved.then(|| interest.clone()); baseline_request = frame.request.clone(); let frame = Arc::new(frame); remember_baseline(&mut baselines, frame.clone()); view.frame = Some(frame); view.fresh_root_generation = None; dirty = false; restart_after_frame = !preserved; }
                                    Err(error) => { view.problem = Some(error.to_string()); dirty = true; }
                                }
                            } else if displayed == observed {
                                future_frame = Some(frame);
                                dirty = true;
                            } else if displayed.0 > observed.0 {
                                // Never display a revision before its stream batch has
                                // been processed. Keep the old frame while catching up.
                                future_frame = Some(frame);
                                dirty = true;
                            } else {
                                // A stale fetch cannot replace a newer applied view.
                                dirty = true;
                            }
                            update_catchup(&mut view, observed, replay_to, admitted);
                            next_load = time::Instant::now() + interval;
                        }
                        Ok(Err(error)) => {
                            view.refreshing = true;
                            view.problem = Some(error.to_string());
                            next_load = time::Instant::now() + Duration::from_millis(500);
                        }
                        Err(error) => {
                            view.refreshing = true;
                            view.problem = Some(error.to_string());
                            next_load = time::Instant::now() + Duration::from_millis(500);
                        }
                    }
                    proof_gate.publish(&updates, view.clone());
                    if restart_after_frame { if reconnect_after_frame { admitted_root = None; } break; }
                    continue;
                }
                event = stream.recv_deferred() => {
                    fence_received_event(proof_gate, &event);
                    event
                },
            };
            match event {
                Ok(StreamEvent::Ready { watermark }) => {
                    view.connected = true;
                    replay_to = watermark;
                    view.interest_ready = (observed.0 >= watermark.0).then_some(interest.token);
                    update_catchup(&mut view, observed, replay_to, admitted);
                    view.problem = None;
                    proof_gate.publish(&updates, view.clone());
                }
                Ok(StreamEvent::Progress { roots }) => {
                    view.progress = roots.into_iter().find(|progress| {
                        dunce::simplified(&progress.root) == dunce::simplified(&refresh_root)
                    });
                    if view.progress.as_ref().is_some_and(|progress| {
                        progress.phase == crate::api::RefreshPhase::Complete
                    }) {
                        preview_latest = None;
                        preview_template = None;
                        preview_pending = None;
                        if let Some(task) = preview_task.take() {
                            task.abort();
                        }
                        view.preview = None;
                        preview_closed = preview_generation_seen;
                    }
                    proof_gate.publish(&updates, view.clone());
                }
                Ok(StreamEvent::Preview {
                    generation: preview_generation,
                    instance,
                    base,
                    root,
                    paged,
                    snapshot: _,
                    problem,
                }) => {
                    if dunce::simplified(&root) != dunce::simplified(&refresh_root)
                        || base != observed
                    {
                        continue;
                    }
                    if preview_generation_seen.is_some_and(|latest| preview_generation < latest)
                        || preview_closed.is_some_and(|closed| preview_generation <= closed)
                    {
                        continue;
                    }
                    preview_generation_seen = Some(preview_generation);
                    if let Some(descriptor) = paged.filter(|_| problem.is_none()) {
                        if preview_latest.is_some_and(|(old, _, epoch, revision)| {
                            old == preview_generation
                                && (descriptor.epoch, descriptor.revision) < (epoch, revision)
                        }) {
                            continue;
                        }
                        let key = (
                            preview_generation,
                            base,
                            descriptor.epoch,
                            descriptor.revision,
                        );
                        if preview_latest != Some(key) {
                            if preview_latest.is_none_or(|old| !same_preview_epoch(old, key))
                                && let Some(task) = preview_task.take()
                            {
                                task.abort();
                            }
                            if preview_latest.is_none_or(|(old, old_base, epoch, _)| {
                                old != preview_generation
                                    || old_base != base
                                    || epoch != descriptor.epoch
                            }) {
                                view.preview = None;
                                proof_gate.publish(&updates, view.clone());
                            }
                        }
                        preview_latest = Some(key);
                        #[cfg(test)]
                        proof_gate.set_preview_revision_for_test(descriptor.revision);
                        let request = crate::api::PreviewDirectoryRequest {
                            instance,
                            root,
                            generation: preview_generation,
                            epoch: descriptor.epoch,
                            revision: descriptor.revision,
                            directory: None,
                            after: None,
                            before: None,
                            limit: crate::api::MAX_QUERY_PAGE,
                        };
                        preview_template = Some(request.clone());
                        preview_pending = Some(request);
                    } else {
                        if problem.is_some() {
                            preview_closed = Some(preview_generation);
                        }
                        preview_latest = None;
                        preview_template = None;
                        preview_pending = None;
                        if let Some(task) = preview_task.take() {
                            task.abort();
                        }
                        view.preview = None;
                        proof_gate.publish(&updates, view.clone());
                    }
                }
                Ok(event @ (StreamEvent::Commit { .. } | StreamEvent::CommitPaged { .. })) => {
                    preview_latest = None;
                    preview_template = None;
                    preview_pending = None;
                    if let Some(task) = preview_task.take() {
                        task.abort();
                    }
                    view.preview = None;
                    preview_closed = preview_generation_seen;
                    #[cfg(test)]
                    proof_gate.set_test_phase(7);
                    let staged = StagedRevision {
                        source: interest.source.clone(),
                        displayed: interest.displayed,
                        revision: match &event {
                            StreamEvent::Commit { commit } => commit.revision,
                            StreamEvent::CommitPaged { revision } => *revision,
                            _ => unreachable!(),
                        },
                        token: interest.token,
                    };
                    let (revision, applied) = match event {
                        StreamEvent::Commit { commit } => {
                            let revision = commit.revision;
                            let applied =
                                match validate_paged_commit(observed, &refresh_root, &commit) {
                                    Err(error) => Err((false, error.to_owned())),
                                    Ok(()) => {
                                        let staged_result = stage_commit(&mut reducer, &commit);
                                        match staged_result {
                                            Err(error) => Err((false, error.to_string())),
                                            Ok(transaction)
                                                if stages.approve(staged, &fence).await =>
                                            {
                                                transaction
                                                    .finish()
                                                    .map_err(|error| (false, error.to_string()))
                                            }
                                            Ok(_) => Err((
                                                true,
                                                "Displayed interests changed during replay".into(),
                                            )),
                                        }
                                    }
                                };
                            (revision, applied)
                        }
                        StreamEvent::CommitPaged { revision } => {
                            let applied = if observed.0.checked_add(1) == Some(revision.0) {
                                tokio::select! {
                                    result = apply_semantic_revision(&client, &mut stream, &mut reducer, revision, staged, &stages, &fence) => result,
                                    changed = interests.changed() => {
                                        if changed.is_err() { return; }
                                        Err((true, "Displayed interests changed during replay".into()))
                                    }
                                    changed = requests.changed() => {
                                        if changed.is_err() { return; }
                                        Err((true, "Navigation changed during replay".into()))
                                    }
                                }
                            } else {
                                Err((false, "Nonconsecutive index revision".into()))
                            };
                            (revision, applied)
                        }
                        _ => unreachable!(),
                    };
                    if let Err((retryable, error)) = applied {
                        if error == "Displayed interests changed during replay" {
                            replay_interests = true;
                            break;
                        }
                        admitted_root = None;
                        mark_disconnected(&mut view);
                        view.refreshing = true;
                        view.problem = Some(format!("Could not apply index revision: {error}"));
                        proof_gate.publish(&updates, view.clone());
                        if retryable && error.starts_with("API returned 400:") {
                            replay_failures = replay_failures.saturating_add(1);
                        }
                        resnapshot_required = !retryable || replay_failures > 3;
                        break;
                    }
                    replay_failures = 0;
                    observed = revision;
                    view.observed = Some(observed);
                    view.interest_ready = (observed.0 >= replay_to.0).then_some(interest.token);
                    view.interest_evidence = Some((
                        observed,
                        interest
                            .entries
                            .iter()
                            .filter_map(|entry| reducer.identity_entry(entry.id).cloned())
                            .collect(),
                    ));
                    for change in reducer.identity_changes() {
                        if let Some(existing) = view
                            .identity_changes
                            .iter_mut()
                            .find(|old| old.id == change.id)
                        {
                            existing.disappeared |= change.disappeared;
                            existing.replaced |= change.replaced;
                            existing.moved |= change.moved;
                            existing.unresolved |= change.unresolved;
                        } else {
                            view.identity_changes.push(change);
                        }
                    }
                    if !view.identity_changes.is_empty() {
                        view.transition_revision = Some(observed);
                        view.transition_epoch = view.transition_epoch.wrapping_add(1);
                    }
                    proof_gate.publish(&updates, view.clone());
                    if let Err(error) = stream.acknowledge(observed).await {
                        mark_disconnected(&mut view);
                        view.refreshing = true;
                        view.problem =
                            Some(format!("Could not acknowledge applied revision: {error}"));
                        proof_gate.publish(&updates, view.clone());
                        break;
                    }
                    if let Some(frame) = future_frame.take() {
                        if requests.has_changed().unwrap_or(true)
                            || frame.request
                                != resolved_request(&requests, canonical_alias.as_ref())
                        {
                            // A newer navigation supersedes any buffered frame.
                        } else if frame.page.watermark == observed
                            && view.identity_changes.is_empty()
                        {
                            match page_reducer(
                                &frame, &reducer, &interest, &view, observed, &fence, &requests,
                                &interests,
                            ) {
                                Ok((next, preserved)) => {
                                    let root = frame.snapshot.root().path.clone();
                                    reconnect_after_frame = root != refresh_root;
                                    refresh_root = root;
                                    reducer = next;
                                    reducer_interest = preserved.then(|| interest.clone());
                                    baseline_request = frame.request.clone();
                                    let frame = Arc::new(frame);
                                    remember_baseline(&mut baselines, frame.clone());
                                    view.frame = Some(frame);
                                    view.fresh_root_generation = None;
                                    restart_after_frame = !preserved;
                                }
                                Err(error) => {
                                    view.problem = Some(error.to_string());
                                }
                            }
                        } else if frame.page.watermark.0 >= observed.0 {
                            future_frame = Some(frame);
                        }
                    }
                    dirty = view.frame.as_ref().is_none_or(|frame| {
                        frame.request != resolved_request(&requests, canonical_alias.as_ref())
                            || frame.page.watermark.0 < observed.0
                    });
                    update_catchup(&mut view, observed, replay_to, admitted);
                    proof_gate.publish(&updates, view.clone());
                    if restart_after_frame {
                        if reconnect_after_frame {
                            admitted_root = None;
                        }
                        break;
                    }
                }
                Ok(StreamEvent::Resnapshot { .. }) => {
                    admitted_root = None;
                    resnapshot_required = true;
                    break;
                }
                Err(error) => {
                    mark_disconnected(&mut view);
                    view.problem = Some(error.to_string());
                    proof_gate.publish(&updates, view.clone());
                    time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }
        }
        // Every exit from an established subscription invalidates monitors,
        // including intentional interest changes and page/reducer restarts.
        // Earlier error paths may have disconnected already; the helper does
        // not increment twice for the same stream.
        #[cfg(test)]
        proof_gate.set_test_phase(10);
        mark_disconnected(&mut view);
        proof_gate.publish(&updates, view.clone());
        if let Some(task) = loading {
            task.abort();
        }
        if let Some(task) = preview_task {
            task.abort();
        }
        if fresh_root_generation.load(Ordering::SeqCst) != generation {
            baselines.clear();
            retained = None;
            reducer_interest = None;
            view.identity_changes.clear();
            view.transition_revision = None;
            continue 'reconnect;
        }
        if replay_interests {
            let current = interests.borrow_and_update().clone();
            if let Some(ref current) = current
                && fence.current(current.token)
            {
                retain_offered_baseline(&mut baselines, baseline_offers.borrow().clone(), current);
            }
            if let Some(current) = current
                && let Some(frame) = baselines.iter().find(|frame| {
                    current.source == frame.snapshot.root().path
                        && current.displayed == frame.page.watermark
                        && current.page == frame.request
                })
                && let Ok(next) = projection_reducer(frame)
            {
                retained = Some((next, current.displayed, current.source, current.page));
                reducer_interest = None;
                continue;
            }
            // Without the displayed baseline there is no safe identity replay.
            resnapshot_required = true;
        }
        if resnapshot_required {
            if !unresolved_barrier(
                &mut view,
                &mut reducer,
                observed,
                &updates,
                proof_gate,
                &mut acknowledgements,
            )
            .await
            {
                return;
            }
            baselines.clear();
            reducer_interest = None;
            continue;
        }
        retained = Some((reducer, observed, refresh_root, baseline_request));
    }
}

fn resolved_request(
    requests: &watch::Receiver<DirectoryRequest>,
    canonical_alias: Option<&(PathBuf, PathBuf)>,
) -> DirectoryRequest {
    let mut request = requests.borrow().clone();
    if let Some((alias, resolved)) = canonical_alias
        && request.root == *alias
    {
        request.root = resolved.clone();
    }
    request.watermark = None;
    request
}

async fn fetch_for_feed(
    client: &Client,
    request: DirectoryRequest,
    _gate: &super::paged_proof::PagedProofGate,
) -> Result<PagedSnapshot, FrameError> {
    let result = fetch(client, request).await;
    #[cfg(test)]
    if let Ok(frame) = &result {
        _gate.wait_fetch_for_test(frame).await;
    }
    result
}

pub(super) async fn fetch(
    client: &Client,
    request: DirectoryRequest,
) -> Result<PagedSnapshot, FrameError> {
    let operation = telemetry::operation("tui.live.page");
    let started = time::Instant::now();
    let result = fetch_page(client, request)
        .with_context(operation.context().clone())
        .await;
    let labels = [KeyValue::new(
        "operation.outcome",
        if result.is_ok() { "success" } else { "error" },
    )];
    PAGE_REQUESTS.add(1, &labels);
    PAGE_DURATION.record(started.elapsed().as_secs_f64(), &labels);
    if let Ok(frame) = &result {
        PAGE_ENTRIES.record(frame.page.children.len() as u64, &[]);
    } else {
        operation.event(telemetry::Severity::Warn, "tui.live.page.failed", &labels);
    }
    operation.finish_result(&result);
    result
}

async fn fetch_page(
    client: &Client,
    mut request: DirectoryRequest,
) -> Result<PagedSnapshot, FrameError> {
    let mut requested = request.clone();
    requested.watermark = None;
    // A commit can land between the directory read and its ancestry read.
    // Retry with a fresh watermark without mixing data from the two reads.
    for _ in 0..3 {
        let mut effective = request.clone();
        effective.watermark = None;
        let mut page = match client.directory(&request).await {
            Err(error) if error.watermark_changed() => {
                request.watermark = None;
                continue;
            }
            result => result?,
        };
        // A deletion can empty a formerly valid last page. Keep the user in
        // the nearest surviving page instead of stranding them with no cursor
        // or previous-page token. Pin the fallback to the same watermark.
        if page.children.is_empty()
            && let Some(anchor) = request.after
        {
            let mut previous = request.clone();
            previous.after = None;
            previous.before = Some(anchor);
            previous.watermark = Some(page.watermark);
            page = match client.directory(&previous).await {
                Err(error) if error.watermark_changed() => {
                    request.watermark = None;
                    continue;
                }
                result => result?,
            };
            if page.children.len() < request.limit as usize && page.previous.is_none() {
                previous.before = None;
                page = match client.directory(&previous).await {
                    Err(error) if error.watermark_changed() => {
                        request.watermark = None;
                        continue;
                    }
                    result => result?,
                };
            }
            effective = previous;
            effective.watermark = None;
        }
        let query = QueryRequest {
            root: request.root.clone(),
            watermark: Some(page.watermark),
            query: Query::Ancestry {
                id: page.directory.entry.id,
            },
        };
        let ancestors = match client.query(&query).await {
            Err(error) if error.watermark_changed() => {
                request.watermark = None;
                continue;
            }
            result => result?,
        };
        let ancestors = ancestors.entries;
        let snapshot = projection(&page, ancestors.clone())?;
        return Ok(PagedSnapshot {
            snapshot,
            page,
            ancestors,
            request: requested,
            effective_request: effective,
        });
    }
    Err("indexed directory changed repeatedly while loading its page".into())
}

pub(super) fn projection(
    page: &DirectoryPage,
    ancestors: Vec<IndexedEntry>,
) -> Result<Snapshot, FrameError> {
    let root = ancestors
        .iter()
        .find(|entry| entry.entry.parent.is_none())
        .ok_or("indexed directory ancestry has no root")?
        .entry
        .id;
    let mut entries = BTreeMap::new();
    for indexed in ancestors
        .into_iter()
        .chain(std::iter::once(page.directory.clone()))
        .chain(page.children.iter().cloned())
    {
        entries.insert(indexed.entry.id, indexed);
    }
    let ages: Vec<(EntryId, IndexedAge)> = entries
        .values()
        .filter(|entry| entry.entry.kind == crate::snapshot::EntryKind::Directory)
        .map(|entry| {
            (
                entry.entry.id,
                IndexedAge {
                    modified: entry.newest_file_mtime,
                    created: entry.earliest_file_birth,
                },
            )
        })
        .collect();
    let reference = page.reference_at;
    let mut issues = Vec::new();
    crate::index::describe_unreported_gaps(
        entries.values().map(|indexed| &indexed.entry),
        &mut issues,
    );
    Ok(Snapshot::new(
        root,
        entries.into_values().map(|entry| entry.entry),
        SnapshotTimes {
            started_at: reference,
            finished_at: reference,
            reference_at: reference,
        },
        ByteAttribution::OncePerObject,
        issues,
    )?
    .with_indexed_ages(ages))
}

#[cfg(test)]
mod semantic_fragment_tests {
    use super::{IssueFragment, valid_fragment_length};

    #[tokio::test]
    async fn oversized_revision_fences_identities_before_resnapshot() {
        use super::*;
        use std::{ops::ControlFlow, time::SystemTime};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        let read = index.read().unwrap();
        let directory = read.by_path(&root, &root).unwrap().unwrap();
        let file = read.by_path(&root, &root.join("file")).unwrap().unwrap();
        let id = file.entry.id;
        let mut reducer = super::super::paged_projection::PagedProjection::new(
            root.clone(),
            revision,
            directory.entry.id,
            vec![file],
            vec![directory],
        )
        .unwrap();
        reducer.set_test_delta_limit(1);
        let commit = crate::index::Commit {
            revision: Revision(revision.0 + 1),
            roots: vec![crate::index::RootDelta {
                root,
                entries: vec![
                    crate::index::EntryDelta::Remove(id),
                    crate::index::EntryDelta::Remove(EntryId(u64::MAX)),
                ],
                reference_at: SystemTime::UNIX_EPOCH,
                completed_scan: None,
                subtree_scans: Vec::new(),
            }],
        };
        assert!(stage_commit(&mut reducer, &commit).is_err());
        assert_eq!(reducer.revision(), revision);
        assert!(reducer.verified_entry(id).is_some());

        let mut view = PagedView {
            connected: true,
            ..PagedView::default()
        };
        let (updates, mut received) = watch::channel(view.clone());
        let (acknowledge, mut acknowledgements) = watch::channel(None);
        let gate = super::super::paged_proof::PagedProofGate::default();
        let barrier = unresolved_barrier(
            &mut view,
            &mut reducer,
            revision,
            &updates,
            &gate,
            &mut acknowledgements,
        );
        let terminal = async {
            received.changed().await.unwrap();
            let pending = received.borrow_and_update().clone();
            assert!(!pending.connected);
            assert_eq!(pending.transition_revision, Some(revision));
            assert!(
                pending
                    .identity_changes
                    .iter()
                    .any(|change| change.id == id && change.unresolved)
            );
            acknowledge
                .send(Some((revision, pending.transition_epoch)))
                .unwrap();
        };
        let (completed, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(barrier, terminal)
        })
        .await
        .unwrap();
        assert!(completed);
        assert_eq!(reducer.revision(), revision);
        assert!(reducer.verified_entry(id).is_none());
        assert!(view.identity_changes.is_empty());
    }

    #[test]
    fn slow_preview_page_survives_newer_frames_but_not_a_new_epoch() {
        use super::{preview_result_eligible, same_preview_epoch};
        use crate::index::Revision;

        let in_flight = (7, Revision(12), 3, Revision(20));
        let latest = (7, Revision(12), 3, Revision(25));
        assert!(same_preview_epoch(in_flight, latest));
        assert!(preview_result_eligible(Some(latest), in_flight));
        assert!(!preview_result_eligible(Some(in_flight), latest));
        for replacement in [
            (8, Revision(12), 3, Revision(25)),
            (7, Revision(13), 3, Revision(25)),
            (7, Revision(12), 4, Revision(25)),
        ] {
            assert!(!same_preview_epoch(in_flight, replacement));
            assert!(!preview_result_eligible(Some(replacement), in_flight));
        }
        assert!(!preview_result_eligible(None, in_flight));
    }

    #[test]
    fn received_revision_invalidates_before_view_publication() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let initial = super::PagedView {
            connected: true,
            ..Default::default()
        };
        let (_updates, receiver) = tokio::sync::watch::channel(initial);
        let gate = super::super::paged_proof::PagedProofGate::default();
        assert!(gate.arm(&receiver, Arc::new(|view| view.connected)));
        let valid = Arc::new(AtomicBool::new(true));
        let signal = Arc::clone(&valid);
        gate.attach(Arc::new(move || signal.store(false, Ordering::SeqCst)));
        // No reducer, fetch, or PagedView update has happened at this point.
        super::fence_received_event(
            &gate,
            &Ok(crate::api::StreamEvent::CommitPaged {
                revision: crate::index::Revision(2),
            }),
        );
        assert!(!valid.load(Ordering::SeqCst));
        assert!(receiver.borrow().connected);
        assert!(!gate.valid());
    }

    #[test]
    fn disconnect_epoch_survives_coalescing_and_never_wraps() {
        let mut view = super::PagedView::default();
        super::mark_disconnected(&mut view);
        assert_eq!(view.connection_epoch, 0);
        view.connected = true;
        super::mark_disconnected(&mut view);
        assert_eq!(view.connection_epoch, 1);
        super::mark_disconnected(&mut view);
        assert_eq!(view.connection_epoch, 1);
        view.connected = true;
        super::mark_disconnected(&mut view);
        assert_eq!(view.connection_epoch, 2);
        view.connection_epoch = u64::MAX;
        view.connected = true;
        super::mark_disconnected(&mut view);
        assert_eq!(view.connection_epoch, u64::MAX);
    }

    #[test]
    fn validates_fragment_offsets_limits_and_split_utf8() {
        let mut issue = IssueFragment {
            length: 4,
            offset: 0,
            utf8_tail: Vec::new(),
        };
        issue.chunk(0, "61e282").unwrap();
        assert_eq!(issue.utf8_tail, [0xe2, 0x82]);
        issue.chunk(3, "ac").unwrap();
        assert_eq!(issue.offset, issue.length);
        assert!(issue.utf8_tail.is_empty());
        assert!(issue.chunk(3, "61").is_err());
        let mut invalid = IssueFragment {
            length: 2,
            offset: 0,
            utf8_tail: Vec::new(),
        };
        assert!(invalid.chunk(0, "ff61").is_err());
        assert!(invalid.chunk(0, &"00".repeat(65537)).is_err());
    }

    #[test]
    fn fragment_length_matches_writer_and_protocol_boundaries() {
        assert!(!valid_fragment_length(64 * 1024));
        assert!(valid_fragment_length(64 * 1024 + 1));
        assert!(valid_fragment_length(32 * 1024 * 1024 - 1));
        assert!(!valid_fragment_length(32 * 1024 * 1024));
        assert!(!valid_fragment_length(32 * 1024 * 1024 + 1));
    }
}
