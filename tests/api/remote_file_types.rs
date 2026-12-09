use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use ratatui::layout::Rect;
use zdirstat::{
    api::{TypeMembers, TypeMembersRequest, TypeSummaryRequest},
    cleanup::{FilesystemMark, IndexedMarks},
    file_type::{
        FileTypeIndex, IndexedCaptureRequest, IndexedCaptureScope, RankedTypeOutcome,
        RankedTypeRequest, RankedTypeWorker, RemoteTypeError, SuffixRules, TypeSort,
    },
    index::selection::SelectionMark,
    snapshot::{ByteMetric, Coverage},
    tui::{
        input::Action,
        types::{RankedTypeNavigation, RankedTypePage, TypeIntent, TypePanel},
    },
};

use super::*;

fn mark(panel: &mut TypePanel, text: &str) {
    let area = Rect::new(0, 0, 40, 10);
    panel.action(Action::Filter, false, area);
    assert!(panel.paste(text));
    panel.action(Action::Activate, false, area);
    panel.action(Action::ToggleMark, false, area);
    panel.action(Action::ClearQuery, false, area);
}

async fn fixture_routes(routes: Router) -> (Client, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let client = Client::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        None,
        None,
    )
    .unwrap();
    let serve = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    (client, serve)
}

#[tokio::test]
async fn indexed_capture_unions_pinned_paths_with_all_ranked_type_member_pages() {
    use zdirstat::index::type_stage::{TypeRankSort, TypeRankSpec};

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("tree");
    let browse_path = root.join("browse");
    fs::create_dir_all(&browse_path).unwrap();
    for number in 0..260 {
        fs::write(browse_path.join(format!("item-{number:04}.txt")), b"T").unwrap();
    }
    let bin = browse_path.join("item.bin");
    fs::write(&bin, b"B").unwrap();
    let original = browse_path.join("item-0000.txt");
    let alias = root.join("outside-alias.bin");
    fs::hard_link(&original, &alias).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let publish = || {
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap().unwrap();
    };
    publish();
    let read = index.read().unwrap();
    let entry = |path: &Path| read.by_path(&root, path).unwrap().unwrap().entry;
    let source = entry(&root);
    let browse = entry(&browse_path);
    let watermark = read.watermark();
    let marked_file = entry(&original);
    let path_marks = [
        FilesystemMark::from_indexed(
            &source,
            &marked_file,
            vec!["Cache candidate".into(), "Marked file type (.txt)".into()],
        )
        .unwrap(),
        FilesystemMark::from_indexed(&source, &entry(&alias), vec!["Marked from tree".into()])
            .unwrap(),
    ];
    drop(read);
    let scope = IndexedCaptureScope::new(&source, &browse, watermark).unwrap();
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut worker = RankedTypeWorker::start(client.clone()).unwrap();
    let storage = tempfile::tempdir().unwrap();
    let capture = |filesystem, types| IndexedCaptureRequest {
        directory: storage.path().to_owned(),
        scope: scope.clone(),
        filesystem,
        types,
    };

    let generation = worker.request_indexed_capture(capture(path_marks.to_vec(), None));
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, generation);
    let RankedTypeOutcome::IndexedCapture(Ok(paths)) = event.outcome else {
        panic!("expected path-only capture without a Types lease")
    };
    assert_eq!(paths.marks.len(), 2);
    assert_eq!(paths.marks.reasons(&alias).unwrap(), ["Marked from tree"]);
    drop(paths);

    let generation = worker.request_window(RankedTypeRequest {
        source: source.clone(),
        browse: browse.clone(),
        watermark,
        spec: TypeRankSpec {
            metric: ByteMetric::Apparent,
            sort: TypeRankSort::Type,
            search: String::new(),
            after: None,
            before: None,
            last: false,
            limit: 256,
        },
    });
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, generation);
    let RankedTypeOutcome::Window(Ok(window)) = event.outcome else {
        panic!("expected ranked Types")
    };
    let mut panel = TypePanel::new(window.index, ByteMetric::Apparent);
    let area = Rect::new(0, 0, 60, 20);
    panel.action(Action::ToggleMark, false, area);
    panel.action(Action::Move(zdirstat::tui::Direction::Down), false, area);
    panel.action(Action::ToggleMark, false, area);
    let frozen = || panel.freeze_ranked_marks().unwrap();
    let generation = worker.request_indexed_capture(capture(path_marks.to_vec(), frozen()));
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, generation);
    let RankedTypeOutcome::IndexedCapture(Ok(captured)) = event.outcome else {
        panic!("expected completed mixed union")
    };
    assert!(captured.scope.matches(&source, &browse, watermark));
    assert_eq!(captured.marks.watermark(), watermark);
    assert_eq!(captured.marks.len(), 262);
    let rows = captured.marks.page(0, 512).unwrap();
    assert_eq!(rows.iter().filter(|row| row.path == original).count(), 1);
    assert!(
        rows.iter()
            .any(|row| row.path == alias && row.object == marked_file.object)
    );
    assert_eq!(
        captured.marks.reasons(&original).unwrap(),
        ["Cache candidate", "Marked file type (.txt)"]
    );
    assert_eq!(
        captured
            .marks
            .reasons(&browse_path.join("item-0259.txt"))
            .unwrap(),
        ["Marked file type (.txt)"]
    );
    assert_eq!(
        captured.marks.reasons(&bin).unwrap(),
        ["Marked file type (.bin)"]
    );
    assert_eq!(
        captured.marks.reasons(&alias).unwrap(),
        ["Marked from tree"]
    );
    // Carry the actual captured union through the indexed review worker and
    // render the page: both independent reasons must survive the handoff.
    use zdirstat::tui::cleanup_review::{
        MixedDockerInput, MixedReviewWorker, MixedWorkerReply, UnstagedMixedWorkerConfig,
    };
    let review_worker = MixedReviewWorker::start_from_marks(UnstagedMixedWorkerConfig {
        directory: storage.path().to_owned(),
        client: client.clone(),
        marks: captured.marks,
        root_identity: source.object,
        local_root: None,
        docker: MixedDockerInput::Owned(Vec::new()),
        expected_docker: 0,
        engine: zdirstat::docker::DockerEngine::default(),
        refresh: Box::new(|_| Ok(())),
        reason: Box::new(|_| "fallback".into()),
    })
    .unwrap();
    let next_reply = || async {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(reply) = review_worker.try_reply().unwrap() {
                    break reply;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    };
    let MixedWorkerReply::Ready(mut review) = next_reply().await else {
        panic!("expected review")
    };
    review_worker.submit(review.initial_request()).unwrap();
    let MixedWorkerReply::Page(page) = next_reply().await else {
        panic!("expected review page")
    };
    review.set_page(page).unwrap();
    let area = Rect::new(0, 0, 240, 200);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    review.draw(
        area,
        &mut buffer,
        ratatui::style::Style::default(),
        zdirstat::tui::Glyphs::Utf8,
    );
    let rendered: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
    assert!(rendered.contains("Cache candidate; Marked file type (.txt)"));
    review_worker.cancel();
    assert!(matches!(
        next_reply().await,
        MixedWorkerReply::Closed { error: None }
    ));
    drop(review_worker);

    let invalid_reasons =
        FilesystemMark::from_indexed(&source, &marked_file, vec![String::new()]).unwrap();
    worker.request_indexed_capture(capture(
        vec![path_marks[1].clone(), invalid_reasons],
        frozen(),
    ));
    assert!(matches!(
        ranked_worker_result(&worker).await.outcome,
        RankedTypeOutcome::IndexedCapture(Err(RemoteTypeError::ReviewStorage(_)))
    ));
    assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);

    let mut wrong_root_identity = source.clone();
    wrong_root_identity.object.as_mut().unwrap().file ^= 1;
    let wrong_mark =
        FilesystemMark::from_indexed(&wrong_root_identity, &marked_file, Vec::new()).unwrap();
    worker.request_indexed_capture(capture(vec![path_marks[1].clone(), wrong_mark], frozen()));
    assert!(matches!(
        ranked_worker_result(&worker).await.outcome,
        RankedTypeOutcome::IndexedCapture(Err(RemoteTypeError::IncompleteScope))
    ));
    let mut different_root = source.clone();
    different_root.path = source.path.parent().unwrap().to_owned();
    let wrong_path =
        FilesystemMark::from_indexed(&different_root, &marked_file, Vec::new()).unwrap();
    worker.request_indexed_capture(capture(vec![path_marks[1].clone(), wrong_path], None));
    assert!(matches!(
        ranked_worker_result(&worker).await.outcome,
        RankedTypeOutcome::IndexedCapture(Err(RemoteTypeError::IncompleteScope))
    ));
    let different_browse = IndexedCaptureScope::new(&source, &source, watermark).unwrap();
    worker.request_indexed_capture(IndexedCaptureRequest {
        scope: different_browse,
        ..capture(path_marks.to_vec(), frozen())
    });
    assert!(matches!(
        ranked_worker_result(&worker).await.outcome,
        RankedTypeOutcome::IndexedCapture(Err(RemoteTypeError::IncompleteScope))
    ));

    fs::write(browse_path.join("later.txt"), b"new").unwrap();
    publish();
    worker.request_indexed_capture(capture(path_marks.to_vec(), frozen()));
    assert!(matches!(
        ranked_worker_result(&worker).await.outcome,
        RankedTypeOutcome::IndexedCapture(Err(RemoteTypeError::Changed))
    ));
    assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);
    let generation = worker.close();
    assert_eq!(ranked_worker_result(&worker).await.generation, generation);
    server.abort();
}

#[tokio::test]
async fn cancelling_capture_drops_the_private_union_while_final_scope_check_is_stalled() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zdirstat::api::QueryResult;

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("tree");
    fs::create_dir(&root).unwrap();
    let child = root.join("mark");
    fs::write(&child, b"marked").unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap().unwrap();
    let read = index.read().unwrap();
    let pinned_root = read.by_path(&root, &root).unwrap().unwrap();
    let child = read.by_path(&root, &child).unwrap().unwrap().entry;
    let watermark = read.watermark();
    let scope =
        IndexedCaptureScope::new(&pinned_root.entry, &pinned_root.entry, watermark).unwrap();
    let filesystem = vec![
        FilesystemMark::from_indexed(scope.source(), &child, vec!["Manual flag".into()]).unwrap(),
    ];
    let final_check = Arc::new(tokio::sync::Notify::new());
    let checks = AtomicUsize::new(0);
    let router = Router::new().route(
        "/v1/query",
        post({
            let checks = Arc::new(checks);
            let final_check = final_check.clone();
            move |Json(request): Json<QueryRequest>| {
                let checks = checks.clone();
                let final_check = final_check.clone();
                let root = pinned_root.clone();
                async move {
                    assert_eq!(request.watermark, Some(watermark));
                    match checks.fetch_add(1, Ordering::Relaxed) {
                        1 => {
                            final_check.notify_one();
                            std::future::pending().await
                        }
                        3 => (
                            StatusCode::CONFLICT,
                            Json(serde_json::json!({
                                "code": "watermark_changed", "message": "changed"
                            })),
                        )
                            .into_response(),
                        _ => Json(QueryResult {
                            watermark,
                            entries: vec![root],
                            next: None,
                        })
                        .into_response(),
                    }
                }
            }
        }),
    );
    let (client, server) = fixture_routes(router).await;
    let mut worker = RankedTypeWorker::start(client).unwrap();
    let storage = tempfile::tempdir().unwrap();
    let request = || IndexedCaptureRequest {
        directory: storage.path().to_owned(),
        scope: scope.clone(),
        filesystem: filesystem.clone(),
        types: None,
    };
    let generation = worker.request_indexed_capture(request());
    tokio::time::timeout(WAIT, final_check.notified())
        .await
        .unwrap();
    assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 1);
    assert!(worker.try_result().is_none());
    assert!(!worker.cancel_indexed_capture(generation.wrapping_add(1)));
    assert!(worker.cancel_indexed_capture(generation));
    tokio::time::timeout(WAIT, async {
        while fs::read_dir(storage.path()).unwrap().count() != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cancelled capture removes its private union");
    assert!(worker.try_result().is_none());
    let next = worker.request_indexed_capture(request());
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, next);
    assert!(matches!(
        event.outcome,
        RankedTypeOutcome::IndexedCapture(Err(RemoteTypeError::Changed))
    ));
    assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);
    let next = worker.request_indexed_capture(request());
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, next);
    assert!(matches!(
        event.outcome,
        RankedTypeOutcome::IndexedCapture(Ok(_))
    ));
    server.abort();
}

#[tokio::test]
async fn remote_types_freeze_full_cohorts_and_refuse_partial_resolution() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("tree");
    let browse_path = root.join("branch");
    let nested = browse_path.join("nested");
    let empty = root.join("empty");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(&empty).unwrap();
    for i in 0..260 {
        fs::write(nested.join(format!("item-{i:04}.TXT")), b"demo").unwrap();
    }
    // Over 256 distinct keys force the summaries to page independently of members.
    for i in 0..256 {
        fs::write(browse_path.join(format!("data.example{i:04}")), b"x").unwrap();
    }
    let alias_path = browse_path.join("alias.bin");
    let original_path = nested.join("item-0000.TXT");
    fs::hard_link(&original_path, &alias_path).unwrap();
    fs::write(root.join("outside.txt"), b"outside").unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let commit = || {
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap().unwrap();
    };
    commit();
    let read = index.read().unwrap();
    let snapshot = read.snapshot(&root).unwrap().unwrap();
    let source = snapshot.root();
    let browse = read.by_path(&root, &browse_path).unwrap().unwrap().entry;
    let empty = read.by_path(&root, &empty).unwrap().unwrap().entry;
    let watermark = read.watermark();
    drop(read);
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));

    let empty = FileTypeIndex::fetch_remote(&client, source, &empty, watermark)
        .await
        .unwrap();
    assert!(empty.rows(ByteMetric::Apparent, TypeSort::Size).is_empty());
    assert!(
        TypePanel::new(empty, ByteMetric::Apparent)
            .freeze_remote_review()
            .unwrap()
            .is_none()
    );

    let remote = FileTypeIndex::fetch_remote(&client, source, &browse, watermark)
        .await
        .unwrap();
    let local =
        FileTypeIndex::from_snapshot(&snapshot, browse.id, Some(watermark), SuffixRules).unwrap();
    let rows = |index: &FileTypeIndex| {
        index
            .rows(ByteMetric::Allocated, TypeSort::Type)
            .into_iter()
            .map(|row| (row.key.clone(), row.files, row.sizes))
            .collect::<Vec<_>>()
    };
    assert_eq!(rows(&remote), rows(&local));
    assert_eq!(rows(&remote).len(), 258);
    let mut pane = TypePanel::new(remote, ByteMetric::Apparent);
    mark(&mut pane, ".txt");
    mark(&mut pane, ".bin");
    assert!(pane.review_selection([source.id]).is_none());
    let frozen = pane.freeze_remote_review().unwrap().unwrap();
    mark(&mut pane, ".bin");
    let members = frozen.resolve(&client).await.unwrap();
    assert_eq!(members.len(), 261);
    let member = |path: &Path| {
        members
            .iter()
            .find(|member| member.indexed.entry.path == path)
            .expect("member path")
    };
    assert_eq!(
        member(&alias_path).indexed.entry.object,
        member(&original_path).indexed.entry.object
    );
    assert_ne!(
        member(&alias_path).indexed.entry.id,
        member(&original_path).indexed.entry.id
    );
    let ancestry: Vec<_> = member(&original_path)
        .ancestry
        .iter()
        .map(|item| &item.entry.path)
        .collect();
    assert_eq!(ancestry, [&original_path, &nested, &browse_path]);
    assert!(
        members
            .iter()
            .all(|member| member.indexed.entry.path.starts_with(&browse_path))
    );
    let storage = tempfile::tempdir().unwrap();
    let outside_path = root.join("outside.txt");
    let path_marks = [
        member(&original_path).indexed.entry.clone(),
        snapshot
            .entries()
            .find(|entry| entry.path == outside_path)
            .unwrap()
            .clone(),
    ]
    .map(|entry| SelectionMark {
        path: entry.path,
        object: entry.object,
        kind: entry.kind,
        created: entry.created_at,
    });
    let mut marks = IndexedMarks::new(storage.path(), &root, watermark).unwrap();
    marks.append(&root, watermark, &path_marks).unwrap();
    let marks = frozen
        .resolve_into_indexed_marks(&client, marks)
        .await
        .unwrap();
    assert_eq!(marks.len(), 262);
    let stored = marks.page(0, 512).unwrap();
    assert_eq!(
        stored
            .iter()
            .filter(|row| row.path == original_path)
            .count(),
        1
    );
    assert!(stored.iter().any(|row| row.path == alias_path));
    assert!(stored.iter().any(|row| row.path == outside_path));
    drop(marks);
    assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);

    let wrong_revision =
        IndexedMarks::new(storage.path(), &root, Revision(watermark.0 + 1)).unwrap();
    assert!(matches!(
        frozen
            .resolve_into_indexed_marks(&client, wrong_revision)
            .await,
        Err(RemoteTypeError::ReviewStorage(_))
    ));
    assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);

    let upstream = client.clone();
    let mut partial_browse = browse.clone();
    partial_browse.coverage = Coverage::Partial;
    let (incomplete, incomplete_server) = fixture_routes(Router::new().route(
        "/v1/type-summary",
        post(move |Json(request): Json<TypeSummaryRequest>| {
            let upstream = upstream.clone();
            async move {
                let mut page = upstream.type_summary(&request).await.unwrap();
                page.directory.entry.coverage = Coverage::Partial;
                Json(page)
            }
        }),
    ))
    .await;
    let view = FileTypeIndex::fetch_remote(&incomplete, source, &partial_browse, watermark)
        .await
        .unwrap();
    assert_eq!(view.coverage(), Coverage::Partial);
    let mut pane = TypePanel::new(view, ByteMetric::Apparent);
    mark(&mut pane, ".bin");
    assert!(matches!(
        pane.freeze_remote_review(),
        Err(RemoteTypeError::IncompleteScope)
    ));
    incomplete_server.abort();

    let upstream = client.clone();
    let (short, short_server) = fixture_routes(Router::new().route(
        "/v1/type-summary",
        post(move |Json(request): Json<TypeSummaryRequest>| {
            let upstream = upstream.clone();
            async move {
                let mut page = upstream.type_summary(&request).await.unwrap();
                assert!(page.next.take().is_some());
                Json(page)
            }
        }),
    ))
    .await;
    assert!(matches!(
        FileTypeIndex::fetch_remote(&short, source, &browse, watermark).await,
        Err(RemoteTypeError::Inconsistent)
    ));
    short_server.abort();

    for changed in [false, true] {
        let upstream = client.clone();
        let routes = Router::new().route(
            "/v1/type-members",
            post(move |Json(request): Json<TypeMembersRequest>| {
                let upstream = upstream.clone();
                async move {
                    if request.after.is_none() {
                        let page = upstream.type_members(&request).await.unwrap();
                        assert_eq!(page.entries.len(), 256);
                        assert!(page.next.is_some());
                        Json(page).into_response()
                    } else if changed {
                        (
                            StatusCode::CONFLICT,
                            Json(serde_json::json!({
                                "code": "watermark_changed", "message": "changed"
                            })),
                        )
                            .into_response()
                    } else {
                        Json(TypeMembers {
                            watermark,
                            entries: Vec::new(),
                            next: None,
                        })
                        .into_response()
                    }
                }
            }),
        );
        let (faulty, faulty_server) = fixture_routes(routes).await;
        let error = frozen.resolve(&faulty).await.unwrap_err();
        assert!(if changed {
            matches!(error, RemoteTypeError::Changed)
        } else {
            matches!(error, RemoteTypeError::Inconsistent)
        });
        let marks = IndexedMarks::new(storage.path(), &root, watermark).unwrap();
        let outcome = frozen.resolve_into_indexed_marks(&faulty, marks).await;
        assert!(if changed {
            matches!(outcome, Err(RemoteTypeError::Changed))
        } else {
            matches!(outcome, Err(RemoteTypeError::Inconsistent))
        });
        assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);
        faulty_server.abort();
    }

    let upstream = client.clone();
    let second_page = Arc::new(tokio::sync::Notify::new());
    let routes = Router::new().route(
        "/v1/type-members",
        post({
            let second_page = second_page.clone();
            move |Json(request): Json<TypeMembersRequest>| {
                let upstream = upstream.clone();
                let second_page = second_page.clone();
                async move {
                    if request.after.is_none() {
                        return Json(upstream.type_members(&request).await.unwrap());
                    }
                    second_page.notify_one();
                    std::future::pending().await
                }
            }
        }),
    );
    let (stalled, stalled_server) = fixture_routes(routes).await;
    let marks = IndexedMarks::new(storage.path(), &root, watermark).unwrap();
    let mut review = Box::pin(frozen.resolve_into_indexed_marks(&stalled, marks));
    tokio::select! {
        _ = &mut review => panic!("the final type member page was never sent"),
        result = tokio::time::timeout(WAIT, second_page.notified()) => result.unwrap(),
    }
    assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 1);
    drop(review);
    assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);
    stalled_server.abort();

    fs::write(nested.join("arrived-later.txt"), b"new").unwrap();
    commit();
    assert!(matches!(
        frozen.resolve(&client).await,
        Err(RemoteTypeError::Changed)
    ));
    assert!(matches!(
        FileTypeIndex::fetch_remote(&client, source, &browse, watermark).await,
        Err(RemoteTypeError::Changed)
    ));
    server.abort();
}

#[tokio::test]
async fn remote_type_budget_accepts_exact_fill_and_refuses_a_fifth_request() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("tree");
    fs::create_dir(&root).unwrap();
    for number in 0..1024 {
        fs::write(root.join(format!("file.type{number:04}")), b"x").unwrap();
    }
    let index = Index::open(temp.path().join("budget.sqlite")).unwrap();
    let scan = || {
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap().unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        (root_entry, read.watermark())
    };
    let (source, watermark) = scan();
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let upstream = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let requests = Arc::new(AtomicUsize::new(0));
    let (client, proxy) = fixture_routes(Router::new().route(
        "/v1/type-summary",
        post({
            let requests = requests.clone();
            let upstream = upstream.clone();
            move |Json(request): Json<TypeSummaryRequest>| {
                requests.fetch_add(1, Ordering::Relaxed);
                let upstream = upstream.clone();
                async move {
                    assert_eq!(request.limit, 256);
                    Json(upstream.type_summary(&request).await.unwrap())
                }
            }
        }),
    ))
    .await;

    let view = FileTypeIndex::fetch_remote(&client, &source, &source, watermark)
        .await
        .unwrap();
    assert_eq!(view.rows(ByteMetric::Apparent, TypeSort::Count).len(), 1024);
    assert_eq!(requests.swap(0, Ordering::Relaxed), 4);
    let mut panel = TypePanel::new(view, ByteMetric::Apparent);
    mark(&mut panel, ".type0000");
    let frozen = panel.freeze_remote_review().unwrap().unwrap();
    assert_eq!(frozen.resolve(&upstream).await.unwrap().len(), 1);

    fs::write(root.join("file.type1024"), b"y").unwrap();
    let (source, newer) = scan();
    let error = FileTypeIndex::fetch_remote(&client, &source, &source, newer)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RemoteTypeError::CohortLimit { limit: 1024 }
    ));
    assert_eq!(requests.load(Ordering::Relaxed), 4);
    assert!(matches!(
        frozen.resolve(&upstream).await,
        Err(RemoteTypeError::Changed)
    ));
    proxy.abort();
    server.abort();
}

#[tokio::test]
async fn ranked_types_page_exhaustive_scope_and_keep_off_window_marks() {
    use zdirstat::{
        file_type::{
            RankedTypeOutcome, RankedTypeRequest, RankedTypeSession, RankedTypeWorker, TypeKey,
        },
        index::type_stage::{TypeRankSort, TypeRankSpec},
    };

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("tree");
    fs::create_dir(&root).unwrap();
    for number in 0..1101 {
        fs::write(root.join(format!("file.type{number:04}")), b"x").unwrap();
    }
    let pdf = root.join("manual.PDF");
    fs::write(&pdf, vec![0; 4096]).unwrap();
    let index = Index::open(temp.path().join("ranked.sqlite")).unwrap();
    let scan = || {
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap().unwrap();
        let read = index.read().unwrap();
        (
            read.by_path(&root, &root).unwrap().unwrap().entry,
            read.watermark(),
        )
    };
    let (source, watermark) = scan();
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut session = RankedTypeSession::open(&client, &source, &source, watermark)
        .await
        .unwrap();
    assert_eq!(session.summary().files, 1102);
    let base = TypeRankSpec {
        metric: ByteMetric::Apparent,
        sort: TypeRankSort::Type,
        search: String::new(),
        after: None,
        before: None,
        last: false,
        limit: 128,
    };
    let keys = |index: &FileTypeIndex| {
        index
            .rows(ByteMetric::Apparent, TypeSort::Type)
            .iter()
            .map(|row| row.key.clone())
            .collect::<Vec<_>>()
    };

    let first = session.rank(&client, base.clone()).await.unwrap();
    assert_eq!(keys(&first.index).len(), 128);
    assert!(first.previous.is_none());
    let first_keys = keys(&first.index);
    let second = session
        .rank(
            &client,
            TypeRankSpec {
                after: first.next,
                ..base.clone()
            },
        )
        .await
        .unwrap();
    assert!(first_keys.last() < keys(&second.index).first());
    let previous = session
        .rank(
            &client,
            TypeRankSpec {
                before: second.previous,
                ..base.clone()
            },
        )
        .await
        .unwrap();
    assert_eq!(keys(&previous.index), first_keys);

    let expected = TypeKey::Extension("type0000".into());
    let mut panel = TypePanel::new(first.index, ByteMetric::Apparent);
    let visible = Rect::new(0, 0, 40, 10);
    let oversized = Rect::new(0, 0, 40, 140);
    let navigation =
        |page, preferred| TypeIntent::RankedWindow(RankedTypeNavigation { page, preferred });
    assert_eq!(
        panel.action(Action::PageUp, false, visible),
        navigation(RankedTypePage::Previous, None)
    );
    assert_eq!(
        panel.action(Action::PageDown, false, oversized),
        navigation(RankedTypePage::Next, None)
    );
    assert_eq!(
        panel.action(Action::First, false, visible),
        navigation(RankedTypePage::First, None)
    );
    assert_eq!(
        panel.action(Action::Last, false, visible),
        navigation(RankedTypePage::Last, None)
    );
    assert!(matches!(
        panel.action(Action::PageDown, false, visible),
        TypeIntent::HighlightType(_)
    ));
    let selected = panel.selected().cloned();
    assert_eq!(
        panel.action(Action::SortPane, false, visible),
        navigation(RankedTypePage::First, selected.clone())
    );
    panel.replace_ranked_index(
        previous.index,
        ByteMetric::Apparent,
        &RankedTypeNavigation {
            page: RankedTypePage::First,
            preferred: selected.clone(),
        },
    );
    assert_eq!(panel.selected(), selected.as_ref());
    panel.action(Action::Filter, false, visible);
    assert!(panel.paste(".type0000"));
    assert_eq!(
        panel.action(Action::Activate, false, visible),
        navigation(RankedTypePage::First, selected.clone())
    );
    assert_eq!(
        panel.action(Action::ClearQuery, false, visible),
        navigation(RankedTypePage::First, selected)
    );
    mark(&mut panel, ".type0000");
    let last = session
        .rank(
            &client,
            TypeRankSpec {
                last: true,
                ..base.clone()
            },
        )
        .await
        .unwrap();
    assert!(last.next.is_none());
    assert!(last.previous.is_some());
    assert!(last.index.row(&expected).is_none());
    assert!(
        last.index
            .row(&TypeKey::Extension("type1100".into()))
            .is_some()
    );
    panel.replace_index(last.index, ByteMetric::Apparent);
    assert_eq!(panel.marked_keys().collect::<Vec<_>>(), [&expected]);
    mark(&mut panel, ".type1100");
    let marks = panel.freeze_ranked_marks().unwrap().unwrap();

    // Review should represent the captured marks even after the user edits them.
    mark(&mut panel, ".type1100");
    assert!(matches!(
        panel.freeze_remote_review(),
        Err(RemoteTypeError::RankedLookupRequired)
    ));
    let found = session
        .freeze_review(&client, &marks)
        .await
        .unwrap()
        .resolve(&client)
        .await
        .unwrap();
    assert_eq!(found.len(), 2);
    let selected = found
        .iter()
        .map(|member| member.indexed.entry.path.as_path())
        .collect::<Vec<_>>();
    assert!(selected.contains(&root.join("file.type0000").as_path()));
    assert!(selected.contains(&root.join("file.type1100").as_path()));

    let mime = session
        .rank(
            &client,
            TypeRankSpec {
                search: "APPLICATION/PDF".into(),
                sort: TypeRankSort::Size,
                ..base.clone()
            },
        )
        .await
        .unwrap();
    assert_eq!(keys(&mime.index), [TypeKey::Extension("pdf".into())]);
    assert!(mime.next.is_none() && mime.previous.is_none());

    let mut worker = RankedTypeWorker::start(client.clone()).unwrap();
    let ranked_generation = worker.request_window(RankedTypeRequest {
        source: source.clone(),
        browse: source.clone(),
        watermark,
        spec: TypeRankSpec {
            last: true,
            ..base.clone()
        },
    });
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, ranked_generation);
    let RankedTypeOutcome::Window(Ok(window)) = event.outcome else {
        panic!("expected completed last window");
    };
    assert!(window.index.row(&expected).is_none());
    let review_generation = worker.request_review(panel.freeze_ranked_marks().unwrap().unwrap());
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, review_generation);
    let RankedTypeOutcome::Review(Ok(review)) = event.outcome else {
        panic!("expected exact off-window review");
    };
    assert_eq!(review.scope.revision, Some(watermark));
    assert_eq!(review.members.len(), 1);
    assert_eq!(
        review.members[0].indexed.entry.path,
        root.join("file.type0000")
    );
    let storage = tempfile::tempdir().unwrap();
    let union = IndexedMarks::new(storage.path(), &root, watermark).unwrap();
    let generation =
        worker.request_indexed_review(panel.freeze_ranked_marks().unwrap().unwrap(), union);
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, generation);
    let RankedTypeOutcome::IndexedReview(Ok(review)) = event.outcome else {
        panic!("expected complete off-window evidence in the private mark union");
    };
    assert_eq!(review.scope.revision, Some(watermark));
    assert_eq!(review.marks.len(), 1);
    assert_eq!(
        review.marks.page(0, 1).unwrap()[0].path,
        root.join("file.type0000")
    );
    drop(review);
    assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);
    let preferred = TypeKey::Extension("type1100".into());
    assert_eq!(keys(&window.index).last(), Some(&preferred));
    fs::remove_file(root.join("file.type0000")).unwrap();
    let (new_source, newer) = scan();
    let request = |search: &str| RankedTypeRequest {
        source: new_source.clone(),
        browse: new_source.clone(),
        watermark: newer,
        spec: TypeRankSpec {
            search: search.into(),
            limit: 256,
            ..base.clone()
        },
    };
    let generation = worker.request_window_preserving_focus(request(""), preferred.clone());
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, generation);
    let RankedTypeOutcome::Window(Ok(window)) = event.outcome else {
        panic!("expected the window containing the preserved selection");
    };
    assert_eq!(window.index.scope().revision, Some(newer));
    assert_eq!(keys(&window.index), std::slice::from_ref(&preferred));
    assert_eq!(
        window.previous.as_ref(),
        Some(&zdirstat::api::TypeKey::Extension("type1100".into()))
    );
    assert!(window.next.is_none());

    worker.request_window_preserving_focus(request(""), expected.clone());
    let RankedTypeOutcome::Window(Ok(window)) = ranked_worker_result(&worker).await.outcome else {
        panic!("expected the first window after the selected cohort disappeared");
    };
    assert_eq!(keys(&window.index).len(), 256);
    assert_eq!(
        keys(&window.index).first(),
        Some(&TypeKey::Extension("pdf".into()))
    );
    assert!(window.previous.is_none() && window.next.is_some());

    for (search, preferred, expected) in [
        (
            "APPLICATION/PDF",
            preferred,
            vec![TypeKey::Extension("pdf".into())],
        ),
        (
            "type0001",
            TypeKey::Extension("type0001".into()),
            vec![TypeKey::Extension("type0001".into())],
        ),
        (
            "no matching cohort",
            TypeKey::Extension("type0001".into()),
            Vec::new(),
        ),
    ] {
        worker.request_window_preserving_focus(request(search), preferred);
        let RankedTypeOutcome::Window(Ok(window)) = ranked_worker_result(&worker).await.outcome
        else {
            panic!("expected a complete window for the current search");
        };
        assert_eq!(keys(&window.index), expected);
        assert!(window.previous.is_none() && window.next.is_none());
    }

    let closed_generation = worker.close();
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, closed_generation);
    assert!(matches!(event.outcome, RankedTypeOutcome::Closed(Ok(()))));
    drop(worker);

    assert!(matches!(
        session.rank(&client, base.clone()).await,
        Err(RemoteTypeError::Changed)
    ));
    assert!(matches!(
        session.freeze_review(&client, &marks).await,
        Err(RemoteTypeError::Changed)
    ));
    session.close(&client).await.unwrap();
    let mut updated = RankedTypeSession::open(&client, &new_source, &new_source, newer)
        .await
        .unwrap();
    let current = updated.rank(&client, base).await.unwrap();
    panel.replace_index(current.index, ByteMetric::Apparent);
    assert_eq!(panel.marked_keys().collect::<Vec<_>>(), [&expected]);
    let missing = panel.freeze_ranked_marks().unwrap().unwrap();
    assert!(matches!(
        updated.freeze_review(&client, &missing).await,
        Err(RemoteTypeError::IncompleteScope)
    ));
    updated.close(&client).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn dropping_ranked_build_closes_the_started_server_session() {
    use tokio::sync::Notify;
    use zdirstat::{
        api::{TypeBuildRequest, TypeClosed, TypeSession, TypeSessionRef},
        file_type::RankedTypeSession,
        index::type_stage::TypeBuildPage,
        scan::NativeSnapshotProvider,
        snapshot::LocalSnapshotProvider,
    };

    let temp = tempfile::tempdir().unwrap();
    let source = NativeSnapshotProvider
        .open(temp.path())
        .unwrap()
        .root()
        .clone();
    let watermark = Revision(7);
    let entered = Arc::new(Notify::new());
    let closed = Arc::new(Notify::new());
    let router = Router::new()
        .route(
            "/v1/type-session/start",
            post(move || async move {
                Json(TypeSession {
                    session: "fixture".into(),
                    watermark,
                })
            }),
        )
        .route(
            "/v1/type-session/build",
            post({
                let entered = entered.clone();
                move |Json(request): Json<TypeBuildRequest>| async move {
                    assert_eq!(request.session, "fixture");
                    entered.notify_one();
                    std::future::pending::<Json<TypeBuildPage>>().await
                }
            }),
        )
        .route(
            "/v1/type-session/close",
            post({
                let closed = closed.clone();
                move |Json(request): Json<TypeSessionRef>| async move {
                    assert_eq!(request.session, "fixture");
                    closed.notify_one();
                    Json(TypeClosed {
                        closed: true,
                        watermark,
                    })
                }
            }),
        );
    let (client, server) = fixture_routes(router).await;
    let opening =
        tokio::spawn(
            async move { RankedTypeSession::open(&client, &source, &source, watermark).await },
        );
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .unwrap();
    opening.abort();
    assert!(matches!(opening.await, Err(error) if error.is_cancelled()));
    tokio::time::timeout(WAIT, closed.notified()).await.unwrap();
    server.abort();
}

async fn ranked_worker_result(
    worker: &zdirstat::file_type::RankedTypeWorker,
) -> zdirstat::file_type::RankedTypeEvent {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(event) = worker.try_result() {
                return event;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn ranked_worker_reopens_the_same_revision_after_a_session_expires() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zdirstat::{
        api::{AgeBuckets, TypeClosed, TypeRankStart, TypeRankToken, TypeSession},
        file_type::{RankedTypeOutcome, RankedTypeRequest, RankedTypeWorker},
        index::type_stage::{
            BuiltTypes, RankedTypes, TypeBuildPage, TypeRankPage, TypeRankSort, TypeRankSpec,
        },
        snapshot::Bytes,
    };

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("empty");
    fs::create_dir(&root).unwrap();
    let index = Index::open(temp.path().join("expiry.sqlite")).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap().unwrap();
    let read = index.read().unwrap();
    let watermark = read.watermark();
    let directory = read.by_path(&root, &root).unwrap().unwrap();
    let source = directory.entry.clone();
    let age = |metric| AgeBuckets {
        metric,
        total: Bytes::Known(0),
        coverage: Coverage::Complete,
        recent: 0,
        middle: 0,
        old: 0,
        unknown_mtime: 0,
        other: 0,
        files_with_incomplete_sizes: 0,
        unattributed: 0,
    };
    let page = TypeBuildPage {
        watermark,
        next: None,
        complete: true,
        summary: Some(BuiltTypes {
            watermark,
            directory,
            reference_at: std::time::SystemTime::UNIX_EPOCH,
            files: 0,
            apparent_age: age(ByteMetric::Apparent),
            allocated_age: age(ByteMetric::Allocated),
        }),
    };
    let starts = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            "/v1/type-session/start",
            post({
                let starts = starts.clone();
                move || {
                    let id = starts.fetch_add(1, Ordering::Relaxed);
                    async move {
                        Json(TypeSession {
                            session: id.to_string(),
                            watermark,
                        })
                    }
                }
            }),
        )
        .route(
            "/v1/type-session/build",
            post(move || {
                let page = page.clone();
                async move { Json(page) }
            }),
        )
        .route(
            "/v1/type-session/rank-start",
            post(move |Json(request): Json<TypeRankStart>| async move {
                if request.session == "0" {
                    return (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({
                            "code": "missing_type_session", "message": "expired"
                        })),
                    )
                        .into_response();
                }
                assert_eq!(request.session, "1");
                Json(TypeRankToken {
                    watermark,
                    token: 1,
                })
                .into_response()
            }),
        )
        .route(
            "/v1/type-session/rank",
            post(move || async move {
                Json(TypeRankPage {
                    watermark,
                    next_offset: None,
                    result: Some(RankedTypes {
                        cohorts: Vec::new(),
                        previous: None,
                        next: None,
                    }),
                })
            }),
        )
        .route(
            "/v1/type-session/close",
            post(move || async move {
                Json(TypeClosed {
                    watermark,
                    closed: true,
                })
            }),
        );
    let (client, server) = fixture_routes(router).await;
    let mut worker = RankedTypeWorker::start(client).unwrap();
    let request = || RankedTypeRequest {
        source: source.clone(),
        browse: source.clone(),
        watermark,
        spec: TypeRankSpec {
            metric: ByteMetric::Apparent,
            sort: TypeRankSort::Type,
            search: String::new(),
            after: None,
            before: None,
            last: false,
            limit: 256,
        },
    };
    worker.request_window(request());
    assert!(matches!(
        ranked_worker_result(&worker).await.outcome,
        RankedTypeOutcome::Window(Err(RemoteTypeError::SessionUnavailable))
    ));
    let generation = worker.request_window(request());
    let event = ranked_worker_result(&worker).await;
    assert_eq!(event.generation, generation);
    assert!(matches!(event.outcome, RankedTypeOutcome::Window(Ok(_))));
    assert_eq!(starts.load(Ordering::Relaxed), 2);
    worker.close();
    assert!(matches!(
        ranked_worker_result(&worker).await.outcome,
        RankedTypeOutcome::Closed(Ok(()))
    ));
    server.abort();
}

#[tokio::test]
async fn ranked_worker_supersedes_build_and_closes_before_runtime_drop() {
    use tokio::sync::Notify;
    use zdirstat::{
        api::{TypeBuildRequest, TypeClosed, TypeSession, TypeSessionRef},
        file_type::{RankedTypeOutcome, RankedTypeRequest, RankedTypeWorker},
        index::type_stage::{TypeBuildPage, TypeRankSort, TypeRankSpec},
        scan::NativeSnapshotProvider,
        snapshot::LocalSnapshotProvider,
    };

    let temp = tempfile::tempdir().unwrap();
    let source = NativeSnapshotProvider
        .open(temp.path())
        .unwrap()
        .root()
        .clone();
    let watermark = Revision(7);
    let entered = Arc::new(Notify::new());
    let closed = Arc::new(Notify::new());
    let router = Router::new()
        .route(
            "/v1/type-session/start",
            post(move || async move {
                Json(TypeSession {
                    session: "fixture".into(),
                    watermark,
                })
            }),
        )
        .route(
            "/v1/type-session/build",
            post({
                let entered = entered.clone();
                move |Json(request): Json<TypeBuildRequest>| async move {
                    assert_eq!(request.session, "fixture");
                    entered.notify_one();
                    std::future::pending::<Json<TypeBuildPage>>().await
                }
            }),
        )
        .route(
            "/v1/type-session/close",
            post({
                let closed = closed.clone();
                move |Json(request): Json<TypeSessionRef>| async move {
                    assert_eq!(request.session, "fixture");
                    closed.notify_one();
                    Json(TypeClosed {
                        closed: true,
                        watermark,
                    })
                }
            }),
        );
    let (client, server) = fixture_routes(router).await;
    let mut worker = RankedTypeWorker::start(client).unwrap();
    let request = || RankedTypeRequest {
        source: source.clone(),
        browse: source.clone(),
        watermark,
        spec: TypeRankSpec {
            metric: ByteMetric::Apparent,
            sort: TypeRankSort::Size,
            search: String::new(),
            after: None,
            before: None,
            last: false,
            limit: 128,
        },
    };

    let first = worker.request_window(request());
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .unwrap();
    let close = worker.close();
    assert_ne!(first, close);
    tokio::time::timeout(WAIT, closed.notified()).await.unwrap();
    let result = ranked_worker_result(&worker).await;
    assert_eq!(result.generation, close);
    assert!(matches!(result.outcome, RankedTypeOutcome::Closed(Ok(()))));

    worker.request_window(request());
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || drop(worker))
        .await
        .unwrap();
    tokio::time::timeout(WAIT, closed.notified()).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn ranked_worker_shutdown_does_not_block_on_a_stalled_close() {
    use tokio::sync::Notify;
    use zdirstat::{
        api::{TypeBuildRequest, TypeClosed, TypeSession, TypeSessionRef},
        file_type::{RankedTypeRequest, RankedTypeWorker},
        index::type_stage::{TypeBuildPage, TypeRankSort, TypeRankSpec},
        scan::NativeSnapshotProvider,
        snapshot::LocalSnapshotProvider,
    };

    let temp = tempfile::tempdir().unwrap();
    let source = NativeSnapshotProvider
        .open(temp.path())
        .unwrap()
        .root()
        .clone();
    let watermark = Revision(7);
    let entered = Arc::new(Notify::new());
    let closing = Arc::new(Notify::new());
    let router = Router::new()
        .route(
            "/v1/type-session/start",
            post(move || async move {
                Json(TypeSession {
                    session: "stalled-close".into(),
                    watermark,
                })
            }),
        )
        .route(
            "/v1/type-session/build",
            post({
                let entered = entered.clone();
                move |Json(request): Json<TypeBuildRequest>| async move {
                    assert_eq!(request.session, "stalled-close");
                    entered.notify_one();
                    std::future::pending::<Json<TypeBuildPage>>().await
                }
            }),
        )
        .route(
            "/v1/type-session/close",
            post({
                let closing = closing.clone();
                move |Json(request): Json<TypeSessionRef>| async move {
                    assert_eq!(request.session, "stalled-close");
                    closing.notify_one();
                    std::future::pending::<Json<TypeClosed>>().await
                }
            }),
        );
    let (client, server) = fixture_routes(router).await;
    for handoff in [false, true] {
        let mut worker = RankedTypeWorker::start(client.clone()).unwrap();
        worker.request_window(RankedTypeRequest {
            source: source.clone(),
            browse: source.clone(),
            watermark,
            spec: TypeRankSpec {
                metric: ByteMetric::Apparent,
                sort: TypeRankSort::Size,
                search: String::new(),
                after: None,
                before: None,
                last: false,
                limit: 128,
            },
        });
        tokio::time::timeout(WAIT, entered.notified())
            .await
            .unwrap();

        if handoff {
            let stopping = tokio::task::spawn_blocking(move || worker.shutdown());
            let join = tokio::time::timeout(Duration::from_millis(750), stopping)
                .await
                .expect("shutdown handoff must not wait for the network")
                .unwrap();
            tokio::time::timeout(WAIT, closing.notified())
                .await
                .unwrap();
            let completion = tokio::task::spawn_blocking(move || join.join().unwrap());
            tokio::time::timeout(Duration::from_secs(4), completion)
                .await
                .expect("the worker runtime must exit despite a stalled close")
                .unwrap();
        } else {
            let dropping = tokio::task::spawn_blocking(move || drop(worker));
            tokio::time::timeout(Duration::from_millis(750), dropping)
                .await
                .expect("dropping a pane worker must not block its caller")
                .unwrap();
            tokio::time::timeout(WAIT, closing.notified())
                .await
                .unwrap();
        }
    }
    server.abort();
}
