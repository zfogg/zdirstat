use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use ratatui::layout::Rect;
use zdirstat::{
    api::{TypeMembers, TypeMembersRequest, TypeSummaryRequest},
    file_type::{FileTypeIndex, RemoteTypeError, SuffixRules, TypeSort},
    snapshot::{ByteMetric, Coverage},
    tui::{input::Action, types::TypePanel},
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
        faulty_server.abort();
    }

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
