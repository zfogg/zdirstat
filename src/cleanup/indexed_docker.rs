//! Bounded, private storage for Docker marks in an indexed review.

use std::{io, path::Path};

use rusqlite::{Connection, OptionalExtension, params};

use crate::docker::{DockerObject, DockerObjectRef, DockerReclaim};
use crate::snapshot::Bytes;

use super::{
    CleanupMode, CleanupOutcome, ConfirmedIndexedReview, IndexedCleanupResults,
    IndexedEvidenceError, IndexedReview,
};

const PAGE_LIMIT: usize = 128;

/// One frozen Docker selection. The opaque token retains the original daemon,
/// endpoint, object identity and dependency evidence for checked removal.
#[derive(Debug, Clone)]
pub struct FrozenDockerMark {
    pub position: u64,
    pub object: DockerObjectRef,
    pub reason: String,
    pub candidate: bool,
    pub estimate: Bytes,
}

impl FrozenDockerMark {
    pub fn blocked_reason(&self, mode: CleanupMode) -> Option<&'static str> {
        if mode == CleanupMode::Trash {
            Some("Docker removal requires permanent mode")
        } else if !self.candidate {
            Some("Docker inventory did not establish eligibility")
        } else {
            None
        }
    }
}

/// An append-only store until frozen. Each append is atomic and each read is
/// bounded; it never retains the full selection in process memory.
pub struct IndexedDockerMarks {
    connection: Connection,
    _file: tempfile::TempPath,
    count: u64,
    frozen: bool,
}

impl IndexedDockerMarks {
    pub fn new(directory: &Path) -> io::Result<Self> {
        let file = tempfile::Builder::new()
            .prefix("zdirstat-docker-review-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let connection = Connection::open(&file).map_err(db)?;
        connection.execute_batch("CREATE TABLE marks (position INTEGER PRIMARY KEY, context TEXT NOT NULL, kind TEXT NOT NULL, id TEXT NOT NULL, token BLOB NOT NULL, reason TEXT NOT NULL, candidate INTEGER NOT NULL, estimate BLOB NOT NULL, UNIQUE(context, kind, id)); CREATE TABLE results (position INTEGER PRIMARY KEY, state INTEGER NOT NULL, outcome BLOB);").map_err(db)?;
        Ok(Self {
            connection,
            _file: file,
            count: 0,
            frozen: false,
        })
    }

    /// Add one bounded batch. Duplicate identities must carry identical frozen
    /// evidence; conflicting observations fail the complete batch.
    pub fn append(&mut self, objects: &[DockerObject]) -> io::Result<()> {
        if self.frozen || objects.len() > PAGE_LIMIT {
            return Err(invalid("Docker selection is frozen or batch is too large"));
        }
        let tx = self.connection.transaction().map_err(db)?;
        let mut count = self.count;
        for object in objects {
            let selected = &object.object_ref;
            let token = selected.encode_frozen().map_err(io::Error::other)?;
            let reason = format!("{:?}", object.disposition);
            let candidate = object.disposition.is_candidate();
            let estimate = match object.reclaim {
                DockerReclaim::Estimated(bytes) => Bytes::Known(bytes),
                _ => Bytes::Unknown,
            };
            let encoded_estimate = serde_json::to_vec(&estimate).map_err(io::Error::other)?;
            let kind = format!("{:?}", selected.kind());
            let existing: Option<(Vec<u8>, String, bool, Vec<u8>)> = tx.query_row(
                "SELECT token, reason, candidate, estimate FROM marks WHERE context=?1 AND kind=?2 AND id=?3",
                params![selected.context().name(), kind, selected.id()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            ).optional().map_err(db)?;
            if let Some((old, old_reason, old_candidate, old_estimate)) = existing {
                if old != token
                    || old_reason != reason
                    || old_candidate != candidate
                    || old_estimate != encoded_estimate
                {
                    return Err(invalid("conflicting Docker selection evidence"));
                }
                continue;
            }
            let position = i64::try_from(count).map_err(|_| invalid("too many Docker marks"))?;
            tx.execute(
                "INSERT INTO marks VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    position,
                    selected.context().name(),
                    kind,
                    selected.id(),
                    token,
                    reason,
                    candidate,
                    encoded_estimate
                ],
            )
            .map_err(db)?;
            count += 1;
        }
        tx.commit().map_err(db)?;
        self.count = count;
        Ok(())
    }

    /// Freezing requires an independently known complete, deduplicated count.
    pub fn freeze(&mut self, expected: u64) -> io::Result<()> {
        if self.frozen || self.count != expected {
            return Err(invalid("incomplete Docker selection"));
        }
        self.frozen = true;
        Ok(())
    }

    pub fn len(&self) -> u64 {
        self.count
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    pub fn page(&self, offset: u64, limit: u32) -> io::Result<Vec<FrozenDockerMark>> {
        if !self.frozen || limit == 0 || limit as usize > PAGE_LIMIT {
            return Err(invalid(
                "Docker review is incomplete or page size is invalid",
            ));
        }
        let offset = i64::try_from(offset).map_err(|_| invalid("invalid Docker page offset"))?;
        let mut statement = self.connection.prepare("SELECT position,token,reason,candidate,estimate FROM marks WHERE position>=?1 ORDER BY position LIMIT ?2").map_err(db)?;
        let mut rows = statement.query(params![offset, limit]).map_err(db)?;
        let mut page = Vec::new();
        while let Some(row) = rows.next().map_err(db)? {
            let position: i64 = row.get(0).map_err(db)?;
            let token: Vec<u8> = row.get(1).map_err(db)?;
            let estimate: Vec<u8> = row.get(4).map_err(db)?;
            page.push(FrozenDockerMark {
                position: u64::try_from(position).map_err(io::Error::other)?,
                object: DockerObjectRef::decode_frozen(&token).map_err(io::Error::other)?,
                reason: row.get(2).map_err(db)?,
                candidate: row.get(3).map_err(db)?,
                estimate: serde_json::from_slice(&estimate).map_err(io::Error::other)?,
            });
        }
        Ok(page)
    }
}

/// A single frozen filesystem and Docker review. Construct this only after all
/// Docker selection pages have been appended and their count verified.
pub struct MixedIndexedReview {
    filesystem: IndexedReview,
    docker: IndexedDockerMarks,
}

impl MixedIndexedReview {
    pub fn new(filesystem: IndexedReview, docker: IndexedDockerMarks) -> io::Result<Self> {
        if !docker.is_frozen() {
            return Err(invalid("Docker selection is incomplete"));
        }
        Ok(Self { filesystem, docker })
    }

    pub fn filesystem(&self) -> &IndexedReview {
        &self.filesystem
    }
    pub fn docker(&self) -> &IndexedDockerMarks {
        &self.docker
    }
    pub fn with_mode(mut self, mode: CleanupMode) -> Self {
        self.filesystem = self.filesystem.with_mode(mode);
        self
    }

    /// One explicit phrase confirms both frozen sources. The filesystem
    /// review performs its full identity and scope verification here.
    pub fn confirm(self, response: &str) -> Result<ConfirmedMixedReview, Box<Self>> {
        self.confirm_cancellable(response, &|| false)
    }

    pub fn confirm_cancellable(
        self,
        response: &str,
        cancelled: &impl Fn() -> bool,
    ) -> Result<ConfirmedMixedReview, Box<Self>> {
        let Self { filesystem, docker } = self;
        match filesystem.confirm_cancellable(response, cancelled) {
            Ok(filesystem) => Ok(ConfirmedMixedReview { filesystem, docker }),
            Err(filesystem) => Err(Box::new(Self {
                filesystem: *filesystem,
                docker,
            })),
        }
    }
}

pub struct ConfirmedMixedReview {
    filesystem: ConfirmedIndexedReview,
    docker: IndexedDockerMarks,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MixedDockerState {
    Untouched,
    Uncertain,
    Complete(CleanupOutcome),
}

#[derive(Debug, Clone)]
pub struct MixedDockerResult {
    pub mark: FrozenDockerMark,
    pub state: MixedDockerState,
}

pub struct MixedIndexedResults {
    pub filesystem: IndexedCleanupResults,
    docker: IndexedDockerMarks,
    pub docker_error: Option<String>,
}

impl MixedIndexedResults {
    pub fn docker_count(&self) -> u64 {
        self.docker.len()
    }

    pub fn docker_page(&self, offset: u64, limit: u32) -> io::Result<Vec<MixedDockerResult>> {
        self.docker.result_page(offset, limit)
    }
}

impl IndexedDockerMarks {
    pub(super) fn initialize_results(&self) -> io::Result<()> {
        self.connection
            .execute_batch("INSERT INTO results(position,state) SELECT position,0 FROM marks")
            .map_err(db)
    }
    pub(super) fn result_page(
        &self,
        offset: u64,
        limit: u32,
    ) -> io::Result<Vec<MixedDockerResult>> {
        self.page(offset, limit)?
            .into_iter()
            .map(|mark| {
                let position = i64::try_from(mark.position).map_err(io::Error::other)?;
                let (state, outcome): (i64, Option<Vec<u8>>) = self
                    .connection
                    .query_row(
                        "SELECT state,outcome FROM results WHERE position=?1",
                        [position],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(db)?;
                let state = match (state, outcome) {
                    (0, None) => MixedDockerState::Untouched,
                    (1, None) => MixedDockerState::Uncertain,
                    (2, Some(outcome)) => MixedDockerState::Complete(
                        serde_json::from_slice(&outcome).map_err(io::Error::other)?,
                    ),
                    _ => return Err(invalid("invalid Docker result state")),
                };
                Ok(MixedDockerResult { mark, state })
            })
            .collect()
    }
}

impl ConfirmedMixedReview {
    /// Recheck the staged session and filesystem scope before any operation.
    /// A recorded in-flight Docker call remains uncertain if its outcome could
    /// not be persisted. The caller retains and closes the staged session.
    pub async fn execute(
        self,
        engine: &crate::docker::DockerEngine,
        refresh: impl FnMut(&Path) -> Result<(), String>,
    ) -> Result<MixedIndexedResults, IndexedEvidenceError> {
        self.execute_with_cancellable(
            refresh,
            |object| engine.remove_for_cleanup(object),
            &|| false,
            std::future::pending(),
        )
        .await
    }

    pub async fn execute_cancellable(
        self,
        engine: &crate::docker::DockerEngine,
        refresh: impl FnMut(&Path) -> Result<(), String>,
        cancelled: &impl Fn() -> bool,
        signal: impl std::future::Future<Output = ()>,
    ) -> Result<MixedIndexedResults, IndexedEvidenceError> {
        self.execute_with_cancellable(
            refresh,
            |object| engine.remove_for_cleanup(object),
            cancelled,
            signal,
        )
        .await
    }

    pub(crate) async fn execute_with_cancellable(
        self,
        refresh: impl FnMut(&Path) -> Result<(), String>,
        remove: impl FnMut(&DockerObjectRef) -> CleanupOutcome,
        cancelled: &impl Fn() -> bool,
        signal: impl std::future::Future<Output = ()>,
    ) -> Result<MixedIndexedResults, IndexedEvidenceError> {
        let Self { filesystem, docker } = self;
        let mode = filesystem.mode();
        docker.initialize_results()?;
        let filesystem = filesystem
            .execute_cancellable(refresh, cancelled, signal)
            .await?;
        let mut docker_error = None;
        if filesystem.execution_error.is_none() {
            let result = apply_docker_cancellable(&docker, mode, remove, cancelled, false);
            docker_error = result.err().map(|error| error.to_string());
        }
        Ok(MixedIndexedResults {
            filesystem,
            docker,
            docker_error,
        })
    }
}

#[cfg(test)]
fn apply_docker(
    docker: &IndexedDockerMarks,
    mode: CleanupMode,
    remove: impl FnMut(&DockerObjectRef) -> CleanupOutcome,
) -> io::Result<()> {
    apply_docker_cancellable(docker, mode, remove, &|| false, false)
}

pub(super) fn apply_docker_cancellable(
    docker: &IndexedDockerMarks,
    mode: CleanupMode,
    mut remove: impl FnMut(&DockerObjectRef) -> CleanupOutcome,
    cancelled: &impl Fn() -> bool,
    _attempted: bool,
) -> io::Result<()> {
    let mut offset = 0;
    loop {
        let page = docker.page(offset, PAGE_LIMIT as u32)?;
        if page.is_empty() {
            break;
        }
        for mark in &page {
            let position = i64::try_from(mark.position).map_err(io::Error::other)?;
            let outcome = if let Some(reason) = mark.blocked_reason(mode) {
                CleanupOutcome::Blocked(reason.into())
            } else {
                docker
                    .connection
                    .execute("UPDATE results SET state=1 WHERE position=?1", [position])
                    .map_err(db)?;
                if cancelled() {
                    docker
                        .connection
                        .execute("UPDATE results SET state=0 WHERE position=?1", [position])
                        .map_err(db)?;
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "cleanup review cancelled",
                    ));
                }
                remove(&mark.object)
            };
            let encoded = serde_json::to_vec(&outcome).map_err(io::Error::other)?;
            super::instrumentation::indexed_docker_target(mode, &outcome);
            docker
                .connection
                .execute(
                    "UPDATE results SET state=2,outcome=?2 WHERE position=?1",
                    params![position, encoded],
                )
                .map_err(db)?;
        }
        offset += page.len() as u64;
    }
    Ok(())
}

fn db(error: rusqlite::Error) -> io::Error {
    io::Error::other(error)
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::{DockerDisposition, DockerReclaim};

    #[test]
    fn freezes_complete_deduplicated_marks_and_pages_without_losing_identity() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = IndexedDockerMarks::new(dir.path()).unwrap();
        let marks: Vec<_> = (0..300)
            .map(|i| DockerObject::dangling_test_image(&format!("image-{i}")))
            .collect();
        for chunk in marks.chunks(100) {
            store.append(chunk).unwrap();
        }
        store.append(&marks[..1]).unwrap();
        assert_eq!(store.len(), 300);
        assert!(store.freeze(301).is_err());
        assert!(store.page(0, 1).is_err());
        store.freeze(300).unwrap();
        assert!(store.append(&marks[..1]).is_err());
        let page = store.page(127, 128).unwrap();
        assert_eq!(page.len(), 128);
        assert_eq!(page[0].position, 127);
        assert_eq!(page[0].object, marks[127].object_ref);
        assert!(page[0].blocked_reason(CleanupMode::Trash).is_some());
        assert!(page[0].blocked_reason(CleanupMode::Permanent).is_none());
        assert_eq!(store.page(299, 128).unwrap().len(), 1);
        assert!(store.page(0, 129).is_err());
    }

    #[test]
    fn conflicting_duplicate_rolls_back_its_whole_batch() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = IndexedDockerMarks::new(dir.path()).unwrap();
        let first = DockerObject::dangling_test_image("first");
        store.append(std::slice::from_ref(&first)).unwrap();
        let mut changed = first.clone();
        changed.disposition = DockerDisposition::InUse;
        changed.reclaim = DockerReclaim::Ineligible;
        let second = DockerObject::dangling_test_image("second");
        assert!(store.append(&[second.clone(), changed]).is_err());
        assert_eq!(store.len(), 1);
        store.append(&[second]).unwrap();
        store.freeze(2).unwrap();
        assert_eq!(store.page(0, 2).unwrap().len(), 2);
    }

    #[test]
    fn result_failure_preserves_completed_uncertain_and_untouched_targets() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = IndexedDockerMarks::new(dir.path()).unwrap();
        let marks: Vec<_> = (0..3)
            .map(|i| DockerObject::dangling_test_image(&format!("image-{i}")))
            .collect();
        store.append(&marks).unwrap();
        store.freeze(3).unwrap();
        store
            .connection
            .execute_batch(
                "INSERT INTO results(position,state) SELECT position,0 FROM marks;
             CREATE TRIGGER fail_second BEFORE UPDATE OF outcome ON results
             WHEN NEW.position=1 BEGIN SELECT RAISE(FAIL, 'injected failure'); END;",
            )
            .unwrap();
        let mut calls = 0;
        assert!(
            apply_docker(&store, CleanupMode::Permanent, |_| {
                calls += 1;
                CleanupOutcome::Removed
            })
            .is_err()
        );
        assert_eq!(calls, 2);
        let mut stmt = store
            .connection
            .prepare("SELECT state FROM results ORDER BY position")
            .unwrap();
        let states: Vec<i64> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(states, [2, 1, 0]);
    }

    #[test]
    fn trash_records_blocked_docker_without_calling_engine() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = IndexedDockerMarks::new(dir.path()).unwrap();
        store
            .append(&[DockerObject::dangling_test_image("image")])
            .unwrap();
        store.freeze(1).unwrap();
        store
            .connection
            .execute_batch("INSERT INTO results(position,state) SELECT position,0 FROM marks")
            .unwrap();
        apply_docker(&store, CleanupMode::Trash, |_| {
            panic!("engine must not be called")
        })
        .unwrap();
        let (state, outcome): (i64, Vec<u8>) = store
            .connection
            .query_row(
                "SELECT state,outcome FROM results WHERE position=0",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, 2);
        assert!(matches!(
            serde_json::from_slice::<CleanupOutcome>(&outcome).unwrap(),
            CleanupOutcome::Blocked(_)
        ));
    }

    #[test]
    fn cancellation_stops_before_each_mutation_and_preserves_results() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let mut store = IndexedDockerMarks::new(dir.path()).unwrap();
        store
            .append(&[
                DockerObject::dangling_test_image("fixture"),
                DockerObject::dangling_test_image("other"),
            ])
            .unwrap();
        store.freeze(2).unwrap();
        store
            .connection
            .execute_batch("INSERT INTO results(position,state) SELECT position,0 FROM marks")
            .unwrap();
        let mut calls = 0;
        let result = apply_docker_cancellable(
            &store,
            CleanupMode::Permanent,
            |_| {
                calls += 1;
                CleanupOutcome::Removed
            },
            &|| true,
            false,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(calls, 0);
        assert_eq!(
            store.result_page(0, 1).unwrap()[0].state,
            MixedDockerState::Untouched
        );
        let cancelled = AtomicBool::new(false);
        let result = apply_docker_cancellable(
            &store,
            CleanupMode::Permanent,
            |_| {
                calls += 1;
                cancelled.store(true, Ordering::SeqCst);
                CleanupOutcome::Removed
            },
            &|| cancelled.load(Ordering::SeqCst),
            true,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(calls, 1);
        let states = store.result_page(0, 2).unwrap();
        assert_eq!(
            states[0].state,
            MixedDockerState::Complete(CleanupOutcome::Removed)
        );
        assert_eq!(states[1].state, MixedDockerState::Untouched);
    }

    #[tokio::test]
    async fn mixed_plan_confirms_once_and_reports_both_sources() {
        exercise_mixed_plan(false).await;
    }

    #[tokio::test]
    async fn cancellation_after_filesystem_keeps_docker_untouched() {
        exercise_mixed_plan(true).await;
    }

    async fn exercise_mixed_plan(cancel_after_filesystem: bool) {
        use crate::{
            api::{
                Api, Client, ListenerConfig, Refresh, RefreshReply, SelectionAppend, SelectionStart,
            },
            cleanup::{IndexedEvidence, NativeCleanupRoot},
            index::{Index, selection::SelectionMark},
        };
        use std::{fs, ops::ControlFlow, path::PathBuf, sync::Arc};
        struct FixtureRefresh(PathBuf);
        impl Refresh for FixtureRefresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let file = root.join("disposable");
        fs::write(&file, b"fixture").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let entry = read.by_path(&root, &file).unwrap().unwrap().entry;
        let revision = read.watermark();
        drop(read);
        let api = Api::new(index, Arc::new(FixtureRefresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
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
        let cancelled_session = client
            .selection_start(&SelectionStart {
                root: root.clone(),
                root_identity: root_entry.object,
                watermark: revision,
            })
            .await
            .unwrap();
        assert!(
            IndexedEvidence::from_session_cancellable(
                temp.path(),
                &client,
                &cancelled_session,
                &summary,
                std::future::ready(()),
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(client.selection_close(&cancelled_session).await.is_err());
        // Hold an actual page request open, cancel only after it arrived, and
        // verify that the worker waits for the close request before returning.
        let arrived = Arc::new(tokio::sync::Notify::new());
        let page_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let page_arrived = arrived.clone();
        let page_seen_handler = page_seen.clone();
        let close_seen = closed.clone();
        let routes = axum::Router::new()
            .route(
                "/v1/selection/page",
                axum::routing::post(move || {
                    let arrived = page_arrived.clone();
                    let page_seen = page_seen_handler.clone();
                    async move {
                        page_seen.store(true, std::sync::atomic::Ordering::SeqCst);
                        arrived.notify_one();
                        std::future::pending::<axum::Json<bool>>().await
                    }
                }),
            )
            .route(
                "/v1/selection/close",
                axum::routing::post(move || {
                    let closed = close_seen.clone();
                    async move {
                        closed.store(true, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(true)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let stalled_client = Client::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
            None,
        )
        .unwrap();
        let stalled_server =
            tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let stalled_session = crate::api::SelectionSession {
            session: "fixture".into(),
            instance: None,
        };
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            IndexedEvidence::from_session_cancellable(
                temp.path(),
                &stalled_client,
                &stalled_session,
                &summary,
                arrived.notified(),
            ),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "stalled selection cancellation timed out; page arrived: {}; close arrived: {}",
                page_seen.load(std::sync::atomic::Ordering::SeqCst),
                closed.load(std::sync::atomic::Ordering::SeqCst)
            )
        })
        .unwrap();
        assert!(cancelled.is_none());
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!fs::read_dir(temp.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("zdirstat-review-")
        }));
        stalled_server.abort();
        let evidence = IndexedEvidence::from_session(temp.path(), &client, &session, &summary)
            .await
            .unwrap();
        let local = NativeCleanupRoot::capture(&root).unwrap();
        let fs_plan = IndexedReview::new(evidence, revision, Some(&local)).unwrap();
        let mut docker = IndexedDockerMarks::new(temp.path()).unwrap();
        docker
            .append(&[DockerObject::dangling_test_image("disposable-image")])
            .unwrap();
        docker.freeze(1).unwrap();
        let mixed = MixedIndexedReview::new(fs_plan, docker)
            .unwrap()
            .with_mode(CleanupMode::Permanent);
        {
            use crate::tui::{
                cleanup_review::{
                    IndexedCleanupReview, IndexedPage, IndexedPageDirection, IndexedPageKind,
                    IndexedReviewEvent, IndexedReviewRow,
                },
                input::Input,
            };
            use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
            let mut widget = IndexedCleanupReview::from_mixed_plan(&mixed, Bytes::Unknown).unwrap();
            let id = widget.review_id();
            let target = mixed
                .filesystem()
                .evidence()
                .targets_page(None, 1)
                .unwrap()
                .remove(0);
            widget
                .set_page(IndexedPage {
                    review_id: id,
                    request_id: 0,
                    revision,
                    kind: IndexedPageKind::Targets,
                    offset: 0,
                    total: 1,
                    rows: vec![IndexedReviewRow::target(target, "selected".into()).unwrap()],
                    has_previous: false,
                    has_next: false,
                })
                .unwrap();
            let mut input = Input::new(false);
            let press = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
            assert_eq!(
                widget.event(&mut input, &press(KeyCode::Tab)),
                IndexedReviewEvent::Page {
                    review_id: id,
                    request_id: 1,
                    kind: IndexedPageKind::DockerTargets,
                    direction: IndexedPageDirection::First,
                }
            );
            let docker_row = IndexedReviewRow::docker(mixed.docker().page(0, 1).unwrap().remove(0));
            widget
                .set_page(IndexedPage {
                    review_id: id,
                    request_id: 1,
                    revision,
                    kind: IndexedPageKind::DockerTargets,
                    offset: 0,
                    total: 1,
                    rows: vec![docker_row],
                    has_previous: false,
                    has_next: false,
                })
                .unwrap();
            assert_eq!(
                widget.event(&mut input, &press(KeyCode::Enter)),
                IndexedReviewEvent::Redraw
            );
            assert_eq!(
                widget.event(&mut input, &press(KeyCode::Enter)),
                IndexedReviewEvent::Redraw
            );
            assert!(file.exists(), "the default No cannot mutate the fixture");
        }
        let mixed = match mixed.confirm("") {
            Ok(_) => panic!("blank confirmation accepted"),
            Err(plan) => *plan,
        };
        assert!(file.exists());
        let confirmed = match mixed.confirm("DELETE PERMANENTLY") {
            Ok(plan) => plan,
            Err(_) => panic!("confirmation rejected"),
        };
        let refreshed = std::sync::atomic::AtomicUsize::new(0);
        let removed = std::sync::atomic::AtomicUsize::new(0);
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let results = confirmed
            .execute_with_cancellable(
                |_| {
                    refreshed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if cancel_after_filesystem {
                        cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Ok(())
                },
                |_| {
                    removed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    CleanupOutcome::Removed
                },
                &|| cancelled.load(std::sync::atomic::Ordering::SeqCst),
                std::future::pending(),
            )
            .await
            .unwrap();
        assert!(!file.exists());
        assert_eq!(refreshed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(results.filesystem.execution_error.is_none());
        if cancel_after_filesystem {
            assert_eq!(removed.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(results.docker_error.is_some());
            assert_eq!(
                results.docker_page(0, 1).unwrap()[0].state,
                MixedDockerState::Untouched
            );
        } else {
            assert_eq!(removed.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert!(results.docker_error.is_none());
            assert_eq!(
                results.docker_page(0, 1).unwrap()[0].state,
                MixedDockerState::Complete(CleanupOutcome::Removed)
            );
        }
        client.selection_close(&session).await.unwrap();
        server.abort();
    }
}
