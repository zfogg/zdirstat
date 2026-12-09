//! Frozen multi-root indexed review and its all-scope preflight.

use std::{io, path::PathBuf};

use crate::index::Revision;

use super::{
    CleanupMode, CleanupOutcome, ConfirmedIndexedReview, IndexedCleanupResults, IndexedDockerMarks,
    IndexedEvidenceError, IndexedReview, MixedDockerResult,
};
use crate::docker::{DockerEngine, DockerObjectRef};

/// One review of disjoint indexed source scopes and the frozen Docker marks.
/// A caller must normalize overlapping source roots before constructing it.
pub struct IndexedReviewUnion {
    scopes: Vec<IndexedReview>,
    docker: IndexedDockerMarks,
    revision: Revision,
    mode: CleanupMode,
}

impl IndexedReviewUnion {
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
            if scope.evidence().watermark() != revision || scope.mode() != CleanupMode::Trash {
                return Err(io::Error::other("indexed union revisions or modes differ"));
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
}

impl ConfirmedIndexedUnion {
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

    #[tokio::test]
    async fn union_confirmation_and_preflight_cover_every_root() {
        let temp = tempfile::tempdir().unwrap();
        let roots: Vec<_> = ["one", "two"]
            .iter()
            .map(|name| {
                let root = temp.path().join(name);
                fs::create_dir(&root).unwrap();
                fs::canonicalize(root).unwrap()
            })
            .collect();
        fs::write(roots[0].join("file"), b"disposable").unwrap();
        fs::hard_link(roots[0].join("file"), roots[1].join("file")).unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        let scans: Vec<_> = roots
            .iter()
            .map(|root| index.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        index.commit(&scans).unwrap();
        let read = index.read().unwrap();
        let revision = read.watermark();
        let entries: Vec<_> = roots
            .iter()
            .map(|root| {
                (
                    read.by_path(root, root).unwrap().unwrap().entry,
                    read.by_path(root, &root.join("file"))
                        .unwrap()
                        .unwrap()
                        .entry,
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
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let mut scope_sets = Vec::new();
        let mut sessions = Vec::new();
        for _ in 0..3 {
            let mut scopes = Vec::new();
            for (root, (root_entry, entry)) in roots.iter().zip(entries.iter().cloned()) {
                let session = client
                    .selection_start(&SelectionStart {
                        root: root.clone(),
                        root_identity: root_entry.object,
                        watermark: revision,
                    })
                    .await
                    .unwrap();
                client
                    .selection_append(&SelectionAppend {
                        session: session.session.clone(),
                        offset: 0,
                        marks: vec![SelectionMark {
                            path: entry.path,
                            object: entry.object,
                            kind: entry.kind,
                            created: entry.created_at,
                        }],
                    })
                    .await
                    .unwrap();
                let summary = client.selection_finish(&session).await.unwrap();
                let evidence =
                    IndexedEvidence::from_session(temp.path(), &client, &session, &summary)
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
        assert!(roots.iter().all(|root| root.join("file").exists()));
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
        assert!(roots.iter().all(|root| root.join("file").exists()));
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
        assert_eq!(
            union.reclaim_estimate_cancellable(&|| false).unwrap(),
            crate::snapshot::Bytes::Unknown
        );
        let union = *union.confirm_cancellable("", &|| false).err().unwrap();
        assert!(roots.iter().all(|root| root.join("file").exists()));
        let displaced = roots[1].join("displaced");
        fs::rename(roots[1].join("file"), &displaced).unwrap();
        let union = *union
            .confirm_cancellable("DELETE PERMANENTLY", &|| false)
            .err()
            .unwrap();
        assert!(roots[0].join("file").exists());
        fs::rename(displaced, roots[1].join("file")).unwrap();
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
        assert!(roots.iter().all(|root| root.join("file").exists()));
        let mut refreshed = Vec::new();
        let cancel_after_first = std::sync::atomic::AtomicBool::new(false);
        let results = preflighted
            .execute_with_hooks(
                |root| {
                    refreshed.push(root.to_owned());
                    Ok(())
                },
                |_| panic!("cancellation must leave Docker untouched"),
                &|| cancel_after_first.load(std::sync::atomic::Ordering::SeqCst),
                |scope| {
                    if scope == 1 {
                        cancel_after_first.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                },
                |_, _| {},
            )
            .unwrap();
        assert!(cancel_after_first.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(results.scopes.len(), 2);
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
        assert!(!roots[0].join("file").exists());
        assert!(roots[1].join("file").exists());
        for (index, session) in sessions.into_iter().enumerate() {
            if index != 3 {
                client.selection_close(&session).await.unwrap();
            }
        }
        server.abort();
    }
}
