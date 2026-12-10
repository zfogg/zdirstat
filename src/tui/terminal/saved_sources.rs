//! Retained source views stay inert until their exact baseline has replayed.
//! The indexed source-switch controls remain disabled until the host uses this.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    cleanup::{FilesystemMark, IndexedMarkWithReasons},
    index::Revision,
    snapshot::Entry,
    tui::{
        HistoryError, MapState, PagedHistory,
        paged_interest::InterestToken,
        paged_live::{PagedFeed, PagedSnapshot, PagedView},
        paged_projection::MAX_TRACKED,
    },
};

const MAX_SOURCES: usize = 16;

/// An evicted or unprovable saved view is unresolved, not a fresh baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReturnError {
    Missing,
    Evidence(HistoryError),
    WrongSource,
    UnresolvedMarks,
    TokenExhausted,
}

/// Source and mark evidence proven at the same committed revision.
#[allow(
    dead_code,
    reason = "Used by the upcoming multi-source review coordinator"
)]
pub(super) struct VerifiedMarkScope {
    pub root: Entry,
    pub revision: Revision,
    pub marks: Vec<IndexedMarkWithReasons>,
    pub orders: Vec<Option<usize>>,
}

pub(super) struct SavedSource {
    pub frame: Arc<PagedSnapshot>,
    pub state: MapState,
    pub history: PagedHistory,
    interests: Result<Vec<Entry>, HistoryError>,
    unresolved_marks: usize,
    unresolved_quarantined: bool,
    offer: Option<InterestToken>,
    invalidated: bool,
}

impl SavedSource {
    /// A bounded proof-only copy leaves the user's retained navigation history
    /// in place while background capture starts or is cancelled.
    #[allow(
        dead_code,
        reason = "Used by the upcoming multi-source review coordinator"
    )]
    pub fn proof_copy(&self) -> Self {
        Self {
            frame: self.frame.clone(),
            state: self.state.clone(),
            history: PagedHistory::default(),
            interests: self.interests.clone(),
            unresolved_marks: self.unresolved_marks,
            unresolved_quarantined: self.unresolved_quarantined,
            offer: None,
            invalidated: self.invalidated,
        }
    }
    /// All extra identities must be captured at the frame's watermark. Callers
    /// must quarantine any mark for which they do not have such evidence.
    pub fn capture(
        frame: Arc<PagedSnapshot>,
        state: MapState,
        history: PagedHistory,
        extra_revision: Revision,
        extras: Vec<Entry>,
        unresolved_marks: usize,
        unresolved_quarantined: bool,
    ) -> Self {
        let revision = frame.page.watermark;
        let interests = (|| {
            if extra_revision != revision {
                return Err(HistoryError::StaleRevision);
            }
            let mut combined: BTreeMap<_, _> = history
                .view_interests_at(&state, &frame.snapshot, revision)?
                .into_iter()
                .map(|entry| (entry.id, entry))
                .collect();
            for entry in extras {
                if entry.object.is_none() {
                    return Err(HistoryError::UnresolvedEntry(entry.id));
                }
                if let Some(old) = combined.insert(entry.id, entry.clone())
                    && old != entry
                {
                    return Err(HistoryError::ReplacedEntry(entry.id));
                }
                if combined.len() > MAX_TRACKED {
                    return Err(HistoryError::TooManyInterests);
                }
            }
            Ok(combined.into_values().collect())
        })();
        Self {
            frame,
            state,
            history,
            interests,
            unresolved_marks,
            unresolved_quarantined,
            offer: None,
            invalidated: false,
        }
    }

    /// Publish the saved page and evidence as one fenced worker interest. This
    /// starts replay but deliberately does not install the saved state.
    pub fn offer(&mut self, feed: &PagedFeed) -> Result<InterestToken, ReturnError> {
        if self.invalidated {
            return Err(ReturnError::Missing);
        }
        if self.frame.request.root != self.frame.snapshot.root().path
            || self.frame.page.directory.entry.id != self.state.root()
        {
            return Err(ReturnError::WrongSource);
        }
        if self.unresolved_marks > 0 && !self.unresolved_quarantined {
            return Err(ReturnError::UnresolvedMarks);
        }
        let interests = self.interests.clone().map_err(ReturnError::Evidence)?;
        let token = feed
            .offer_saved_baseline(
                self.frame.clone(),
                interests,
                self.unresolved_marks,
                self.unresolved_quarantined,
            )
            .ok_or(ReturnError::TokenExhausted)?;
        self.offer = Some(token);
        Ok(token)
    }

    /// Return only identities proven at the displayed watermark.
    pub fn proven_entries(&self, view: &PagedView) -> Result<Vec<Entry>, ReturnError> {
        let revision = view.observed.ok_or(ReturnError::Missing)?;
        if revision == self.frame.page.watermark {
            return self.interests.clone().map_err(ReturnError::Evidence);
        }
        view.interest_evidence
            .as_ref()
            .filter(|(at, _)| *at == revision)
            .map(|(_, entries)| entries.clone())
            .ok_or(ReturnError::Missing)
    }

    /// Freeze only mark-specific evidence after the saved baseline has replayed.
    /// Callers must still fence the complete selection and all source scopes.
    #[allow(
        dead_code,
        reason = "Used by the upcoming multi-source review coordinator"
    )]
    pub fn verify_marks_at(
        &mut self,
        feed: &PagedFeed,
        view: &PagedView,
        target: Revision,
        marks: &[FilesystemMark],
        evidence: &HashMap<PathBuf, (Revision, Entry)>,
        quarantined: &HashSet<PathBuf>,
    ) -> Result<VerifiedMarkScope, ReturnError> {
        if marks.is_empty() || marks.len() > MAX_TRACKED || !self.observe(feed, view) {
            return Err(ReturnError::UnresolvedMarks);
        }
        if view.observed != Some(target) {
            return Err(ReturnError::Missing);
        }
        let frame = view.frame.as_ref().ok_or(ReturnError::Missing)?;
        if frame.page.watermark != target {
            return Err(ReturnError::Missing);
        }
        let original = self.frame.snapshot.root();
        let root = frame.snapshot.root();
        if root.path != original.path
            || root.id != original.id
            || root.object.is_none()
            || root.object != original.object
            || root.created_at != original.created_at
            || root.stale
        {
            return Err(ReturnError::WrongSource);
        }
        let baseline = self
            .interests
            .as_ref()
            .map_err(|error| ReturnError::Evidence(error.clone()))?;
        let proven = self.proven_entries(view)?;
        let baseline_by_id: BTreeMap<_, _> =
            baseline.iter().map(|entry| (entry.id, entry)).collect();
        let proven_by_id: BTreeMap<_, _> = proven.iter().map(|entry| (entry.id, entry)).collect();
        if baseline_by_id.len() != baseline.len() || proven_by_id.len() != proven.len() {
            return Err(ReturnError::UnresolvedMarks);
        }
        let mut result = Vec::with_capacity(marks.len());
        let mut seen = HashSet::new();
        for mark in marks {
            if mark.source_root() != root.path
                || quarantined.contains(mark.path())
                || !seen.insert(mark.path())
            {
                return Err(ReturnError::UnresolvedMarks);
            }
            let (revision, original_entry) = evidence
                .get(mark.path())
                .ok_or(ReturnError::UnresolvedMarks)?;
            if *revision != self.frame.page.watermark
                || !mark.matches_in(&self.frame.snapshot, original_entry)
                || baseline_by_id.get(&original_entry.id).copied() != Some(original_entry)
                || !proven_by_id
                    .get(&original_entry.id)
                    .is_some_and(|entry| mark.matches_in(&frame.snapshot, entry) && !entry.stale)
            {
                return Err(ReturnError::UnresolvedMarks);
            }
            result.push(IndexedMarkWithReasons {
                mark: mark
                    .indexed_evidence(root)
                    .ok_or(ReturnError::UnresolvedMarks)?,
                reasons: mark.reasons().to_vec(),
            });
        }
        Ok(VerifiedMarkScope {
            root: root.clone(),
            revision: target,
            marks: result,
            orders: marks.iter().map(FilesystemMark::selection_order).collect(),
        })
    }

    pub fn into_state(self) -> (MapState, PagedHistory) {
        (self.state, self.history)
    }

    /// A caller must deliver every observed transition before acknowledging it.
    /// Any transition invalidates this retained view conservatively; a later
    /// matching page alone cannot restore continuity.
    pub fn observe(&mut self, feed: &PagedFeed, view: &PagedView) -> bool {
        if !view.identity_changes.is_empty() {
            self.invalidated = true;
        }
        let Some(token) = self.offer else {
            return false;
        };
        if self.invalidated || view.interest_ready != Some(token) || !feed.interest_ready(view) {
            return false;
        }
        view.frame.as_ref().is_some_and(|current| {
            current.snapshot.root().path == self.frame.snapshot.root().path
                && current.request == self.frame.request
                && current.page.watermark >= self.frame.page.watermark
                && view.observed == Some(current.page.watermark)
        })
    }
}

#[derive(Default)]
pub(super) struct SavedSources(VecDeque<SavedSource>);

impl SavedSources {
    /// Returns the evicted source so its caller can surface unresolved history.
    pub fn save(&mut self, value: SavedSource) -> Option<PathBuf> {
        let path = value.frame.snapshot.root().path.clone();
        self.0.retain(|old| old.frame.snapshot.root().path != path);
        self.0.push_back(value);
        (self.0.len() > MAX_SOURCES).then(|| {
            self.0
                .pop_front()
                .unwrap()
                .frame
                .snapshot
                .root()
                .path
                .clone()
        })
    }

    pub fn take(&mut self, source: &Path) -> Option<SavedSource> {
        let index = self
            .0
            .iter()
            .position(|saved| saved.frame.snapshot.root().path == source)?;
        self.0.remove(index)
    }

    #[allow(
        dead_code,
        reason = "Source-return controls remain disabled until replay recovery is integrated"
    )]
    pub fn get_mut(&mut self, source: &Path) -> Result<&mut SavedSource, ReturnError> {
        self.0
            .iter_mut()
            .find(|saved| saved.frame.snapshot.root().path == source)
            .ok_or(ReturnError::Missing)
    }
}
