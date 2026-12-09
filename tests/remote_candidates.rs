use std::{
    fs,
    net::Ipv4Addr,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use axum::{Json, Router, routing::post};
use ratatui::{Terminal, backend::TestBackend};
use zdirstat::{
    api::{
        Api, CandidateClosed, CandidateRules, CandidateSession, Client, ListenerConfig, Refresh,
        RefreshReply,
    },
    index::{
        Index, Revision,
        candidate_stage::{CandidateBuildPage, CandidatePhase, CandidateSearchSpec},
    },
    map::Glyphs,
    palette::{ColorDepth, TerminalPalette, Theme},
    query::{Filters, Query, Sort, View},
    snapshot::{ByteMetric, Bytes},
    tui::candidates::{
        CandidateError, CandidateEvent, CandidateNavigation, CandidateOutcome, CandidatePane,
        CandidatePaneState, CandidateReviewRequest, CandidateScope, CandidateSearchRequest,
        CandidateWindowRequest, CandidateWorker,
    },
};

const WAIT: Duration = Duration::from_secs(30);

struct FixtureRefresh(PathBuf);

impl Refresh for FixtureRefresh {
    fn roots(&self) -> Vec<PathBuf> {
        vec![self.0.clone()]
    }

    fn request(&self, _: &Path) -> RefreshReply {
        RefreshReply::Fresh
    }
}

async fn event(worker: &CandidateWorker, generation: u64) -> CandidateEvent {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(event) = worker.try_result() {
                assert_eq!(event.generation, generation);
                return event;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("candidate worker to finish")
}

#[tokio::test]
async fn group_back_restores_both_parent_windows_and_recenters_after_a_commit() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("tree");
    let project = root.join("m-project");
    let outer = project.join("target");
    let inner = outer.join("m-nested/.pytest_cache");
    fs::create_dir_all(&inner).unwrap();
    fs::write(project.join("Cargo.toml"), b"[package]").unwrap();
    fs::write(inner.join("member.pyc"), b"member").unwrap();
    for directory in [&root, &outer] {
        for i in 0..258 {
            fs::write(directory.join(format!("a-{i:04}.pyc")), b"x").unwrap();
        }
        fs::write(directory.join("z-tail.pyc"), b"tail").unwrap();
    }
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let rescan = || {
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap().unwrap();
        let read = index.read().unwrap();
        let source = read.by_path(&root, &root).unwrap().unwrap().entry;
        CandidateScope::new(&source, &source, read.watermark()).unwrap()
    };
    let scope = rescan();
    let api = Api::new(index.clone(), Arc::new(FixtureRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut worker = CandidateWorker::start(client).unwrap();
    let mut pane = CandidatePane::default();
    let rules = CandidateRules::default();
    let request = |rank| CandidateWindowRequest {
        scope: scope.clone(),
        rules: rules.clone(),
        rank,
    };
    let ids = |pane: &CandidatePane| {
        let CandidatePaneState::Ready(window) = pane.state() else {
            panic!("expected a ranked window")
        };
        window
            .page
            .candidates
            .iter()
            .map(|row| row.indexed.entry.id)
            .collect::<Vec<_>>()
    };
    let generation = worker.request_window(request(CandidatePane::first_window()));
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    let generation =
        worker.request_window(request(pane.navigate(CandidateNavigation::Next).unwrap()));
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    let root_page = ids(&pane);
    for _ in 0..2 {
        assert!(pane.navigate(CandidateNavigation::Down).is_none());
    }
    assert_eq!(pane.selected().unwrap().indexed.entry.path, outer);
    let outer_group = pane.selected().unwrap().indexed.entry.id;

    let generation = worker.request_window(request(
        pane.navigate(CandidateNavigation::OpenGroup).unwrap(),
    ));
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    let generation =
        worker.request_window(request(pane.navigate(CandidateNavigation::Next).unwrap()));
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    let outer_page = ids(&pane);
    for _ in 0..2 {
        assert!(pane.navigate(CandidateNavigation::Down).is_none());
    }
    assert_eq!(pane.selected().unwrap().indexed.entry.path, inner);
    let inner_group = pane.selected().unwrap().indexed.entry.id;

    let generation = worker.request_window(request(
        pane.navigate(CandidateNavigation::OpenGroup).unwrap(),
    ));
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    assert!(
        pane.selected()
            .unwrap()
            .indexed
            .entry
            .path
            .ends_with("member.pyc")
    );
    let back = pane
        .group_back_request(scope.clone(), rules.clone())
        .unwrap();
    let generation = worker.request_refresh(back);
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    assert!(pane.in_group());
    assert_eq!(ids(&pane), outer_page);
    assert_eq!(pane.selected().unwrap().indexed.entry.id, inner_group);

    let generation = worker.request_window(request(
        pane.navigate(CandidateNavigation::OpenGroup).unwrap(),
    ));
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    fs::write(outer.join("a-000a.pyc"), b"new before the inner group").unwrap();
    let updated = rescan();
    let back = pane
        .group_back_request(updated.clone(), rules.clone())
        .unwrap();
    let generation = worker.request_refresh(back);
    pane.begin(generation, &updated);
    assert!(pane.apply(event(&worker, generation).await));
    let CandidatePaneState::Ready(window) = pane.state() else {
        panic!("expected re-centered group")
    };
    assert_eq!(window.rank.group, Some(outer_group));
    assert_eq!(window.page.previous, Some(inner_group));
    assert_eq!(pane.selected().unwrap().indexed.entry.id, inner_group);

    let back = pane
        .group_back_request(updated.clone(), rules.clone())
        .unwrap();
    let generation = worker.request_refresh(back);
    pane.begin(generation, &updated);
    assert!(pane.apply(event(&worker, generation).await));
    assert_eq!(pane.selected().unwrap().indexed.entry.id, outer_group);
    assert!(!pane.in_group());

    let rank = CandidatePane::first_window();
    let generation = worker.request_window(CandidateWindowRequest {
        scope: updated.clone(),
        rules: rules.clone(),
        rank,
    });
    pane.begin(generation, &updated);
    assert!(pane.apply(event(&worker, generation).await));
    let rank = pane.navigate(CandidateNavigation::Next).unwrap();
    let generation = worker.request_window(CandidateWindowRequest {
        scope: updated.clone(),
        rules: rules.clone(),
        rank,
    });
    pane.begin(generation, &updated);
    assert!(pane.apply(event(&worker, generation).await));
    assert_eq!(ids(&pane), root_page);
    for _ in 0..2 {
        assert!(pane.navigate(CandidateNavigation::Down).is_none());
    }
    let rank = pane.navigate(CandidateNavigation::OpenGroup).unwrap();
    let generation = worker.request_window(CandidateWindowRequest {
        scope: updated.clone(),
        rules: rules.clone(),
        rank,
    });
    pane.begin(generation, &updated);
    assert!(pane.apply(event(&worker, generation).await));
    let back = pane.group_back_request(updated.clone(), rules).unwrap();
    let generation = worker.request_refresh(back);
    pane.begin(generation, &updated);
    assert!(pane.apply(event(&worker, generation).await));
    assert_eq!(ids(&pane), root_page);
    assert_eq!(pane.selected().unwrap().indexed.entry.id, outer_group);
    assert!(!pane.in_group());
    let generation = worker.close();
    assert!(matches!(
        event(&worker, generation).await.outcome,
        CandidateOutcome::Closed(Ok(()))
    ));
    server.abort();
}

#[tokio::test]
async fn candidate_worker_pages_groups_and_keeps_review_evidence_separate_from_attributed_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("tree");
    let group = root.join(".pytest_cache");
    fs::create_dir_all(&group).unwrap();
    for index in 0..300 {
        fs::write(group.join(format!("item-{index:04}.pyc")), vec![0u8; 8192]).unwrap();
    }
    fs::hard_link(group.join("item-0000.pyc"), temp.path().join("outside.pyc")).unwrap();
    fs::write(root.join("ordinary.txt"), b"ordinary").unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let rescan = || {
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap().unwrap();
    };
    rescan();
    let snapshot = index.read().unwrap();
    let source = snapshot.by_path(&root, &root).unwrap().unwrap().entry;
    let cached = snapshot.by_path(&root, &group).unwrap().unwrap().entry;
    let revision = snapshot.watermark();
    drop(snapshot);
    let scope = CandidateScope::new(&source, &source, revision).unwrap();
    let browse = CandidateScope::new(&source, &cached, revision).unwrap();
    let server = Api::new(index.clone(), Arc::new(FixtureRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(server)
    .await
    .unwrap();
    let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut worker = CandidateWorker::start(client).unwrap();
    let mut pane = CandidatePane::default();
    let rules = CandidateRules::default();
    let mut rank = CandidatePane::first_window();
    rank.limit = 256;

    let mut generation = worker.request_window(CandidateWindowRequest {
        scope: scope.clone(),
        rules: rules.clone(),
        rank,
    });
    pane.begin(generation, &scope);
    assert!(pane.toggle_mark().unwrap().is_none());
    assert!(pane.apply(event(&worker, generation).await));
    assert_eq!(pane.selected().unwrap().indexed.entry.id, cached.id);
    let rank = pane.navigate(CandidateNavigation::OpenGroup).unwrap();
    generation = worker.request_window(CandidateWindowRequest {
        scope: scope.clone(),
        rules: rules.clone(),
        rank,
    });
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    let CandidatePaneState::Ready(window) = pane.state() else {
        panic!("expected first group window")
    };
    assert_eq!(window.page.total, 300);
    assert_eq!(window.page.candidates.len(), 256);
    let first = pane.selected().unwrap().indexed.entry.id;
    let intent = pane.toggle_mark().unwrap().unwrap();
    assert_eq!(intent.entry, first);
    assert!(intent.scope.matches(&scope));
    let mark = intent.mark;
    assert!(mark.path().ends_with("item-0000.pyc"));

    let rank = pane.navigate(CandidateNavigation::Next).unwrap();
    generation = worker.request_window(CandidateWindowRequest {
        scope: scope.clone(),
        rules: rules.clone(),
        rank,
    });
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    let CandidatePaneState::Ready(window) = pane.state() else {
        panic!("expected second group window")
    };
    assert_eq!(window.page.candidates.len(), 44);
    assert_eq!(window.page.total, 300);
    assert!(window.page.next.is_none());
    let rank = pane.navigate(CandidateNavigation::Previous).unwrap();
    generation = worker.request_window(CandidateWindowRequest {
        scope: scope.clone(),
        rules: rules.clone(),
        rank,
    });
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    assert!(
        pane.selected()
            .unwrap()
            .indexed
            .entry
            .path
            .ends_with("item-0255.pyc")
    );
    assert!(pane.navigate(CandidateNavigation::First).is_none());
    assert_eq!(pane.selected().unwrap().indexed.entry.id, first);

    let mut terminal = Terminal::new(TestBackend::new(76, 6)).unwrap();
    terminal
        .draw(|frame| {
            pane.draw(
                frame,
                frame.area(),
                TerminalPalette {
                    theme: Theme::Dark,
                    depth: ColorDepth::Monochrome,
                },
                Glyphs::Ascii,
                true,
                |scope, entry| scope.watermark() == revision && entry.path == mark.path(),
            );
        })
        .unwrap();
    let rendered = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(rendered.contains(">* .pytest_cache"));
    assert!(rendered.contains("Allocated (attributed)"));
    assert!(!rendered.contains("Reclaim"));

    generation = worker.request_review(CandidateReviewRequest {
        scope: scope.clone(),
        rules: rules.clone(),
        marks: vec![(first, mark.clone())],
    });
    let outcome = event(&worker, generation).await.outcome;
    let CandidateOutcome::Review(Ok(review)) = outcome else {
        panic!("expected validated review evidence")
    };
    assert_eq!(review.validated_marks, 1);
    assert_eq!(
        review.estimated_reclaim,
        Bytes::Known(0),
        "external hard link retains the object"
    );
    generation = worker.request_review(CandidateReviewRequest {
        scope: scope.clone(),
        rules: rules.clone(),
        marks: vec![(cached.id, mark.clone())],
    });
    assert!(matches!(
        event(&worker, generation).await.outcome,
        CandidateOutcome::Review(Err(CandidateError::InvalidMark))
    ));

    let query = Query {
        view: View::List,
        text: "".into(),
        scope: None,
        metric: ByteMetric::Apparent,
        filters: Filters {
            hidden: true,
            category: Some("cache".into()),
            sort: Sort::Path,
            ..Default::default()
        },
    };
    generation = worker.request_search(CandidateSearchRequest {
        scope: browse.clone(),
        rules: rules.clone(),
        search: CandidateSearchSpec {
            query: query.clone(),
            after: None,
            limit: 256,
        },
    });
    let CandidateOutcome::Search(result) = event(&worker, generation).await.outcome else {
        panic!("expected scoped search using the completed candidate report");
    };
    let result = result.expect("candidate search evidence");
    assert_eq!(result.page.total, 301);
    assert_eq!(result.page.hits.len(), 256);
    assert!(result.page.next.is_some());
    assert_eq!(
        result.page.hits[0].ancestry.last().unwrap().entry.id,
        source.id
    );
    generation = worker.request_search(CandidateSearchRequest {
        scope: browse,
        rules: rules.clone(),
        search: CandidateSearchSpec {
            query,
            after: result.page.next,
            limit: 256,
        },
    });
    let CandidateOutcome::Search(Ok(second)) = event(&worker, generation).await.outcome else {
        panic!("expected the second scoped search window");
    };
    assert_eq!(second.page.total, 301);
    assert_eq!(second.page.hits.len(), 45);
    assert!(second.page.next.is_none());
    assert!(pane.in_group());
    assert!(
        pane.navigate(CandidateNavigation::Back)
            .unwrap()
            .group
            .is_none()
    );

    let rank = pane.navigate(CandidateNavigation::Next).unwrap();
    generation = worker.request_window(CandidateWindowRequest {
        scope: scope.clone(),
        rules: rules.clone(),
        rank,
    });
    pane.begin(generation, &scope);
    assert!(pane.apply(event(&worker, generation).await));
    let selected = pane.selected().unwrap().indexed.entry.clone();
    assert!(selected.path.ends_with("item-0256.pyc"));

    fs::write(group.join("item-000a.pyc"), b"before the selection").unwrap();
    fs::write(group.join("new.pyc"), b"new").unwrap();
    rescan();
    generation = worker.request_review(CandidateReviewRequest {
        scope: scope.clone(),
        rules: rules.clone(),
        marks: vec![(first, mark)],
    });
    assert!(matches!(
        event(&worker, generation).await.outcome,
        CandidateOutcome::Review(Err(CandidateError::Changed))
    ));
    let latest_scope = || {
        let read = index.read().unwrap();
        let source = read.by_path(&root, &root).unwrap().unwrap().entry;
        CandidateScope::new(&source, &source, read.watermark()).unwrap()
    };
    let current = latest_scope();
    let mut unverified = current.source().clone();
    unverified.object = None;
    let unverified = CandidateScope::new(&unverified, &unverified, current.watermark()).unwrap();
    assert!(pane.refresh_request(unverified, rules.clone()).is_none());
    let request = pane
        .refresh_request(current.clone(), rules.clone())
        .unwrap();
    generation = worker.request_refresh(request);
    pane.begin(generation, &current);
    assert!(pane.in_group());
    assert!(pane.selected().is_none());
    assert!(pane.apply(event(&worker, generation).await));
    let CandidatePaneState::Ready(window) = pane.state() else {
        panic!("expected refreshed group")
    };
    assert_eq!(window.summary.watermark, current.watermark());
    assert_eq!(window.rank.group, Some(cached.id));
    assert_eq!(window.page.previous, Some(selected.id));
    assert_eq!(pane.selected().unwrap().indexed.entry.path, selected.path);
    assert_eq!(
        pane.selected().unwrap().indexed.entry.object,
        selected.object
    );

    fs::rename(&selected.path, temp.path().join("kept-original.pyc")).unwrap();
    fs::write(&selected.path, b"new object at the identical path").unwrap();
    rescan();
    let current = latest_scope();
    let request = pane
        .refresh_request(current.clone(), rules.clone())
        .unwrap();
    generation = worker.request_refresh(request);
    pane.begin(generation, &current);
    assert!(pane.apply(event(&worker, generation).await));
    assert!(pane.in_group());
    assert_eq!(pane.selected().unwrap().indexed.entry.id, first);

    fs::rename(&group, root.join("former-cache")).unwrap();
    rescan();
    let current = latest_scope();
    let request = pane
        .refresh_request(current.clone(), rules.clone())
        .unwrap();
    generation = worker.request_refresh(request);
    pane.begin(generation, &current);
    assert!(pane.apply(event(&worker, generation).await));
    assert!(!pane.in_group());
    assert!(pane.navigate(CandidateNavigation::Back).is_none());

    let generation = worker.close();
    assert!(matches!(
        event(&worker, generation).await.outcome,
        CandidateOutcome::Closed(Ok(()))
    ));
    server.abort();
}

#[tokio::test]
async fn candidate_worker_discards_superseded_build_and_rejects_incomplete_protocol() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("tree");
    fs::create_dir(&root).unwrap();
    let index = Index::open(temp.path().join("index.sqlite")).unwrap();
    let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    index.commit(&[update]).unwrap();
    let read = index.read().unwrap();
    let root = read.by_path(&root, &root).unwrap().unwrap().entry;
    let scope = CandidateScope::new(&root, &root, read.watermark()).unwrap();
    let watermark = scope.watermark();
    let entered = Arc::new(tokio::sync::Notify::new());
    let closed = Arc::new(tokio::sync::Notify::new());
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let router = Router::new()
        .route(
            "/v1/candidate-session/start",
            post(move || async move {
                Json(CandidateSession {
                    session: "fixture".into(),
                    watermark,
                })
            }),
        )
        .route(
            "/v1/candidate-session/build",
            post({
                let entered = entered.clone();
                let fail = fail.clone();
                move || {
                    let entered = entered.clone();
                    let fail = fail.clone();
                    async move {
                        if fail.load(std::sync::atomic::Ordering::Acquire) {
                            return Json(CandidateBuildPage {
                                watermark,
                                next_step: Some(5),
                                phase: CandidatePhase::Ingest,
                                complete: false,
                                summary: None,
                            });
                        }
                        entered.notify_one();
                        std::future::pending().await
                    }
                }
            }),
        )
        .route(
            "/v1/candidate-session/close",
            post({
                let closed = closed.clone();
                move || {
                    let closed = closed.clone();
                    async move {
                        closed.notify_one();
                        Json(CandidateClosed {
                            watermark,
                            closed: true,
                        })
                    }
                }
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
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut worker = CandidateWorker::start(client).unwrap();
    let mut pane = CandidatePane::default();
    let request = || CandidateWindowRequest {
        scope: scope.clone(),
        rules: CandidateRules::default(),
        rank: CandidatePane::first_window(),
    };
    let first = worker.request_window(request());
    pane.begin(first, &scope);
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .unwrap();
    assert!(worker.try_result().is_none());
    let generation = worker.close();
    tokio::time::timeout(WAIT, closed.notified()).await.unwrap();
    assert!(matches!(
        event(&worker, generation).await.outcome,
        CandidateOutcome::Closed(Ok(()))
    ));
    fail.store(true, std::sync::atomic::Ordering::Release);
    let generation = worker.request_window(request());
    pane.begin(generation, &scope);
    assert!(!pane.apply(CandidateEvent {
        generation,
        scope: Some(CandidateScope::new(&root, &root, Revision(watermark.0 + 1)).unwrap()),
        outcome: CandidateOutcome::Window(Err(CandidateError::EvidenceUnavailable)),
    }));
    assert!(pane.apply(event(&worker, generation).await));
    assert!(matches!(
        pane.state(),
        CandidatePaneState::Unavailable(CandidateError::Inconsistent)
    ));
    assert!(pane.toggle_mark().unwrap().is_none());
    server.abort();
}
