//! Frozen multi-root indexed review and its all-scope preflight.

use std::{io, path::PathBuf};

use crate::{
    index::{Revision, selection::InventoryEntry},
    snapshot::{ByteMetric, EntryId},
    util::sort::SortOrder,
};

use super::{
    CleanupMode, CleanupOutcome, ConfirmedIndexedReview, IndexedCleanupItem, IndexedCleanupName,
    IndexedCleanupResults, IndexedDockerMarks, IndexedEvidenceError, IndexedNameState,
    IndexedReview, MixedDockerResult,
};
use crate::docker::{DockerEngine, DockerObjectRef};

fn check_limit(limit: u32) -> io::Result<()> {
    if limit == 0 || limit > 128 {
        Err(io::Error::other("invalid cleanup page size"))
    } else {
        Ok(())
    }
}

fn merge_page<T>(
    merged: &mut Vec<T>,
    page: Vec<T>,
    limit: u32,
    before: bool,
    key: impl Fn(&T) -> EntryId,
) {
    merged.extend(page);
    merged.sort_by_key(key);
    let excess = merged.len().saturating_sub(limit as usize);
    if before {
        drop(merged.drain(..excess));
    } else {
        merged.truncate(limit as usize);
    }
}

/// One review of disjoint indexed source scopes and the frozen Docker marks.
/// A caller must normalize overlapping source roots before constructing it.
/// Active scopes must come from clones of the same API client so equal entry
/// IDs cannot be mistaken for one another across independently opened sources.
pub struct IndexedReviewUnion {
    scopes: Vec<IndexedReview>,
    docker: IndexedDockerMarks,
    revision: Revision,
    mode: CleanupMode,
}

impl IndexedReviewUnion {
    pub(crate) fn review_inventory_count(&self) -> io::Result<u64> {
        self.scopes.iter().try_fold(0u64, |total, scope| {
            total
                .checked_add(scope.evidence().review_inventory_count()?)
                .ok_or_else(|| io::Error::other("too many review names"))
        })
    }

    pub(crate) fn review_inventory_page(
        &self,
        marks: &[super::IndexedMarks],
        order: SortOrder,
        anchor: Option<EntryId>,
        reverse: bool,
        limit: u32,
    ) -> io::Result<(Vec<super::indexed_evidence::IndexedReviewEntry>, u64)> {
        check_limit(limit)?;
        let store_for = |scope: &IndexedReview| {
            marks
                .iter()
                .find(|store| Some(store.root()) == scope.source_root())
        };
        let anchor = if let Some(id) = anchor {
            let mut found = None;
            for scope in &self.scopes {
                if let Some(entry) = scope
                    .evidence()
                    .review_inventory_entry(id, store_for(scope))?
                    && found.replace(entry).is_some()
                {
                    return Err(io::Error::other("duplicate indexed review identity"));
                }
            }
            Some(found.ok_or_else(|| io::Error::other("invalid indexed review cursor"))?)
        } else {
            None
        };
        let compare = |a: &super::indexed_evidence::IndexedReviewEntry,
                       b: &super::indexed_evidence::IndexedReviewEntry| {
            crate::util::sort::compare(a, b, order, ByteMetric::Apparent)
                .then_with(|| a.item.indexed.entry.id.cmp(&b.item.indexed.entry.id))
        };
        let mut merged = Vec::new();
        let mut total = 0u64;
        for scope in &self.scopes {
            let (page, count) = scope.evidence().review_inventory_page(
                order,
                store_for(scope),
                anchor.as_ref(),
                reverse,
                limit,
            )?;
            total = total
                .checked_add(count)
                .ok_or_else(|| io::Error::other("too many review names"))?;
            merged.extend(page);
            merged.sort_by(&compare);
            if merged.len() > limit as usize {
                if reverse {
                    merged.drain(..merged.len() - limit as usize);
                } else {
                    merged.truncate(limit as usize);
                }
            }
        }
        Ok((merged, total))
    }

    pub fn new(scopes: Vec<IndexedReview>, docker: IndexedDockerMarks) -> io::Result<Self> {
        let revision = scopes
            .first()
            .ok_or_else(|| io::Error::other("indexed union has no filesystem scope"))?
            .evidence()
            .watermark();
        if !docker.is_frozen() {
            return Err(io::Error::other("Docker selection is incomplete"));
        }
        let mut roots: Vec<PathBuf> = Vec::with_capacity(scopes.len());
        let mut resolved_roots: Vec<PathBuf> = Vec::with_capacity(scopes.len());
        for scope in &scopes {
            if scope.evidence().watermark() != revision
                || scope.mode() != CleanupMode::Trash
                || !scope.same_source(&scopes[0])
            {
                return Err(io::Error::other(
                    "indexed union sources, revisions, or modes differ",
                ));
            }
            let root = scope
                .source_root()
                .ok_or_else(|| io::Error::other("indexed union root is unavailable"))?;
            if roots
                .iter()
                .any(|other| root.starts_with(other) || other.starts_with(root))
            {
                return Err(io::Error::other(
                    "indexed union roots must first be normalized",
                ));
            }
            roots.push(root.to_owned());
            if let Some(resolved) = scope.resolved_root() {
                if resolved_roots
                    .iter()
                    .any(|other| resolved.starts_with(other) || other.starts_with(resolved))
                {
                    return Err(io::Error::other("native cleanup roots overlap"));
                }
                resolved_roots.push(resolved.to_owned());
            }
        }
        Ok(Self {
            scopes,
            docker,
            revision,
            mode: CleanupMode::Trash,
        })
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }
    pub fn scopes(&self) -> &[IndexedReview] {
        &self.scopes
    }
    pub fn docker(&self) -> &IndexedDockerMarks {
        &self.docker
    }
    pub fn mode(&self) -> CleanupMode {
        self.mode
    }

    pub fn target_count(&self) -> io::Result<u64> {
        self.scopes.iter().try_fold(0u64, |count, scope| {
            count
                .checked_add(scope.evidence().target_count()?)
                .ok_or_else(|| io::Error::other("too many cleanup targets"))
        })
    }

    pub fn targets_page(
        &self,
        cursor: Option<EntryId>,
        limit: u32,
        before: bool,
    ) -> io::Result<Vec<InventoryEntry>> {
        check_limit(limit)?;
        let mut merged = Vec::new();
        for scope in &self.scopes {
            let page = if before {
                scope.evidence().targets_before(cursor, limit)?
            } else {
                scope.evidence().targets_page(cursor, limit)?
            };
            merge_page(&mut merged, page, limit, before, |member| member.owner);
        }
        Ok(merged)
    }

    pub fn target_members_page(
        &self,
        owner: EntryId,
        cursor: Option<EntryId>,
        limit: u32,
        before: bool,
    ) -> io::Result<Vec<InventoryEntry>> {
        check_limit(limit)?;
        let mut found = None;
        for scope in &self.scopes {
            if scope.evidence().target_member_count(owner)? != 0 {
                if found.is_some() {
                    return Err(io::Error::other("duplicate indexed target identity"));
                }
                found = Some(if before {
                    scope
                        .evidence()
                        .target_members_before(owner, cursor, limit)?
                } else {
                    scope.evidence().target_members_page(owner, cursor, limit)?
                });
            }
        }
        found.ok_or_else(|| io::Error::other("indexed target is unavailable"))
    }

    pub fn target_member_count(&self, owner: EntryId) -> io::Result<u64> {
        let mut found = 0;
        for scope in &self.scopes {
            let count = scope.evidence().target_member_count(owner)?;
            if count != 0 && found != 0 {
                return Err(io::Error::other("duplicate indexed target identity"));
            }
            if count != 0 {
                found = count;
            }
        }
        if found == 0 {
            Err(io::Error::other("indexed target is unavailable"))
        } else {
            Ok(found)
        }
    }

    /// Multiple scopes may contain hard links to the same allocation. Do not
    /// add per-scope estimates until those identities have been unioned.
    pub fn reclaim_estimate_cancellable(
        &self,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<crate::snapshot::Bytes> {
        if self.scopes.len() == 1 {
            self.scopes[0].reclaim_estimate_cancellable(cancelled)
        } else if cancelled() {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "cleanup review cancelled",
            ))
        } else {
            // A union may share hard links across roots, so its total remains
            // unknown. Populate each locally verified scope's display evidence
            // independently when it has missing allocations.
            for scope in &self.scopes {
                if cancelled() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "cleanup review cancelled",
                    ));
                }
                if scope.is_locally_verified() && scope.evidence().has_missing_allocations()? {
                    let _ = scope.reclaim_estimate_cancellable(cancelled);
                }
            }
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "cleanup review cancelled",
                ));
            }
            Ok(crate::snapshot::Bytes::Unknown)
        }
    }

    /// Populate independently verified root evidence concurrently while
    /// retaining an unknown union estimate for cross-root hard links.
    pub(crate) fn reclaim_estimate_parallel(
        &mut self,
        cancelled: &(impl Fn() -> bool + Sync),
    ) -> io::Result<crate::snapshot::Bytes> {
        if self.scopes.len() == 1 {
            return self.scopes[0].preview_estimate_with_limit(cancelled, 15);
        }
        let width = self.scopes.len().clamp(1, 15);
        let per_scope = (15 / width).max(1);
        let mut all_prepared = true;
        for batch in self.scopes.chunks_mut(width) {
            let batch_prepared = std::thread::scope(|threads| -> io::Result<bool> {
                let mut handles = Vec::with_capacity(batch.len());
                for scope in batch {
                    handles.push(threads.spawn(move || -> io::Result<bool> {
                        if cancelled() {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "cleanup review cancelled",
                            ));
                        }
                        let prepared = scope
                            .preview_estimate_with_limit(cancelled, per_scope)
                            .is_ok();
                        if cancelled() {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "cleanup review cancelled",
                            ));
                        }
                        Ok(prepared)
                    }));
                }
                let mut verified = true;
                for handle in handles {
                    verified &= handle
                        .join()
                        .map_err(|_| io::Error::other("cleanup allocation worker panicked"))??;
                }
                Ok(verified)
            })?;
            all_prepared &= batch_prepared;
        }
        if cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "cleanup review cancelled",
            ));
        }
        if all_prepared {
            super::indexed_evidence::aggregate_reclaim_evidence(&self.scopes, cancelled)
        } else {
            Ok(crate::snapshot::Bytes::Unknown)
        }
    }

    pub fn with_mode(mut self, mode: CleanupMode) -> Self {
        self.scopes = self
            .scopes
            .into_iter()
            .map(|scope| scope.with_mode(mode))
            .collect();
        self.mode = mode;
        self
    }

    /// One exact response confirms the whole frozen union. No operation is
    /// attempted when any root is untrusted, incomplete, or changed.
    pub fn confirm_cancellable(
        self,
        response: &str,
        cancelled: &impl Fn() -> bool,
    ) -> Result<ConfirmedIndexedUnion, Box<Self>> {
        let accepted = response == self.mode.confirmation()
            && !self.scopes.iter().any(|scope| {
                scope.blocked_reason().is_some()
                    || scope
                        .revalidate_cancellable(self.revision, cancelled)
                        .is_err()
            })
            && !cancelled();
        super::instrumentation::confirmation(self.mode, accepted, response.is_empty());
        if !accepted {
            return Err(Box::new(self));
        }
        Ok(ConfirmedIndexedUnion {
            scopes: self
                .scopes
                .into_iter()
                .map(IndexedReview::accept_validated)
                .collect(),
            docker: self.docker,
            revision: self.revision,
            mode: self.mode,
        })
    }
}

pub struct ConfirmedIndexedUnion {
    scopes: Vec<ConfirmedIndexedReview>,
    docker: IndexedDockerMarks,
    revision: Revision,
    mode: CleanupMode,
}

/// Proof that every server lease and native manifest was checked before any
/// operation. This is consumed by the union executor.
struct PreflightedIndexedUnion {
    pub(super) scopes: Vec<ConfirmedIndexedReview>,
    pub(super) docker: IndexedDockerMarks,
    pub(super) revision: Revision,
    pub(super) mode: CleanupMode,
}

impl PreflightedIndexedUnion {
    fn execute(
        self,
        engine: &DockerEngine,
        refresh: impl FnMut(&std::path::Path) -> Result<(), String>,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<IndexedUnionResults> {
        self.execute_with(
            refresh,
            |object| engine.remove_for_cleanup(object),
            cancelled,
        )
    }

    fn execute_with(
        self,
        refresh: impl FnMut(&std::path::Path) -> Result<(), String>,
        remove: impl FnMut(&DockerObjectRef) -> CleanupOutcome,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<IndexedUnionResults> {
        self.execute_with_hooks(refresh, remove, cancelled, |_| {}, |_, _| {})
    }

    fn execute_with_hooks(
        self,
        mut refresh: impl FnMut(&std::path::Path) -> Result<(), String>,
        remove: impl FnMut(&DockerObjectRef) -> CleanupOutcome,
        cancelled: &impl Fn() -> bool,
        mut before_scope: impl FnMut(usize),
        mut before_remove: impl FnMut(usize, &std::path::Path),
    ) -> io::Result<IndexedUnionResults> {
        // Prepare all private result stores before any external mutation.
        for scope in &self.scopes {
            scope.prepare_execution(self.revision, cancelled)?;
        }
        self.docker.initialize_results()?;
        if cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "cleanup review cancelled",
            ));
        }
        let mut results = Vec::with_capacity(self.scopes.len());
        let mut stopped = false;
        for (index, scope) in self.scopes.into_iter().enumerate() {
            before_scope(index);
            let root = scope
                .evidence()
                .root
                .as_ref()
                .expect("preflighted scope root")
                .path
                .clone();
            if stopped || cancelled() {
                stopped = true;
                results.push(IndexedUnionScopeResult::Untouched(Box::new(
                    IndexedUnionUntouched { root, scope },
                )));
                continue;
            }
            let execution = super::instrumentation::indexed_execute(self.mode, || {
                Ok(scope.execute_prepared(
                    |_| Ok(()),
                    |_| {},
                    |path| before_remove(index, path),
                    cancelled,
                    true,
                ))
            })?;
            stopped = execution.execution_error.is_some();
            results.push(IndexedUnionScopeResult::Complete {
                root,
                result: Box::new(execution),
            });
        }
        let docker_error = if stopped || cancelled() {
            None
        } else {
            super::indexed_docker::apply_docker_cancellable(
                &self.docker,
                self.mode,
                remove,
                cancelled,
                false,
            )
            .err()
            .map(|error| error.to_string())
        };
        for scope in &mut results {
            if let IndexedUnionScopeResult::Complete { result, .. } = scope
                && result.mutation_attempted
            {
                result.refresh_deferred(self.mode, &mut refresh);
            }
        }
        Ok(IndexedUnionResults {
            scopes: results,
            docker: self.docker,
            docker_error,
        })
    }
}

pub enum IndexedUnionScopeResult {
    Untouched(Box<IndexedUnionUntouched>),
    Complete {
        root: PathBuf,
        result: Box<IndexedCleanupResults>,
    },
}

pub struct IndexedUnionUntouched {
    root: PathBuf,
    scope: ConfirmedIndexedReview,
}

impl IndexedUnionUntouched {
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }
    pub fn evidence(&self) -> &super::IndexedEvidence {
        self.scope.evidence()
    }
}

pub struct IndexedUnionResults {
    pub scopes: Vec<IndexedUnionScopeResult>,
    docker: IndexedDockerMarks,
    pub docker_error: Option<String>,
}

impl IndexedUnionResults {
    pub fn docker_count(&self) -> u64 {
        self.docker.len()
    }
    pub fn docker_page(&self, offset: u64, limit: u32) -> io::Result<Vec<MixedDockerResult>> {
        self.docker.result_page(offset, limit)
    }

    pub fn target_count(&self) -> io::Result<u64> {
        self.scopes.iter().try_fold(0u64, |count, scope| {
            let current = match scope {
                IndexedUnionScopeResult::Untouched(item) => item.evidence().target_count()?,
                IndexedUnionScopeResult::Complete { result, .. } => result.target_count()?,
            };
            count
                .checked_add(current)
                .ok_or_else(|| io::Error::other("too many cleanup results"))
        })
    }

    pub fn items_page(
        &self,
        cursor: Option<EntryId>,
        limit: u32,
        before: bool,
    ) -> io::Result<Vec<IndexedCleanupItem>> {
        check_limit(limit)?;
        let mut merged = Vec::new();
        for scope in &self.scopes {
            let page = match scope {
                IndexedUnionScopeResult::Untouched(item) => {
                    let targets = if before {
                        item.evidence().targets_before(cursor, limit)?
                    } else {
                        item.evidence().targets_page(cursor, limit)?
                    };
                    targets
                        .into_iter()
                        .map(|target| IndexedCleanupItem {
                            target,
                            outcome: None,
                        })
                        .collect()
                }
                IndexedUnionScopeResult::Complete { result, .. } => {
                    if before {
                        result.items_before(cursor, limit)?
                    } else {
                        result.items_page(cursor, limit)?
                    }
                }
            };
            merge_page(&mut merged, page, limit, before, |item| item.target.owner);
        }
        Ok(merged)
    }

    pub fn target_member_count(&self, owner: EntryId) -> io::Result<u64> {
        let mut found = 0;
        for scope in &self.scopes {
            let count = match scope {
                IndexedUnionScopeResult::Untouched(item) => {
                    item.evidence().target_member_count(owner)?
                }
                IndexedUnionScopeResult::Complete { result, .. } => {
                    result.target_member_count(owner)?
                }
            };
            if count != 0 && found != 0 {
                return Err(io::Error::other("duplicate indexed target identity"));
            }
            if count != 0 {
                found = count;
            }
        }
        if found == 0 {
            Err(io::Error::other("indexed result is unavailable"))
        } else {
            Ok(found)
        }
    }

    pub fn names_page(
        &self,
        owner: EntryId,
        cursor: Option<EntryId>,
        limit: u32,
        before: bool,
    ) -> io::Result<Vec<IndexedCleanupName>> {
        check_limit(limit)?;
        let mut found = None;
        for scope in &self.scopes {
            let count = match scope {
                IndexedUnionScopeResult::Untouched(item) => {
                    item.evidence().target_member_count(owner)?
                }
                IndexedUnionScopeResult::Complete { result, .. } => {
                    result.target_member_count(owner)?
                }
            };
            if count == 0 {
                continue;
            }
            if found.is_some() {
                return Err(io::Error::other("duplicate indexed target identity"));
            }
            found = Some(match scope {
                IndexedUnionScopeResult::Untouched(item) => {
                    let members = if before {
                        item.evidence()
                            .target_members_before(owner, cursor, limit)?
                    } else {
                        item.evidence().target_members_page(owner, cursor, limit)?
                    };
                    members
                        .into_iter()
                        .map(|member| IndexedCleanupName {
                            member,
                            state: IndexedNameState::Untouched,
                        })
                        .collect()
                }
                IndexedUnionScopeResult::Complete { result, .. } => {
                    if before {
                        result.names_before(owner, cursor, limit)?
                    } else {
                        result.names_page(owner, cursor, limit)?
                    }
                }
            });
        }
        found.ok_or_else(|| io::Error::other("indexed result is unavailable"))
    }
}

impl ConfirmedIndexedUnion {
    #[cfg(test)]
    pub(crate) async fn execute_with_cancellable(
        self,
        refresh: impl FnMut(&std::path::Path) -> Result<(), String>,
        remove: impl FnMut(&DockerObjectRef) -> CleanupOutcome,
        cancelled: &impl Fn() -> bool,
        signal: &mut tokio::sync::watch::Receiver<bool>,
        before_scope: impl FnMut(usize),
    ) -> Result<IndexedUnionResults, IndexedEvidenceError> {
        let preflighted = self.preflight_cancellable(cancelled, signal).await?;
        Ok(preflighted.execute_with_hooks(refresh, remove, cancelled, before_scope, |_, _| {})?)
    }
    pub async fn execute_cancellable(
        self,
        engine: &DockerEngine,
        refresh: impl FnMut(&std::path::Path) -> Result<(), String>,
        cancelled: &impl Fn() -> bool,
        signal: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<IndexedUnionResults, IndexedEvidenceError> {
        let preflighted = self.preflight_cancellable(cancelled, signal).await?;
        Ok(preflighted.execute(engine, refresh, cancelled)?)
    }

    async fn preflight_cancellable(
        self,
        cancelled: &impl Fn() -> bool,
        signal: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<PreflightedIndexedUnion, IndexedEvidenceError> {
        for scope in &self.scopes {
            let mut waiting = signal.clone();
            let current = scope
                .preflight_cancellable(cancelled, async move {
                    if !*waiting.borrow() {
                        let _ = waiting.changed().await;
                    }
                })
                .await?;
            if current != self.revision {
                return Err(io::Error::other("indexed union revision changed").into());
            }
            scope.revalidate_cancellable(current, cancelled)?;
        }
        if cancelled() {
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "cleanup review cancelled").into(),
            );
        }
        Ok(PreflightedIndexedUnion {
            scopes: self.scopes,
            docker: self.docker,
            revision: self.revision,
            mode: self.mode,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{
            Api, Client, ListenerConfig, Refresh, RefreshReply, SelectionAppend, SelectionStart,
        },
        cleanup::{IndexedEvidence, NativeCleanupRoot},
        index::{Index, selection::SelectionMark},
    };
    use std::{fs, ops::ControlFlow, path::Path, sync::Arc};

    struct FixtureRefresh(Vec<PathBuf>);
    impl Refresh for FixtureRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            self.0.clone()
        }
        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }

    #[test]
    fn missing_allocations_complete_for_each_verified_root() {
        use crate::index::selection::SelectionStage;
        use crate::snapshot::Bytes;
        let temp = tempfile::tempdir().unwrap();
        let roots: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|name| {
                let path = temp.path().join(name);
                fs::create_dir(&path).unwrap();
                fs::canonicalize(path).unwrap()
            })
            .collect();
        fs::write(roots[0].join("file"), b"fixture").unwrap();
        fs::hard_link(roots[0].join("file"), roots[1].join("file")).unwrap();
        let expected = match crate::scan::observe_file(&roots[0].join("file"))
            .unwrap()
            .0
            .bytes
            .allocated
        {
            Bytes::Known(value) => value,
            other => panic!("fixture allocation unavailable: {other:?}"),
        };
        let index = Index::open(temp.path().join("index")).unwrap();
        let scans: Vec<_> = roots
            .iter()
            .map(|root| index.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        index.commit(&scans).unwrap();
        let read = index.read().unwrap();
        let revision = read.watermark();
        let mut scopes = Vec::new();
        for root in &roots {
            let root_entry = read.by_path(root, root).unwrap().unwrap().entry;
            let entry = read
                .by_path(root, &root.join("file"))
                .unwrap()
                .unwrap()
                .entry;
            let mut stage =
                SelectionStage::new(temp.path(), root.clone(), root_entry.object, revision)
                    .unwrap();
            stage
                .append(
                    0,
                    &[SelectionMark {
                        path: entry.path.clone(),
                        object: entry.object,
                        kind: entry.kind,
                        created: entry.created_at,
                    }],
                )
                .unwrap();
            let summary = stage.resolve(&read).unwrap();
            let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
            evidence
                .append_marks(0, &stage.page(&read, 0, 512).unwrap())
                .unwrap();
            evidence
                .append_inventory(None, &stage.inventory(&read, None, 512).unwrap())
                .unwrap();
            evidence.test_forget_allocations().unwrap();
            scopes.push(
                IndexedReview::new(
                    evidence,
                    revision,
                    Some(&NativeCleanupRoot::capture(root).unwrap()),
                )
                .unwrap(),
            );
        }
        let mut docker = IndexedDockerMarks::new(temp.path()).unwrap();
        docker.freeze(0).unwrap();
        let mut union = IndexedReviewUnion::new(scopes, docker).unwrap();
        assert_eq!(
            union.reclaim_estimate_parallel(&|| false).unwrap(),
            Bytes::Known(expected)
        );
        for scope in union.scopes() {
            let member = scope
                .evidence()
                .targets_page(None, 1)
                .unwrap()
                .pop()
                .unwrap();
            assert!(matches!(
                scope.evidence().display_allocation(&member).unwrap(),
                Bytes::Known(_)
            ));
        }
    }

    #[tokio::test]
    async fn union_confirmation_and_preflight_cover_every_root() {
        exercise_union(true).await;
    }

    #[tokio::test]
    async fn union_removes_both_roots_and_docker_then_refreshes_both() {
        exercise_union(false).await;
    }

    async fn exercise_union(cancel_between_roots: bool) {
        let intact = |root: &Path| ["a", "b", "c"].iter().all(|name| root.join(name).exists());
        let gone = |root: &Path| ["a", "b", "c"].iter().all(|name| !root.join(name).exists());
        let temp = tempfile::tempdir().unwrap();
        let roots: Vec<_> = ["one", "two"]
            .iter()
            .map(|name| {
                let root = temp.path().join(name);
                fs::create_dir(&root).unwrap();
                fs::canonicalize(root).unwrap()
            })
            .collect();
        let index = Index::open(temp.path().join("index")).unwrap();
        let scans: Vec<_> = roots
            .iter()
            .map(|root| index.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        index.commit(&scans).unwrap();
        for name in ["a", "b", "c"] {
            fs::write(roots[0].join(name), b"disposable").unwrap();
            fs::hard_link(roots[0].join(name), roots[1].join(name)).unwrap();
            for root in &roots {
                let scan = index.scan(root, |_| ControlFlow::Continue(())).unwrap();
                index.commit(&[scan]).unwrap();
            }
        }
        let read = index.read().unwrap();
        let revision = read.watermark();
        let entries: Vec<_> = roots
            .iter()
            .map(|root| {
                (
                    read.by_path(root, root).unwrap().unwrap().entry,
                    ["a", "b", "c"]
                        .into_iter()
                        .map(|name| read.by_path(root, &root.join(name)).unwrap().unwrap().entry)
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        drop(read);
        let api = Api::new(index, Arc::new(FixtureRefresh(roots.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let independent =
            Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let mut scope_sets = Vec::new();
        let mut sessions = Vec::new();
        for set_index in 0..4 {
            let mut scopes = Vec::new();
            for (root_index, (root, (root_entry, entries))) in
                roots.iter().zip(entries.iter().cloned()).enumerate()
            {
                let scope_client = if set_index == 3 && root_index == 1 {
                    &independent
                } else {
                    &client
                };
                let session = scope_client
                    .selection_start(&SelectionStart {
                        root: root.clone(),
                        root_identity: root_entry.object,
                        watermark: revision,
                    })
                    .await
                    .unwrap();
                scope_client
                    .selection_append(&SelectionAppend {
                        session: session.session.clone(),
                        offset: 0,
                        marks: entries
                            .into_iter()
                            .map(|entry| SelectionMark {
                                path: entry.path,
                                object: entry.object,
                                kind: entry.kind,
                                created: entry.created_at,
                            })
                            .collect(),
                    })
                    .await
                    .unwrap();
                let summary = scope_client.selection_finish(&session).await.unwrap();
                let evidence =
                    IndexedEvidence::from_session(temp.path(), scope_client, &session, &summary)
                        .await
                        .unwrap();
                scopes.push(
                    IndexedReview::new(
                        evidence,
                        revision,
                        Some(&NativeCleanupRoot::capture(root).unwrap()),
                    )
                    .unwrap(),
                );
                sessions.push(session);
            }
            scope_sets.push(scopes);
        }
        let scopes = scope_sets.remove(0);
        let other_scopes = scope_sets.remove(0);
        let cancel_scopes = scope_sets.remove(0);
        let different_source_scopes = scope_sets.remove(0);
        let mut different_docker = IndexedDockerMarks::new(temp.path()).unwrap();
        different_docker.freeze(0).unwrap();
        assert!(IndexedReviewUnion::new(different_source_scopes, different_docker).is_err());
        let mut other_docker = IndexedDockerMarks::new(temp.path()).unwrap();
        other_docker.freeze(0).unwrap();
        let other = IndexedReviewUnion::new(other_scopes, other_docker)
            .unwrap()
            .confirm_cancellable("TRASH", &|| false)
            .ok()
            .unwrap();
        client.selection_close(&sessions[3]).await.unwrap();
        let (_other_send, mut other_cancel) = tokio::sync::watch::channel(false);
        assert!(
            other
                .preflight_cancellable(&|| false, &mut other_cancel)
                .await
                .is_err()
        );
        assert!(roots.iter().all(|root| intact(root)));
        let mut cancel_docker = IndexedDockerMarks::new(temp.path()).unwrap();
        cancel_docker.freeze(0).unwrap();
        let cancelled_plan = IndexedReviewUnion::new(cancel_scopes, cancel_docker)
            .unwrap()
            .with_mode(CleanupMode::Permanent)
            .confirm_cancellable("DELETE PERMANENTLY", &|| false)
            .ok()
            .unwrap();
        let (_cancel_send, mut cancel_signal) = tokio::sync::watch::channel(false);
        let prepared = cancelled_plan
            .preflight_cancellable(&|| false, &mut cancel_signal)
            .await
            .unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let interrupted = prepared
            .execute_with_hooks(
                |_| panic!("no mutation needs refresh"),
                |_| panic!("no Docker marks"),
                &|| cancelled.load(std::sync::atomic::Ordering::SeqCst),
                |_| {},
                |scope, _| {
                    if scope == 0 {
                        cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                },
            )
            .unwrap();
        assert!(matches!(
            &interrupted.scopes[1],
            IndexedUnionScopeResult::Untouched(_)
        ));
        match &interrupted.scopes[0] {
            IndexedUnionScopeResult::Complete { result, .. } => {
                assert!(result.execution_error.is_some());
                let owner = result.items_page(None, 1).unwrap()[0].target.owner;
                assert_eq!(
                    result.names_page(owner, None, 1).unwrap()[0].state,
                    super::super::IndexedNameState::Untouched
                );
            }
            _ => panic!("expected interrupted scope results"),
        }
        assert!(roots.iter().all(|root| intact(root)));
        let mut docker = IndexedDockerMarks::new(temp.path()).unwrap();
        docker
            .append(&[crate::docker::DockerObject::dangling_test_image(
                "union-fixture",
            )])
            .unwrap();
        docker.freeze(1).unwrap();
        let union = IndexedReviewUnion::new(scopes, docker)
            .unwrap()
            .with_mode(CleanupMode::Permanent);
        assert_eq!(union.target_count().unwrap(), 6);
        let first = union.targets_page(None, 2, false).unwrap();
        let second = union.targets_page(Some(first[1].owner), 2, false).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(second.len(), 2);
        assert_ne!(
            first[0].indexed.entry.path.parent(),
            first[1].indexed.entry.path.parent()
        );
        assert_eq!(
            union.targets_page(Some(second[0].owner), 2, true).unwrap()[0].owner,
            first[0].owner
        );
        assert_eq!(
            union
                .target_members_page(first[0].owner, None, 1, false)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            union.reclaim_estimate_cancellable(&|| false).unwrap(),
            crate::snapshot::Bytes::Unknown
        );
        let union = *union.confirm_cancellable("", &|| false).err().unwrap();
        assert!(roots.iter().all(|root| intact(root)));
        let displaced = roots[1].join("displaced");
        fs::rename(roots[1].join("a"), &displaced).unwrap();
        let union = *union
            .confirm_cancellable("DELETE PERMANENTLY", &|| false)
            .err()
            .unwrap();
        assert!(intact(&roots[0]));
        fs::rename(displaced, roots[1].join("a")).unwrap();
        let union = *union
            .confirm_cancellable("DELETE PERMANENTLY", &|| true)
            .err()
            .unwrap();
        let confirmed = union
            .confirm_cancellable("DELETE PERMANENTLY", &|| false)
            .ok()
            .unwrap();
        let (_send, mut cancel) = tokio::sync::watch::channel(false);
        let preflighted = confirmed
            .preflight_cancellable(&|| false, &mut cancel)
            .await
            .unwrap();
        assert_eq!(preflighted.scopes.len(), 2);
        assert_eq!(preflighted.revision, revision);
        assert_eq!(preflighted.mode, CleanupMode::Permanent);
        assert_eq!(preflighted.docker.len(), 1);
        assert!(roots.iter().all(|root| intact(root)));
        let mut refreshed = Vec::new();
        let cancel_after_first = std::sync::atomic::AtomicBool::new(false);
        let results = preflighted
            .execute_with_hooks(
                |root| {
                    refreshed.push(root.to_owned());
                    Ok(())
                },
                |_| {
                    assert!(
                        !cancel_between_roots,
                        "cancellation must leave Docker untouched"
                    );
                    assert!(roots.iter().all(|root| gone(root)));
                    CleanupOutcome::Removed
                },
                &|| cancel_after_first.load(std::sync::atomic::Ordering::SeqCst),
                |scope| {
                    if scope == 1 && cancel_between_roots {
                        cancel_after_first.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                },
                |_, _| {},
            )
            .unwrap();
        assert_eq!(
            cancel_after_first.load(std::sync::atomic::Ordering::SeqCst),
            cancel_between_roots
        );
        assert_eq!(results.scopes.len(), 2);
        assert_eq!(results.target_count().unwrap(), 6);
        let page = results.items_page(None, 2, false).unwrap();
        let next = results
            .items_page(Some(page[1].target.owner), 2, false)
            .unwrap();
        assert_eq!(
            results
                .items_page(Some(next[0].target.owner), 2, true)
                .unwrap()[0]
                .target
                .owner,
            page[0].target.owner
        );
        assert_eq!(
            results
                .names_page(next[0].target.owner, None, 1, false)
                .unwrap()
                .len(),
            1
        );
        if cancel_between_roots {
            assert!(matches!(
                results.docker_page(0, 1).unwrap()[0].state,
                super::super::MixedDockerState::Untouched
            ));
            assert!(
                matches!(&results.scopes[0], IndexedUnionScopeResult::Complete { result, .. } if result.execution_error.is_none())
            );
            match &results.scopes[1] {
                IndexedUnionScopeResult::Complete { result, .. } => {
                    assert!(result.execution_error.is_some());
                    let owner = result.items_page(None, 1).unwrap()[0].target.owner;
                    assert_eq!(
                        result.names_page(owner, None, 1).unwrap()[0].state,
                        super::super::IndexedNameState::Untouched
                    );
                }
                IndexedUnionScopeResult::Untouched(_) => (),
            }
            assert_eq!(refreshed, vec![roots[0].clone()]);
            assert!(gone(&roots[0]));
            assert!(intact(&roots[1]));
            assert!(page.iter().any(|item| item.outcome.is_some()));
            assert!(page.iter().any(|item| item.outcome.is_none()));
        } else {
            assert!(matches!(
                results.docker_page(0, 1).unwrap()[0].state,
                super::super::MixedDockerState::Complete(CleanupOutcome::Removed)
            ));
            assert!(results.scopes.iter().all(|scope| matches!(scope, IndexedUnionScopeResult::Complete { result, .. } if result.execution_error.is_none())));
            assert_eq!(refreshed, roots);
            assert!(roots.iter().all(|root| gone(root)));
        }
        for (index, session) in sessions.into_iter().enumerate() {
            if index != 3 {
                client.selection_close(&session).await.unwrap();
            }
        }
        server.abort();
    }
}
