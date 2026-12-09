//! Revision-pinned candidate report, pane and worker. The host owns shared marks.
mod pane;
mod session;
mod worker;

pub use pane::{CandidateNavigation, CandidatePane, CandidatePaneState};
pub use worker::{CandidateEvent, CandidateOutcome, CandidateWorker};

use std::{collections::HashSet, path::Component};

use crate::{
    api::{self, CandidateRules},
    cleanup::FilesystemMark,
    index::{
        Revision,
        candidate_stage::{
            CandidateEvidence, CandidateRankSpec, CandidateRanked, CandidateSearchResult,
            CandidateSearchSpec, CandidateSummary,
        },
    },
    snapshot::{Bytes, Coverage, Entry, EntryId, EntryKind},
};

#[derive(Debug, thiserror::Error)]
pub enum CandidateError {
    #[error("The index changed. Refresh candidates.")]
    Changed,
    #[error("The index does not have the evidence needed for a candidate report.")]
    EvidenceUnavailable,
    #[error("The candidate report expired. Reload candidates.")]
    SessionUnavailable,
    #[error("The candidate request expired. Try again.")]
    RequestUnavailable,
    #[error("The candidate scope has no verified identity.")]
    InvalidScope,
    #[error("A marked candidate is missing, changed, or has incomplete evidence.")]
    InvalidMark,
    #[error("The server returned incomplete or inconsistent candidate evidence.")]
    Inconsistent,
    #[error("The candidate service could not complete this request.")]
    Api(#[source] api::Error),
}

impl From<api::Error> for CandidateError {
    fn from(error: api::Error) -> Self {
        if error.watermark_changed() {
            return Self::Changed;
        }
        match &error {
            api::Error::Response {
                status: 422, code, ..
            } if code == "candidate_evidence_unavailable" => Self::EvidenceUnavailable,
            api::Error::Response {
                status: 404, code, ..
            } if code == "missing_candidate_session" => Self::SessionUnavailable,
            api::Error::Response {
                status: 404, code, ..
            } if matches!(
                code.as_str(),
                "missing_candidate_rank"
                    | "missing_candidate_search"
                    | "missing_candidate_estimate"
            ) =>
            {
                Self::RequestUnavailable
            }
            _ => Self::Api(error),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CandidateScope {
    source: Entry,
    browse: Entry,
    watermark: Revision,
}

impl CandidateScope {
    pub fn new(
        source: &Entry,
        browse: &Entry,
        watermark: Revision,
    ) -> Result<Self, CandidateError> {
        if source.kind != EntryKind::Directory
            || source.parent.is_some()
            || browse.kind != EntryKind::Directory
            || !source.path.is_absolute()
            || !browse.path.starts_with(&source.path)
            || browse
                .path
                .components()
                .any(|part| part == Component::ParentDir)
            || (source.path == browse.path && !same_entry(source, browse))
        {
            return Err(CandidateError::InvalidScope);
        }
        Ok(Self {
            source: source.clone(),
            browse: browse.clone(),
            watermark,
        })
    }

    pub fn source(&self) -> &Entry {
        &self.source
    }

    pub fn browse(&self) -> &Entry {
        &self.browse
    }

    pub fn watermark(&self) -> Revision {
        self.watermark
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.watermark == other.watermark
            && same_entry(&self.source, &other.source)
            && same_entry(&self.browse, &other.browse)
    }

    fn same_browse(&self, other: &Self) -> bool {
        self.source.object.is_some()
            && self.browse.object.is_some()
            && same_entry(&self.source, &other.source)
            && same_entry(&self.browse, &other.browse)
    }

    fn contains(&self, entry: &Entry) -> bool {
        entry.path.starts_with(&self.browse.path)
            && entry
                .path
                .components()
                .all(|part| part != Component::ParentDir)
    }

    fn markable(&self, row: &CandidateEvidence) -> bool {
        self.source.object.is_some()
            && self.browse.object.is_some()
            && self.contains(&row.indexed.entry)
            && row.coverage == Coverage::Complete
            && !row.indexed.entry.stale
            && matches!(
                row.indexed.entry.kind,
                EntryKind::File | EntryKind::Directory
            )
    }
}

fn same_entry(left: &Entry, right: &Entry) -> bool {
    left.id == right.id
        && left.path == right.path
        && left.kind == right.kind
        && left.object == right.object
        && left.created_at == right.created_at
}

pub struct CandidateWindowRequest {
    pub scope: CandidateScope,
    pub rules: CandidateRules,
    pub rank: CandidateRankSpec,
}

pub struct CandidateRefreshRequest {
    window: CandidateWindowRequest,
    focus: CandidateFocus,
}

struct CandidateFocus {
    selected: Option<Entry>,
    groups: Vec<CandidateGroup>,
    original: Option<CandidateOrigin>,
}

#[derive(Clone)]
struct CandidateGroup {
    entry: Entry,
    origin: Option<CandidateOrigin>,
}

#[derive(Clone)]
struct CandidateOrigin {
    watermark: Revision,
    rank: CandidateRankSpec,
}

#[non_exhaustive]
pub struct CandidateWindow {
    pub summary: CandidateSummary,
    pub rank: CandidateRankSpec,
    pub page: CandidateRanked,
    group_entry: Option<Entry>,
    restored_groups: Option<Vec<CandidateGroup>>,
    selected_index: Option<usize>,
}

pub struct CandidateSearchRequest {
    pub scope: CandidateScope,
    pub rules: CandidateRules,
    pub search: CandidateSearchSpec,
}

#[derive(Debug)]
pub struct CandidateSearchWindow {
    pub reference_at: std::time::SystemTime,
    pub page: CandidateSearchResult,
}

/// A captured selection from the host. IDs are only lookup keys; the marks
/// carry the full path and filesystem identity needed to verify each result.
pub struct CandidateReviewRequest {
    pub scope: CandidateScope,
    pub rules: CandidateRules,
    pub marks: Vec<(EntryId, FilesystemMark)>,
}

pub struct CandidateMarkIntent {
    pub scope: CandidateScope,
    pub entry: EntryId,
    pub mark: FilesystemMark,
}

pub struct CandidateReviewEvidence {
    /// This is a reclaim estimate of the captured candidates, in allocated
    /// bytes. The host still prepares and revalidates its own cleanup plan.
    pub estimated_reclaim: Bytes,
    pub validated_marks: usize,
}

fn unique_ids(ids: impl Iterator<Item = EntryId>) -> bool {
    let mut seen = HashSet::new();
    ids.into_iter().all(|id| seen.insert(id))
}
