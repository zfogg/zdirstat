use super::*;

use std::{fs, net::Ipv4Addr, ops::ControlFlow, time::SystemTime};

use axum::{
    Json, Router,
    extract::{Query, WebSocketUpgrade, ws::Message},
    routing::{get, post},
};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{Terminal, backend::TestBackend, layout::Rect};
use tokio::sync::mpsc;

use crate::{
    api::{Api, ListenerConfig, Refresh, SnapshotData},
    index::{Index, IndexedEntry},
    map::TileId,
    palette::{ColorDepth, TerminalPalette, Theme},
    tui::{MapApp, Options, TerminalMapSource},
};

const WAIT: Duration = Duration::from_secs(12);

#[test]
fn committing_status_animates_without_claiming_scan_progress() {
    let view = LiveView {
        progress: Some(Progress {
            root: PathBuf::from("."),
            phase: RefreshPhase::Committing,
            observed: 42,
            issues: 0,
            message: None,
            loading: Some(crate::loading::LoadingProgress {
                kind: crate::loading::LoadingKind::Files,
                completed: 10,
                total: Some(42),
            }),
        }),
        ..LiveView::default()
    };
    let first = view.status_with_loading(None, 0, true);
    let second = view.status_with_loading(None, 1, true);
    assert!(first.contains("Saving index | 42 observed"));
    assert!(!first.contains("Scanning files"));
    assert_ne!(first, second);
}

#[tokio::test]
async fn live_snapshot_download_reports_progress_before_response_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let routes = Router::new().route(
        "/v1/snapshot",
        post(|| async {
            let body = serde_json::to_vec(&SnapshotResponse {
                watermark: Revision(0),
                snapshot: None,
            })
            .unwrap();
            let stream = futures_util::stream::unfold((body, 0), |(body, part)| async move {
                if part == 8 {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
                let start = body.len() * part / 8;
                let end = body.len() * (part + 1) / 8;
                Some((
                    Ok::<_, std::io::Error>(body[start..end].to_vec()),
                    (body, part + 1),
                ))
            });
            axum::body::Body::from_stream(stream)
        }),
    );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let client = Client::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        None,
        None,
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let mut feed = LiveFeed::start(client, root.clone(), root, Duration::from_millis(50)).unwrap();
    let loading = until(&mut feed, |view| {
        view.loading.is_some_and(|progress| progress.completed > 0)
    })
    .await;
    assert!(loading.snapshot.is_none());
    assert!(
        loading
            .status_with_loading(None, 0, true)
            .contains("Downloading index bytes")
    );
    assert_ne!(
        loading.status_with_loading(None, 0, true),
        loading.status_with_loading(None, 1, true)
    );
    drop(feed);
    server.abort();
}

#[tokio::test]
async fn slow_extra_preview_page_keeps_verified_first_page() {
    check_extra_preview_page(0).await;
}

#[tokio::test]
async fn inconsistent_extra_preview_page_is_rejected() {
    check_extra_preview_page(1).await;
}

#[tokio::test]
async fn forbidden_extra_preview_page_is_reported() {
    check_extra_preview_page(2).await;
}

async fn check_extra_preview_page(mode: u8) {
    let temp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(temp.path()).unwrap();
    let mut preview = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
    let (directory, _) = crate::scan::observe_file(&root).unwrap();
    preview
        .accept(crate::scan::ScanEvent::Observed(&directory))
        .unwrap();
    for name in ["first", "second"] {
        let mut file = directory.clone();
        file.path = root.join(name);
        file.kind = crate::snapshot::EntryKind::File;
        file.object = None;
        file.links = None;
        preview
            .accept(crate::scan::ScanEvent::Observed(&file))
            .unwrap();
    }
    let handle = preview.publish(1, Revision(0)).unwrap();
    let convert = |page: crate::index::preview::PreviewPage| crate::api::PreviewDirectoryPage {
        ancestors: page.ancestors,
        page: crate::api::DirectoryPage {
            watermark: handle.revision,
            reference_at: page.reference_at,
            directory: page.directory,
            children: page.children,
            next: page.next,
            previous: page.previous,
        },
    };
    let first = convert(handle.directory(None, None, None, 1).unwrap().unwrap());
    let mut second = convert(
        handle
            .directory(None, first.page.next, None, 1)
            .unwrap()
            .unwrap(),
    );
    if mode == 1 {
        second.page.reference_at += Duration::from_secs(1);
    }
    let routes = Router::new().route(
        "/v2/preview/directory",
        post(
            move |Json(request): Json<crate::api::PreviewDirectoryRequest>| {
                let first = first.clone();
                let second = second.clone();
                async move {
                    if request.after.is_some() {
                        if mode == 0 {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                        if mode == 2 {
                            (axum::http::StatusCode::FORBIDDEN, Json(second))
                        } else {
                            (axum::http::StatusCode::OK, Json(second))
                        }
                    } else {
                        (axum::http::StatusCode::OK, Json(first))
                    }
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let client = Client::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        None,
        None,
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let request = crate::api::PreviewDirectoryRequest {
        instance: "test".into(),
        root,
        generation: 1,
        epoch: handle.epoch,
        revision: handle.revision,
        directory: None,
        after: None,
        before: None,
        limit: 1,
    };
    let (request, result) = crate::api::bounded_preview_page(&client, request, None).await;
    if mode == 0 {
        let page = result.unwrap().unwrap();
        assert_eq!(page.page.children.len(), 1);
        assert!(page.page.next.is_some());
        assert!(crate::api::valid_preview_batch(&request, &page));
    } else if mode == 1 {
        assert!(matches!(result, Err(crate::api::Error::Protocol(_))));
    } else {
        assert!(matches!(
            result,
            Err(crate::api::Error::Response { status: 403, .. })
        ));
    }
    server.abort();
}

#[tokio::test]
async fn bounded_live_preview_collects_multiple_protocol_pages() {
    let temp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(temp.path()).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let api = Api::new(index, Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut preview = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
    let (directory, _) = crate::scan::observe_file(&root).unwrap();
    preview
        .accept(crate::scan::ScanEvent::Observed(&directory))
        .unwrap();
    for number in 0..520 {
        let mut file = directory.clone();
        file.path = root.join(format!("file-{number:04}"));
        file.kind = crate::snapshot::EntryKind::File;
        file.object = None;
        file.links = None;
        preview
            .accept(crate::scan::ScanEvent::Observed(&file))
            .unwrap();
    }
    let handle = preview.publish(1, Revision(0)).unwrap();
    let mut stream = client.subscribe_preview(Revision(0)).await.unwrap();
    api.preview(crate::daemon::Preview::Paged(handle.clone()));
    let instance = tokio::time::timeout(WAIT, async {
        loop {
            if let StreamEvent::Preview { instance, .. } = stream.recv().await.unwrap() {
                break instance;
            }
        }
    })
    .await
    .unwrap();
    let request = crate::api::PreviewDirectoryRequest {
        instance,
        root,
        generation: handle.generation,
        epoch: handle.epoch,
        revision: handle.revision,
        directory: None,
        after: None,
        before: None,
        limit: crate::api::MAX_QUERY_PAGE,
    };
    let (request, result) = crate::api::bounded_preview_page(&client, request, None).await;
    let page = result.unwrap().unwrap();
    assert!(crate::api::valid_preview_batch(&request, &page));
    assert_eq!(page.page.children.len(), 520);
    assert!(page.page.next.is_none());
    server.abort();
}

#[test]
fn limited_live_preview_status_discloses_the_directory_page() {
    use crate::snapshot::LocalSnapshotProvider;
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().to_owned();
    let snapshot = crate::scan::NativeSnapshotProvider
        .open(&root)
        .unwrap()
        .with_issue(crate::snapshot::ScanIssue {
            path: root,
            kind: std::io::ErrorKind::Other,
            message: super::super::local_scan::PREVIEW_PAGE_LIMIT_MESSAGE.into(),
        });
    let view = LiveView {
        preview: Some((1, Arc::new(snapshot))),
        ..LiveView::default()
    };
    assert!(
        view.status_with_loading(None, 0, true)
            .contains("partial directory")
    );
}

#[tokio::test]
async fn initial_feed_retries_transient_paged_preview_failure_without_new_events() {
    initial_feed_retries_preview(false, false, false, false).await;
}

#[tokio::test]
async fn initial_feed_keeps_preview_after_committed_snapshot_exists() {
    initial_feed_retries_preview(true, false, false, false).await;
}

#[tokio::test]
async fn initial_feed_keeps_preview_when_snapshot_exceeds_limit() {
    initial_feed_retries_preview(false, true, false, false).await;
}

#[tokio::test]
async fn initial_feed_ignores_regressing_preview_descriptor() {
    initial_feed_retries_preview(false, false, false, true).await;
}

#[cfg(windows)]
#[tokio::test]
async fn initial_feed_loads_paged_preview_with_equivalent_windows_root() {
    initial_feed_retries_preview(false, false, true, false).await;
}

async fn initial_feed_retries_preview(
    committed: bool,
    limited: bool,
    verbatim: bool,
    regress: bool,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let mut preview = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
    for path in [&root, &root.join("file")] {
        let (observation, issues) = crate::scan::observe_file(path).unwrap();
        assert!(issues.is_empty());
        preview
            .accept(crate::scan::ScanEvent::Observed(&observation))
            .unwrap();
    }
    let handle = preview.publish(1, Revision(0)).unwrap();
    let observed = handle.directory(None, None, None, 50).unwrap().unwrap();
    let page = crate::api::PreviewDirectoryPage {
        ancestors: observed.ancestors,
        page: crate::api::DirectoryPage {
            watermark: handle.revision,
            reference_at: observed.reference_at,
            directory: observed.directory,
            children: observed.children,
            next: observed.next,
            previous: observed.previous,
        },
    };
    let descriptor = crate::api::PreviewDescriptor {
        epoch: handle.epoch,
        revision: handle.revision,
        files_sized: handle.files_sized,
        files_found: handle.files_found,
        discovery_complete: handle.discovery_complete,
    };
    let mut stale_descriptor = descriptor.clone();
    stale_descriptor.revision = Revision(descriptor.revision.0.checked_sub(1).unwrap());
    let stale_event = serde_json::to_string(&StreamEvent::Preview {
        generation: 1,
        instance: "test".into(),
        base: Revision(0),
        root: root.clone(),
        snapshot: None,
        paged: Some(stale_descriptor),
        problem: None,
    })
    .unwrap();
    let expected_revision = descriptor.revision;
    let event = serde_json::to_string(&StreamEvent::Preview {
        generation: 1,
        instance: "test".into(),
        base: Revision(0),
        root: root.clone(),
        snapshot: None,
        paged: Some(descriptor),
        problem: None,
    })
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let initial = if committed {
        response(
            &super::super::local_scan::provisional_page_snapshot(page.clone()).unwrap(),
            0,
        )
    } else {
        SnapshotResponse {
            watermark: Revision(0),
            snapshot: None,
        }
    };
    let page_json = serde_json::to_value(page).unwrap();
    let initial_json = serde_json::to_value(initial).unwrap();
    let expected_page_root = root.clone();
    let routes = Router::new()
        .route(
            "/v1/snapshot",
            post(move || {
                let initial_json = initial_json.clone();
                async move {
                    if limited {
                        (axum::http::StatusCode::UNPROCESSABLE_ENTITY, Json(serde_json::json!({"code":"index_limit", "message":"fixture limit"})))
                    } else {
                        (axum::http::StatusCode::OK, Json(initial_json))
                    }
                }
            }),
        )
        .route("/v1/status", get(|| async { Json(crate::api::Status { pid: 1, watermark: Revision(0), roots: Vec::new(), progress: Vec::new() }) }))
        .route(
            "/v2/preview/directory",
            post({
                let calls = calls.clone();
                move |Json(request): Json<crate::api::PreviewDirectoryRequest>| {
                    let calls = calls.clone();
                    let page_json = page_json.clone();
                    let expected_page_root = expected_page_root.clone();
                    async move {
                        if request.root != expected_page_root {
                            return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"code":"wrong_root", "message":"wrong preview root"})));
                        }
                        if request.revision != expected_revision {
                            return (axum::http::StatusCode::BAD_REQUEST, Json(serde_json::json!({"code":"stale_page", "message":"regressing preview requested"})));
                        }
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                Json(serde_json::json!({"code":"busy", "message":"temporary"})),
                            )
                        } else {
                            (axum::http::StatusCode::OK, Json(page_json))
                        }
                    }
                }
            }),
        )
        .route(
            "/v1/stream",
            get(move |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(move |mut socket| async move {
                    let ready = StreamEvent::Ready {
                        watermark: Revision(0),
                    };
                    socket
                        .send(Message::Text(serde_json::to_string(&ready).unwrap().into()))
                        .await
                        .unwrap();
                    socket.send(Message::Text(event.into())).await.unwrap();
                    if regress {
                        socket.send(Message::Text(stale_event.into())).await.unwrap();
                    }
                    std::future::pending::<()>().await;
                })
            }),
        );
    let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, routes).await.unwrap() });
    let requested = if verbatim {
        std::fs::canonicalize(&root).unwrap()
    } else {
        root.clone()
    };
    let mut feed = LiveFeed::start_initial(
        Client::new(&endpoint, None, None).unwrap(),
        requested.clone(),
        requested,
        Duration::from_millis(50),
    )
    .unwrap();
    let view = until(&mut feed, |view| {
        view.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .entries()
                .any(|entry| entry.path == root.join("file"))
        })
    })
    .await;
    assert!(calls.load(Ordering::SeqCst) >= 2);
    assert!(view.refresh_problem.is_none());
    drop(feed);
    server.abort();
}

#[tokio::test]
async fn initial_feed_resumes_preview_after_resnapshot_gap() {
    initial_feed_recovers_gap(false).await;
}

#[tokio::test]
async fn initial_feed_resumes_preview_after_unexpected_revision() {
    initial_feed_recovers_gap(true).await;
}

async fn initial_feed_recovers_gap(unexpected: bool) {
    use crate::snapshot::LocalSnapshotProvider;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let snapshot = crate::scan::NativeSnapshotProvider.open(&root).unwrap();
    let preview = serde_json::to_string(&StreamEvent::Preview {
        generation: 1,
        instance: "test".into(),
        base: Revision(1),
        root: root.clone(),
        snapshot: Some(Box::new(SnapshotData::from_snapshot(
            snapshot,
            None,
            Vec::new(),
        ))),
        paged: None,
        problem: None,
    })
    .unwrap();
    let (subscriptions, mut seen) = mpsc::unbounded_channel();
    let routes = Router::new()
        .route(
            "/v1/status",
            get(|| async {
                Json(crate::api::Status {
                    pid: 1,
                    watermark: Revision(1),
                    roots: Vec::new(),
                    progress: Vec::new(),
                })
            }),
        )
        .route(
            "/v1/snapshot",
            post(|| async {
                Json(SnapshotResponse {
                    watermark: Revision(0),
                    snapshot: None,
                })
            }),
        )
        .route(
            "/v1/stream",
            get(
                move |Query(params): Query<BTreeMap<String, String>>, ws: WebSocketUpgrade| {
                    let preview = preview.clone();
                    let subscriptions = subscriptions.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let after: u64 = params["after"].parse().unwrap();
                            subscriptions.send(after).unwrap();
                            let ready = StreamEvent::Ready {
                                watermark: Revision(after),
                            };
                            socket
                                .send(Message::Text(serde_json::to_string(&ready).unwrap().into()))
                                .await
                                .unwrap();
                            if after == 0 {
                                let gap = if unexpected {
                                    StreamEvent::CommitPaged {
                                        revision: Revision(2),
                                    }
                                } else {
                                    StreamEvent::Resnapshot {
                                        watermark: Revision(1),
                                        reason: crate::api::Gap::ReplayLimit,
                                    }
                                };
                                socket
                                    .send(Message::Text(
                                        serde_json::to_string(&gap).unwrap().into(),
                                    ))
                                    .await
                                    .unwrap();
                            } else {
                                socket.send(Message::Text(preview.into())).await.unwrap();
                            }
                            std::future::pending::<()>().await;
                        })
                    }
                },
            ),
        );
    let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, routes).await.unwrap() });
    let mut feed = LiveFeed::start_initial(
        Client::new(&endpoint, None, None).unwrap(),
        root.clone(),
        root.clone(),
        Duration::from_millis(50),
    )
    .unwrap();
    until(&mut feed, |view| {
        view.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .entries()
                .any(|entry| entry.path == root.join("file"))
        })
    })
    .await;
    assert_eq!(time::timeout(WAIT, seen.recv()).await.unwrap(), Some(0));
    assert_eq!(time::timeout(WAIT, seen.recv()).await.unwrap(), Some(1));
    drop(feed);
    server.abort();
}

#[tokio::test]
async fn initial_feed_acknowledges_paged_commit_and_accepts_next_preview() {
    use crate::snapshot::LocalSnapshotProvider;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let snapshot = crate::scan::NativeSnapshotProvider.open(&root).unwrap();
    let preview = serde_json::to_string(&StreamEvent::Preview {
        generation: 1,
        instance: "test".into(),
        base: Revision(1),
        root: root.clone(),
        snapshot: Some(Box::new(SnapshotData::from_snapshot(
            snapshot,
            None,
            Vec::new(),
        ))),
        paged: None,
        problem: None,
    })
    .unwrap();
    let (acknowledged, mut ack) = mpsc::unbounded_channel();
    let routes = Router::new()
        .route("/v1/snapshot", post(|| async { Json(SnapshotResponse { watermark: Revision(0), snapshot: None }) }))
        .route("/v1/stream", get(move |Query(params): Query<BTreeMap<String, String>>, ws: WebSocketUpgrade| async move {
            assert_eq!(params.get("semantic").map(String::as_str), Some("true"));
            assert_eq!(params.get("preview").map(String::as_str), Some("true"));
            ws.on_upgrade(move |mut socket| async move {
                for event in [StreamEvent::Ready { watermark: Revision(0) }, StreamEvent::CommitPaged { revision: Revision(1) }] {
                    socket.send(Message::Text(serde_json::to_string(&event).unwrap().into())).await.unwrap();
                }
                let Some(Ok(Message::Text(message))) = socket.recv().await else { panic!("missing paged commit acknowledgement") };
                acknowledged.send(message.to_string()).unwrap();
                socket.send(Message::Text(preview.into())).await.unwrap();
                std::future::pending::<()>().await;
            })
        }));
    let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, routes).await.unwrap() });
    let mut feed = LiveFeed::start_initial(
        Client::new(&endpoint, None, None).unwrap(),
        root.clone(),
        root.clone(),
        Duration::from_millis(50),
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &time::timeout(WAIT, ack.recv()).await.unwrap().unwrap()
        )
        .unwrap()["ack"],
        1
    );
    let view = until(&mut feed, |view| {
        view.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .entries()
                .any(|entry| entry.path == root.join("file"))
        })
    })
    .await;
    assert!(view.revision.is_none());
    drop(feed);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_initial_walk_reaches_live_feed_before_file_commit() {
    use crate::daemon::{Preview, RefreshHandle, Runtime, Settings};
    use std::num::NonZeroU32;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let handle = RefreshHandle::new(vec![root]).unwrap();
    let root = handle.roots()[0].clone();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let api = Api::new(index.clone(), Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut feed = LiveFeed::start_initial(
        client,
        root.clone(),
        root.clone(),
        Duration::from_millis(50),
    )
    .unwrap();
    until(&mut feed, |view| view.connected).await;

    let (release, wait) = std::sync::mpsc::sync_channel::<()>(1);
    let wait = Mutex::new(wait);
    let blocked = AtomicBool::new(false);
    let preview_api = api.clone();
    let publish_api = api.clone();
    let file = root.join("file");
    let observed_file = file.clone();
    let runtime = Runtime::start_revisions_with_preview(
        index.clone(),
        Settings { roots: vec![root.clone()], ntfs_mft: false, resumable_initial_walk: true,
            observations_per_second: NonZeroU32::new(1).unwrap(), ..Settings::default() },
        handle,
        move |revisions| { publish_api.publish_revisions(revisions)?; Ok(()) },
        |_| {},
        move |event| {
            let has_file = matches!(&event, Preview::Paged(page) if page.directory(None, None, None, 10).unwrap().is_some_and(|page| page.children.iter().any(|entry| entry.entry.path == observed_file)));
            preview_api.preview(event);
            if has_file && !blocked.swap(true, Ordering::SeqCst) {
                let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(8));
            }
        },
    ).unwrap();
    let view = until(&mut feed, |view| {
        view.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.entries().any(|entry| entry.path == file))
    })
    .await;
    assert!(view.revision.is_none());
    assert!(
        index
            .read()
            .unwrap()
            .by_path(&root, &file)
            .unwrap()
            .is_none()
    );
    release.send(()).unwrap();
    drop(runtime);
    drop(feed);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_walk_refresh_reaches_live_feed_before_commit() {
    use crate::daemon::{Preview, RefreshHandle, Runtime, Settings};
    use std::num::NonZeroU32;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("old"), b"old").unwrap();
    let handle = RefreshHandle::new(vec![root]).unwrap();
    let root = handle.roots()[0].clone();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let scan = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let revision = index.commit_revision(&[scan]).unwrap().unwrap();
    let file = root.join("new");
    fs::write(&file, b"new").unwrap();
    let api = Api::new(index.clone(), Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut feed = LiveFeed::start(
        client,
        root.clone(),
        root.clone(),
        Duration::from_millis(50),
    )
    .unwrap();
    until(&mut feed, |view| {
        view.connected && view.revision == Some(revision)
    })
    .await;

    let (release, wait) = std::sync::mpsc::sync_channel::<()>(1);
    let wait = Mutex::new(wait);
    let blocked = AtomicBool::new(false);
    let preview_api = api.clone();
    let publish_api = api.clone();
    let observed_file = file.clone();
    let runtime = Runtime::start_revisions_with_preview(
        index.clone(),
        Settings { roots: vec![root.clone()], ntfs_mft: false, resumable_initial_walk: false,
            observations_per_second: NonZeroU32::new(1).unwrap(), ..Settings::default() },
        handle,
        move |revisions| { publish_api.publish_revisions(revisions)?; Ok(()) },
        |_| {},
        move |event| {
            let has_file = matches!(&event, Preview::Paged(page) if page.directory(None, None, None, 10).unwrap().is_some_and(|page| page.children.iter().any(|entry| entry.entry.path == observed_file)));
            preview_api.preview(event);
            if has_file && !blocked.swap(true, Ordering::SeqCst) {
                let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(8));
            }
        },
    ).unwrap();
    let view = until(&mut feed, |view| {
        view.preview
            .as_ref()
            .is_some_and(|(_, snapshot)| snapshot.entries().any(|entry| entry.path == file))
    })
    .await;
    // Provisional pages are not an actionable committed revision.
    assert!(view.revision.is_none());
    let read = index.read().unwrap();
    assert_eq!(read.watermark(), revision);
    assert!(read.by_path(&root, &file).unwrap().is_none());
    drop(read);
    release.send(()).unwrap();
    drop(runtime);
    drop(feed);
    server.abort();
}

#[tokio::test]
async fn paged_feed_keeps_provisional_pages_separate_from_committed_frame() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountRefresh {
        root: PathBuf,
        calls: Arc<AtomicUsize>,
    }
    impl Refresh for CountRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            self.calls.fetch_add(1, Ordering::SeqCst);
            RefreshReply::Queued
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join("old"), b"old").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    let revision = index.commit_revision(&[scan]).unwrap().unwrap();
    let nested = root.join("nested");
    let nested_id = index
        .read()
        .unwrap()
        .by_path(&root, &nested)
        .unwrap()
        .unwrap()
        .entry
        .id;
    let calls = Arc::new(AtomicUsize::new(0));
    let api = Api::new(
        index,
        Arc::new(CountRefresh {
            root: root.clone(),
            calls: calls.clone(),
        }),
    )
    .unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let request = crate::api::DirectoryRequest {
        root: root.clone(),
        directory: None,
        after: None,
        before: None,
        limit: 50,
        watermark: None,
    };
    let mut feed = crate::tui::paged_live::PagedFeed::start_observing(
        client,
        request.clone(),
        None,
        Duration::from_secs(1),
    )
    .unwrap();
    assert!(feed.follows_previews());
    let _terminal = feed.drive_test_terminal();
    tokio::time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view.connected && view.frame.is_some() {
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let mut preview = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
    let new = root.join("new");
    fs::write(&new, b"new").unwrap();
    let nested_new = nested.join("nested-new");
    fs::write(&nested_new, b"new").unwrap();
    for path in [&root, &new] {
        let (observation, issues) = crate::scan::observe_file(path).unwrap();
        assert!(issues.is_empty());
        preview
            .accept(crate::scan::ScanEvent::Observed(&observation))
            .unwrap();
    }
    let (entered, entered_rx) = std::sync::mpsc::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    feed.proof_gate.pause_preview_for_test(entered, wait);
    let first = preview.publish(99, revision).unwrap();
    let first_revision = first.revision;
    api.preview(crate::daemon::Preview::Paged(first));
    tokio::time::timeout(WAIT, async {
        loop {
            if entered_rx.try_recv().is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("preview page was not fetched");
    let newer = root.join("newer");
    fs::write(&newer, b"newer").unwrap();
    let (observation, issues) = crate::scan::observe_file(&newer).unwrap();
    assert!(issues.is_empty());
    preview
        .accept(crate::scan::ScanEvent::Observed(&observation))
        .unwrap();
    let next = preview.publish(99, revision).unwrap();
    assert!(next.revision > first_revision);
    let next_revision = next.revision;
    api.preview(crate::daemon::Preview::Paged(next));
    tokio::time::timeout(WAIT, async {
        while feed.proof_gate.preview_revision_for_test() < next_revision.0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("new preview did not arrive while the old page was in flight");
    release.send(()).expect("in-flight preview was cancelled");
    tokio::time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view
                .preview
                .as_ref()
                .is_some_and(|(_, snapshot)| snapshot.entries().any(|entry| entry.path == new))
            {
                let frame = view.frame.unwrap();
                assert_eq!(frame.page.watermark, revision);
                assert!(frame.snapshot.entries().all(|entry| entry.path != new));
                assert!(
                    view.preview
                        .unwrap()
                        .1
                        .entries()
                        .all(|entry| entry.path != newer)
                );
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .expect("paged preview was not received");
    tokio::time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view
                .preview
                .as_ref()
                .is_some_and(|(_, snapshot)| snapshot.entries().any(|entry| entry.path == newer))
            {
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .expect("newer preview did not follow the delayed page");
    feed.navigate(crate::api::DirectoryRequest {
        directory: Some(nested_id),
        ..request
    });
    tokio::time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view
                .frame
                .as_ref()
                .is_some_and(|frame| frame.page.directory.entry.path == nested)
                && view.preview.is_none()
            {
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .expect("undiscovered nested preview was not cleared");
    for path in [&nested, &nested_new] {
        let (observation, issues) = crate::scan::observe_file(path).unwrap();
        assert!(issues.is_empty());
        preview
            .accept(crate::scan::ScanEvent::Observed(&observation))
            .unwrap();
    }
    api.preview(crate::daemon::Preview::Paged(
        preview.publish(99, revision).unwrap(),
    ));
    tokio::time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view.preview.as_ref().is_some_and(|(_, snapshot)| {
                snapshot.root().path == nested
                    && snapshot.entries().any(|entry| entry.path == nested_new)
            }) {
                let frame = view.frame.unwrap();
                assert_eq!(frame.page.directory.entry.path, nested);
                assert_eq!(frame.page.watermark, revision);
                assert!(
                    frame
                        .snapshot
                        .entries()
                        .all(|entry| entry.path != nested_new)
                );
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .expect("nested preview did not follow navigation");
    api.preview(crate::daemon::Preview::Clear { generation: 99 });
    tokio::time::timeout(WAIT, async {
        loop {
            if feed.view.borrow_and_update().preview.is_none() {
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .expect("paged preview was not cleared");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    drop(feed);
    server.abort();
}

#[tokio::test]
async fn initial_live_feed_renders_paged_scan_updates_and_clears_them() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let api = Api::new(index, Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut feed = LiveFeed::start_initial(
        client,
        root.clone(),
        root.clone(),
        Duration::from_millis(50),
    )
    .unwrap();
    until(&mut feed, |view| view.connected).await;

    let mut preview = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
    for path in [root.clone(), root.join("first")] {
        if path != root {
            fs::write(&path, b"first").unwrap();
        }
        let (observation, issues) = crate::scan::observe_file(&path).unwrap();
        assert!(issues.is_empty());
        preview
            .accept(crate::scan::ScanEvent::Observed(&observation))
            .unwrap();
    }
    api.preview(crate::daemon::Preview::Paged(
        preview.publish(1, Revision(0)).unwrap(),
    ));
    let view = until(&mut feed, |view| {
        view.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .entries()
                .any(|entry| entry.path == root.join("first"))
        })
    })
    .await;
    assert!(view.revision.is_none());

    let second = root.join("second");
    fs::write(&second, b"second").unwrap();
    let (observation, issues) = crate::scan::observe_file(&second).unwrap();
    assert!(issues.is_empty());
    preview
        .accept(crate::scan::ScanEvent::Observed(&observation))
        .unwrap();
    api.preview(crate::daemon::Preview::Paged(
        preview.publish(1, Revision(0)).unwrap(),
    ));
    until(&mut feed, |view| {
        view.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.entries().any(|entry| entry.path == second))
    })
    .await;
    let mut replacement = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
    let (observation, _) = crate::scan::observe_file(&root).unwrap();
    replacement
        .accept(crate::scan::ScanEvent::Observed(&observation))
        .unwrap();
    api.preview(crate::daemon::Preview::Paged(
        replacement.publish(1, Revision(0)).unwrap(),
    ));
    until(&mut feed, |view| {
        view.snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.entries().all(|entry| entry.path != second))
    })
    .await;
    until(&mut feed, |view| {
        view.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.entries().count() == 1)
    })
    .await;
    api.preview(crate::daemon::Preview::Clear { generation: 1 });
    until(&mut feed, |view| view.snapshot.is_none()).await;
    drop(feed);
    server.abort();
}

#[cfg(windows)]
#[tokio::test]
async fn initial_feed_accepts_equivalent_windows_progress_and_preview_root() {
    use crate::snapshot::LocalSnapshotProvider;
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let simplified = dunce::simplified(&root).to_path_buf();
    assert_ne!(root, simplified);
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let api = Api::new(index, Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut feed =
        LiveFeed::start_initial(client, root.clone(), root, Duration::from_millis(50)).unwrap();
    until(&mut feed, |view| view.connected).await;
    api.progress(Progress {
        root: simplified.clone(),
        phase: RefreshPhase::Scanning,
        observed: 3,
        issues: 0,
        message: None,
        loading: None,
    });
    until(&mut feed, |view| {
        view.progress
            .as_ref()
            .is_some_and(|progress| progress.observed == 3)
    })
    .await;
    let snapshot = crate::scan::NativeSnapshotProvider
        .open(&simplified)
        .unwrap();
    assert_eq!(snapshot.root().path, simplified);
    api.preview(crate::daemon::Preview::Snapshot {
        generation: 1,
        base: Revision(0),
        root: simplified,
        snapshot,
    });
    until(&mut feed, |view| view.preview.is_some()).await;
    drop(feed);
    server.abort();
}

#[tokio::test]
async fn websocket_progress_preserves_file_and_mft_counts() {
    use crate::loading::{LoadingKind, LoadingProgress, LoadingSource};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let api = Api::new(index, Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut feed = LiveFeed::start_initial(
        client,
        root.clone(),
        root.clone(),
        Duration::from_millis(50),
    )
    .unwrap();
    until(&mut feed, |view| view.connected).await;
    for loading in [
        LoadingProgress {
            kind: LoadingKind::Mft,
            completed: 7,
            total: Some(100),
        },
        LoadingProgress {
            kind: LoadingKind::Files,
            completed: 2,
            total: Some(5),
        },
    ] {
        api.progress(Progress {
            root: root.clone(),
            phase: RefreshPhase::Scanning,
            observed: 9,
            issues: 0,
            message: None,
            loading: Some(loading),
        });
        let view = until(&mut feed, |view| {
            view.progress
                .as_ref()
                .is_some_and(|progress| progress.loading == Some(loading))
        })
        .await;
        assert_eq!(LoadingSource::progress(&view), loading);
        let first = view.status_with_loading(None, 0, true);
        let second = view.status_with_loading(None, 1, true);
        assert!(first.contains(&format!("{}/{}", loading.completed, loading.total.unwrap())));
        assert_ne!(first, second);
    }
    api.progress(Progress {
        root: root.clone(),
        phase: RefreshPhase::Scanning,
        observed: 9,
        issues: 0,
        message: Some(crate::api::CATCH_UP_MESSAGE.into()),
        loading: Some(LoadingProgress {
            kind: LoadingKind::Files,
            completed: 3,
            total: Some(5),
        }),
    });
    let view = until(&mut feed, |view| {
        view.progress.as_ref().is_some_and(|progress| {
            progress.message.as_deref() == Some(crate::api::CATCH_UP_MESSAGE)
        })
    })
    .await;
    assert_eq!(
        LoadingSource::progress(&view).kind,
        LoadingKind::RecheckingFiles
    );
    assert!(
        view.status_with_loading(None, 0, true)
            .contains("Rechecking files")
    );
    api.progress(Progress {
        root: root.clone(),
        phase: RefreshPhase::Scanning,
        observed: 10,
        issues: 1,
        message: Some("Scan issues: bad\nname: PermissionDenied".into()),
        loading: None,
    });
    let view = until(&mut feed, |view| {
        view.progress
            .as_ref()
            .is_some_and(|progress| progress.issues == 1)
    })
    .await;
    let status = view.status_with_loading(None, 0, true);
    assert!(
        status.contains("Scan issues: bad\\nname: PermissionDenied"),
        "{status}"
    );
    assert!(!status.contains('\n'));
    api.progress(Progress {
        root: root.clone(),
        phase: RefreshPhase::Scanning,
        observed: 11,
        issues: 2,
        message: Some("x".repeat(1024)),
        loading: None,
    });
    let view = until(&mut feed, |view| {
        view.progress
            .as_ref()
            .is_some_and(|progress| progress.issues == 2)
    })
    .await;
    let status = view.status_with_loading(None, 0, false);
    assert!(status.ends_with("..."));
    assert!(status.len() < 600);
    drop(feed);
    server.abort();
}

#[test]
fn live_status_uses_ascii_separators_in_ascii_mode() {
    let view = LiveView {
        problem: Some("connection lost".into()),
        ..LiveView::default()
    };
    assert_eq!(
        view.status_with_loading(Some(Revision(7)), 0, false),
        "Disconnected - stale - revision 7 | connection lost"
    );
    assert_eq!(
        view.status_with_loading(Some(Revision(7)), 0, true),
        "Disconnected · stale · revision 7 | connection lost"
    );
}

#[tokio::test]
async fn websocket_preview_burst_materializes_at_most_twice_per_second() {
    use crate::snapshot::LocalSnapshotProvider;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"content").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let snapshot = crate::scan::NativeSnapshotProvider.open(&root).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let api = Api::new(index, Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut feed =
        LiveFeed::start_initial(client, root.clone(), root.clone(), Duration::from_millis(8))
            .unwrap();
    until(&mut feed, |view| view.connected).await;
    let mut views = feed.view.clone();
    let (observed, mut received) = mpsc::unbounded_channel();
    let collector = tokio::spawn(async move {
        let mut previous: Option<Arc<Snapshot>> = None;
        while views.changed().await.is_ok() {
            let snapshot = views.borrow_and_update().snapshot.clone();
            if let Some(snapshot) = snapshot
                && previous
                    .as_ref()
                    .is_none_or(|last| !Arc::ptr_eq(last, &snapshot))
            {
                previous = Some(snapshot);
                let _ = observed.send(time::Instant::now());
            }
        }
    });
    let started = time::Instant::now();
    for _ in 0..120 {
        api.preview(crate::daemon::Preview::Snapshot {
            generation: 1,
            base: Revision(0),
            root: root.clone(),
            snapshot: snapshot.clone(),
        });
        time::sleep(Duration::from_millis(8)).await;
    }
    time::sleep(Duration::from_millis(600)).await;
    let mut timestamps = Vec::new();
    while let Ok(at) = received.try_recv() {
        timestamps.push(at);
    }
    assert!(
        timestamps.len() >= 2,
        "only {} previews reached the client",
        timestamps.len()
    );
    let allowance = 1 + started.elapsed().as_millis().div_ceil(500) as usize;
    assert!(
        timestamps.len() <= allowance,
        "{} previews exceeded the {allowance} interval allowance",
        timestamps.len()
    );
    collector.abort();
    drop(feed);
    server.abort();
}

#[test]
fn preview_burst_coalesces_and_fences_cleared_generations() {
    let (_temp, _root, _index, snapshot) = indexed_tree();
    let data = SnapshotData::from_snapshot(snapshot, None, Vec::new());
    let start = time::Instant::now();
    let interval = crate::flow::presentation_batch_interval(Duration::from_millis(8));
    let mut batch = PreviewBatch::new(start);
    let mut published = Vec::new();
    for tick in 0..120_u64 {
        let now = start + Duration::from_nanos(tick * 1_000_000_000 / 120);
        assert!(batch.push(tick, Revision(1), data.clone()));
        if let Some(preview) = batch.take_ready(now, interval) {
            published.push(preview.generation);
        }
    }
    assert_eq!(published, vec![0, 60]);
    assert_eq!(
        batch
            .take_ready(start + Duration::from_secs(1), interval)
            .unwrap()
            .generation,
        119
    );
    assert!(batch.push(120, Revision(1), data.clone()));
    assert!(!batch.clear(119, false));
    assert!(batch.clear(120, false));
    assert!(batch.pending.is_none());
    // A scan fallback may restart the same generation after a clear.
    assert!(batch.push(120, Revision(1), data.clone()));
    batch.close_current();
    assert!(!batch.push(120, Revision(1), data.clone()));
    assert!(batch.push(121, Revision(2), data));
}

#[tokio::test]
async fn paged_feed_requests_first_scan_when_no_index_exists() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("first"), b"content").unwrap();
    let root = fs::canonicalize(root).unwrap();
    let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
    let (refresh, worker) = crate::api::Foreground::new([root.clone()]);
    let api = Api::new(index.clone(), refresh.clone()).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let endpoint = format!("http://{}", bound.addresses()[0]);
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let scan = std::thread::spawn(move || worker.run(index, api));
    let client = crate::api::Client::new(&endpoint, None, None).unwrap();
    let request = crate::api::DirectoryRequest {
        root: root.clone(),
        directory: None,
        after: None,
        before: None,
        limit: 256,
        watermark: None,
    };
    let mut feed = crate::tui::paged_live::PagedFeed::start_live(
        client,
        request,
        Some(root.clone()),
        Duration::from_millis(16),
    )
    .unwrap();
    let page = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(frame) = feed.view.borrow_and_update().frame.clone() {
                break frame;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .expect("first scan should produce a page");
    assert!(
        page.snapshot
            .entries()
            .any(|entry| entry.path == root.join("first"))
    );
    drop(feed);
    refresh.stop();
    tokio::task::spawn_blocking(move || scan.join().unwrap())
        .await
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn paged_first_scan_refresh_does_not_block_navigation() {
    use std::sync::Arc;
    use tokio::sync::Notify;

    let refresh_started = Arc::new(Notify::new());
    let second_page_requested = Arc::new(Notify::new());
    let pages = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let routes = Router::new()
        .route(
            "/v1/directory",
            post({
                let pages = pages.clone();
                let second_page_requested = second_page_requested.clone();
                move || {
                    let pages = pages.clone();
                    let second_page_requested = second_page_requested.clone();
                    async move {
                        if pages.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                            second_page_requested.notify_one();
                        }
                        (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            Json(serde_json::json!({
                                "code": "first_scan", "message": "first scan pending"
                            })),
                        )
                    }
                }
            }),
        )
        .route(
            "/v1/refresh",
            post({
                let refresh_started = refresh_started.clone();
                move || {
                    let refresh_started = refresh_started.clone();
                    async move {
                        refresh_started.notify_one();
                        std::future::pending::<()>().await;
                    }
                }
            }),
        );
    let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, routes).await.unwrap() });
    let root = std::env::current_dir().unwrap();
    let request = crate::api::DirectoryRequest {
        root: root.clone(),
        directory: None,
        after: None,
        before: None,
        limit: 256,
        watermark: None,
    };
    let feed = crate::tui::paged_live::PagedFeed::start_live(
        crate::api::Client::new(&endpoint, None, None).unwrap(),
        request.clone(),
        None,
        Duration::from_millis(16),
    )
    .unwrap();
    tokio::time::timeout(WAIT, refresh_started.notified())
        .await
        .unwrap();
    let mut next = request;
    next.limit = 128;
    feed.navigate(next);
    tokio::time::timeout(Duration::from_secs(3), second_page_requested.notified())
        .await
        .expect("navigation must interrupt the pending refresh request");
    drop(feed);
    server.abort();
}

#[test]
fn paged_projection_reports_stale_directory_and_clears_after_recovery() {
    let (_temp, root, index, snapshot) = indexed_tree();
    let read = index.read().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap();
    let mut branch = read.by_path(&root, &root.join("branch")).unwrap().unwrap();
    branch.entry.stale = true;
    branch.entry.coverage = crate::snapshot::Coverage::Unobserved;
    let mut page = crate::api::DirectoryPage {
        watermark: Revision(1),
        reference_at: snapshot.times().reference_at,
        directory: root_entry.clone(),
        children: vec![branch],
        next: None,
        previous: None,
    };
    let projection = crate::tui::paged_live::projection(&page, vec![root_entry.clone()]).unwrap();
    assert!(
        projection
            .issues()
            .iter()
            .any(|issue| issue.path == root.join("branch")
                && issue.message.contains("detailed scan error is unavailable"))
    );
    page.children[0].entry.stale = false;
    page.children[0].entry.coverage = crate::snapshot::Coverage::Complete;
    let projection = crate::tui::paged_live::projection(&page, vec![root_entry]).unwrap();
    assert!(projection.issues().is_empty());
}

#[test]
fn initial_gap_issue_tracks_stale_directory_across_materializations() {
    let (_temp, root, _index, snapshot) = indexed_tree();
    let mut data = SnapshotData::from_snapshot(snapshot, None, Vec::new());
    let branch = data
        .entries
        .iter_mut()
        .find(|entry| entry.path == root.join("branch"))
        .unwrap();
    let id = branch.id;
    branch.stale = true;
    branch.coverage = crate::snapshot::Coverage::Unobserved;
    let mut replica = Replica::default();
    replica
        .reset(
            &root,
            SnapshotResponse {
                watermark: Revision(1),
                snapshot: Some(data),
            },
        )
        .unwrap();
    replica.dirty = true;
    replica.materialize().unwrap();
    assert!(
        replica
            .snapshot
            .as_ref()
            .unwrap()
            .issues()
            .iter()
            .any(|issue| issue.path == root.join("branch")
                && issue.message.contains("detailed scan error is unavailable"))
    );
    let branch = replica.entries.get_mut(&id).unwrap();
    branch.stale = false;
    branch.coverage = crate::snapshot::Coverage::Complete;
    replica.dirty = true;
    replica.materialize().unwrap();
    assert!(replica.snapshot.as_ref().unwrap().issues().is_empty());
}

#[test]
fn preview_is_uncommitted_and_reset_is_generation_fenced() {
    let (_temp, root, _index, snapshot) = indexed_tree();
    let data = SnapshotData::from_snapshot(snapshot, None, Vec::new());
    let mut state = LiveView::default();
    let (updates, view) = watch::channel(LiveView::default());
    let mut replica = Replica::default();
    replica.preview(&mut state, &root, &root, 7, Revision(0), Some(data.clone()));
    replica.publish(&mut state, &updates);
    assert!(view.borrow().snapshot.is_some());
    assert_eq!(view.borrow().revision, None);
    replica.preview(&mut state, &root, &root, 6, Revision(0), None);
    replica.publish(&mut state, &updates);
    assert!(view.borrow().snapshot.is_some());
    replica.preview(&mut state, &root, &root, 7, Revision(0), None);
    replica.publish(&mut state, &updates);
    assert!(view.borrow().snapshot.is_none());
    replica.dirty = true;
    replica.preview(&mut state, &root, &root, 8, Revision(0), Some(data.clone()));
    assert!(state.preview.is_none());
    replica.dirty = false;
    replica.revision = Revision(1);
    replica.snapshot = Some(Arc::new(data.clone().into_snapshot().unwrap()));
    replica.preview(&mut state, &root, &root, 9, Revision(0), Some(data.clone()));
    assert!(
        state.preview.is_none(),
        "a stale preview replaced a newer revision"
    );
    replica.preview(&mut state, &root, &root, 10, Revision(1), Some(data));
    replica.publish(&mut state, &updates);
    assert_eq!(view.borrow().revision, None);
    replica.preview(&mut state, &root, &root, 10, Revision(1), None);
    replica.publish(&mut state, &updates);
    assert_eq!(view.borrow().revision, Some(Revision(1)));
}

#[test]
fn provisional_snapshot_changes_the_rendered_map() {
    use crate::snapshot::LocalSnapshotProvider;
    let (_temp, root, _index, committed) = indexed_tree();
    let mut app = MapApp::shared(Arc::new(committed), Options::default(), renderer());
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    let before = terminal.backend().buffer().clone();
    fs::write(root.join("new-large-file"), vec![0; 128 * 1024]).unwrap();
    let provisional = crate::scan::NativeSnapshotProvider.open(&root).unwrap();
    app.replace_snapshot(Arc::new(provisional));
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    assert_ne!(&before, terminal.backend().buffer());
}

#[tokio::test]
async fn initial_feed_displays_preview_without_requesting_a_refresh() {
    use crate::snapshot::LocalSnapshotProvider;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingRefresh {
        root: PathBuf,
        requests: Arc<AtomicUsize>,
    }
    impl Refresh for CountingRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            self.requests.fetch_add(1, Ordering::Relaxed);
            RefreshReply::Queued
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("fresh"), b"fresh observation").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let snapshot = crate::scan::NativeSnapshotProvider.open(&root).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let api = Api::new(
        index,
        Arc::new(CountingRefresh {
            root: root.clone(),
            requests: requests.clone(),
        }),
    )
    .unwrap();
    let listener = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = listener
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let server = tokio::spawn(listener.serve(std::future::pending()));
    let mut feed = LiveFeed::start_initial(
        client,
        root.clone(),
        root.clone(),
        Duration::from_millis(50),
    )
    .unwrap();
    api.preview(crate::daemon::Preview::Snapshot {
        generation: 44,
        base: Revision(0),
        root: root.clone(),
        snapshot,
    });
    time::timeout(WAIT, async {
        loop {
            let state = feed.view.borrow_and_update().clone();
            if state.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot
                    .entries()
                    .any(|entry| entry.path.ends_with("fresh"))
            }) {
                assert_eq!(state.revision, None);
                assert!(state.status(None).contains("provisional"));
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    api.preview(crate::daemon::Preview::Clear { generation: 44 });
    time::timeout(WAIT, async {
        loop {
            if feed.view.borrow_and_update().snapshot.is_none() {
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    drop(feed);
    server.abort();
}

#[tokio::test]
async fn paged_read_only_feed_does_not_request_a_refresh() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingRefresh {
        root: PathBuf,
        requests: Arc<AtomicUsize>,
    }
    impl Refresh for CountingRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            self.requests.fetch_add(1, Ordering::Relaxed);
            RefreshReply::Queued
        }
    }
    let (_temp, root, index, _) = indexed_tree();
    let requests = Arc::new(AtomicUsize::new(0));
    let api = Api::new(
        index,
        Arc::new(CountingRefresh {
            root: root.clone(),
            requests: requests.clone(),
        }),
    )
    .unwrap();
    let listener = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api)
    .await
    .unwrap();
    let address = listener
        .addresses()
        .iter()
        .find(|address| address.is_ipv4())
        .unwrap();
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let server = tokio::spawn(listener.serve(std::future::pending()));
    let request = crate::api::DirectoryRequest {
        root,
        directory: None,
        after: None,
        before: None,
        limit: 256,
        watermark: None,
    };
    let mut feed = crate::tui::paged_live::PagedFeed::start_read_only(
        client,
        request,
        None,
        Duration::from_millis(50),
    )
    .unwrap();
    let terminal = feed.drive_test_terminal();
    time::timeout(WAIT, async {
        loop {
            let state = feed.view.borrow_and_update().clone();
            if state.frame.is_some() && state.connected && !state.refreshing {
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(requests.load(Ordering::Relaxed), 0);
    drop(terminal);
    drop(feed);
    server.abort();
}

#[tokio::test]
async fn paged_read_only_empty_index_does_not_request_a_refresh() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingRefresh {
        root: PathBuf,
        requests: Arc<AtomicUsize>,
    }
    impl Refresh for CountingRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            self.requests.fetch_add(1, Ordering::SeqCst);
            RefreshReply::Queued
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let index = Index::open(temp.path().join("empty.sqlite")).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let api = Api::new(
        index,
        Arc::new(CountingRefresh {
            root: root.clone(),
            requests: requests.clone(),
        }),
    )
    .unwrap();
    let request = crate::api::DirectoryRequest {
        root,
        directory: None,
        after: None,
        before: None,
        limit: 16,
        watermark: None,
    };
    let mut feed = crate::tui::paged_live::PagedFeed::start_read_only(
        Client::in_process(api),
        request,
        None,
        Duration::from_millis(50),
    )
    .unwrap();
    time::timeout(WAIT, async {
        loop {
            if feed.view.borrow_and_update().problem.is_some() {
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn paged_refresh_handoff_rejects_a_different_watermark() {
    struct NoRefresh(PathBuf);
    impl Refresh for NoRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.0.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            panic!("pinned handoff must be read-only")
        }
    }
    let (_temp, root, index, _) = indexed_tree();
    let current = index.read().unwrap().watermark();
    let api = Api::new(index, Arc::new(NoRefresh(root.clone()))).unwrap();
    let request = crate::api::DirectoryRequest {
        root,
        directory: None,
        after: None,
        before: None,
        limit: 16,
        watermark: None,
    };
    let mut feed = crate::tui::paged_live::PagedFeed::start_read_only_pinned(
        Client::in_process(api),
        request,
        None,
        Duration::from_millis(50),
        Revision(current.0 + 1),
    )
    .unwrap();
    let problem = time::timeout(WAIT, async {
        loop {
            if let Some(problem) = feed.view.borrow_and_update().problem.clone() {
                break problem;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(problem.contains("index changed"));
    assert!(feed.view.borrow().frame.is_none());
}

#[test]
fn paged_commit_rejects_gaps_and_duplicate_root_deltas() {
    let root = PathBuf::from("root");
    let delta = crate::index::RootDelta {
        root: root.clone(),
        entries: Vec::new(),
        reference_at: std::time::UNIX_EPOCH,
        completed_scan: None,
        subtree_scans: Vec::new(),
    };
    let mut commit = crate::index::Commit {
        revision: Revision(2),
        roots: vec![delta.clone()],
    };
    assert!(crate::tui::paged_live::validate_paged_commit(Revision(1), &root, &commit).is_ok());
    commit.roots.push(delta);
    assert!(crate::tui::paged_live::validate_paged_commit(Revision(1), &root, &commit).is_err());
    commit.roots.clear();
    assert!(crate::tui::paged_live::validate_paged_commit(Revision(0), &root, &commit).is_err());
}

#[test]
fn full_live_commit_rejects_duplicate_entry_deltas_without_advancing() {
    let (_temp, root, _index, snapshot) = indexed_tree();
    let file = snapshot
        .entries()
        .find(|entry| entry.kind == EntryKind::File)
        .unwrap()
        .clone();
    for changes in [
        vec![EntryDelta::Remove(file.id), EntryDelta::Remove(file.id)],
        vec![upsert(file.clone()), EntryDelta::Remove(file.id)],
        vec![EntryDelta::Remove(file.id), upsert(file.clone())],
    ] {
        let mut replica = Replica::default();
        replica.reset(&root, response(&snapshot, 1)).unwrap();
        assert!(replica.apply(&root, commit(&root, 2, changes)).is_err());
        assert_eq!(replica.revision, Revision(1));
        assert_eq!(replica.entries.get(&file.id), Some(&file));
        replica
            .apply(&root, commit(&root, 2, vec![EntryDelta::Remove(file.id)]))
            .unwrap();
        assert_eq!(replica.revision, Revision(2));
        assert!(!replica.entries.contains_key(&file.id));
    }
}

#[cfg(windows)]
#[test]
fn equivalent_windows_roots_apply_live_changes_and_reject_ambiguous_deltas() {
    let (_temp, root, index, snapshot) = indexed_tree();
    let alias = dunce::simplified(&root).to_owned();
    assert_ne!(root, alias);
    let read = index.read().unwrap();
    let directory = read.by_path(&root, &root).unwrap().unwrap();
    let branch = read.by_path(&root, &root.join("branch")).unwrap().unwrap();
    let file = read
        .by_path(&root, &root.join("branch/file"))
        .unwrap()
        .unwrap();

    let mut replica = Replica::default();
    replica.reset(&alias, response(&snapshot, 1)).unwrap();
    replica
        .apply(
            &alias,
            commit(&root, 2, vec![EntryDelta::Remove(file.entry.id)]),
        )
        .unwrap();
    assert!(!replica.entries.contains_key(&file.entry.id));

    let mut duplicate = commit(&root, 3, Vec::new());
    let mut second = duplicate.roots[0].clone();
    second.root = alias.clone();
    duplicate.roots.push(second);
    assert!(replica.apply(&alias, duplicate.clone()).is_err());
    assert!(
        crate::tui::paged_live::validate_paged_commit(Revision(2), &alias, &duplicate).is_err()
    );

    let mut projection = crate::tui::paged_projection::PagedProjection::new(
        root.clone(),
        Revision(1),
        branch.entry.id,
        vec![file.clone()],
        vec![directory, branch],
    )
    .unwrap();
    let mut transaction = projection.begin(Revision(2)).unwrap();
    transaction.begin_root(&alias).unwrap();
    let mut alias_file = file.clone();
    alias_file.entry.path = alias.join("branch/file");
    transaction
        .push(&EntryDelta::Upsert(Box::new(alias_file)))
        .unwrap();
    transaction.end_root().unwrap();
    transaction.finish().unwrap();
    assert!(projection.identity_changes().is_empty());

    let mut transaction = projection.begin(Revision(3)).unwrap();
    transaction.begin_root(&alias).unwrap();
    transaction
        .push(&EntryDelta::Remove(file.entry.id))
        .unwrap();
    transaction.end_root().unwrap();
    transaction.finish().unwrap();
    assert!(projection.entry(file.entry.id).is_none());
    assert!(projection.page_dirty());

    let mut transaction = projection.begin(Revision(4)).unwrap();
    transaction.begin_root(&root).unwrap();
    transaction.end_root().unwrap();
    assert!(transaction.begin_root(&alias).is_err());
    assert!(transaction.finish().is_err());
}

fn indexed_tree() -> (tempfile::TempDir, PathBuf, Index, Snapshot) {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("root/branch")).unwrap();
    let root = fs::canonicalize(temp.path().join("root")).unwrap();
    fs::write(root.join("branch/file"), b"abc").unwrap();
    let db = Index::open(temp.path().join("index.sqlite")).unwrap();
    let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    db.commit(&[update]).unwrap();
    let snapshot = db.read().unwrap().snapshot(&root).unwrap().unwrap();
    (temp, root, db, snapshot)
}

#[tokio::test]
async fn paged_worker_replays_changed_interest_before_acknowledging() {
    let (_temp, root, db, _) = indexed_tree();
    fs::write(root.join("branch/marked"), b"marked").unwrap();
    let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    db.commit(&[scan]).unwrap();
    let read = db.read().unwrap();
    let snapshot = read.snapshot(&root).unwrap().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap();
    let branch = read.by_path(&root, &root.join("branch")).unwrap().unwrap();
    let file = read
        .by_path(&root, &root.join("branch/file"))
        .unwrap()
        .unwrap();
    let marked = read
        .by_path(&root, &root.join("branch/marked"))
        .unwrap()
        .unwrap();
    drop(read);
    let removed = file.entry.id;
    let marked_id = marked.entry.id;
    let mut selection = crate::cleanup::CleanupSelection::default();
    selection.flag_filesystem(
        crate::cleanup::FilesystemMark::from_indexed(
            &root_entry.entry,
            &marked.entry,
            vec!["reason from candidate".into()],
        )
        .unwrap(),
    );
    let mut moved = marked.clone();
    moved.entry.path = root.join("branch/moved");
    let mut replacement = file.clone();
    replacement.entry.object = marked.entry.object;
    let update = serde_json::to_string(&StreamEvent::Commit {
        commit: commit(
            &root,
            3,
            vec![
                EntryDelta::Remove(removed),
                EntryDelta::Upsert(Box::new(moved)),
            ],
        ),
    })
    .unwrap();
    let recreate = serde_json::to_string(&StreamEvent::Commit {
        commit: commit(&root, 4, vec![EntryDelta::Upsert(Box::new(replacement))]),
    })
    .unwrap();
    let (trace, mut events) = mpsc::unbounded_channel::<String>();
    let routes = Router::new()
        .route(
            "/v1/directory",
            post({
                let root_entry = root_entry.clone();
                let branch = branch.clone();
                let reference_at = snapshot.times().reference_at;
                move || {
                    let root_entry = root_entry.clone();
                    let branch = branch.clone();
                    async move {
                        Json(crate::api::DirectoryPage {
                            watermark: Revision(2),
                            reference_at,
                            directory: root_entry,
                            children: vec![branch],
                            next: None,
                            previous: None,
                        })
                    }
                }
            }),
        )
        .route(
            "/v1/query",
            post({
                let root_entry = root_entry.clone();
                move || {
                    let root_entry = root_entry.clone();
                    async move {
                        Json(crate::api::QueryResult {
                            watermark: Revision(2),
                            entries: vec![root_entry],
                            next: None,
                        })
                    }
                }
            }),
        )
        .route("/v1/refresh", post(|| async { Json(RefreshReply::Fresh) }))
        .route(
            "/v1/stream",
            get(
                move |Query(params): Query<BTreeMap<String, String>>, ws: WebSocketUpgrade| {
                    let trace = trace.clone();
                    let update = update.clone();
                    let recreate = recreate.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let after = params["after"].clone();
                            trace.send(format!("after={after}")).unwrap();
                            socket
                                .send(Message::Text(
                                    serde_json::to_string(&StreamEvent::Ready {
                                        watermark: Revision(4),
                                    })
                                    .unwrap()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            if after == "2" {
                                socket.send(Message::Text(update.into())).await.unwrap();
                            }
                            if let Some(Ok(Message::Text(message))) = socket.recv().await {
                                let _ = trace.send(format!("ack={message}"));
                                socket.send(Message::Text(recreate.into())).await.unwrap();
                                if let Some(Ok(Message::Text(message))) = socket.recv().await {
                                    let _ = trace.send(format!("ack={message}"));
                                }
                            }
                        })
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let request = crate::api::DirectoryRequest {
        root: root.clone(),
        directory: None,
        after: None,
        before: None,
        limit: 256,
        watermark: None,
    };
    let mut feed = crate::tui::paged_live::PagedFeed::start(
        Client::new(&endpoint, None, None).unwrap(),
        request,
        Duration::from_millis(16),
    )
    .unwrap();
    let frame = time::timeout(WAIT, async {
        loop {
            if let Some(frame) = feed.view.borrow_and_update().frame.clone() {
                break frame;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    feed.update_interest(
        root.clone(),
        Revision(2),
        frame.request.clone(),
        Vec::new(),
        0,
        true,
    );
    assert_eq!(
        time::timeout(WAIT, events.recv()).await.unwrap().unwrap(),
        "after=2"
    );
    time::timeout(WAIT, async {
        while !feed.stage_pending() {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // This focus is outside the map page. The unapproved first transaction
    // must be discarded, then replayed with the new pinned evidence.
    feed.update_interest(
        root,
        Revision(2),
        frame.request.clone(),
        vec![file.entry, marked.entry],
        0,
        true,
    );
    assert_eq!(
        time::timeout(WAIT, events.recv()).await.unwrap().unwrap(),
        "after=2"
    );
    time::timeout(WAIT, async {
        loop {
            feed.poll_stage();
            let replayed = {
                let view = feed.view.borrow();
                view.identity_changes
                    .iter()
                    .any(|change| change.id == removed && change.disappeared && change.replaced)
                    && view
                        .identity_changes
                        .iter()
                        .any(|change| change.id == marked_id && change.moved)
            };
            if replayed {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let acknowledged = time::timeout(WAIT, events.recv()).await.unwrap().unwrap();
    assert!(acknowledged.starts_with("ack="), "{acknowledged}");
    assert!(
        time::timeout(WAIT, events.recv())
            .await
            .unwrap()
            .unwrap()
            .starts_with("ack=")
    );
    assert_eq!(
        selection.filesystem()[0].reasons(),
        &["reason from candidate"]
    );
    server.abort();
}

#[tokio::test]
async fn missing_paged_baseline_enters_unresolved_recovery() {
    let (_temp, root, db, _) = indexed_tree();
    let api = Api::new(db, Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api)
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .copied()
        .find(|address| address.is_ipv4())
        .unwrap();
    let server = tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
    let request = crate::api::DirectoryRequest {
        root: root.clone(),
        directory: None,
        after: None,
        before: None,
        limit: 256,
        watermark: None,
    };
    let mut feed = crate::tui::paged_live::PagedFeed::start(
        Client::new(&format!("http://{address}"), None, None).unwrap(),
        request,
        Duration::from_millis(16),
    )
    .unwrap();
    let initial = time::timeout(WAIT, async {
        loop {
            if let Some(frame) = feed.view.borrow_and_update().frame.clone() {
                break frame;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let mut evicted = initial.request.clone();
    evicted.after = Some(EntryId(u64::MAX));
    feed.update_interest(
        root.clone(),
        initial.page.watermark,
        evicted,
        Vec::new(),
        0,
        true,
    );
    let unresolved = time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view.identity_changes.iter().any(|change| change.unresolved) {
                break view;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(
        unresolved
            .problem
            .as_deref()
            .unwrap()
            .contains("unresolved")
    );
    let revision = unresolved.transition_revision.unwrap();
    feed.invalidate_interest();
    feed.acknowledge_identities(revision, unresolved.transition_epoch);
    let fresh = time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if let Some(frame) = view.frame.filter(|frame| !Arc::ptr_eq(frame, &initial)) {
                break frame;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    feed.update_interest(
        root,
        fresh.page.watermark,
        fresh.request.clone(),
        Vec::new(),
        0,
        true,
    );
    time::timeout(WAIT, async {
        loop {
            if feed.view.borrow_and_update().connected {
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test]
async fn evicted_paged_baseline_enters_unresolved_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    let root = fs::canonicalize(root).unwrap();
    for index in 0..20 {
        fs::write(root.join(format!("item-{index:02}")), b"x").unwrap();
    }
    let db = Index::open(temp.path().join("index.sqlite")).unwrap();
    let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    db.commit(&[scan]).unwrap();
    let api = Api::new(db, Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api)
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .copied()
        .find(|address| address.is_ipv4())
        .unwrap();
    let server = tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
    let request = crate::api::DirectoryRequest {
        root: root.clone(),
        directory: None,
        after: None,
        before: None,
        limit: 1,
        watermark: None,
    };
    let mut feed = crate::tui::paged_live::PagedFeed::start(
        Client::new(&format!("http://{address}"), None, None).unwrap(),
        request,
        Duration::from_millis(16),
    )
    .unwrap();
    let mut frame = time::timeout(WAIT, async {
        loop {
            if let Some(frame) = feed.view.borrow_and_update().frame.clone() {
                break frame;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let initial = frame.clone();
    for page_index in 0..16 {
        feed.update_interest(
            root.clone(),
            frame.page.watermark,
            frame.request.clone(),
            Vec::new(),
            0,
            true,
        );
        time::timeout(WAIT, async {
            loop {
                feed.poll_stage();
                let view = feed.view.borrow_and_update().clone();
                if feed.interest_ready(&view) {
                    break;
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            let view = feed.view.borrow().clone();
            panic!("page {page_index}: interest replay timed out: {error}; displayed={:?}; observed={:?}; ready={:?}; token={:?}; connected={}; refreshing={}; problem={:?}; transition={:?}; pending_stage={}; phase={}", frame.request, view.observed, view.interest_ready, feed.interest_token(), view.connected, view.refreshing, view.problem, view.transition_revision, feed.stage_pending(), feed.proof_gate.test_phase())
        });
        let mut next = frame.request.clone();
        next.after = Some(frame.page.next.expect("more pages in fixture"));
        feed.navigate(next.clone());
        frame = time::timeout(WAIT, async {
            loop {
                let view = feed.view.borrow_and_update().clone();
                if let Some(frame) = view.frame.filter(|frame| frame.request == next) {
                    break frame;
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    feed.update_interest(
        root,
        initial.page.watermark,
        initial.request.clone(),
        Vec::new(),
        0,
        true,
    );
    let unresolved = time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view.identity_changes.iter().any(|change| change.unresolved) {
                break view;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        unresolved
            .problem
            .as_deref()
            .unwrap()
            .contains("unresolved")
    );
    assert!(unresolved.transition_revision.is_some());
    server.abort();
}

#[tokio::test]
async fn remote_candidates_toggle_the_shared_filesystem_selection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join(".pytest_cache")).unwrap();
    fs::write(root.join(".pytest_cache/item.pyc"), b"cached").unwrap();
    fs::write(root.join(".pytest_cache/item2.pyc"), b"cached").unwrap();
    fs::write(root.join("ordinary.txt"), b"ordinary").unwrap();
    let root = fs::canonicalize(root).unwrap();
    let db = Index::open(temp.path().join("index.sqlite")).unwrap();
    let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    db.commit(&[update]).unwrap();
    let snapshot = db.read().unwrap().snapshot(&root).unwrap().unwrap();
    let api = Api::new(db, Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api)
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .copied()
        .find(|address| address.is_ipv4())
        .unwrap();
    let server = tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let search_client = client.clone();
    let mut pane = crate::tui::cleanup::RemoteCandidates::new(
        client,
        snapshot.root(),
        snapshot.root(),
        Revision(1),
        false,
    )
    .unwrap();
    let mut selection = crate::cleanup::CleanupSelection::default();
    time::timeout(WAIT, async {
        loop {
            pane.update(snapshot.root(), snapshot.root(), Revision(1))
                .unwrap();
            if pane
                .event(&key(KeyCode::Char(' '), KeyModifiers::NONE), &mut selection)
                .unwrap()
                == crate::tui::Outcome::Flag
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(selection.filesystem().len(), 1);
    assert!(
        selection.filesystem()[0]
            .path()
            .starts_with(root.join(".pytest_cache"))
    );
    assert_eq!(
        pane.event(&key(KeyCode::Char(' '), KeyModifiers::NONE), &mut selection)
            .unwrap(),
        crate::tui::Outcome::Flag
    );
    assert!(selection.filesystem().is_empty());
    pane.event(&key(KeyCode::Enter, KeyModifiers::NONE), &mut selection)
        .unwrap();
    time::timeout(WAIT, async {
        loop {
            pane.update(snapshot.root(), snapshot.root(), Revision(1))
                .unwrap();
            if pane
                .event(&key(KeyCode::Char(' '), KeyModifiers::NONE), &mut selection)
                .unwrap()
                == crate::tui::Outcome::Flag
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(selection.filesystem()[0].path().ends_with("item.pyc"));
    pane.event(&key(KeyCode::Char(' '), KeyModifiers::NONE), &mut selection)
        .unwrap();
    pane.event(&key(KeyCode::Esc, KeyModifiers::NONE), &mut selection)
        .unwrap();
    time::timeout(WAIT, async {
        loop {
            pane.update(snapshot.root(), snapshot.root(), Revision(1))
                .unwrap();
            if pane
                .event(&key(KeyCode::Char(' '), KeyModifiers::NONE), &mut selection)
                .unwrap()
                == crate::tui::Outcome::Flag
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(selection.filesystem()[0].path(), root.join(".pytest_cache"));
    let source = snapshot.root().clone();
    let nested_scope = snapshot
        .entries()
        .find(|entry| entry.path == root.join(".pytest_cache"))
        .unwrap()
        .clone();
    let (category, sorted) = tokio::task::spawn_blocking(move || {
        let backend = crate::tui::paged_live::PagedSearchBackend::new(
            search_client.clone(),
            &source,
            &source,
            Revision(1),
        )
        .unwrap();
        let query = crate::query::Query {
            view: crate::query::View::Search,
            text: "item".into(),
            scope: Some(source.path.clone()),
            metric: crate::snapshot::ByteMetric::Apparent,
            filters: crate::query::Filters {
                category: Some("cache".into()),
                hidden: true,
                ..Default::default()
            },
        };
        let category = crate::query::Backend::page(&backend, &query, 1, None, &|| false).unwrap();
        let cursor = category.next.as_deref().expect("more than one candidate");
        for invalid in [
            "candidate:zz".to_owned(),
            format!("candidate:{}", "00".repeat(257)),
            format!("{cursor}00"),
            cursor.replacen("candidate:01", "candidate:02", 1),
        ] {
            assert!(matches!(
                crate::query::Backend::page(&backend, &query, 1, Some(&invalid), &|| false),
                Err(crate::query::Error::Invalid(_))
            ));
        }
        let second =
            crate::query::Backend::page(&backend, &query, 1, Some(cursor), &|| false).unwrap();
        assert_ne!(
            category.hits[0].indexed.entry.id,
            second.hits[0].indexed.entry.id
        );
        let mut changed = query.clone();
        changed.text = "other".into();
        assert!(matches!(
            crate::query::Backend::page(&backend, &changed, 1, Some(cursor), &|| false),
            Err(crate::query::Error::Restart)
        ));
        let other_scope = crate::tui::paged_live::PagedSearchBackend::new(
            search_client.clone(),
            &source,
            &nested_scope,
            Revision(1),
        )
        .unwrap();
        assert!(matches!(
            crate::query::Backend::page(&other_scope, &query, 1, Some(cursor), &|| false),
            Err(crate::query::Error::Restart)
        ));
        let newer = crate::tui::paged_live::PagedSearchBackend::new(
            search_client,
            &source,
            &source,
            Revision(2),
        )
        .unwrap();
        assert!(matches!(
            crate::query::Backend::page(&newer, &query, 1, Some(cursor), &|| false),
            Err(crate::query::Error::Restart)
        ));
        let sorted = crate::query::Backend::page(
            &backend,
            &crate::query::Query {
                view: crate::query::View::List,
                text: "".into(),
                scope: Some(source.path.clone()),
                metric: crate::snapshot::ByteMetric::Apparent,
                filters: crate::query::Filters {
                    sort: crate::query::Sort::Category,
                    hidden: true,
                    ..Default::default()
                },
            },
            50,
            None,
            &|| false,
        )
        .unwrap();
        (category, sorted)
    })
    .await
    .unwrap();
    assert!(!category.hits.is_empty());
    assert!(
        category
            .hits
            .iter()
            .all(|hit| hit.candidate_category.is_some())
    );
    assert!(
        sorted
            .hits
            .iter()
            .any(|hit| hit.indexed.entry.path.ends_with("ordinary.txt")
                && hit.candidate_category.is_none())
    );
    server.abort();
}

#[tokio::test]
async fn remote_candidates_retry_after_same_revision_failure() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join(".pytest_cache")).unwrap();
    fs::write(root.join(".pytest_cache/item.pyc"), b"cached").unwrap();
    let root = fs::canonicalize(root).unwrap();
    let db = Index::open(temp.path().join("index.sqlite")).unwrap();
    let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    db.commit(&[update]).unwrap();
    let snapshot = db.read().unwrap().snapshot(&root).unwrap().unwrap();
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let client = Client::new(&format!("http://127.0.0.1:{port}"), None, None).unwrap();
    let mut pane = crate::tui::cleanup::RemoteCandidates::new(
        client,
        snapshot.root(),
        snapshot.root(),
        Revision(1),
        false,
    )
    .unwrap();
    time::timeout(WAIT, async {
        while !pane.unavailable() {
            pane.update(snapshot.root(), snapshot.root(), Revision(1))
                .unwrap();
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let api = Api::new(db, Arc::new(Fresh(vec![root]))).unwrap();
    let bound = ListenerConfig {
        port,
        ..ListenerConfig::default()
    }
    .bind(api)
    .await
    .unwrap();
    let server = tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
    let mut selection = crate::cleanup::CleanupSelection::default();
    assert_eq!(
        pane.event(&key(KeyCode::Enter, KeyModifiers::NONE), &mut selection)
            .unwrap(),
        crate::tui::Outcome::Redraw
    );
    time::timeout(WAIT, async {
        loop {
            pane.update(snapshot.root(), snapshot.root(), Revision(1))
                .unwrap();
            if pane
                .event(&key(KeyCode::Char(' '), KeyModifiers::NONE), &mut selection)
                .unwrap()
                == crate::tui::Outcome::Flag
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(selection.filesystem().len(), 1);
    server.abort();
}

fn response(snapshot: &Snapshot, revision: u64) -> SnapshotResponse {
    SnapshotResponse {
        watermark: Revision(revision),
        snapshot: Some(SnapshotData {
            root: snapshot.root().id,
            entries: snapshot.entries().cloned().collect(),
            times: snapshot.times(),
            issues: snapshot.issues().to_vec(),
            completed_scan: None,
            subtree_scans: Vec::new(),
        }),
    }
}

fn upsert(entry: Entry) -> EntryDelta {
    EntryDelta::Upsert(Box::new(IndexedEntry {
        direct_coverage: entry.coverage,
        links: None,
        newest_file_mtime: None,
        earliest_file_birth: None,
        entry,
    }))
}

fn commit(root: &Path, revision: u64, entries: Vec<EntryDelta>) -> Commit {
    Commit {
        revision: Revision(revision),
        roots: vec![RootDelta {
            root: root.to_owned(),
            reference_at: SystemTime::UNIX_EPOCH + Duration::from_secs(revision),
            entries,
            completed_scan: None,
            subtree_scans: Vec::new(),
        }],
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn renderer() -> TerminalMapSource {
    TerminalMapSource::new(TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    })
}

#[tokio::test]
async fn paged_projection_keeps_ancestry_and_retries_changed_watermark() {
    use crate::api::DirectoryRequest;
    use crate::tui::paged_live;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountedFresh {
        root: PathBuf,
        requests: Arc<AtomicUsize>,
    }
    impl Refresh for CountedFresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            self.requests.fetch_add(1, Ordering::Relaxed);
            RefreshReply::Fresh
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("nested")).unwrap();
    let root = fs::canonicalize(root).unwrap();
    for number in 0..257 {
        let suffix = if number % 2 == 0 { "one" } else { "two" };
        fs::write(
            root.join("nested")
                .join(format!("file-{number:03}.{suffix}")),
            b"a",
        )
        .unwrap();
    }
    let db = Index::open(temp.path().join("index.sqlite")).unwrap();
    let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    db.commit(&[update]).unwrap();
    let nested = db
        .read()
        .unwrap()
        .by_path(&root, &root.join("nested"))
        .unwrap()
        .unwrap()
        .entry
        .id;
    let refreshes = Arc::new(AtomicUsize::new(0));
    let api = Api::new(
        db.clone(),
        Arc::new(CountedFresh {
            root: root.clone(),
            requests: Arc::clone(&refreshes),
        }),
    )
    .unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .copied()
        .find(|address| address.is_ipv4())
        .unwrap();
    let server = tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let mut alias_feed = paged_live::PagedFeed::start_with_canonical(
        client.clone(),
        DirectoryRequest {
            root: temp.path().join("unregistered-alias"),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        },
        Some(root.clone()),
        Duration::from_millis(16),
    )
    .unwrap();
    let _alias_terminal = alias_feed.drive_test_terminal();
    time::timeout(WAIT, async {
        loop {
            let state = alias_feed.view.borrow_and_update().clone();
            if state.connected
                && state
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.snapshot.root().path == root)
            {
                break;
            }
            alias_feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let mut request = DirectoryRequest {
        root: root.clone(),
        directory: Some(nested),
        after: None,
        before: None,
        limit: 256,
        watermark: None,
    };
    let first = paged_live::fetch(&client, request.clone()).await.unwrap();
    assert_eq!(first.page.children.len(), 256);
    assert_eq!(first.snapshot.root().path, root);
    assert_eq!(first.snapshot.children(nested).count(), 256);
    let source = first.snapshot.root();
    let type_index = crate::file_type::FileTypeIndex::fetch_remote(
        &client,
        source,
        source,
        first.page.watermark,
    )
    .await
    .unwrap();
    let mut paged_app = MapApp::shared(
        Arc::new(first.snapshot.clone()),
        Options::default(),
        renderer(),
    );
    paged_app.revision = Some(first.page.watermark);
    paged_app.enable_remote_types();
    paged_app.prepare_types();
    assert!(paged_app.types.is_none());
    assert!(paged_app.install_remote_types_for_navigation(type_index, None));
    paged_app.prepare_types();
    assert!(paged_app.types.as_ref().unwrap().index().is_remote());
    assert_eq!(
        paged_app
            .types
            .as_ref()
            .unwrap()
            .index()
            .rows(
                crate::snapshot::ByteMetric::Apparent,
                crate::file_type::TypeSort::default()
            )
            .iter()
            .map(|row| row.files)
            .sum::<usize>(),
        257
    );
    let mut session =
        crate::file_type::RankedTypeSession::open(&client, source, source, first.page.watermark)
            .await
            .unwrap();
    let window = session
        .rank(
            &client,
            crate::index::type_stage::TypeRankSpec {
                metric: crate::snapshot::ByteMetric::Apparent,
                sort: crate::index::type_stage::TypeRankSort::Size,
                search: String::new(),
                after: None,
                before: None,
                last: false,
                limit: 256,
            },
        )
        .await
        .unwrap();
    let navigation = crate::tui::types::RankedTypeNavigation {
        page: crate::tui::types::RankedTypePage::First,
        preferred: None,
    };
    assert!(paged_app.install_remote_types_for_navigation(window.index, Some(&navigation)));
    let panel = paged_app.types.as_mut().unwrap();
    panel.clamp_ranked_edge(crate::tui::types::RankedTypePage::Next);
    let last = panel.selected().cloned().unwrap();
    panel.clamp_ranked_edge(crate::tui::types::RankedTypePage::Previous);
    assert_ne!(panel.selected(), Some(&last));
    let replacement = session
        .rank(
            &client,
            crate::index::type_stage::TypeRankSpec {
                metric: crate::snapshot::ByteMetric::Apparent,
                sort: crate::index::type_stage::TypeRankSort::Size,
                search: String::new(),
                after: None,
                before: None,
                last: false,
                limit: 256,
            },
        )
        .await
        .unwrap();
    let navigation = crate::tui::types::RankedTypeNavigation {
        page: crate::tui::types::RankedTypePage::First,
        preferred: Some(last.clone()),
    };
    assert!(paged_app.install_remote_types_for_navigation(replacement.index, Some(&navigation)));
    assert_eq!(paged_app.types.as_ref().unwrap().selected(), Some(&last));
    paged_app.panels.toggle(crate::tui::panels::Pane::Types);
    paged_app.panels.set_focus(crate::tui::panels::Pane::Types);
    paged_app
        .event(
            Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)),
            Rect::new(0, 0, 120, 40),
            0.5,
        )
        .unwrap();
    assert_eq!(
        paged_app.ranked_navigation.take().unwrap().page,
        crate::tui::types::RankedTypePage::Last
    );
    session.close(&client).await.unwrap();
    {
        use crate::tui::input::{Action, Context, Mode};
        let area = Rect::new(0, 0, 50, 15);
        let panel = paged_app.types.as_mut().unwrap();
        panel.action(Action::ToggleMark, false, area);
        assert!(panel.freeze_ranked_marks().unwrap().is_some());
        panel.action(Action::SortPane, false, area);
        let sort = panel.sort();
        panel.action(Action::Filter, false, area);
        assert!(panel.paste("o"));
        panel.action(Action::Activate, false, area);
        panel.action(Action::Filter, false, area);
        assert!(panel.paste("ne"));
        panel.action(Action::Move(crate::tui::Direction::Left), false, area);
        panel.action(Action::Move(crate::tui::Direction::Left), false, area);

        paged_app.invalidate_types_history();
        assert!(paged_app.types.is_none());
        assert!(!paged_app.remote_types_ready);
        assert_eq!(paged_app.type_recovery.unresolved_count(), 1);
        let preferences = paged_app.type_recovery.preferences(source, source);
        assert_eq!(preferences, (sort, "o".into()));

        // Even a fresh session pinned to the exact former directory identity
        // and revision cannot prove continuity through the missing history.
        let mut fresh = crate::file_type::RankedTypeSession::open(
            &client,
            source,
            source,
            first.page.watermark,
        )
        .await
        .unwrap();
        let window = fresh
            .rank(
                &client,
                crate::index::type_stage::TypeRankSpec {
                    metric: crate::snapshot::ByteMetric::Apparent,
                    sort: preferences.0.into(),
                    search: preferences.1,
                    after: None,
                    before: None,
                    last: false,
                    limit: 256,
                },
            )
            .await
            .unwrap();
        assert!(paged_app.install_remote_types_for_navigation(window.index, Some(&navigation)));
        assert_eq!(paged_app.type_recovery.unresolved_count(), 1);
        let panel = paged_app.types.as_mut().unwrap();
        assert_eq!(panel.marked_keys().count(), 0);
        assert!(panel.freeze_ranked_marks().unwrap().is_none());
        assert_eq!(panel.sort(), sort);
        assert_eq!(panel.search(), "o");
        assert_eq!(panel.context(), Context::Editor(Mode::Modeless));
        assert!(panel.paste("x"));
        panel.action(Action::Activate, false, area);
        assert_eq!(panel.search(), "oxne");
        panel.action(Action::ClearQuery, false, area);
        panel.action(Action::ToggleMark, false, area);
        assert!(panel.freeze_ranked_marks().unwrap().is_some());
        panel.action(Action::ToggleMark, false, area);
        assert!(panel.freeze_ranked_marks().unwrap().is_none());
        fresh.close(&client).await.unwrap();
    }
    let marked = &first.page.children[0].entry;
    let mark = crate::cleanup::FilesystemMark::from_indexed(source, marked, Vec::new()).unwrap();
    assert_eq!(mark.path(), marked.path);
    let summary = paged_live::selection_summary(
        &client,
        source,
        first.page.watermark,
        std::slice::from_ref(&mark),
    )
    .await
    .unwrap();
    assert_eq!(summary.marks, 1);
    assert!(summary.identities_resolved);
    assert!(crate::cleanup::FilesystemMark::from_indexed(source, source, Vec::new()).is_none());
    let mut outside = marked.clone();
    outside.path = root.parent().unwrap().join("outside");
    assert!(crate::cleanup::FilesystemMark::from_indexed(source, &outside, Vec::new()).is_none());
    let mut unverified = marked.clone();
    unverified.object = None;
    assert!(
        crate::cleanup::FilesystemMark::from_indexed(source, &unverified, Vec::new()).is_none()
    );
    let tree_request = crate::tui::tree::remote::DirectoryFetch {
        generation: 1,
        revision: first.page.watermark,
        root: root.clone(),
        directory: nested,
        after: None,
        before: None,
        last: false,
        sort: crate::tui::tree::TreeSort::Name,
        metric: crate::snapshot::ByteMetric::Apparent,
        limit: 256,
    };
    let tree_page = paged_live::tree_directory(&client, &tree_request)
        .await
        .unwrap();
    assert_eq!(tree_page.children.len(), 256);
    assert!(tree_page.next.is_some());
    assert_eq!(tree_page.total, 257);
    let mut last_tree_request = tree_request.clone();
    last_tree_request.last = true;
    let last_tree_page = paged_live::tree_directory(&client, &last_tree_request)
        .await
        .unwrap();
    assert_eq!(last_tree_page.children.len(), 256);
    assert!(last_tree_page.previous.is_some());
    let mut remote_tree = crate::tui::tree::remote::RemoteTree::new_in_root(
        root.clone(),
        first.page.directory.entry.clone(),
        first.page.watermark,
        crate::snapshot::ByteMetric::Apparent,
    )
    .unwrap();
    let remote_request = remote_tree.pending_requests().pop().unwrap();
    let page = paged_live::tree_directory(&client, &remote_request)
        .await
        .unwrap();
    remote_tree.accept_page(&remote_request, page).unwrap();
    remote_tree.action(
        crate::tui::tree::TreeAction::Move(crate::tui::tree::TreeMotion::Down),
        10,
    );
    let focused = remote_tree.focused_entry().id;
    paged_app.remote_tree = Some(remote_tree);
    paged_app.panels.toggle(crate::tui::panels::Pane::Tree);
    assert_eq!(paged_app.active_entry().unwrap().id, focused);
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|frame| paged_app.draw(frame, 2.0).unwrap())
        .unwrap();
    let search_request = crate::tui::tree::remote::SearchFetch {
        generation: 1,
        revision: first.page.watermark,
        root: root.clone(),
        browse: nested,
        query: crate::tui::tree::TreeQuery {
            text: "file-".into(),
            pattern: false,
        },
        position: crate::tui::tree::remote::SearchPosition::First,
        limit: 256,
    };
    let matches = paged_live::tree_search(&client, &search_request, &|| false)
        .await
        .unwrap();
    assert_eq!(matches.chains.len(), 256);
    assert!(
        matches
            .chains
            .iter()
            .all(|chain| chain.first().unwrap().id == nested)
    );
    let mut search_last = search_request.clone();
    search_last.position = crate::tui::tree::remote::SearchPosition::Last;
    assert!(
        paged_live::tree_search(&client, &search_last, &|| true)
            .await
            .is_err()
    );
    let last_matches = paged_live::tree_search(&client, &search_last, &|| false)
        .await
        .unwrap();
    assert_eq!(last_matches.chains.len(), 1);
    let mut search_before = search_request.clone();
    search_before.position =
        crate::tui::tree::remote::SearchPosition::Before(last_matches.start_cursor.unwrap());
    assert_eq!(
        paged_live::tree_search(&client, &search_before, &|| false)
            .await
            .unwrap()
            .chains
            .len(),
        256
    );
    request.after = first.page.next;
    request.watermark = Some(first.page.watermark);
    let last_request = request.clone();
    let last = paged_live::fetch(&client, request.clone()).await.unwrap();
    assert_eq!(last.page.children.len(), 1);
    assert!(last.page.previous.is_some());
    let last_id = last.page.children[0].entry.id;
    let probe = paged_live::refresh_probe(&client, &root, nested, last_id, last.page.watermark)
        .await
        .unwrap();
    assert_eq!(probe.entry.unwrap().id, last_id);
    assert!(probe.request.unwrap().after.is_some());
    assert!(matches!(
        paged_live::seek_child(
            &client,
            &root,
            first.snapshot.root().id,
            last_id,
            last.page.watermark
        )
        .await
        .unwrap(),
        paged_live::SeekResult::Moved
    ));
    let paged_live::SeekResult::Found(seek) =
        paged_live::seek_child(&client, &root, nested, last_id, last.page.watermark)
            .await
            .unwrap()
    else {
        panic!("saved entry should be found");
    };
    assert!(
        paged_live::fetch(&client, seek)
            .await
            .unwrap()
            .page
            .children
            .iter()
            .any(|item| item.entry.id == last_id)
    );
    let mut feed =
        paged_live::PagedFeed::start(client.clone(), request.clone(), Duration::from_millis(16))
            .unwrap();
    let _feed_terminal = feed.drive_test_terminal();
    let hit = crate::query::Hit {
        root: root.clone(),
        indexed: last.page.children[0].clone(),
        matched: crate::query::Match::Name,
        candidate_category: None,
        candidate_reason: None,
    };
    let jumped = paged_live::paged_search_jump(&client, &hit, last.page.watermark)
        .await
        .unwrap();
    assert!(jumped.entry(hit.indexed.entry.id).is_some());
    assert!(jumped.children(nested).count() <= 256);
    let search_client = client.clone();
    let search_root = root.clone();
    let search_source = first.snapshot.root().clone();
    let search_browse = first.snapshot.entry(nested).unwrap().clone();
    let revision = last.page.watermark;
    let search_page = tokio::task::spawn_blocking(move || {
        let backend = paged_live::PagedSearchBackend::new(
            search_client,
            &search_source,
            &search_browse,
            revision,
        )
        .unwrap();
        crate::query::Backend::page(
            &backend,
            &crate::query::Query {
                view: crate::query::View::Search,
                text: "file-".into(),
                scope: Some(search_root),
                metric: crate::snapshot::ByteMetric::Apparent,
                filters: Default::default(),
            },
            50,
            None,
            &|| false,
        )
        .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(search_page.revision, revision);
    assert_eq!(search_page.hits.len(), 50);
    assert!(search_page.next.is_some());
    let view = &mut feed.view;
    time::timeout(WAIT, async {
        loop {
            if view.borrow_and_update().connected
                && view
                    .borrow()
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.page.children.len() == 1)
            {
                break;
            }
            view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    fs::write(root.join("nested/new-file"), b"new").unwrap();
    let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    api.publish(
        &db.commit(&[update])
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let updated = paged_live::fetch(&client, request).await.unwrap();
    assert!(
        paged_live::paged_search_jump(&client, &hit, last.page.watermark)
            .await
            .is_err()
    );
    let stale_client = client.clone();
    let stale_source = first.snapshot.root().clone();
    let stale_browse = first.snapshot.entry(nested).unwrap().clone();
    let stale_revision = last.page.watermark;
    let stale_search = tokio::task::spawn_blocking(move || {
        let backend = paged_live::PagedSearchBackend::new(
            stale_client,
            &stale_source,
            &stale_browse,
            stale_revision,
        )
        .unwrap();
        crate::query::Backend::page(
            &backend,
            &crate::query::Query {
                view: crate::query::View::Search,
                text: "file-".into(),
                scope: None,
                metric: crate::snapshot::ByteMetric::Apparent,
                filters: Default::default(),
            },
            50,
            None,
            &|| false,
        )
    })
    .await
    .unwrap();
    assert!(matches!(stale_search, Err(crate::query::Error::Restart)));
    time::timeout(WAIT, async {
        loop {
            let state = alias_feed.view.borrow_and_update().clone();
            if state.frame.as_ref().is_some_and(|frame| {
                frame.page.watermark == updated.page.watermark && frame.snapshot.root().path == root
            }) {
                break;
            }
            alias_feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    drop(alias_feed);
    paged_app.revision = Some(updated.page.watermark);
    paged_app.prepare_types();
    assert_eq!(
        paged_app.types.as_ref().unwrap().index().scope().revision,
        Some(first.page.watermark)
    );
    paged_app.remote_types_ready = false;
    paged_app.panels.toggle(crate::tui::panels::Pane::Types);
    let area = terminal.get_frame().area();
    paged_app
        .event(key(KeyCode::Char(' '), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    assert_eq!(paged_app.types.as_ref().unwrap().marked_keys().count(), 0);
    assert!(
        paged_live::selection_summary(&client, source, first.page.watermark, &[mark])
            .await
            .is_err()
    );
    assert!(
        paged_live::tree_search(&client, &search_request, &|| false)
            .await
            .is_err()
    );
    assert!(
        paged_live::tree_directory(&client, &tree_request)
            .await
            .is_err()
    );
    assert!(updated.page.watermark.0 > last.page.watermark.0);
    assert_eq!(updated.snapshot.root().path, root);
    assert_eq!(updated.snapshot.children(nested).count(), 2);
    time::timeout(WAIT, async {
        loop {
            if view
                .borrow_and_update()
                .frame
                .as_ref()
                .is_some_and(|frame| {
                    frame.page.watermark == updated.page.watermark && frame.page.children.len() == 2
                })
            {
                break;
            }
            view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let current = view.borrow().frame.as_ref().unwrap().page.clone();
    let previous = DirectoryRequest {
        root: root.clone(),
        directory: Some(nested),
        after: None,
        before: current.previous,
        limit: 256,
        watermark: Some(current.watermark),
    };
    feed.navigate(previous);
    let view = &mut feed.view;
    time::timeout(WAIT, async {
        loop {
            if view
                .borrow_and_update()
                .frame
                .as_ref()
                .is_some_and(|frame| {
                    frame.page.watermark == updated.page.watermark
                        && frame.page.children.len() == 256
                })
            {
                break;
            }
            view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    fs::remove_file(root.join("nested/file-256.one")).unwrap();
    fs::remove_file(root.join("nested/new-file")).unwrap();
    let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    api.publish(
        &db.commit(&[update])
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let fallback = paged_live::fetch(&client, last_request).await.unwrap();
    assert_eq!(fallback.page.children.len(), 256);
    assert!(fallback.request.after.is_some());
    assert!(fallback.effective_request.after.is_none());
    assert!(fallback.effective_request.before.is_none());
    assert!(fallback.page.watermark.0 > updated.page.watermark.0);
    assert!(matches!(
        paged_live::seek_child(&client, &root, nested, last_id, fallback.page.watermark)
            .await
            .unwrap(),
        paged_live::SeekResult::Missing
    ));
    let missing =
        paged_live::refresh_probe(&client, &root, nested, last_id, fallback.page.watermark)
            .await
            .unwrap();
    assert!(missing.entry.is_none() && missing.request.is_none());
    let mut final_revision = fallback.page.watermark;
    for number in 0..4 {
        fs::write(root.join(format!("nested/burst-{number}")), b"burst").unwrap();
        let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let commits = db
            .commit(&[update])
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>();
        final_revision = commits.last().unwrap().revision;
        api.publish(&commits).unwrap();
    }
    let view = &mut feed.view;
    time::timeout(WAIT, async {
        loop {
            let state = view.borrow_and_update().clone();
            if state.observed == Some(final_revision)
                && state
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.page.watermark == final_revision)
                && !state.refreshing
            {
                break;
            }
            view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(refreshes.load(Ordering::Relaxed), 2);
    drop(feed);
    server.abort();
}

#[test]
fn large_burst_applies_in_order_while_map_input_keeps_viewport_and_modal() {
    let (_temp, root, _, snapshot) = indexed_tree();
    let mut initial = response(&snapshot, 1);
    let data = initial.snapshot.as_mut().unwrap();
    let file = data
        .entries
        .iter()
        .find(|entry| entry.kind == EntryKind::File)
        .unwrap()
        .clone();
    let branch = file.parent.unwrap();
    for n in 100..20_100 {
        let mut other = file.clone();
        other.id = EntryId(n);
        other.path = root.join(format!("file-{n}"));
        other.parent = Some(data.root);
        data.entries.push(other);
    }
    let mut replica = Replica::default();
    replica.reset(&root, initial).unwrap();
    let initial = replica.snapshot.clone().unwrap();
    let (published, displayed) = watch::channel(LiveView::default());
    let mut view = LiveView::default();
    replica.publish(&mut view, &published);
    let mut app = MapApp::shared(initial.clone(), Options::default(), renderer());
    app.jump(file.id);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    let area = terminal.get_frame().area();
    for n in 2..602 {
        let mut changed = file.clone();
        changed.stale = n % 2 == 0;
        replica
            .apply(&root, commit(&root, n, vec![upsert(changed)]))
            .unwrap();
        if n % 60 == 0 {
            app.event(key(KeyCode::Char('+'), KeyModifiers::NONE), area, 2.0)
                .unwrap();
            app.event(key(KeyCode::Right, KeyModifiers::SHIFT), area, 2.0)
                .unwrap();
        }
    }
    assert_eq!(replica.revision, Revision(601));
    assert!(Arc::ptr_eq(replica.snapshot.as_ref().unwrap(), &initial));
    view.catching_up = true;
    replica.publish(&mut view, &published);
    assert_eq!(displayed.borrow().revision, Some(Revision(1)));
    assert_eq!(view.status(view.revision), "Refreshing · revision 1");
    assert!(Arc::ptr_eq(
        displayed.borrow().snapshot.as_ref().unwrap(),
        &initial
    ));
    let viewport = app.state().viewport();
    assert!(viewport.scale() > 1.0);
    app.event(key(KeyCode::Char('?'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    replica
        .apply(&root, commit(&root, 602, vec![EntryDelta::Remove(file.id)]))
        .unwrap();
    replica.materialize().unwrap();
    replica.publish(&mut view, &published);
    assert_eq!(displayed.borrow().revision, Some(Revision(602)));
    assert!(
        displayed
            .borrow()
            .snapshot
            .as_ref()
            .unwrap()
            .entry(file.id)
            .is_none()
    );
    app.replace_snapshot(replica.snapshot.unwrap());
    app.event(key(KeyCode::Char('-'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    assert!(app.help.is_open());
    assert_eq!(app.state().root(), branch);
    assert_eq!(app.state().viewport(), viewport);
    assert_eq!(app.state().selection(), None);
}

#[test]
fn resize_and_wheel_use_new_cells_and_a_revision_keeps_drag_without_a_stale_click() {
    let (_temp, root, _, snapshot) = indexed_tree();
    let mut app = MapApp::shared(Arc::new(snapshot.clone()), Options::default(), renderer());
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    let area = terminal.get_frame().area();
    let pane = app.painted.pane;
    let x = pane.x + pane.width / 2;
    let y = pane.y + pane.height / 2;
    app.event(mouse(MouseEventKind::ScrollUp, x, y), area, 2.0)
        .unwrap();
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    let fitted = app.state().viewport();
    app.event(
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
        area,
        2.0,
    )
    .unwrap();
    let mut replica = Replica::default();
    replica.reset(&root, response(&snapshot, 1)).unwrap();
    let mut file = snapshot
        .entries()
        .find(|entry| entry.kind == EntryKind::File)
        .unwrap()
        .clone();
    file.stale = true;
    replica
        .apply(&root, commit(&root, 2, vec![upsert(file)]))
        .unwrap();
    replica.materialize().unwrap();
    app.replace_snapshot(replica.snapshot.unwrap());
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    app.event(
        mouse(MouseEventKind::Up(MouseButton::Left), x, y),
        area,
        2.0,
    )
    .unwrap();
    assert_eq!(app.state().selection(), None);
    app.event(
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
        area,
        2.0,
    )
    .unwrap();
    app.event(
        mouse(MouseEventKind::Drag(MouseButton::Left), x + 4, y),
        area,
        2.0,
    )
    .unwrap();
    assert_ne!(app.state().viewport(), fitted);
    app.event(Event::Resize(40, 12), Rect::new(0, 0, 40, 12), 2.0)
        .unwrap();
    terminal.backend_mut().resize(40, 12);
    terminal
        .draw(|frame| app.draw(frame, 2.0).unwrap())
        .unwrap();
    let pane = app.painted.pane;
    let (_, _, hit) = (pane.x..pane.right())
        .flat_map(|x| (pane.y..pane.bottom()).map(move |y| (x, y)))
        .find_map(|(x, y)| {
            app.painted
                .cells
                .as_ref()?
                .hit_test(x, y)
                .map(|hit| (x, y, hit))
        })
        .expect("resized frame has a pickable cell");
    assert!(matches!(hit, TileId::Entry(_) | TileId::Group(_)));
}

async fn until(feed: &mut LiveFeed, predicate: impl Fn(&LiveView) -> bool) -> LiveView {
    time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if predicate(&view) {
                return view;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "live state did not arrive: {error}; {}",
            feed.view.borrow().status(feed.view.borrow().revision)
        )
    })
}

#[tokio::test]
async fn acknowledged_invalid_batch_reopens_snapshot_and_keeps_map_history() {
    check_invalid_batch_recovery(false).await;
}

#[tokio::test]
async fn duplicate_live_entry_reopens_snapshot_and_keeps_map_history() {
    check_invalid_batch_recovery(true).await;
}

async fn check_invalid_batch_recovery(duplicate: bool) {
    let (_temp, root, _, snapshot) = indexed_tree();
    let first = response(&snapshot, 1);
    let last = response(&snapshot, 2);
    let mut broken = snapshot
        .entries()
        .find(|entry| entry.kind == EntryKind::File)
        .unwrap()
        .clone();
    let selected = broken.id;
    let entries = if duplicate {
        vec![upsert(broken.clone()), upsert(broken)]
    } else {
        broken.parent = Some(EntryId(999));
        vec![upsert(broken)]
    };
    let invalid = serde_json::to_string(&StreamEvent::Commit {
        commit: commit(&root, 2, entries),
    })
    .unwrap();
    let (observe, mut seen) = mpsc::unbounded_channel();
    let (release, gate) = watch::channel(false);
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let routes = Router::new()
        .route("/v1/snapshot", post(move || async move {
            let n = requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Json(if n == 0 { first } else { last })
        }))
        .route("/v1/refresh", post(|| async { Json(RefreshReply::Fresh) }))
        .route("/v1/stream", get(move |Query(params): Query<BTreeMap<String, String>>, ws: WebSocketUpgrade| async move {
            ws.on_upgrade(move |mut socket| async move {
                let after: u64 = params["after"].parse().unwrap();
                observe.send(format!("after={after}")).unwrap();
                let ready = serde_json::to_string(&StreamEvent::Ready { watermark: Revision(after) }).unwrap();
                socket.send(Message::Text(ready.into())).await.unwrap();
                if after == 1 {
                    let mut gate = gate;
                    gate.wait_for(|value| *value).await.unwrap();
                    socket.send(Message::Text(invalid.into())).await.unwrap();
                    if let Some(Ok(Message::Text(ack))) = socket.recv().await {
                        observe.send(ack.to_string()).unwrap();
                    }
                } else {
                    std::future::pending::<()>().await;
                }
            })
        }));
    let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, routes).await.unwrap() });
    let mut feed = LiveFeed::start(
        Client::new(&endpoint, None, None).unwrap(),
        root.clone(),
        root,
        Duration::from_millis(16),
    )
    .unwrap();
    let first = until(&mut feed, |view| view.revision == Some(Revision(1))).await;
    let mut app = MapApp::shared(first.snapshot.unwrap(), Options::default(), renderer());
    app.jump(selected);
    let area = Rect::new(0, 0, 80, 24);
    app.event(key(KeyCode::Char('+'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    app.event(key(KeyCode::Char('?'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    let viewport = app.state().viewport();
    release.send(true).unwrap();
    let stale = until(&mut feed, |view| view.problem.is_some()).await;
    assert_eq!(stale.revision, Some(Revision(1)));
    let fresh = until(&mut feed, |view| view.revision == Some(Revision(2))).await;
    app.replace_snapshot(fresh.snapshot.unwrap());
    assert!(app.help.is_open());
    assert_eq!(app.state().selection(), Some(TileId::Entry(selected)));
    assert_eq!(app.state().viewport(), viewport);
    let trace = time::timeout(WAIT, async {
        let mut messages = Vec::new();
        while messages.len() < 3 {
            messages.push(seen.recv().await.unwrap());
        }
        messages
    })
    .await
    .unwrap();
    assert_eq!(trace, ["after=1", "{\"ack\":2}", "after=2"]);
    server.abort();
}

#[tokio::test]
async fn unacknowledged_invalid_paged_batch_resnapshots_after_identity_invalidation() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let (_temp, root, db, snapshot) = indexed_tree();
    let read = db.read().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap();
    let branch = read.by_path(&root, &root.join("branch")).unwrap().unwrap();
    drop(read);
    let selected = branch.entry.id;
    let observed_revision = Arc::new(AtomicU64::new(1));
    let mut malformed = commit(&root, 2, Vec::new());
    malformed.roots.push(malformed.roots[0].clone());
    let invalid = serde_json::to_string(&StreamEvent::Commit { commit: malformed }).unwrap();
    let (observe, mut seen) = mpsc::unbounded_channel();
    let (release, gate) = watch::channel(false);
    let routes = Router::new()
        .route("/v1/directory", post({
            let observed_revision = Arc::clone(&observed_revision);
            let root_entry = root_entry.clone();
            let reference_at = snapshot.times().reference_at;
            move || { let observed_revision = Arc::clone(&observed_revision); let root_entry = root_entry.clone(); let branch = branch.clone(); async move {
                Json(crate::api::DirectoryPage {
                    watermark: Revision(observed_revision.load(Ordering::Relaxed)),
                    reference_at,
                    directory: root_entry,
                    children: vec![branch],
                    next: None,
                    previous: None,
                })
            }}
        }))
        .route("/v1/query", post({
            let observed_revision = Arc::clone(&observed_revision);
            move || { let observed_revision = Arc::clone(&observed_revision); let root_entry = root_entry.clone(); async move {
                Json(crate::api::QueryResult {
                    watermark: Revision(observed_revision.load(Ordering::Relaxed)),
                    entries: vec![root_entry],
                    next: None,
                })
            }}
        }))
        .route("/v1/refresh", post(|| async { Json(RefreshReply::Fresh) }))
        .route("/v1/stream", get(move |Query(params): Query<BTreeMap<String, String>>, ws: WebSocketUpgrade| async move {
            ws.on_upgrade(move |mut socket| async move {
                let after: u64 = params["after"].parse().unwrap();
                observe.send(format!("after={after}")).unwrap();
                socket.send(Message::Text(serde_json::to_string(&StreamEvent::Ready { watermark: Revision(after) }).unwrap().into())).await.unwrap();
                if after == 1 {
                    let mut gate = gate;
                    gate.wait_for(|value| *value).await.unwrap();
                    observed_revision.store(2, Ordering::Relaxed);
                    socket.send(Message::Text(invalid.into())).await.unwrap();
                    if let Some(Ok(Message::Text(ack))) = socket.recv().await { observe.send(ack.to_string()).unwrap(); }
                } else { std::future::pending::<()>().await; }
            })
        }));
    let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, routes).await.unwrap() });
    let mut feed = crate::tui::paged_live::PagedFeed::start(
        Client::new(&endpoint, None, None).unwrap(),
        crate::api::DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        },
        Duration::from_millis(16),
    )
    .unwrap();
    let first = time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if let Some(frame) = view
                .frame
                .filter(|frame| frame.page.watermark == Revision(1))
            {
                break frame;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    // This test owns terminal interests and acknowledgement throughout the
    // gap. A background fixture driver could otherwise overwrite a fresh
    // interest with a decision made from the previous watch value.
    assert!(feed.update_interest(
        root.clone(),
        first.page.watermark,
        first.request.clone(),
        Vec::new(),
        0,
        true,
    ));
    assert_eq!(
        time::timeout(WAIT, seen.recv()).await.unwrap().unwrap(),
        "after=1"
    );
    let mut app = MapApp::shared(
        Arc::new(first.snapshot.clone()),
        Options::default(),
        renderer(),
    );
    app.select(TileId::Entry(selected));
    let area = Rect::new(0, 0, 80, 24);
    app.event(key(KeyCode::Char('+'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    app.event(key(KeyCode::Char('?'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    let viewport = app.state().viewport();
    release.send(true).unwrap();
    let fresh = time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if let Some(revision) = view.transition_revision {
                assert!(view.identity_changes.iter().all(|change| change.unresolved));
                if view
                    .identity_changes
                    .iter()
                    .any(|change| change.id == selected)
                {
                    app.state.clear_selection();
                }
                feed.invalidate_interest();
                feed.acknowledge_identities(revision, view.transition_epoch);
            }
            if let Some(frame) = view
                .frame
                .filter(|frame| frame.page.watermark == Revision(2))
            {
                break frame;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    app.replace_snapshot(Arc::new(fresh.snapshot.clone()));
    assert!(app.help.is_open());
    assert_eq!(app.state().selection(), None);
    assert_eq!(app.state().viewport(), viewport);
    // The terminal publishes its newly displayed baseline after the gap.
    // Do not depend on the background fixture driver winning that race.
    assert!(feed.update_interest(
        root.clone(),
        fresh.page.watermark,
        fresh.request.clone(),
        Vec::new(),
        0,
        true,
    ));
    let trace = time::timeout(WAIT, seen.recv()).await.unwrap().unwrap();
    assert_eq!(
        trace, "after=2",
        "malformed commit must not be acknowledged"
    );
    server.abort();
}

#[tokio::test]
async fn paged_frame_waits_for_applied_revision_before_display() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let (_temp, root, db, snapshot) = indexed_tree();
    let read = db.read().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap();
    let branch = read.by_path(&root, &root.join("branch")).unwrap().unwrap();
    drop(read);
    let selected = branch.entry.id;
    let latest = Arc::new(AtomicU64::new(1));
    let (fetch_seen, mut fetched) = mpsc::unbounded_channel();
    let (start, mut start_gate) = watch::channel(false);
    let (finish, mut finish_gate) = watch::channel(false);
    let change2 = serde_json::to_string(&StreamEvent::Commit {
        commit: commit(&root, 2, Vec::new()),
    })
    .unwrap();
    let change3 = serde_json::to_string(&StreamEvent::Commit {
        commit: commit(&root, 3, Vec::new()),
    })
    .unwrap();
    let routes = Router::new()
        .route(
            "/v1/directory",
            post({
                let latest = latest.clone();
                let root_entry = root_entry.clone();
                let reference_at = snapshot.times().reference_at;
                move || {
                    let latest = latest.clone();
                    let root_entry = root_entry.clone();
                    let branch = branch.clone();
                    let fetch_seen = fetch_seen.clone();
                    async move {
                        let revision = latest.load(Ordering::SeqCst);
                        if revision == 3 {
                            let _ = fetch_seen.send(());
                        }
                        Json(crate::api::DirectoryPage {
                            watermark: Revision(revision),
                            reference_at,
                            directory: root_entry,
                            children: vec![branch],
                            next: None,
                            previous: None,
                        })
                    }
                }
            }),
        )
        .route(
            "/v1/query",
            post({
                let latest = latest.clone();
                move || {
                    let latest = latest.clone();
                    let root_entry = root_entry.clone();
                    async move {
                        Json(crate::api::QueryResult {
                            watermark: Revision(latest.load(Ordering::SeqCst)),
                            entries: vec![root_entry],
                            next: None,
                        })
                    }
                }
            }),
        )
        .route("/v1/refresh", post(|| async { Json(RefreshReply::Fresh) }))
        .route(
            "/v1/stream",
            get(move |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(move |mut socket| async move {
                    socket
                        .send(Message::Text(
                            serde_json::to_string(&StreamEvent::Ready {
                                watermark: Revision(1),
                            })
                            .unwrap()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    start_gate.wait_for(|value| *value).await.unwrap();
                    latest.store(3, Ordering::SeqCst);
                    socket.send(Message::Text(change2.into())).await.unwrap();
                    finish_gate.wait_for(|value| *value).await.unwrap();
                    socket.send(Message::Text(change3.into())).await.unwrap();
                    std::future::pending::<()>().await;
                })
            }),
        );
    let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, routes).await.unwrap() });
    let mut feed = crate::tui::paged_live::PagedFeed::start(
        Client::new(&endpoint, None, None).unwrap(),
        crate::api::DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        },
        Duration::from_millis(16),
    )
    .unwrap();
    let _feed_terminal = feed.drive_test_terminal();
    let first = time::timeout(WAIT, async {
        loop {
            if let Some(frame) = feed
                .view
                .borrow_and_update()
                .frame
                .clone()
                .filter(|frame| frame.page.watermark == Revision(1))
            {
                break frame;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let mut app = MapApp::shared(
        Arc::new(first.snapshot.clone()),
        Options::default(),
        renderer(),
    );
    app.select(TileId::Entry(selected));
    let area = Rect::new(0, 0, 80, 24);
    app.event(key(KeyCode::Char('+'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    app.event(key(KeyCode::Char('?'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    let viewport = app.state().viewport();
    start.send(true).unwrap();
    time::timeout(WAIT, fetched.recv()).await.unwrap().unwrap();
    let early = time::timeout(Duration::from_millis(400), async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view
                .frame
                .as_ref()
                .is_some_and(|frame| frame.page.watermark == Revision(3))
            {
                return true;
            }
            if feed.view.changed().await.is_err() {
                return false;
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        !early,
        "revision 3 was displayed before its commit was applied"
    );
    assert!(app.help.is_open());
    assert_eq!(app.state().selection(), Some(TileId::Entry(selected)));
    assert_eq!(app.state().viewport(), viewport);
    finish.send(true).unwrap();
    time::timeout(WAIT, async {
        loop {
            if feed
                .view
                .borrow_and_update()
                .frame
                .as_ref()
                .is_some_and(|frame| frame.page.watermark == Revision(3))
            {
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test]
async fn paged_reconnect_replays_before_navigation_and_blocks_on_history_gap() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let (_temp, root, db, snapshot) = indexed_tree();
    let read = db.read().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap();
    let branch = read.by_path(&root, &root.join("branch")).unwrap().unwrap();
    drop(read);
    let selected = branch.entry.id;
    let latest = Arc::new(AtomicU64::new(1));
    let (starts, mut starts_seen) = mpsc::unbounded_channel();
    let (acks, mut acks_seen) = mpsc::unbounded_channel();
    let (begin, begin_gate) = watch::channel(false);
    let (gap, gap_gate) = watch::channel(false);
    let c2 = serde_json::to_string(&StreamEvent::Commit {
        commit: commit(&root, 2, Vec::new()),
    })
    .unwrap();
    let c3 = serde_json::to_string(&StreamEvent::Commit {
        commit: commit(&root, 3, Vec::new()),
    })
    .unwrap();
    let routes = Router::new()
        .route(
            "/v1/directory",
            post({
                let latest = latest.clone();
                let root_entry = root_entry.clone();
                let reference_at = snapshot.times().reference_at;
                move || {
                    let latest = latest.clone();
                    let root_entry = root_entry.clone();
                    let branch = branch.clone();
                    async move {
                        Json(crate::api::DirectoryPage {
                            watermark: Revision(latest.load(Ordering::SeqCst)),
                            reference_at,
                            directory: root_entry,
                            children: vec![branch],
                            next: None,
                            previous: None,
                        })
                    }
                }
            }),
        )
        .route(
            "/v1/query",
            post({
                let latest = latest.clone();
                move || {
                    let latest = latest.clone();
                    let root_entry = root_entry.clone();
                    async move {
                        Json(crate::api::QueryResult {
                            watermark: Revision(latest.load(Ordering::SeqCst)),
                            entries: vec![root_entry],
                            next: None,
                        })
                    }
                }
            }),
        )
        .route("/v1/refresh", post(|| async { Json(RefreshReply::Fresh) }))
        .route(
            "/v1/stream",
            get(
                move |Query(params): Query<BTreeMap<String, String>>, ws: WebSocketUpgrade| {
                    let starts = starts.clone();
                    let acks = acks.clone();
                    let latest = latest.clone();
                    let mut begin_gate = begin_gate.clone();
                    let mut gap_gate = gap_gate.clone();
                    let c2 = c2.clone();
                    let c3 = c3.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let after: u64 = params["after"].parse().unwrap();
                            starts.send(after).unwrap();
                            socket
                                .send(Message::Text(
                                    serde_json::to_string(&StreamEvent::Ready {
                                        watermark: Revision(after),
                                    })
                                    .unwrap()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            match after {
                                1 => {
                                    begin_gate.wait_for(|value| *value).await.unwrap();
                                    latest.store(3, Ordering::SeqCst);
                                    socket.send(Message::Text(c2.into())).await.unwrap();
                                    if let Some(Ok(Message::Text(ack))) = socket.recv().await {
                                        acks.send(ack.to_string()).unwrap();
                                    }
                                    let _ = socket.send(Message::Close(None)).await;
                                }
                                2 => {
                                    socket.send(Message::Text(c3.into())).await.unwrap();
                                    if let Some(Ok(Message::Text(ack))) = socket.recv().await {
                                        acks.send(ack.to_string()).unwrap();
                                    }
                                    gap_gate.wait_for(|value| *value).await.unwrap();
                                    latest.store(4, Ordering::SeqCst);
                                    let _ = socket
                                        .send(Message::Text(
                                            serde_json::to_string(&StreamEvent::Resnapshot {
                                                watermark: Revision(4),
                                                reason: crate::api::Gap::ReplayLimit,
                                            })
                                            .unwrap()
                                            .into(),
                                        ))
                                        .await;
                                }
                                3 => {
                                    gap_gate.wait_for(|value| *value).await.unwrap();
                                    latest.store(4, Ordering::SeqCst);
                                    socket
                                        .send(Message::Text(
                                            serde_json::to_string(&StreamEvent::Resnapshot {
                                                watermark: Revision(4),
                                                reason: crate::api::Gap::ReplayLimit,
                                            })
                                            .unwrap()
                                            .into(),
                                        ))
                                        .await
                                        .unwrap();
                                }
                                _ => std::future::pending::<()>().await,
                            }
                        })
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let request = crate::api::DirectoryRequest {
        root: root.clone(),
        directory: None,
        after: None,
        before: None,
        limit: 256,
        watermark: None,
    };
    let mut feed = crate::tui::paged_live::PagedFeed::start(
        Client::new(&endpoint, None, None).unwrap(),
        request.clone(),
        Duration::from_millis(16),
    )
    .unwrap();
    let _feed_terminal = feed.drive_test_terminal();
    let first = time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if let Some(frame) = view
                .frame
                .filter(|frame| frame.page.watermark == Revision(1))
            {
                break frame;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        time::timeout(WAIT, starts_seen.recv()).await.unwrap(),
        Some(1)
    );
    let mut app = MapApp::shared(
        Arc::new(first.snapshot.clone()),
        Options::default(),
        renderer(),
    );
    app.select(TileId::Entry(selected));
    let area = Rect::new(0, 0, 80, 24);
    app.event(key(KeyCode::Char('+'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    app.event(key(KeyCode::Char('?'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    let viewport = app.state().viewport();
    begin.send(true).unwrap();
    assert_eq!(
        time::timeout(WAIT, acks_seen.recv())
            .await
            .unwrap()
            .unwrap(),
        "{\"ack\":2}"
    );
    assert_eq!(
        time::timeout(WAIT, starts_seen.recv()).await.unwrap(),
        Some(2),
        "reconnect must resume from applied revision 2"
    );
    assert_eq!(
        time::timeout(WAIT, acks_seen.recv())
            .await
            .unwrap()
            .unwrap(),
        "{\"ack\":3}"
    );
    let view3 = time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view.observed == Some(Revision(3)) {
                break view;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(view3.observed, Some(Revision(3)));
    let mut navigation = request;
    navigation.directory = Some(first.snapshot.root().id);
    feed.navigate(navigation.clone());
    time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view.frame.as_ref().is_some_and(|frame| {
                frame.request == navigation && frame.page.watermark == Revision(3)
            }) {
                break;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    gap.send(true).unwrap();
    let unresolved = time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if view
                .identity_changes
                .iter()
                .any(|change| change.id == selected && change.unresolved)
            {
                break view;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(unresolved.transition_revision, Some(Revision(3)));
    assert_ne!(
        unresolved.frame.as_ref().unwrap().page.watermark,
        Revision(4)
    );
    assert!(app.help.is_open());
    assert_eq!(app.state().viewport(), viewport);
    app.state.clear_selection();
    feed.acknowledge_identities(Revision(3), unresolved.transition_epoch);
    let fresh = time::timeout(WAIT, async {
        loop {
            let view = feed.view.borrow_and_update().clone();
            if let Some(frame) = view
                .frame
                .filter(|frame| frame.page.watermark == Revision(4))
            {
                break frame;
            }
            feed.view.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    app.replace_snapshot(Arc::new(fresh.snapshot.clone()));
    assert_ne!(app.state().selection(), Some(TileId::Entry(selected)));
    server.abort();
}

#[tokio::test]
async fn replay_limit_reloads_committed_snapshot_without_acking_a_gap() {
    let (_temp, root, _, snapshot) = indexed_tree();
    let first = response(&snapshot, 1);
    let latest = response(&snapshot, 2050);
    let (observations, mut seen) = mpsc::unbounded_channel();
    let routes = Router::new()
        .route("/v1/snapshot", post({
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            move || async move {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Json(if n == 0 { first } else { latest })
            }
        }))
        .route("/v1/refresh", post(|| async { Json(RefreshReply::Fresh) }))
        .route("/v1/stream", get(move |Query(params): Query<BTreeMap<String, String>>, ws: WebSocketUpgrade| async move {
            ws.on_upgrade(move |mut socket| async move {
                let after: u64 = params["after"].parse().unwrap();
                observations.send(after).unwrap();
                let event = if after == 1 {
                    StreamEvent::Resnapshot { watermark: Revision(2050), reason: crate::api::Gap::ReplayLimit }
                } else {
                    StreamEvent::Ready { watermark: Revision(after) }
                };
                socket.send(Message::Text(serde_json::to_string(&event).unwrap().into())).await.unwrap();
                std::future::pending::<()>().await;
            })
        }));
    let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, routes).await.unwrap() });
    let mut feed = LiveFeed::start(
        Client::new(&endpoint, None, None).unwrap(),
        root.clone(),
        root,
        Duration::from_millis(16),
    )
    .unwrap();
    let latest = until(&mut feed, |view| view.revision == Some(Revision(2050))).await;
    assert_eq!(*latest.snapshot.unwrap(), snapshot);
    assert_eq!(time::timeout(WAIT, seen.recv()).await.unwrap(), Some(1));
    assert_eq!(time::timeout(WAIT, seen.recv()).await.unwrap(), Some(2050));
    server.abort();
}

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
async fn real_api_applies_commits_and_replays_after_restart() {
    let (_temp, root, db, _) = indexed_tree();
    let api = Api::new(db.clone(), Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..ListenerConfig::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let address = bound
        .addresses()
        .iter()
        .copied()
        .find(|address| address.is_ipv4())
        .unwrap();
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        bound
            .serve(async {
                let _ = shutdown.await;
            })
            .await
            .unwrap();
    });
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let mut feed = LiveFeed::start(
        client.clone(),
        root.clone(),
        root.clone(),
        Duration::from_millis(16),
    )
    .unwrap();
    until(&mut feed, |view| view.revision == Some(Revision(1))).await;
    fs::write(root.join("branch/file"), b"abcdef").unwrap();
    let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    let commits = db.commit(&[update]).unwrap();
    api.publish(&commits.into_iter().collect::<Vec<_>>())
        .unwrap();
    let view = until(&mut feed, |view| view.revision == Some(Revision(2))).await;
    let http = client
        .snapshot(&root)
        .await
        .unwrap()
        .snapshot
        .unwrap()
        .into_snapshot()
        .unwrap();
    let cached = view.snapshot.unwrap();
    assert_eq!(*cached, http);
    stop.send(()).unwrap();
    server.await.unwrap();
    let stale = until(&mut feed, |view| {
        view.status(view.revision).contains("Disconnected")
    })
    .await;
    assert_eq!(stale.revision, Some(Revision(2)));
    assert!(Arc::ptr_eq(stale.snapshot.as_ref().unwrap(), &cached));
    for size in [8, 13] {
        fs::write(root.join("branch/file"), vec![0; size]).unwrap();
        let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        db.commit(&[update]).unwrap();
    }
    let restarted = Api::new(db, Arc::new(Fresh(vec![root.clone()]))).unwrap();
    let rebound = ListenerConfig {
        port: address.port(),
        ..ListenerConfig::default()
    }
    .bind(restarted)
    .await
    .unwrap();
    let server = tokio::spawn(async move { rebound.serve(std::future::pending()).await.unwrap() });
    let recovered = until(&mut feed, |view| view.revision == Some(Revision(4))).await;
    let http = client
        .snapshot(&root)
        .await
        .unwrap()
        .snapshot
        .unwrap()
        .into_snapshot()
        .unwrap();
    assert_eq!(*recovered.snapshot.unwrap(), http);
    server.abort();
}

#[tokio::test]
async fn snapshot_limit_is_delivered_to_the_terminal_host() {
    use axum::http::StatusCode;

    let routes = Router::new().route(
        "/v1/snapshot",
        post(|| async {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "code": "index_limit",
                    "message": "snapshot exceeds the index read limit"
                })),
            )
        }),
    );
    let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, routes).await.unwrap() });
    let root = tempfile::tempdir().unwrap().path().to_owned();
    let mut feed = LiveFeed::start(
        Client::new(&endpoint, None, None).unwrap(),
        root.clone(),
        root,
        Duration::from_millis(16),
    )
    .unwrap();

    let result = until(&mut feed, |view| view.snapshot_limit).await;
    assert!(result.snapshot.is_none());
    assert!(feed.view.has_changed().is_ok());
    drop(feed);
    server.abort();
}
