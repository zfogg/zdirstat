use std::path::{Component, PathBuf};

use crate::{
    api::{Client, Query, QueryRequest},
    cleanup::{FilesystemMark, IndexedMarkWithReasons, IndexedMarks},
    index::Revision,
    snapshot::{Entry, EntryKind},
};

use super::{RankedTypeMarks, RankedTypeSession, RemoteTypeError, TypeScope, check_watermark};

const MARK_BATCH: usize = 512;

/// The exact displayed index scope for a cleanup review capture.
#[derive(Clone)]
pub struct IndexedCaptureScope {
    source: Entry,
    browse: Entry,
    watermark: Revision,
}

impl IndexedCaptureScope {
    pub fn new(
        source: &Entry,
        browse: &Entry,
        watermark: Revision,
    ) -> Result<Self, RemoteTypeError> {
        if source.parent.is_some()
            || source.kind != EntryKind::Directory
            || browse.kind != EntryKind::Directory
            || source.object.is_none()
            || browse.object.is_none()
            || !source.path.is_absolute()
            || !browse.path.starts_with(&source.path)
            || browse
                .path
                .components()
                .any(|part| part == Component::ParentDir)
            || (source.path == browse.path && !same_entry(source, browse))
        {
            return Err(RemoteTypeError::IncompleteScope);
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

    pub fn matches(&self, source: &Entry, browse: &Entry, watermark: Revision) -> bool {
        self.watermark == watermark
            && same_entry(&self.source, source)
            && same_entry(&self.browse, browse)
    }

    fn matches_types(&self, types: &TypeScope) -> bool {
        !types.read_only
            && types.revision == Some(self.watermark)
            && types.source == self.source.path
            && types.source_object == self.source.object
            && types.browse_path == self.browse.path
            && types.browse_object == self.browse.object
            && types.root == self.browse.id
    }

    async fn check(&self, client: &Client) -> Result<(), RemoteTypeError> {
        let pinned = client
            .query(&QueryRequest {
                root: self.source.path.clone(),
                watermark: Some(self.watermark),
                query: Query::Ancestry { id: self.browse.id },
            })
            .await?;
        check_watermark(pinned.watermark, self.watermark)?;
        if pinned.next.is_some()
            || pinned
                .entries
                .first()
                .is_none_or(|row| !same_entry(&row.entry, &self.browse))
            || pinned
                .entries
                .last()
                .is_none_or(|row| !same_entry(&row.entry, &self.source))
            || pinned.entries.windows(2).any(|pair| {
                let child = &pair[0].entry;
                let parent = &pair[1].entry;
                parent.kind != EntryKind::Directory
                    || child.parent != Some(parent.id)
                    || child.path.parent() != Some(parent.path.as_path())
            })
        {
            return Err(RemoteTypeError::IncompleteScope);
        }
        Ok(())
    }
}

fn same_entry(left: &Entry, right: &Entry) -> bool {
    left.id == right.id
        && left.path == right.path
        && left.parent == right.parent
        && left.kind == right.kind
        && left.object == right.object
        && left.created_at == right.created_at
}

/// The host freezes its current selection before sending this owned request.
/// Indexed capture produces review evidence with no native execution authority.
pub struct IndexedCaptureRequest {
    pub directory: PathBuf,
    pub scope: IndexedCaptureScope,
    pub filesystem: Vec<FilesystemMark>,
    pub types: Option<RankedTypeMarks>,
}

pub struct CapturedIndexedMarks {
    pub scope: IndexedCaptureScope,
    pub marks: IndexedMarks,
}

/// Resolve previously proven native cohort keys through a new revision-pinned
/// ranked session. The caller must prove scope continuity before calling.
/// A started session is closed on success, failure, or cooperative cancellation;
/// a close failure is returned even when capture itself also failed. The caller
/// must signal cancellation and await this future rather than dropping it.
#[allow(dead_code, reason = "Awaiting prior-scope Types integration")]
pub(crate) async fn capture_proven_type_scope(
    client: &Client,
    directory: PathBuf,
    source: &Entry,
    browse: &Entry,
    revision: Revision,
    keys: std::collections::BTreeSet<super::TypeKey>,
    mut cancelled: tokio::sync::watch::Receiver<bool>,
) -> Result<crate::cleanup::IndexedScopeMarks, String> {
    if keys.is_empty() || keys.len() > crate::tui::paged_projection::MAX_TRACKED {
        return Err("invalid number of marked file types".into());
    }
    let scope =
        IndexedCaptureScope::new(source, browse, revision).map_err(|error| error.to_string())?;
    if *cancelled.borrow() {
        return Err("file-type capture cancelled".into());
    }
    // Wait for the start response even after cancellation so that any returned
    // session ID can be closed. A failed start may have unknown remote ownership.
    let mut lease = super::TypeSessionLease::start(client, source, browse, revision)
        .await
        .map_err(|error| {
            format!("file-type session start failed; ownership may be unknown: {error}")
        })?;
    let built = if *cancelled.borrow() {
        Err("file-type capture cancelled".to_owned())
    } else {
        tokio::select! {
            biased;
            _ = cancelled.changed() => Err("file-type capture cancelled".to_owned()),
            result = super::build(client, lease.request(), browse, revision) => result.map_err(|error| error.to_string()),
        }
    };
    let summary = match built {
        Ok(summary)
            if summary.directory.entry.coverage == crate::snapshot::Coverage::Complete
                && !summary.directory.entry.stale =>
        {
            summary
        }
        other => {
            let error = other
                .err()
                .unwrap_or_else(|| "file-type scope is incomplete".into());
            return match lease.close(client, revision).await {
                Ok(()) => Err(error),
                Err(close) => Err(format!("{error}; file-type session close failed: {close}")),
            };
        }
    };
    let session = RankedTypeSession::from_ready(lease, source, browse, revision, summary);
    let marks = super::RankedTypeMarks {
        scope: session.scope().clone(),
        keys,
    };
    let result = if *cancelled.borrow() {
        Err("file-type capture cancelled".to_owned())
    } else {
        tokio::select! {
            biased;
            _ = cancelled.changed() => Err("file-type capture cancelled".to_owned()),
            result = capture(client, Some(&session), IndexedCaptureRequest {
                directory, scope, filesystem: Vec::new(), types: Some(marks),
            }) => result.map_err(|error| error.to_string()),
        }
    };
    let closed = session.close(client).await;
    match (result, closed) {
        (Ok(captured), Ok(())) => Ok(crate::cleanup::IndexedScopeMarks {
            root: captured.scope.source().clone(),
            marks: captured.marks,
        }),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(close)) => Err(format!("file-type session close failed: {close}")),
        (Err(error), Err(close)) => {
            Err(format!("{error}; file-type session close failed: {close}"))
        }
    }
}

pub(super) async fn capture(
    client: &Client,
    session: Option<&RankedTypeSession>,
    request: IndexedCaptureRequest,
) -> Result<CapturedIndexedMarks, RemoteTypeError> {
    let IndexedCaptureRequest {
        directory,
        scope,
        filesystem,
        types,
    } = request;
    let types = if let Some(types) = &types {
        if types.scope().revision != Some(scope.watermark) {
            return Err(RemoteTypeError::Changed);
        }
        let session = session.ok_or(RemoteTypeError::IncompleteScope)?;
        if !scope.matches_types(types.scope()) || session.scope() != types.scope() {
            return Err(RemoteTypeError::IncompleteScope);
        }
        Some((types, session))
    } else {
        None
    };
    scope.check(client).await?;
    let mut marks = IndexedMarks::new(&directory, &scope.source.path, scope.watermark)
        .map_err(RemoteTypeError::ReviewStorage)?;
    for batch in filesystem.chunks(MARK_BATCH) {
        let evidence = batch
            .iter()
            .map(|mark| {
                mark.indexed_evidence(&scope.source)
                    .filter(|evidence| evidence.object.is_some())
                    .map(|evidence| IndexedMarkWithReasons {
                        mark: evidence,
                        reasons: mark.reasons().to_vec(),
                    })
                    .ok_or(RemoteTypeError::IncompleteScope)
            })
            .collect::<Result<Vec<_>, _>>()?;
        marks
            .append_with_reasons(&scope.source.path, scope.watermark, &evidence)
            .map_err(RemoteTypeError::ReviewStorage)?;
        for mark in batch {
            if let Some(order) = mark.selection_order() {
                marks
                    .set_review_order(mark.path(), order)
                    .map_err(RemoteTypeError::ReviewStorage)?;
            }
        }
        tokio::task::yield_now().await;
    }
    if let Some((types, session)) = types {
        let frozen = session.freeze_review(client, types).await?;
        marks = frozen.resolve_into_indexed_marks(client, marks).await?;
    }
    scope.check(client).await?;
    Ok(CapturedIndexedMarks { scope, marks })
}
