mod capture;
mod worker;
pub(crate) use capture::capture_proven_type_scope;
pub use capture::{CapturedIndexedMarks, IndexedCaptureRequest, IndexedCaptureScope};
pub use worker::{
    RankedTypeEvent, RankedTypeOutcome, RankedTypeRequest, RankedTypeWorker,
    ResolvedIndexedRankedReview, ResolvedRankedReview,
};

use std::{collections::BTreeSet, time::Duration};

use crate::{
    api::{
        self, Client, TypeBuildRequest, TypeLookupRequest, TypeRankRequest, TypeRankStart,
        TypeSessionRef, TypeSessionStart,
    },
    index::type_stage::{BuiltTypes, RankedTypes, TypeRankSort, TypeRankSpec},
};

use super::{
    remote::{check_watermark, wire_key},
    *,
};

const TYPE_SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// A completed, disk-backed cohort session owned by one remote Types worker.
pub struct RankedTypeSession {
    lease: TypeSessionLease,
    scope: TypeScope,
    summary: BuiltTypes,
    telemetry: Dimensions,
}

// Close a started server stage even when the owning task cancels during build.
struct TypeSessionLease {
    client: Client,
    runtime: tokio::runtime::Handle,
    request: Option<TypeSessionRef>,
}

impl TypeSessionLease {
    async fn start(
        client: &Client,
        source: &Entry,
        browse: &Entry,
        watermark: Revision,
    ) -> Result<Self, RemoteTypeError> {
        if source.kind != EntryKind::Directory
            || browse.kind != EntryKind::Directory
            || !browse.path.starts_with(&source.path)
            || (source.id == browse.id) != (source.path == browse.path)
            || (source.id == browse.id && source != browse)
        {
            return Err(RemoteTypeError::Inconsistent);
        }
        let session = client
            .type_session_start(&TypeSessionStart {
                root: source.path.clone(),
                browse_id: browse.id,
                watermark,
            })
            .await?;
        let mut lease = Self {
            client: client.clone(),
            runtime: tokio::runtime::Handle::current(),
            request: Some(TypeSessionRef {
                session: session.session,
            }),
        };
        if let Err(error) = check_watermark(session.watermark, watermark) {
            if let Err(close) = lease.close(client, session.watermark).await {
                return Err(RemoteTypeError::ReviewStorage(std::io::Error::other(
                    format!("{error}; session close failed: {close}"),
                )));
            }
            return Err(error);
        }
        Ok(lease)
    }

    async fn close(&mut self, client: &Client, watermark: Revision) -> Result<(), RemoteTypeError> {
        let result = tokio::time::timeout(
            TYPE_SESSION_CLOSE_TIMEOUT,
            client.type_session_close(self.request()),
        )
        .await;
        self.request.take();
        let closed = result.map_err(|_| api::Error::Timeout)??;
        check_watermark(closed.watermark, watermark)?;
        if !closed.closed {
            return Err(RemoteTypeError::Inconsistent);
        }
        Ok(())
    }

    fn request(&self) -> &TypeSessionRef {
        self.request.as_ref().expect("live type session lease")
    }
}

impl Drop for TypeSessionLease {
    fn drop(&mut self) {
        if let Some(request) = self.request.take() {
            let client = self.client.clone();
            self.runtime.spawn(async move {
                let _ = tokio::time::timeout(
                    TYPE_SESSION_CLOSE_TIMEOUT,
                    client.type_session_close(&request),
                )
                .await;
            });
        }
    }
}

/// One complete, globally ranked window. The cursors belong to the metric,
/// sort, and search of the request that fetched it.
pub struct RankedTypeWindow {
    pub index: FileTypeIndex,
    pub previous: Option<api::TypeKey>,
    pub next: Option<api::TypeKey>,
}

/// The native cohorts marked when review was requested. No visible-window
/// row or count is required to retain a mark.
pub struct RankedTypeMarks {
    scope: TypeScope,
    keys: BTreeSet<TypeKey>,
}

impl From<TypeSort> for TypeRankSort {
    fn from(sort: TypeSort) -> Self {
        match sort {
            TypeSort::Type => Self::Type,
            TypeSort::Count => Self::Count,
            TypeSort::Size => Self::Size,
        }
    }
}

impl RankedTypeSession {
    /// Complete the cohort build before exposing ranking or lookup. The host
    /// can cancel the worker future and should close superseded ready sessions.
    pub async fn open(
        client: &Client,
        source: &Entry,
        browse: &Entry,
        watermark: Revision,
    ) -> Result<Self, RemoteTypeError> {
        let lease = TypeSessionLease::start(client, source, browse, watermark).await?;
        let summary = build(client, lease.request(), browse, watermark).await?;
        Ok(Self::from_ready(lease, source, browse, watermark, summary))
    }

    fn from_ready(
        lease: TypeSessionLease,
        source: &Entry,
        browse: &Entry,
        watermark: Revision,
        summary: BuiltTypes,
    ) -> Self {
        Self {
            lease,
            scope: TypeScope {
                source: source.path.clone(),
                source_object: source.object,
                browse_path: browse.path.clone(),
                browse_object: browse.object,
                root: browse.id,
                revision: Some(watermark),
                reference_at: summary.reference_at,
                read_only: false,
            },
            summary,
            telemetry: Dimensions {
                source: Source::Remote,
                subtree: source.id != browse.id,
            },
        }
    }

    pub fn scope(&self) -> &TypeScope {
        &self.scope
    }

    pub fn summary(&self) -> &BuiltTypes {
        &self.summary
    }

    /// Complete a single bounded rank request. An exclusive mutable borrow
    /// prevents this worker from superseding its own in-flight rank token.
    pub async fn rank(
        &mut self,
        client: &Client,
        spec: TypeRankSpec,
    ) -> Result<RankedTypeWindow, RemoteTypeError> {
        let limit = spec.limit;
        let token = self.start_rank(client, spec).await?;
        self.finish_rank(client, token, limit).await
    }

    async fn rank_preserving_focus(
        &mut self,
        client: &Client,
        mut first: TypeRankSpec,
        preferred: &TypeKey,
    ) -> Result<RankedTypeWindow, RemoteTypeError> {
        if first.after.is_some() || first.before.is_some() || first.last {
            return self.rank(client, first).await;
        }
        let preferred = wire_key(preferred);
        let probe = TypeRankSpec {
            before: Some(preferred.clone()),
            limit: 1,
            ..first.clone()
        };
        // A one-row reverse rank finds the immediate predecessor under the
        // requested sort, metric and search. Its next cursor is that row.
        match self.start_rank(client, probe).await {
            Ok(token) => first.after = self.finish_rank(client, token, 1).await?.next,
            Err(RemoteTypeError::Api(api::Error::Response {
                status: 400, code, ..
            })) if code == "invalid_request" => {
                // The fixed probe is valid except when the anchor is absent
                // or excluded by the filter. Rank from the start in either case.
                return self.rank(client, first).await;
            }
            Err(error) => return Err(error),
        }
        let anchored = first.after.is_some();
        let window = self.rank(client, first).await?;
        if anchored && window.previous.as_ref() != Some(&preferred) {
            return Err(RemoteTypeError::Inconsistent);
        }
        Ok(window)
    }

    async fn start_rank(
        &self,
        client: &Client,
        spec: TypeRankSpec,
    ) -> Result<u64, RemoteTypeError> {
        let result = client
            .type_rank_start(&TypeRankStart {
                session: self.lease.request().session.clone(),
                spec,
            })
            .await?;
        check_watermark(result.watermark, self.summary.watermark)?;
        Ok(result.token)
    }

    async fn finish_rank(
        &self,
        client: &Client,
        token: u64,
        limit: u32,
    ) -> Result<RankedTypeWindow, RemoteTypeError> {
        let watermark = self.summary.watermark;
        let mut request = TypeRankRequest {
            session: self.lease.request().session.clone(),
            token,
            offset: 0,
        };
        loop {
            let page = client.type_rank(&request).await?;
            check_watermark(page.watermark, watermark)?;
            match (page.next_offset, page.result) {
                (None, Some(result)) => return self.window(result, limit),
                (Some(next), None) if next > request.offset => request.offset = next,
                _ => return Err(RemoteTypeError::Inconsistent),
            }
        }
    }

    fn window(&self, page: RankedTypes, limit: u32) -> Result<RankedTypeWindow, RemoteTypeError> {
        if page.cohorts.len() > limit as usize
            || page
                .previous
                .as_ref()
                .is_some_and(|key| page.cohorts.first().is_none_or(|cohort| &cohort.key != key))
            || page
                .next
                .as_ref()
                .is_some_and(|key| page.cohorts.last().is_none_or(|cohort| &cohort.key != key))
        {
            return Err(RemoteTypeError::Inconsistent);
        }
        let mut groups = BTreeMap::new();
        let mut order = Vec::with_capacity(page.cohorts.len());
        let mut files = 0u64;
        for cohort in page.cohorts {
            files = files
                .checked_add(cohort.files)
                .ok_or(RemoteTypeError::Inconsistent)?;
            let count = cohort_files(&cohort)?;
            let key = match cohort.key {
                api::TypeKey::NoExtension => TypeKey::NoExtension,
                api::TypeKey::Extension(suffix) => TypeKey::Extension(suffix),
            };
            let mime_hint = key.mime_hint();
            let row = FileTypeRow {
                icon: FileIcon::for_key(&key, mime_hint),
                key: key.clone(),
                files: count,
                sizes: if cohort.coverage == Coverage::Complete {
                    cohort.bytes
                } else {
                    accounting::incomplete(cohort.bytes)
                },
                mime_hint,
                members: Vec::new(),
                directories: HashSet::new(),
            };
            order.push(key.clone());
            if groups.insert(key, row).is_some() {
                return Err(RemoteTypeError::Inconsistent);
            }
        }
        if files > self.summary.files {
            return Err(RemoteTypeError::Inconsistent);
        }
        let browse = &self.summary.directory.entry;
        Ok(RankedTypeWindow {
            index: FileTypeIndex {
                scope: self.scope.clone(),
                coverage: if browse.stale && browse.coverage == Coverage::Complete {
                    Coverage::Partial
                } else {
                    browse.coverage
                },
                telemetry: self.telemetry,
                groups,
                ranked_order: Some(order),
                entries: HashMap::new(),
            },
            previous: page.previous,
            next: page.next,
        })
    }

    /// Look up the complete captured mark set independently of the current
    /// rank, search, or window. Member resolution remains a separate step.
    pub async fn freeze_review(
        &self,
        client: &Client,
        marks: &RankedTypeMarks,
    ) -> Result<RemoteTypeReview, RemoteTypeError> {
        let watermark = self.summary.watermark;
        check_watermark(
            marks.scope.revision.ok_or(RemoteTypeError::Inconsistent)?,
            watermark,
        )?;
        if marks.scope != self.scope {
            return Err(RemoteTypeError::IncompleteScope);
        }
        let keys: Vec<_> = marks.keys.iter().collect();
        let mut counts = BTreeMap::new();
        for batch in keys.chunks(api::MAX_QUERY_PAGE as usize) {
            let reply = client
                .type_lookup(&TypeLookupRequest {
                    session: self.lease.request().session.clone(),
                    keys: batch.iter().map(|key| wire_key(key)).collect(),
                })
                .await?;
            check_watermark(reply.watermark, watermark)?;
            if reply.rows.len() != batch.len() {
                return Err(RemoteTypeError::Inconsistent);
            }
            for (&key, row) in batch.iter().zip(reply.rows) {
                if row.key != wire_key(key) {
                    return Err(RemoteTypeError::Inconsistent);
                }
                let cohort = row.cohort.ok_or(RemoteTypeError::IncompleteScope)?;
                if cohort.key != row.key {
                    return Err(RemoteTypeError::Inconsistent);
                }
                counts.insert(key.clone(), cohort_files(&cohort)?);
            }
        }
        Ok(RemoteTypeReview {
            scope: self.scope.clone(),
            watermark,
            counts,
            telemetry: self.telemetry,
        })
    }

    /// Release the server-side stage. Call when the source, browse scope,
    /// watermark, or owning worker changes.
    pub async fn close(mut self, client: &Client) -> Result<(), RemoteTypeError> {
        self.lease.close(client, self.summary.watermark).await
    }
}

impl FileTypeIndex {
    pub fn is_ranked(&self) -> bool {
        self.ranked_order.is_some()
    }

    pub(crate) fn freeze_ranked_marks<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a TypeKey>,
    ) -> Result<Option<RankedTypeMarks>, RemoteTypeError> {
        if !self.is_ranked() {
            return Ok(None);
        }
        let keys: BTreeSet<_> = keys.into_iter().cloned().collect();
        if keys.is_empty() {
            return Ok(None);
        }
        if self.coverage != Coverage::Complete
            || self.scope.source_object.is_none()
            || self.scope.browse_object.is_none()
        {
            return Err(RemoteTypeError::IncompleteScope);
        }
        Ok(Some(RankedTypeMarks {
            scope: self.scope.clone(),
            keys,
        }))
    }
}

impl RankedTypeMarks {
    pub fn scope(&self) -> &TypeScope {
        &self.scope
    }
}

async fn build(
    client: &Client,
    session: &TypeSessionRef,
    browse: &Entry,
    watermark: Revision,
) -> Result<BuiltTypes, RemoteTypeError> {
    let mut request = TypeBuildRequest {
        session: session.session.clone(),
        after: None,
    };
    loop {
        let step = client.type_session_build(&request).await?;
        check_watermark(step.watermark, watermark)?;
        match (step.complete, step.next, step.summary) {
            (true, None, Some(summary)) => {
                check_watermark(summary.watermark, watermark)?;
                if &summary.directory.entry != browse || summary.files != browse.descendants.files {
                    return Err(RemoteTypeError::Inconsistent);
                }
                return Ok(summary);
            }
            (false, Some(next), None) if request.after.is_none_or(|after| next > after) => {
                request.after = Some(next);
            }
            _ => return Err(RemoteTypeError::Inconsistent),
        }
    }
}

fn cohort_files(cohort: &api::TypeCohort) -> Result<usize, RemoteTypeError> {
    let count = usize::try_from(cohort.files).map_err(|_| RemoteTypeError::Inconsistent)?;
    if count == 0 {
        return Err(RemoteTypeError::Inconsistent);
    }
    Ok(count)
}
