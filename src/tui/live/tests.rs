use super::*;

use std::{fs, net::Ipv4Addr, ops::ControlFlow, time::SystemTime};

use axum::{
    Json, Router,
    extract::{Query, WebSocketUpgrade, ws::Message},
    routing::{get, post},
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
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

fn renderer() -> TerminalMapSource {
    TerminalMapSource::new(TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    })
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
    let viewport = app.state().viewport();
    assert!(viewport.scale() > 1.0);
    app.event(key(KeyCode::Char('?'), KeyModifiers::NONE), area, 2.0)
        .unwrap();
    replica
        .apply(&root, commit(&root, 602, vec![EntryDelta::Remove(file.id)]))
        .unwrap();
    replica.materialize().unwrap();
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
    .expect("live state did not arrive")
}

#[tokio::test]
async fn acknowledged_invalid_batch_reopens_snapshot_and_keeps_map_history() {
    let (_temp, root, _, snapshot) = indexed_tree();
    let first = response(&snapshot, 1);
    let last = response(&snapshot, 2);
    let mut broken = snapshot
        .entries()
        .find(|entry| entry.kind == EntryKind::File)
        .unwrap()
        .clone();
    let selected = broken.id;
    broken.parent = Some(EntryId(999));
    let invalid = serde_json::to_string(&StreamEvent::Commit {
        commit: commit(&root, 2, vec![upsert(broken)]),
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
        .route("/v1/stream", get(move |Query(params): Query<BTreeMap<String, u64>>, ws: WebSocketUpgrade| async move {
            ws.on_upgrade(move |mut socket| async move {
                let after = params["after"];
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
async fn real_api_applies_watcher_style_branch_updates_to_match_http_snapshot() {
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
    let server = tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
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
    assert_eq!(*view.snapshot.unwrap(), http);
    server.abort();
}
