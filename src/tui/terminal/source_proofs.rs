//! Bounded, nonblocking replay of mark-specific evidence for cleanup capture.
//!
//! The host owns the selection/revision fence and must cancel this coordinator
//! if the user changes the frozen selection, scope, or displayed revision.

#![allow(dead_code, reason = "Awaiting terminal multi-source review wiring")]

use std::{
    collections::{HashMap, HashSet},
    io,
    path::PathBuf,
    time::{Duration, Instant},
};

use crate::{
    api::Client,
    cleanup::FilesystemMark,
    index::Revision,
    snapshot::Entry,
    tui::{paged_live::PagedFeed, paged_projection::MAX_TRACKED},
};

use super::saved_sources::{ReturnError, SavedSource, VerifiedMarkScope};

const MAX_SOURCES: usize = 16;

pub(super) struct ProofInput {
    pub saved: SavedSource,
    pub marks: Vec<FilesystemMark>,
    pub evidence: HashMap<PathBuf, (Revision, Entry)>,
    pub quarantined: HashSet<PathBuf>,
}

struct SourceProof {
    saved: SavedSource,
    feed: PagedFeed,
    marks: Vec<FilesystemMark>,
    evidence: HashMap<PathBuf, (Revision, Entry)>,
    quarantined: HashSet<PathBuf>,
    ready: Option<VerifiedMarkScope>,
}

pub(super) struct SourceProofs {
    target: Revision,
    deadline: Instant,
    sources: Vec<SourceProof>,
}

pub(super) struct ProofStartError {
    pub error: io::Error,
    pub saved: Vec<SavedSource>,
}

impl SourceProofs {
    pub fn start(
        client: &Client,
        inputs: Vec<ProofInput>,
        target: Revision,
        interval: Duration,
        timeout: Duration,
    ) -> Result<Self, ProofStartError> {
        if inputs.is_empty()
            || inputs.len() > MAX_SOURCES
            || inputs.iter().map(|input| input.marks.len()).sum::<usize>() > MAX_TRACKED
        {
            return Err(ProofStartError {
                error: io::Error::other("too many or no source marks"),
                saved: inputs.into_iter().map(|input| input.saved).collect(),
            });
        }
        let mut roots = HashSet::new();
        if inputs.iter().any(|input| {
            input.marks.is_empty()
                || !roots.insert(input.saved.frame.snapshot.root().path.clone())
                || input.saved.frame.page.watermark > target
        }) {
            return Err(ProofStartError {
                error: io::Error::other("source baseline is invalid"),
                saved: inputs.into_iter().map(|input| input.saved).collect(),
            });
        }
        let mut sources = Vec::with_capacity(inputs.len());
        let mut remaining = inputs.into_iter();
        while let Some(mut input) = remaining.next() {
            let feed = match PagedFeed::start_with_canonical(
                client.clone(),
                input.saved.frame.request.clone(),
                None,
                interval,
            ) {
                Ok(feed) => feed,
                Err(error) => {
                    let saved = sources
                        .into_iter()
                        .map(|source: SourceProof| source.saved)
                        .chain(std::iter::once(input.saved))
                        .chain(remaining.map(|input| input.saved))
                        .collect();
                    return Err(ProofStartError { error, saved });
                }
            };
            if input.saved.offer(&feed).is_err() {
                let saved = sources
                    .into_iter()
                    .map(|source: SourceProof| source.saved)
                    .chain(std::iter::once(input.saved))
                    .chain(remaining.map(|input| input.saved))
                    .collect();
                return Err(ProofStartError {
                    error: io::Error::other("source evidence is unavailable"),
                    saved,
                });
            }
            sources.push(SourceProof {
                saved: input.saved,
                feed,
                marks: input.marks,
                evidence: input.evidence,
                quarantined: input.quarantined,
                ready: None,
            });
        }
        Ok(Self {
            target,
            deadline: Instant::now() + timeout,
            sources,
        })
    }

    /// Poll from the existing event loop. No worker result is accepted until
    /// every source has replayed to the same frozen revision.
    pub fn poll(&mut self) -> Result<Option<Vec<VerifiedMarkScope>>, ReturnError> {
        if Instant::now() >= self.deadline {
            return Err(ReturnError::Missing);
        }
        for source in &mut self.sources {
            if source.ready.is_some() {
                continue;
            }
            source.feed.poll_stage();
            let view = source.feed.view.borrow_and_update().clone();
            if !view.identity_changes.is_empty() {
                return Err(ReturnError::UnresolvedMarks);
            }
            if let Some(revision) = view.transition_revision {
                source
                    .feed
                    .acknowledge_identities(revision, view.transition_epoch);
            }
            if view.observed.is_some_and(|revision| revision > self.target) {
                return Err(ReturnError::Missing);
            }
            if view.observed != Some(self.target) || !source.feed.interest_ready(&view) {
                continue;
            }
            source.ready = Some(source.saved.verify_marks_at(
                &source.feed,
                &view,
                self.target,
                &source.marks,
                &source.evidence,
                &source.quarantined,
            )?);
        }
        if self.sources.iter().any(|source| source.ready.is_none()) {
            return Ok(None);
        }
        Ok(Some(
            self.sources
                .iter_mut()
                .map(|source| source.ready.take().expect("all sources ready"))
                .collect(),
        ))
    }

    /// Return saved views even on cancellation so navigating away does not
    /// silently discard independently retained source histories.
    pub fn into_saved(self) -> Vec<SavedSource> {
        self.sources
            .into_iter()
            .map(|source| source.saved)
            .collect()
    }
}
