//! Revision-pinned disk-backed accounting for an explicit multi-root selection.
#![allow(dead_code, reason = "Awaiting host integration and acceptance")]
use crate::{
    api::{
        Client, SelectionAppend, SelectionInventoryRequest, SelectionPageRequest, SelectionStart,
    },
    cleanup::{IndexedMarks, IndexedScopeMarks, normalize_indexed_scopes_for_summary},
    index::selection::SelectionResult,
    snapshot::{ByteSizes, Bytes, EntryKind},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{io, path::Path};

#[cfg(test)]
pub(super) type TestStageProbe = std::sync::Arc<dyn Fn(bool) + Send + Sync>;
#[cfg(test)]
thread_local! { static TEST_STAGE_PROBE: std::cell::RefCell<Option<TestStageProbe>> = std::cell::RefCell::new(None); }
#[cfg(test)]
pub(super) fn set_test_stage_probe(probe: Option<TestStageProbe>) {
    TEST_STAGE_PROBE.with(|slot| *slot.borrow_mut() = probe);
}
#[cfg(test)]
fn test_stage(open: bool) {
    TEST_STAGE_PROBE.with(|slot| {
        if let Some(probe) = slot.borrow().as_ref() {
            probe(open);
        }
    });
}

fn merge_charge(a: Bytes, b: Bytes) -> Bytes {
    match (a, b) {
        (Bytes::Known(x), Bytes::Known(y)) if x != 0 && y != 0 && x != y => {
            Bytes::Partial(x.max(y))
        }
        (Bytes::Known(x), Bytes::Known(y)) => Bytes::Known(x.max(y)),
        (Bytes::Unknown, Bytes::Unknown) => Bytes::Unknown,
        (Bytes::Unknown, Bytes::Known(0)) | (Bytes::Known(0), Bytes::Unknown) => Bytes::Unknown,
        (Bytes::Unknown, Bytes::Known(x) | Bytes::Partial(x))
        | (Bytes::Known(x) | Bytes::Partial(x), Bytes::Unknown) => Bytes::Partial(x),
        (Bytes::Partial(x), Bytes::Known(y) | Bytes::Partial(y))
        | (Bytes::Known(x), Bytes::Partial(y)) => Bytes::Partial(x.max(y)),
    }
}
fn merge_sizes(a: ByteSizes, b: ByteSizes) -> ByteSizes {
    ByteSizes {
        apparent: merge_charge(a.apparent, b.apparent),
        allocated: merge_charge(a.allocated, b.allocated),
    }
}
fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

/// A watermark conflict is returned before the server creates a selection
/// stage. Transport failures and timeouts cannot establish that outcome.
pub(super) fn selection_start_failure(error: &crate::api::Error, cancelled: bool) -> String {
    if error.watermark_changed() {
        format!("selection start rejected: {error}")
    } else if cancelled {
        format!("selection start cancelled; remote session ownership is unknown: {error}")
    } else {
        format!("selection start failed; remote session ownership is unknown: {error}")
    }
}

async fn request<T, E: std::fmt::Display>(
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    operation: impl std::future::Future<Output = Result<T, E>>,
) -> io::Result<T> {
    if *cancel.borrow() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    tokio::select! {
        biased;
        _ = cancel.changed() => Err(io::ErrorKind::Interrupted.into()),
        result = operation => result.map_err(other),
    }
}

const SESSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn start_session(
    client: &Client,
    start: &SelectionStart,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    timeout: std::time::Duration,
) -> io::Result<crate::api::SelectionSession> {
    if *cancel.borrow() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let operation = client.selection_start(start);
    tokio::pin!(operation);
    let cancelled = tokio::select! {
        biased;
        _ = cancel.changed() => true,
        result = tokio::time::timeout_at(deadline, &mut operation) => return match result {
            Ok(Ok(session)) if *cancel.borrow() => {
                close_session(client, &session, timeout).await?;
                Err(io::ErrorKind::Interrupted.into())
            },
            Ok(Ok(session)) => Ok(session),
            Ok(Err(error)) if error.watermark_changed() && *cancel.borrow() => Err(io::ErrorKind::Interrupted.into()),
            Ok(Err(error)) => Err(other(selection_start_failure(&error, false))),
            Err(_) => Err(other("selection start timed out; remote session ownership is unknown")),
        },
    };
    debug_assert!(cancelled);
    match tokio::time::timeout_at(deadline, &mut operation).await {
        Ok(Ok(session)) => {
            close_session(client, &session, timeout).await?;
            Err(io::ErrorKind::Interrupted.into())
        }
        Ok(Err(error)) if error.watermark_changed() => Err(io::ErrorKind::Interrupted.into()),
        Ok(Err(error)) => Err(other(selection_start_failure(&error, true))),
        Err(_) => Err(other(
            "selection start cancelled; remote session ownership is unknown",
        )),
    }
}

async fn close_session(
    client: &Client,
    session: &crate::api::SelectionSession,
    timeout: std::time::Duration,
) -> io::Result<()> {
    match tokio::time::timeout(timeout, client.selection_close(session)).await {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(other("selection close was not acknowledged")),
        Ok(Err(error)) => Err(other(format!("selection close failed: {error}"))),
        Err(_) => Err(other(
            "selection close timed out; remote session may remain open",
        )),
    }
}

async fn resolve_scope(
    client: &Client,
    directory: &Path,
    union: &Connection,
    scope: IndexedScopeMarks,
    revision: crate::index::Revision,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> io::Result<(Option<IndexedScopeMarks>, u64)> {
    let session = start_session(
        client,
        &SelectionStart {
            root: scope.root.path.clone(),
            root_identity: scope.root.object,
            watermark: revision,
        },
        cancel,
        SESSION_TIMEOUT,
    )
    .await?;
    #[cfg(test)]
    test_stage(true);
    let result: io::Result<(Option<IndexedScopeMarks>, u64)> = async {
        let mut offset = 0;
        loop {
            let page = scope.marks.page(offset, 128)?;
            if page.is_empty() {
                break;
            }
            let reply = request(
                cancel,
                client.selection_append(&SelectionAppend {
                    session: session.session.clone(),
                    offset,
                    marks: page.clone(),
                }),
            )
            .await?;
            offset += page.len() as u64;
            if reply.next != offset {
                return Err(other("inconsistent selection append"));
            }
        }
        let mut finish = 0;
        let summary = loop {
            let page = request(
                cancel,
                client.selection_finish_page(&SelectionPageRequest {
                    session: session.session.clone(),
                    offset: finish,
                    limit: 128,
                }),
            )
            .await?;
            if page.watermark != revision {
                return Err(other("selection watermark changed"));
            }
            match (page.next, page.result) {
                (None, Some(summary)) => break summary,
                (Some(next), None) if next > finish && next <= scope.marks.len() => finish = next,
                _ => return Err(other("invalid selection finish")),
            }
        };
        if summary.watermark != revision || summary.marks != scope.marks.len() {
            return Err(other("inconsistent selection summary"));
        }
        if summary.unresolved == 0 {
            return Ok((Some(scope), 0));
        }
        let mut valid = IndexedMarks::new(directory, &scope.root.path, revision)?;
        let mut cursor = 0;
        loop {
            let page = request(
                cancel,
                client.selection_page(&SelectionPageRequest {
                    session: session.session.clone(),
                    offset: cursor,
                    limit: 1,
                }),
            )
            .await?;
            if page.watermark != revision || page.members.len() != 1 {
                return Err(other("invalid resolved selection page"));
            }
            for member in page.members {
                if member.indexed.is_some() {
                    valid.append(&scope.root.path, revision, &[member.mark])?;
                } else {
                    let path = crate::index::NativePath::new(&member.mark.path).0;
                    if union
                        .execute("UPDATE marks SET unresolved=1 WHERE path=?1", [&path])
                        .map_err(other)?
                        != 1
                    {
                        return Err(other("unresolved mark missing from union"));
                    }
                }
            }
            match page.next {
                Some(next) if next == cursor + 1 && next < scope.marks.len() => cursor = next,
                None if cursor + 1 == scope.marks.len() => break,
                _ => return Err(other("invalid resolved selection cursor")),
            }
        }
        if valid.len() + summary.unresolved != scope.marks.len() {
            return Err(other("inconsistent unresolved selection"));
        }
        Ok((
            (!valid.is_empty()).then_some(IndexedScopeMarks {
                root: scope.root,
                marks: valid,
            }),
            summary.unresolved,
        ))
    }
    .await;
    let close = close_session(client, &session, SESSION_TIMEOUT).await;
    #[cfg(test)]
    if close.is_ok() {
        test_stage(false);
    }
    match (result, close) {
        (Ok(result), Ok(_)) => Ok(result),
        (Err(error), Ok(_)) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(close)) => Err(other(format!("{error}; selection close: {close}"))),
    }
}

/// Input stores are frozen at one watermark; cancellation is cooperative and
/// every opened remote stage is closed before this future returns.
pub(super) async fn summarize(
    client: &Client,
    directory: &Path,
    scopes: Vec<IndexedScopeMarks>,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> io::Result<SelectionResult> {
    let revision = scopes
        .first()
        .ok_or_else(|| other("no marked scopes"))?
        .marks
        .watermark();
    if scopes.len() > 16
        || scopes.iter().any(|scope| {
            scope.marks.watermark() != revision
                || scope.marks.root() != scope.root.path
                || scope.marks.is_empty()
        })
    {
        return Err(other("invalid or excessive selection scopes"));
    }
    let file = tempfile::Builder::new()
        .prefix("zdirstat-summary-")
        .suffix(".sqlite")
        .tempfile_in(directory)?
        .into_temp_path();
    let db = Connection::open(&file).map_err(other)?;
    db.execute_batch("CREATE TABLE objects (id BLOB PRIMARY KEY, sizes BLOB NOT NULL); CREATE TABLE marks (path BLOB PRIMARY KEY, data BLOB NOT NULL, unresolved INTEGER NOT NULL DEFAULT 0)").map_err(other)?;
    let mut counts = [0u64; 3];
    let mut incoming = 0u64;
    for scope in &scopes {
        let mut offset = 0;
        loop {
            if *cancel.borrow() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let page = scope.marks.page(offset, 128)?;
            if page.is_empty() {
                break;
            }
            for mark in &page {
                incoming = incoming
                    .checked_add(1)
                    .ok_or_else(|| other("too many marks"))?;
                if incoming > crate::tui::paged_projection::MAX_TRACKED as u64 {
                    return Err(other("too many marks"));
                }
                let path = crate::index::NativePath::new(&mark.path).0;
                let data = bincode::serialize(mark).map_err(other)?;
                let previous: Option<Vec<u8>> = db
                    .query_row("SELECT data FROM marks WHERE path=?1", [&path], |row| {
                        row.get(0)
                    })
                    .optional()
                    .map_err(other)?;
                if let Some(previous) = previous {
                    if previous != data {
                        return Err(other("conflicting identities for selected path"));
                    }
                    continue;
                }
                db.execute(
                    "INSERT INTO marks(path,data) VALUES(?1,?2)",
                    params![path, data],
                )
                .map_err(other)?;
                let index = match mark.kind {
                    EntryKind::File => 0,
                    EntryKind::Directory => 1,
                    _ => 2,
                };
                counts[index] = counts[index]
                    .checked_add(1)
                    .ok_or_else(|| other("too many marks"))?;
            }
            offset += page.len() as u64;
        }
    }
    let total = counts
        .iter()
        .try_fold(0u64, |sum, count| sum.checked_add(*count))
        .ok_or_else(|| other("too many marks"))?;
    if total > crate::tui::paged_projection::MAX_TRACKED as u64 {
        return Err(other("too many marks"));
    }
    let mut resolved = Vec::new();
    for scope in scopes {
        let (scope, _) = resolve_scope(client, directory, &db, scope, revision, cancel).await?;
        if let Some(scope) = scope {
            resolved.push(scope);
        }
    }
    let unresolved: i64 = db
        .query_row("SELECT COUNT(*) FROM marks WHERE unresolved=1", [], |row| {
            row.get(0)
        })
        .map_err(other)?;
    let unresolved = u64::try_from(unresolved).map_err(other)?;
    if resolved.is_empty() {
        return Ok(SelectionResult {
            watermark: revision,
            marks: total,
            files: counts[0],
            directories: counts[1],
            other: counts[2],
            unresolved,
            sizes: ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
            identities_resolved: false,
        });
    }
    let scopes = normalize_indexed_scopes_for_summary(directory, client, resolved, cancel)
        .await
        .map_err(other)?;
    let mut partial_apparent = false;
    let mut partial_allocated = false;
    let mut unknown_apparent = false;
    let mut unknown_allocated = false;
    let mut known_apparent = false;
    let mut known_allocated = false;
    for scope in scopes {
        if *cancel.borrow() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let session = start_session(
            client,
            &SelectionStart {
                root: scope.root.path.clone(),
                root_identity: scope.root.object,
                watermark: revision,
            },
            cancel,
            SESSION_TIMEOUT,
        )
        .await?;
        let result: io::Result<()> = async {
            let mut offset = 0;
            loop {
                if *cancel.borrow() { return Err(io::ErrorKind::Interrupted.into()); }
                let page = scope.marks.page(offset, 128)?;
                if page.is_empty() { break; }
                let next = request(cancel, client.selection_append(&SelectionAppend { session: session.session.clone(), offset, marks: page.clone() })).await?;
                offset += page.len() as u64;
                if next.next != offset { return Err(other("inconsistent selection append")); }
            }
            let mut finish = 0;
            let summary = loop {
                if *cancel.borrow() { return Err(io::ErrorKind::Interrupted.into()); }
                let page = request(cancel, client.selection_finish_page(&SelectionPageRequest { session: session.session.clone(), offset: finish, limit: 128 })).await?;
                if page.watermark != revision { return Err(other("selection watermark changed")); }
                match (page.next, page.result) { (None, Some(result)) => break result, (Some(next), None) if next > finish && next <= scope.marks.len() => finish = next, _ => return Err(other("invalid selection finish")) }
            };
            if summary.watermark != revision || summary.marks != scope.marks.len() || !summary.identities_resolved { return Err(other("selection identities are unresolved or inconsistent")); }
            partial_apparent |= matches!(summary.sizes.apparent, Bytes::Partial(_));
            partial_allocated |= matches!(summary.sizes.allocated, Bytes::Partial(_));
            unknown_apparent |= matches!(summary.sizes.apparent, Bytes::Unknown);
            unknown_allocated |= matches!(summary.sizes.allocated, Bytes::Unknown);
            known_apparent |= !matches!(summary.sizes.apparent, Bytes::Unknown);
            known_allocated |= !matches!(summary.sizes.allocated, Bytes::Unknown);
            let mut after = None;
            loop {
                if *cancel.borrow() { return Err(io::ErrorKind::Interrupted.into()); }
                let page = request(cancel, client.selection_summary_inventory(&SelectionInventoryRequest { session: session.session.clone(), after, limit: 128 })).await?;
                if page.watermark != revision { return Err(other("inventory watermark changed")); }
                for item in page.entries {
                    let entry = item.indexed.entry;
                    if entry.kind != EntryKind::File { continue; }
                    let mut key = Vec::new();
                    if let Some(object) = entry.object {
                        key.push(1);
                        key.extend(bincode::serialize(&object).map_err(other)?);
                    } else {
                        key.push(0);
                        key.extend(crate::index::NativePath::new(&entry.path).0);
                    }
                    let previous: Option<Vec<u8>> = db.query_row("SELECT sizes FROM objects WHERE id=?1", [&key], |row| row.get(0)).optional().map_err(other)?;
                    let mut sizes = entry.subtree_bytes;
                    if entry.stale || entry.coverage != crate::snapshot::Coverage::Complete { sizes = crate::accounting::incomplete(sizes); }
                    if let Some(previous) = previous { sizes = merge_sizes(bincode::deserialize(&previous).map_err(other)?, sizes); }
                    let encoded = bincode::serialize(&sizes).map_err(other)?;
                    db.execute("INSERT INTO objects(id,sizes) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET sizes=excluded.sizes", params![key,encoded]).map_err(other)?;
                }
                match (page.next, page.complete) { (None,true) => break, (Some(next),false) if after.is_none_or(|previous| next > previous) => after=Some(next), _ => return Err(other("invalid inventory cursor")) }
            }
            Ok(())
        }.await;
        let close = close_session(client, &session, SESSION_TIMEOUT).await;
        match (result, close) {
            (Err(error), Err(close)) => {
                return Err(other(format!("{error}; selection close: {close}")));
            }
            (Err(error), _) | (_, Err(error)) => return Err(error),
            (Ok(()), Ok(_)) => {}
        }
    }
    let mut statement = db.prepare("SELECT sizes FROM objects").map_err(other)?;
    let mut rows = statement.query([]).map_err(other)?;
    let mut totals = ByteSizes {
        apparent: Bytes::Known(0),
        allocated: Bytes::Known(0),
    };
    while let Some(row) = rows.next().map_err(other)? {
        if *cancel.borrow() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let encoded: Vec<u8> = row.get(0).map_err(other)?;
        let sizes: ByteSizes = bincode::deserialize(&encoded).map_err(other)?;
        totals.apparent = crate::accounting::sum(totals.apparent, sizes.apparent);
        totals.allocated = crate::accounting::sum(totals.allocated, sizes.allocated);
    }
    if unknown_apparent {
        totals.apparent = if known_apparent {
            crate::accounting::sum(totals.apparent, Bytes::Unknown)
        } else {
            Bytes::Unknown
        };
    }
    if unknown_allocated {
        totals.allocated = if known_allocated {
            crate::accounting::sum(totals.allocated, Bytes::Unknown)
        } else {
            Bytes::Unknown
        };
    }
    if unresolved > 0 {
        totals = crate::accounting::incomplete(totals);
    }
    if partial_apparent && let Bytes::Known(n) = totals.apparent {
        totals.apparent = Bytes::Partial(n);
    }
    if partial_allocated && let Bytes::Known(n) = totals.allocated {
        totals.allocated = Bytes::Partial(n);
    }
    Ok(SelectionResult {
        watermark: revision,
        marks: total,
        files: counts[0],
        directories: counts[1],
        other: counts[2],
        unresolved,
        sizes: totals,
        identities_resolved: unresolved == 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{Api, ListenerConfig, Refresh, RefreshReply},
        cleanup::IndexedMarks,
        index::{Index, selection::SelectionMark},
    };
    use std::{fs, ops::ControlFlow, path::PathBuf, sync::Arc};
    struct Fresh(Vec<PathBuf>);
    impl Refresh for Fresh {
        fn roots(&self) -> Vec<PathBuf> {
            self.0.clone()
        }
        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }

    #[tokio::test]
    async fn stale_selection_start_reports_rejection_without_unknown_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(dir.path().join("index.sqlite")).unwrap();
        let stages = || {
            let mut names = fs::read_dir(index.staging_directory())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name.to_string_lossy().starts_with("zdirstat-selection-"))
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let before = stages();
        let api = Api::new(index.clone(), Arc::new(Fresh(vec![dir.path().to_owned()]))).unwrap();
        let client = Client::in_process(api);
        let (_stop, mut cancel) = tokio::sync::watch::channel(false);
        let request = SelectionStart {
            root: dir.path().to_owned(),
            root_identity: None,
            watermark: crate::index::Revision(index.read().unwrap().watermark().0 + 1),
        };
        let error = start_session(&client, &request, &mut cancel, SESSION_TIMEOUT)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("selection start rejected"), "{error}");
        assert!(error.contains("watermark changed"), "{error}");
        assert!(!error.contains("ownership is unknown"), "{error}");
        assert_eq!(stages(), before);

        let transport = crate::api::Error::Transport(io::Error::other("connection lost"));
        assert!(selection_start_failure(&transport, false).contains("ownership is unknown"));
    }

    #[tokio::test]
    async fn cancelled_start_with_stale_watermark_reports_interrupted() {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handler_arrived = arrived.clone();
        let handler_release = release.clone();
        let routes = axum::Router::new().route(
            "/v1/selection/start",
            axum::routing::post(move || {
                let arrived = handler_arrived.clone();
                let release = handler_release.clone();
                async move {
                    arrived.notify_one();
                    release.notified().await;
                    (
                        axum::http::StatusCode::CONFLICT,
                        axum::Json(serde_json::json!({
                            "code": "watermark_changed",
                            "message": "index watermark changed; restart the query"
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = Client::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let (stop, mut cancel) = tokio::sync::watch::channel(false);
        let request = SelectionStart {
            root: PathBuf::from("root"),
            root_identity: None,
            watermark: crate::index::Revision(1),
        };
        let task = tokio::spawn(async move {
            start_session(&client, &request, &mut cancel, SESSION_TIMEOUT).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), arrived.notified())
            .await
            .unwrap();
        stop.send_replace(true);
        release.notify_one();
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        server.abort();
    }
    #[test]
    fn charged_alias_merge_preserves_unknown_and_detects_disagreement() {
        assert_eq!(
            merge_charge(Bytes::Known(0), Bytes::Known(10)),
            Bytes::Known(10)
        );
        assert_eq!(
            merge_charge(Bytes::Known(10), Bytes::Known(10)),
            Bytes::Known(10)
        );
        assert_eq!(
            merge_charge(Bytes::Known(10), Bytes::Known(12)),
            Bytes::Partial(12)
        );
        assert_eq!(
            merge_charge(Bytes::Unknown, Bytes::Known(0)),
            Bytes::Unknown
        );
        assert_eq!(
            merge_charge(Bytes::Unknown, Bytes::Known(10)),
            Bytes::Partial(10)
        );
    }

    #[tokio::test]
    async fn stalled_session_start_and_close_are_bounded() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let started = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let start_count = started.clone();
        let close_count = closed.clone();
        let routes = axum::Router::new()
            .route(
                "/v1/selection/start",
                axum::routing::post(move || {
                    let count = start_count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        std::future::pending::<axum::Json<bool>>().await
                    }
                }),
            )
            .route(
                "/v1/selection/close",
                axum::routing::post(move || {
                    let count = close_count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        std::future::pending::<axum::Json<bool>>().await
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = Client::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let (_stop, mut cancel) = tokio::sync::watch::channel(false);
        let dir = tempfile::tempdir().unwrap();
        let start = SelectionStart {
            root: dir.path().to_owned(),
            root_identity: None,
            watermark: crate::index::Revision(1),
        };
        let error = start_session(
            &client,
            &start,
            &mut cancel,
            std::time::Duration::from_millis(300),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("ownership is unknown"));
        assert_eq!(started.load(Ordering::SeqCst), 1);
        let (stop, mut cancelled) = tokio::sync::watch::channel(false);
        let pending_client = client.clone();
        let pending_start = start.clone();
        let pending = tokio::spawn(async move {
            start_session(
                &pending_client,
                &pending_start,
                &mut cancelled,
                std::time::Duration::from_millis(500),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while started.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        stop.send_replace(true);
        let error = pending.await.unwrap().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cancelled; remote session ownership is unknown")
        );
        let session = crate::api::SelectionSession {
            session: "fixture".into(),
            instance: None,
        };
        let error = close_session(&client, &session, std::time::Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("may remain open"));
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_start_waits_for_created_session_and_closes_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let arrived = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let closed = Arc::new(AtomicBool::new(false));
        let on_start = arrived.clone();
        let start_release = release.clone();
        let on_close = closed.clone();
        let routes = axum::Router::new()
            .route(
                "/v1/selection/start",
                axum::routing::post(move || {
                    let arrived = on_start.clone();
                    let release = start_release.clone();
                    async move {
                        arrived.notify_one();
                        release.notified().await;
                        axum::Json(crate::api::SelectionSession {
                            session: "created".into(),
                            instance: None,
                        })
                    }
                }),
            )
            .route(
                "/v1/selection/close",
                axum::routing::post(move || {
                    let closed = on_close.clone();
                    async move {
                        closed.store(true, Ordering::SeqCst);
                        axum::Json(true)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = Client::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let (stop, mut cancel) = tokio::sync::watch::channel(false);
        let dir = tempfile::tempdir().unwrap();
        let start = SelectionStart {
            root: dir.path().to_owned(),
            root_identity: None,
            watermark: crate::index::Revision(1),
        };
        let task = tokio::spawn(async move {
            start_session(
                &client,
                &start,
                &mut cancel,
                std::time::Duration::from_secs(5),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), arrived.notified())
            .await
            .unwrap();
        stop.send_replace(true);
        release.notify_one();
        assert_eq!(
            task.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert!(closed.load(Ordering::SeqCst));
        server.abort();
    }

    #[tokio::test]
    async fn nonfile_direct_bytes_match_indexed_selection() {
        use crate::{
            index::{Change, Update},
            scan::Observation,
            snapshot::Coverage,
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("dir")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let initial = index.commit(&[scan]).unwrap().unwrap().revision;
        let read = index.read().unwrap();
        let directory = read
            .by_path(&root, &root.join("dir"))
            .unwrap()
            .unwrap()
            .entry;
        drop(read);
        let bytes = ByteSizes {
            apparent: Bytes::Known(123),
            allocated: Bytes::Known(456),
        };
        let observed = std::time::SystemTime::now();
        let make = |path, kind, object, created_at| Change::Put {
            observation: Observation {
                path,
                kind,
                object,
                links: None,
                bytes,
                observed_at: observed,
                modified_at: None,
                created_at,
            },
            coverage: Coverage::Complete,
        };
        index
            .commit(&[Update::changes(
                root.clone(),
                initial,
                vec![
                    make(
                        directory.path.clone(),
                        EntryKind::Directory,
                        directory.object,
                        directory.created_at,
                    ),
                    make(
                        root.join("link"),
                        EntryKind::Symlink,
                        directory.object,
                        None,
                    ),
                    make(
                        root.join("special"),
                        EntryKind::Other,
                        directory.object,
                        None,
                    ),
                ],
            )])
            .unwrap();
        let read = index.read().unwrap();
        let revision = read.watermark();
        let source = read.by_path(&root, &root).unwrap().unwrap().entry;
        let entries: Vec<_> = [root.join("dir"), root.join("link"), root.join("special")]
            .iter()
            .map(|path| read.by_path(&root, path).unwrap().unwrap().entry)
            .collect();
        assert!(entries.iter().all(|entry| entry.observed_bytes == bytes));
        let selection: Vec<_> = entries
            .iter()
            .map(|entry| SelectionMark {
                path: entry.path.clone(),
                object: entry.object,
                kind: entry.kind,
                created: entry.created_at,
            })
            .collect();
        let mut stage = crate::index::selection::SelectionStage::new(
            temp.path(),
            root.clone(),
            source.object,
            revision,
        )
        .unwrap();
        stage.append(0, &selection).unwrap();
        let expected = stage.resolve(&read).unwrap();
        let mut marks = IndexedMarks::new(temp.path(), &root, revision).unwrap();
        marks.append(&root, revision, &selection).unwrap();
        drop(read);
        let api = Api::new(index, Arc::new(Fresh(vec![root]))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let (_stop, mut cancel) = tokio::sync::watch::channel(false);
        let actual = summarize(
            &client,
            temp.path(),
            vec![IndexedScopeMarks {
                root: source,
                marks,
            }],
            &mut cancel,
        )
        .await
        .unwrap();
        assert_eq!(actual.sizes, expected.sizes);
        assert_eq!(actual.sizes.apparent, Bytes::Known(0));
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_contribution_matches_single_root_selection() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("target"), b"payload").unwrap();
        std::os::unix::fs::symlink("target", root.join("link")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap();
        let read = index.read().unwrap();
        let revision = read.watermark();
        let source = read.by_path(&root, &root).unwrap().unwrap().entry;
        let entry = read
            .by_path(&root, &root.join("link"))
            .unwrap()
            .unwrap()
            .entry;
        let mark = SelectionMark {
            path: entry.path,
            object: entry.object,
            kind: entry.kind,
            created: entry.created_at,
        };
        let mut stage = crate::index::selection::SelectionStage::new(
            temp.path(),
            root.clone(),
            source.object,
            revision,
        )
        .unwrap();
        stage.append(0, std::slice::from_ref(&mark)).unwrap();
        let expected = stage.resolve(&read).unwrap();
        let mut marks = IndexedMarks::new(temp.path(), &root, revision).unwrap();
        marks.append(&root, revision, &[mark]).unwrap();
        drop(read);
        let api = Api::new(index, Arc::new(Fresh(vec![root]))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let (_stop, mut cancel) = tokio::sync::watch::channel(false);
        let actual = summarize(
            &client,
            temp.path(),
            vec![IndexedScopeMarks {
                root: source,
                marks,
            }],
            &mut cancel,
        )
        .await
        .unwrap();
        assert_eq!(actual.sizes, expected.sizes);
        server.abort();
    }

    #[tokio::test]
    async fn pending_request_stops_on_cancellation() {
        let (stop, mut cancel) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(async move {
            request(&mut cancel, std::future::pending::<Result<(), io::Error>>()).await
        });
        stop.send_replace(true);
        assert_eq!(
            task.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[tokio::test]
    async fn union_deduplicates_nested_roots_and_cross_root_hardlinks() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a");
        let nested = a.join("nested");
        let b = temp.path().join("b");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(nested.join("file"), b"0123456789").unwrap();
        fs::hard_link(nested.join("file"), b.join("alias")).unwrap();
        // This earlier alias is charged within root A but is outside the selected directory.
        fs::hard_link(nested.join("file"), a.join("aaa")).unwrap();
        let a = fs::canonicalize(a).unwrap();
        let nested = fs::canonicalize(nested).unwrap();
        let b = fs::canonicalize(b).unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        let scans: Vec<_> = [&a, &nested, &b]
            .into_iter()
            .map(|root| index.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        index.commit(&scans).unwrap();
        let read = index.read().unwrap();
        let revision = read.watermark();
        let mut scopes = Vec::new();
        for (root, path) in [
            (&a, nested.clone()),
            (&a, nested.join("file")),
            (&nested, nested.join("file")),
            (&b, b.join("alias")),
        ] {
            let root_entry = read.by_path(root, root).unwrap().unwrap().entry;
            let entry = read.by_path(root, &path).unwrap().unwrap().entry;
            let mut marks = IndexedMarks::new(temp.path(), root, revision).unwrap();
            marks
                .append(
                    root,
                    revision,
                    &[SelectionMark {
                        path: entry.path,
                        object: entry.object,
                        kind: entry.kind,
                        created: entry.created_at,
                    }],
                )
                .unwrap();
            scopes.push(IndexedScopeMarks {
                root: root_entry,
                marks,
            });
        }
        let root_entry = read.by_path(&a, &a).unwrap().unwrap().entry;
        let selected_entry = read.by_path(&a, &nested).unwrap().unwrap().entry;
        let mut alias_marks = IndexedMarks::new(temp.path(), &a, revision).unwrap();
        alias_marks
            .append(
                &a,
                revision,
                &[SelectionMark {
                    path: selected_entry.path.clone(),
                    object: selected_entry.object,
                    kind: selected_entry.kind,
                    created: selected_entry.created_at,
                }],
            )
            .unwrap();
        let alias_scope = IndexedScopeMarks {
            root: root_entry.clone(),
            marks: alias_marks,
        };
        let mut mixed_marks = IndexedMarks::new(temp.path(), &a, revision).unwrap();
        mixed_marks
            .append(
                &a,
                revision,
                &[
                    SelectionMark {
                        path: selected_entry.path.clone(),
                        object: selected_entry.object,
                        kind: selected_entry.kind,
                        created: selected_entry.created_at,
                    },
                    SelectionMark {
                        path: a.join("missing"),
                        object: root_entry.object,
                        kind: EntryKind::File,
                        created: None,
                    },
                ],
            )
            .unwrap();
        let mixed_scope = IndexedScopeMarks {
            root: root_entry.clone(),
            marks: mixed_marks,
        };
        let mut missing_marks = IndexedMarks::new(temp.path(), &a, revision).unwrap();
        missing_marks
            .append(
                &a,
                revision,
                &[SelectionMark {
                    path: a.join("missing"),
                    object: root_entry.object,
                    kind: EntryKind::File,
                    created: None,
                }],
            )
            .unwrap();
        let missing_scope = IndexedScopeMarks {
            root: root_entry.clone(),
            marks: missing_marks,
        };
        let mut duplicate_missing = IndexedMarks::new(temp.path(), &a, revision).unwrap();
        duplicate_missing
            .append(&a, revision, &missing_scope.marks.page(0, 1).unwrap())
            .unwrap();
        let duplicate_missing_scope = IndexedScopeMarks {
            root: root_entry.clone(),
            marks: duplicate_missing,
        };
        let mut conflicts = Vec::new();
        for kind in [EntryKind::File, EntryKind::Directory] {
            let mut marks = IndexedMarks::new(temp.path(), &a, revision).unwrap();
            marks
                .append(
                    &a,
                    revision,
                    &[SelectionMark {
                        path: a.join("conflict"),
                        object: root_entry.object,
                        kind,
                        created: None,
                    }],
                )
                .unwrap();
            conflicts.push(IndexedScopeMarks {
                root: root_entry.clone(),
                marks,
            });
        }
        drop(read);
        let api = Api::new(
            index.clone(),
            Arc::new(Fresh(vec![a.clone(), nested.clone(), b])),
        )
        .unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api)
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let (_send, mut cancel) = tokio::sync::watch::channel(false);
        let result = summarize(&client, temp.path(), scopes, &mut cancel)
            .await
            .unwrap();
        assert_eq!((result.marks, result.files, result.directories), (3, 2, 1));
        assert_eq!(result.sizes.apparent, Bytes::Known(10));
        assert!(matches!(result.sizes.allocated, Bytes::Known(_)));
        let single = summarize(&client, temp.path(), vec![alias_scope], &mut cancel)
            .await
            .unwrap();
        assert_eq!(
            single.sizes.apparent,
            Bytes::Known(0),
            "the charged alias lies outside the selected directory"
        );
        let mixed = summarize(&client, temp.path(), vec![mixed_scope], &mut cancel)
            .await
            .unwrap();
        assert_eq!((mixed.marks, mixed.unresolved), (2, 1));
        assert!(!mixed.identities_resolved);
        assert_eq!(mixed.sizes.apparent, Bytes::Partial(0));
        let missing = summarize(
            &client,
            temp.path(),
            vec![missing_scope, duplicate_missing_scope],
            &mut cancel,
        )
        .await
        .unwrap();
        assert_eq!((missing.marks, missing.unresolved), (1, 1));
        assert_eq!(missing.sizes.apparent, Bytes::Unknown);
        let conflict = summarize(&client, temp.path(), conflicts, &mut cancel)
            .await
            .unwrap_err();
        assert!(conflict.to_string().contains("conflicting identities"));
        // Summary traversal cannot be switched into cleanup inventory on the
        // same server-side session, even for the same cursor.
        let session = client
            .selection_start(&SelectionStart {
                root: a.clone(),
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
                    path: selected_entry.path,
                    object: selected_entry.object,
                    kind: selected_entry.kind,
                    created: selected_entry.created_at,
                }],
            })
            .await
            .unwrap();
        client
            .selection_finish_page(&SelectionPageRequest {
                session: session.session.clone(),
                offset: 0,
                limit: 128,
            })
            .await
            .unwrap();
        let request = SelectionInventoryRequest {
            session: session.session.clone(),
            after: None,
            limit: 128,
        };
        client.selection_summary_inventory(&request).await.unwrap();
        assert!(client.selection_inventory(&request).await.is_err());
        client.selection_close(&session).await.unwrap();
        // A stale retained child produces a partial indexed subtree. Compare
        // the union path with the existing single-root finish contract.
        index
            .commit(&[crate::index::Update::changes(
                a.clone(),
                revision,
                vec![crate::index::Change::MarkStale {
                    path: nested.join("file"),
                    at: std::time::SystemTime::now(),
                }],
            )])
            .unwrap();
        let read = index.read().unwrap();
        let partial_revision = read.watermark();
        let partial_root = read.by_path(&a, &a).unwrap().unwrap().entry;
        let partial_dir = read.by_path(&a, &nested).unwrap().unwrap().entry;
        let mark = SelectionMark {
            path: partial_dir.path,
            object: partial_dir.object,
            kind: partial_dir.kind,
            created: partial_dir.created_at,
        };
        let mut stage = crate::index::selection::SelectionStage::new(
            temp.path(),
            a.clone(),
            partial_root.object,
            partial_revision,
        )
        .unwrap();
        stage.append(0, std::slice::from_ref(&mark)).unwrap();
        let expected = stage.resolve(&read).unwrap();
        assert!(matches!(
            expected.sizes.apparent,
            Bytes::Partial(_) | Bytes::Unknown
        ));
        let mut marks = IndexedMarks::new(temp.path(), &a, partial_revision).unwrap();
        marks.append(&a, partial_revision, &[mark]).unwrap();
        drop(read);
        let partial = summarize(
            &client,
            temp.path(),
            vec![IndexedScopeMarks {
                root: partial_root,
                marks,
            }],
            &mut cancel,
        )
        .await
        .unwrap();
        assert_eq!(partial.sizes, expected.sizes);
        server.abort();
    }
}
