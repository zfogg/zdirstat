use std::time::Duration;

use crate::{
    api::{
        CandidateBuildRequest, CandidateEstimateAppend, CandidateEstimateRequest,
        CandidateEstimateStart, CandidateLookupRequest, CandidateRankRequest, CandidateRankStart,
        CandidateRules, CandidateSearchRequest as SearchStep, CandidateSearchStart,
        CandidateSessionRef, CandidateSessionStart, Client, Query, QueryRequest,
    },
    index::{
        Revision,
        candidate_stage::{
            CandidateEstimatePhase, CandidateEvidence, CandidatePhase, CandidateRankSpec,
            CandidateRanked, CandidateSearchSpec, CandidateSummary,
        },
    },
    snapshot::{EntryId, EntryKind},
};

use super::*;

const BATCH: usize = 512;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct PendingSession {
    handle: CandidateSessionRef,
    watermark: Revision,
}

pub(super) struct Session {
    pending: PendingSession,
    summary: CandidateSummary,
    rules: CandidateRules,
}

impl PendingSession {
    pub(super) async fn start(
        client: &Client,
        scope: &CandidateScope,
        rules: CandidateRules,
    ) -> Result<Self, CandidateError> {
        let opened = client
            .candidate_session_start(&CandidateSessionStart {
                root: scope.source.path.clone(),
                watermark: scope.watermark,
                rules,
            })
            .await?;
        let session = Self {
            watermark: opened.watermark,
            handle: CandidateSessionRef {
                session: opened.session,
            },
        };
        if let Err(error) = check_watermark(scope.watermark, session.watermark) {
            let _ = session.close(client).await;
            return Err(error);
        }
        Ok(session)
    }

    pub(super) async fn build(
        &self,
        client: &Client,
        scope: &CandidateScope,
    ) -> Result<CandidateSummary, CandidateError> {
        let mut request = CandidateBuildRequest {
            session: self.handle.session.clone(),
            step: 0,
        };
        loop {
            let page = client.candidate_session_build(&request).await?;
            check_watermark(self.watermark, page.watermark)?;
            match (page.complete, page.phase, page.next_step, page.summary) {
                (true, CandidatePhase::Complete, None, Some(summary)) => {
                    check_watermark(self.watermark, summary.watermark)?;
                    if !same_entry(&summary.root.entry, &scope.source)
                        || summary.root_revision > self.watermark
                    {
                        return Err(CandidateError::Inconsistent);
                    }
                    return Ok(summary);
                }
                (false, phase, Some(next), None)
                    if phase != CandidatePhase::Complete
                        && request.step.checked_add(1) == Some(next) =>
                {
                    request.step = next
                }
                _ => return Err(CandidateError::Inconsistent),
            }
        }
    }

    pub(super) async fn close(self, client: &Client) -> Result<(), CandidateError> {
        match tokio::time::timeout(CLOSE_TIMEOUT, client.candidate_session_close(&self.handle))
            .await
        {
            Ok(Ok(response)) if response.closed && response.watermark == self.watermark => Ok(()),
            Ok(Ok(_)) => Err(CandidateError::Inconsistent),
            Ok(Err(error)) => match CandidateError::from(error) {
                CandidateError::SessionUnavailable => Ok(()),
                other => Err(other),
            },
            Err(_) => Err(CandidateError::RequestUnavailable),
        }
    }
}

impl Session {
    pub(super) fn new(
        pending: PendingSession,
        summary: CandidateSummary,
        rules: CandidateRules,
    ) -> Self {
        Self {
            pending,
            summary,
            rules,
        }
    }

    pub(super) fn matches(&self, scope: &CandidateScope, rules: &CandidateRules) -> bool {
        self.pending.watermark == scope.watermark
            && same_entry(&self.summary.root.entry, &scope.source)
            && self.rules.large_bytes == rules.large_bytes
            && self.rules.temporary_age_secs == rules.temporary_age_secs
            && self
                .rules
                .exclusions
                .iter()
                .map(|item| &item.path)
                .eq(rules.exclusions.iter().map(|item| &item.path))
    }

    pub(super) async fn close(self, client: &Client) -> Result<(), CandidateError> {
        self.pending.close(client).await
    }

    async fn check_browse(
        &self,
        client: &Client,
        scope: &CandidateScope,
    ) -> Result<(), CandidateError> {
        if same_entry(&scope.source, &scope.browse) {
            return Ok(());
        }
        let pinned = client
            .query(&QueryRequest {
                root: scope.source.path.clone(),
                watermark: Some(scope.watermark),
                query: Query::Entry {
                    id: scope.browse.id,
                },
            })
            .await?;
        check_watermark(scope.watermark, pinned.watermark)?;
        match pinned.entries.as_slice() {
            [entry] if pinned.next.is_none() && same_entry(&entry.entry, &scope.browse) => Ok(()),
            _ => Err(CandidateError::InvalidScope),
        }
    }

    pub(super) async fn window(
        &self,
        client: &Client,
        scope: &CandidateScope,
        mut rank: CandidateRankSpec,
    ) -> Result<CandidateWindow, CandidateError> {
        self.check_browse(client, scope).await?;
        if rank
            .scope
            .as_ref()
            .is_some_and(|path| path != &scope.browse.path)
        {
            return Err(CandidateError::InvalidScope);
        }
        rank.scope = Some(scope.browse.path.clone());
        let group_path = if let Some(id) = rank.group {
            let mut rows = self.lookup(client, scope, vec![id]).await?;
            let group = rows
                .pop()
                .flatten()
                .filter(|row| {
                    row.grouping.is_some() && row.indexed.entry.kind == EntryKind::Directory
                })
                .ok_or(CandidateError::InvalidScope)?;
            Some(group.indexed.entry.path)
        } else {
            None
        };
        let opened = client
            .candidate_rank_start(&CandidateRankStart {
                session: self.pending.handle.session.clone(),
                spec: rank.clone(),
            })
            .await?;
        check_watermark(scope.watermark, opened.watermark)?;
        let mut request = CandidateRankRequest {
            session: self.pending.handle.session.clone(),
            token: opened.token,
            offset: 0,
        };
        loop {
            let page = client.candidate_rank(&request).await?;
            check_watermark(scope.watermark, page.watermark)?;
            match (page.next_offset, page.result) {
                (Some(next), None) if next > request.offset => request.offset = next,
                (None, Some(page)) => {
                    validate_window(
                        scope,
                        &rank,
                        &page,
                        group_path.as_deref(),
                        self.summary.candidates,
                    )?;
                    return Ok(CandidateWindow {
                        summary: self.summary.clone(),
                        rank,
                        page,
                    });
                }
                _ => return Err(CandidateError::Inconsistent),
            }
        }
    }

    pub(super) async fn search(
        &self,
        client: &Client,
        scope: &CandidateScope,
        mut search: CandidateSearchSpec,
    ) -> Result<CandidateSearchWindow, CandidateError> {
        self.check_browse(client, scope).await?;
        if search
            .query
            .scope
            .as_ref()
            .is_some_and(|path| path != &scope.browse.path)
        {
            return Err(CandidateError::InvalidScope);
        }
        search.query.scope = Some(scope.browse.path.clone());
        let limit = search.limit;
        let after = search.after;
        let opened = client
            .candidate_search_start(&CandidateSearchStart {
                session: self.pending.handle.session.clone(),
                spec: search,
            })
            .await?;
        check_watermark(scope.watermark, opened.watermark)?;
        let mut request = SearchStep {
            session: self.pending.handle.session.clone(),
            token: opened.token,
            offset: 0,
        };
        loop {
            let page = client.candidate_search(&request).await?;
            check_watermark(scope.watermark, page.watermark)?;
            if page.reference_at != self.summary.reference_at {
                return Err(CandidateError::Inconsistent);
            }
            match (page.next_offset, page.result) {
                (Some(next), None) if next > request.offset => request.offset = next,
                (None, Some(result))
                    if result.hits.len() <= limit as usize
                        && result.total >= result.hits.len() as u64
                        && result.next.is_none_or(|id| {
                            result
                                .hits
                                .last()
                                .is_some_and(|row| row.hit.indexed.entry.id == id)
                        })
                        && unique_ids(result.hits.iter().map(|row| row.hit.indexed.entry.id))
                        && result.hits.iter().all(|row| {
                            let entry = &row.hit.indexed.entry;
                            Some(entry.id) != after
                                && row.hit.root == scope.source.path
                                && scope.contains(entry)
                                && valid_ancestry(scope, entry, &row.ancestry)
                        }) =>
                {
                    return Ok(CandidateSearchWindow {
                        reference_at: page.reference_at,
                        page: result,
                    });
                }
                _ => return Err(CandidateError::Inconsistent),
            }
        }
    }

    async fn lookup(
        &self,
        client: &Client,
        scope: &CandidateScope,
        entries: Vec<EntryId>,
    ) -> Result<Vec<Option<CandidateEvidence>>, CandidateError> {
        let reply = client
            .candidate_lookup(&CandidateLookupRequest {
                session: self.pending.handle.session.clone(),
                scope: Some(scope.browse.path.clone()),
                entries: entries.clone(),
            })
            .await?;
        check_watermark(scope.watermark, reply.watermark)?;
        if reply.rows.len() != entries.len() {
            return Err(CandidateError::Inconsistent);
        }
        reply
            .rows
            .into_iter()
            .zip(entries)
            .map(|(row, id)| {
                if row.entry != id
                    || row.candidate.as_ref().is_some_and(|item| {
                        item.indexed.entry.id != id || !scope.contains(&item.indexed.entry)
                    })
                {
                    return Err(CandidateError::Inconsistent);
                }
                Ok(row.candidate)
            })
            .collect()
    }

    pub(super) async fn review(
        &self,
        client: &Client,
        scope: &CandidateScope,
        marks: &[(EntryId, FilesystemMark)],
    ) -> Result<CandidateReviewEvidence, CandidateError> {
        self.check_browse(client, scope).await?;
        if marks.is_empty() || !unique_ids(marks.iter().map(|(id, _)| *id)) {
            return Err(CandidateError::InvalidMark);
        }
        let opened = client
            .candidate_estimate_start(&CandidateEstimateStart {
                session: self.pending.handle.session.clone(),
            })
            .await?;
        check_watermark(scope.watermark, opened.watermark)?;
        let mut offset = 0;
        for batch in marks.chunks(BATCH) {
            let ids: Vec<_> = batch.iter().map(|(id, _)| *id).collect();
            let evidence = self.lookup(client, scope, ids.clone()).await?;
            for ((_, mark), row) in batch.iter().zip(evidence) {
                let row = row.ok_or(CandidateError::InvalidMark)?;
                let entry = &row.indexed.entry;
                if mark.indexed_evidence(&self.summary.root.entry).is_none()
                    || !scope.markable(&row)
                    || mark.path() != entry.path
                    || !mark.matches(entry)
                {
                    return Err(CandidateError::InvalidMark);
                }
            }
            let accepted = client
                .candidate_estimate_append(&CandidateEstimateAppend {
                    session: self.pending.handle.session.clone(),
                    token: opened.token,
                    offset,
                    entries: ids,
                })
                .await?;
            check_watermark(scope.watermark, accepted.watermark)?;
            if offset.checked_add(batch.len() as u64) != Some(accepted.next) {
                return Err(CandidateError::Inconsistent);
            }
            offset = accepted.next;
        }
        let mut request = CandidateEstimateRequest {
            session: self.pending.handle.session.clone(),
            token: opened.token,
            step: 0,
        };
        loop {
            let page = client.candidate_estimate(&request).await?;
            check_watermark(scope.watermark, page.watermark)?;
            match (page.phase, page.next_step, page.result) {
                (CandidateEstimatePhase::Complete, None, Some(estimated_reclaim)) => {
                    return Ok(CandidateReviewEvidence {
                        estimated_reclaim,
                        validated_marks: marks.len(),
                    });
                }
                (phase, Some(next), None)
                    if phase != CandidateEstimatePhase::Complete
                        && request.step.checked_add(1) == Some(next) =>
                {
                    request.step = next
                }
                _ => return Err(CandidateError::Inconsistent),
            }
        }
    }
}

fn check_watermark(expected: Revision, actual: Revision) -> Result<(), CandidateError> {
    if expected == actual {
        Ok(())
    } else {
        Err(CandidateError::Changed)
    }
}

fn valid_ancestry(
    scope: &CandidateScope,
    entry: &Entry,
    ancestry: &[crate::index::IndexedEntry],
) -> bool {
    ancestry
        .first()
        .is_some_and(|row| same_entry(entry, &row.entry))
        && ancestry
            .last()
            .is_some_and(|row| same_entry(&scope.source, &row.entry))
        && ancestry
            .iter()
            .any(|row| same_entry(&scope.browse, &row.entry))
        && ancestry.windows(2).all(|pair| {
            pair[0].entry.parent == Some(pair[1].entry.id)
                && pair[0].entry.path.parent() == Some(&pair[1].entry.path)
        })
}

fn validate_window(
    scope: &CandidateScope,
    rank: &CandidateRankSpec,
    page: &CandidateRanked,
    group_path: Option<&std::path::Path>,
    report_total: u64,
) -> Result<(), CandidateError> {
    let rows = &page.candidates;
    if rows.len() > rank.limit as usize
        || (rows.len() as u64) > page.total
        || page.total > report_total
        || page.previous.is_some_and(|previous| {
            rows.first()
                .is_none_or(|row| row.indexed.entry.id != previous)
        })
        || page
            .next
            .is_some_and(|next| rows.last().is_none_or(|row| row.indexed.entry.id != next))
        || !unique_ids(rows.iter().map(|row| row.indexed.entry.id))
        || rows.windows(2).any(|pair| {
            let first = &pair[0].indexed.entry;
            let second = &pair[1].indexed.entry;
            (&first.path, first.id) >= (&second.path, second.id)
        })
        || rows.iter().any(|row| {
            let entry = &row.indexed.entry;
            !scope.contains(entry)
                || rank.after == Some(entry.id)
                || rank.before == Some(entry.id)
                || group_path
                    .is_some_and(|group| entry.path == group || !entry.path.starts_with(group))
        })
    {
        return Err(CandidateError::Inconsistent);
    }
    Ok(())
}
