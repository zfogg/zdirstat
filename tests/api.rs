#[path = "api/remote_file_types.rs"]
mod remote_file_types;

#[cfg(windows)]
#[allow(dead_code)]
#[path = "support/windows_security.rs"]
mod windows_security;

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, Ipv6Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, SystemTime},
};

use pkcs8::{EncodePrivateKey, LineEnding, PrivateKeyInfoRef, der::Decode};
use zdirstat::{
    api::{
        Api, Client, Error, Gap, ListenerConfig, PageFilter, Query, QueryRequest, Refresh,
        RefreshReply, SnapshotData, SnapshotResponse, StreamEvent, Subscription,
    },
    index::{Change, Commit, Index, Revision, Update},
};

const WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn semantic_replay_v2_rejects_oversized_chunked_response_before_json_parsing() {
    use axum::{Router, body::Body, response::Response, routing::post};
    use hyper::body::Bytes;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zdirstat::api::SemanticReplayRequest;

    let calls = Arc::new(AtomicUsize::new(0));
    let routes = Router::new().route(
        "/v2/semantic-replay",
        post({
            let calls = Arc::clone(&calls);
            move || {
                let over = calls.fetch_add(1, Ordering::SeqCst) != 0;
                async move {
                    let prefix = br#"{"revision":0,"ordinal":0,"events":[],"next":null}"#;
                    let total = 1024 * 1024 + usize::from(over);
                    let mut parts = vec![Ok::<_, std::convert::Infallible>(Bytes::from_static(
                        prefix,
                    ))];
                    let mut left = total - prefix.len();
                    while left != 0 {
                        let count = left.min(8192);
                        parts.push(Ok(Bytes::from(vec![b' '; count])));
                        left -= count;
                    }
                    Response::builder()
                        .header("content-type", "application/json")
                        .body(Body::from_stream(futures_util::stream::iter(parts)))
                        .unwrap()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let client = Client::new(&endpoint, None, None).unwrap();
    let request = SemanticReplayRequest {
        revision: Revision(0),
        ordinal: 0,
        cursor: None,
    };
    assert!(client.semantic_replay_v2(&request).await.is_ok());
    assert!(matches!(client.semantic_replay_v2(&request).await,
        Err(Error::Protocol(ref message)) if message.contains("length limit")));
    server.abort();
}

#[tokio::test]
async fn semantic_replay_pages_preserve_commit_and_validate_cursors() {
    use zdirstat::{api::SemanticReplayRequest, index::SemanticEvent};
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("tree");
    fs::create_dir(&root).unwrap();
    for n in 0..700 {
        fs::write(root.join(format!("{n:03}")), b"x").unwrap();
    }
    let database = temp.path().join("index.sqlite");
    let index = Index::open(&database).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let commit = index.commit(&[update]).unwrap().unwrap();
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let addr = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{addr}"), None, None).unwrap();
    assert!(matches!(
        client
            .semantic_replay(&SemanticReplayRequest {
                revision: Revision(99),
                ordinal: 0,
                cursor: None
            })
            .await,
        Err(Error::Response { status: 404, .. })
    ));
    let mut request = SemanticReplayRequest {
        revision: commit.revision,
        ordinal: 0,
        cursor: None,
    };
    let cancelled_client = client.clone();
    let cancelled_request = request.clone();
    let cancelled =
        tokio::spawn(async move { cancelled_client.semantic_replay(&cancelled_request).await });
    cancelled.abort();
    let _ = cancelled.await;
    let mut entries = Vec::new();
    let mut ordinal = 0;
    loop {
        let page = client.semantic_replay(&request).await.unwrap();
        assert_eq!(page.ordinal, ordinal);
        assert_eq!(page.revision, commit.revision);
        if ordinal == 0 {
            fs::write(root.join("later"), b"later").unwrap();
            let update = index
                .scan(&root, |_| std::ops::ControlFlow::Continue(()))
                .unwrap();
            index.commit(&[update]).unwrap();
        }
        if let Some(cursor) = &request.cursor {
            let repeated = client.semantic_replay(&request).await.unwrap();
            assert_eq!(
                serde_json::to_value(&page).unwrap(),
                serde_json::to_value(&repeated).unwrap()
            );
            let wrong_ordinal = SemanticReplayRequest {
                revision: commit.revision,
                ordinal: ordinal + 1,
                cursor: Some(cursor.clone()),
            };
            assert!(client.semantic_replay(&wrong_ordinal).await.is_err());
            let wrong_revision = SemanticReplayRequest {
                revision: Revision(commit.revision.0 + 1),
                ordinal,
                cursor: Some(cursor.clone()),
            };
            assert!(client.semantic_replay(&wrong_revision).await.is_err());
            let mut corrupt = cursor.clone();
            corrupt.replace_range(0..2, if &cursor[0..2] == "00" { "01" } else { "00" });
            assert!(
                client
                    .semantic_replay(&SemanticReplayRequest {
                        revision: commit.revision,
                        ordinal,
                        cursor: Some(corrupt)
                    })
                    .await
                    .is_err()
            );
        }
        let mut ended = false;
        for event in page.events {
            match event {
                SemanticEvent::Entry(entry) => entries.push(entry),
                SemanticEvent::End => ended = true,
                _ => {}
            }
        }
        match page.next {
            Some(next) => {
                assert!(!ended);
                request.cursor = Some(next);
                ordinal += 1;
                request.ordinal = ordinal;
            }
            None => {
                assert!(ended);
                break;
            }
        }
    }
    assert_eq!(entries, commit.roots[0].entries);
    let first = client
        .semantic_replay(&SemanticReplayRequest {
            revision: commit.revision,
            ordinal: 0,
            cursor: None,
        })
        .await
        .unwrap();
    let continuation = first.next.expect("first page has a continuation");
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute(
            "DELETE FROM commit_chunks WHERE revision=?1 AND ordinal=0",
            [commit.revision.0 as i64],
        )
        .unwrap();
    assert!(matches!(
        client
            .semantic_replay(&SemanticReplayRequest {
                revision: commit.revision,
                ordinal: 1,
                cursor: Some(continuation)
            })
            .await,
        Err(Error::Response { status: 404, .. })
    ));
    server.abort();
}

fn binary(cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
    command
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", cwd.join("xdg"))
        .env("XDG_STATE_HOME", cwd.join("state-home"))
        .env("HOME", cwd)
        .env("USERPROFILE", cwd)
        .env("PROGRAMDATA", cwd.join("programdata"))
        .env_remove("ZDIRSTAT_ENDPOINT")
        .env_remove("ZDIRSTAT_API_TOKEN_FILE")
        .env_remove("ZDIRSTAT_API_CA_FILE");
    #[cfg(windows)]
    command
        .env("PROGRAMDATA", cwd.join("programdata"))
        .env("APPDATA", cwd.join("appdata"));
    command
}

struct Server(Child);

impl Server {
    fn start(command: &mut Command) -> (Self, String) {
        let mut server = Self(command.stdout(Stdio::piped()).spawn().unwrap());
        let output = server.0.stdout.take().unwrap();
        let (send, roots) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Some(endpoint) = line.strip_prefix("zdirstat API listening at ")
                    && send.send(endpoint.to_owned()).is_err()
                {
                    break;
                }
            }
        });
        let endpoint = roots.recv_timeout(WAIT).expect("API startup endpoint");
        (server, endpoint)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn next_commit(stream: &mut Subscription) -> Commit {
    tokio::time::timeout(WAIT, async {
        loop {
            if let StreamEvent::Commit { commit } = stream.recv().await.unwrap() {
                return commit;
            }
        }
    })
    .await
    .unwrap()
}

async fn wait_for_initial_scan(client: &Client) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = client.status().await.unwrap();
            if status
                .progress
                .iter()
                .any(|progress| progress.phase == zdirstat::api::RefreshPhase::Complete)
            {
                break;
            }
            assert!(
                !status
                    .progress
                    .iter()
                    .any(|progress| progress.phase == zdirstat::api::RefreshPhase::Failed),
                "initial scan failed: {:?}",
                status.progress
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("initial scan did not complete");
}

async fn get_status_with_headers(port: u16, headers: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let request = format!("GET /v1/status HTTP/1.1\r\nConnection: close\r\n{headers}\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(WAIT, socket.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

#[tokio::test]
async fn indexed_stdout_is_visible_while_the_refresh_response_is_blocked() {
    use axum::{Json, Router, routing::post};
    use tokio::sync::{Notify, oneshot};

    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("cached"), b"1234567").unwrap();
    let index = Index::open(temp.path().join("db")).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();
    let snapshot = index.read().unwrap().snapshot(&root).unwrap().unwrap();
    // The binary can only get the seven cached bytes over the API.
    fs::remove_file(root.join("cached")).unwrap();
    let response = SnapshotResponse {
        watermark: Revision(1),
        snapshot: Some(SnapshotData {
            root: snapshot.root().id,
            entries: snapshot.entries().cloned().collect(),
            times: snapshot.times(),
            issues: vec![],
            completed_scan: None,
            subtree_scans: vec![],
        }),
        sync: None,
    };
    let release = Arc::new(Notify::new());
    let refresh_arrived = Arc::new(Notify::new());
    let routes = Router::new()
        .route("/v1/snapshot", post(move || async move { Json(response) }))
        .route(
            "/v1/refresh",
            post({
                let release = release.clone();
                let refresh_arrived = refresh_arrived.clone();
                move || async move {
                    refresh_arrived.notify_one();
                    release.notified().await;
                    Json(RefreshReply::Queued)
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let mut child = Server(
        binary(temp.path())
            .args(["--server", &endpoint, "--metric", "apparent"])
            .arg(root)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pipe = child.0.stdout.take().unwrap();
    let (visible, stdout) = oneshot::channel();
    thread::spawn(move || {
        let mut visible = Some(visible);
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            if line.contains("Apparent: 7 B")
                && let Some(visible) = visible.take()
            {
                let _ = visible.send(());
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(4), async {
        refresh_arrived.notified().await;
        stdout.await.expect("cached stdout");
    })
    .await
    .expect("map visible while refresh is in flight");
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "stdout exited before refresh admission"
    );
    release.notify_one();
    let status = tokio::task::spawn_blocking(move || child.0.wait().unwrap())
        .await
        .unwrap();
    assert!(status.success());
    server.abort();
}

#[test]
fn server_without_index_does_not_create_missing_database() {
    let fixture = tempfile::tempdir().unwrap();
    let database = fixture.path().join("missing.sqlite3");
    let output = binary(fixture.path())
        .args(["server", "--port", "0", "--index-file"])
        .arg(&database)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot open existing index"));
    assert!(!database.exists());
}

#[tokio::test]
async fn standalone_server_opens_index_when_default_home_is_missing() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let database = fixture.path().join("index.sqlite3");
    let index = Index::open(&database).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();
    drop(index);
    let missing_home = fixture.path().join("missing-home");
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--port", "0"])
            .arg("--index-file")
            .arg(&database)
            .env("HOME", &missing_home)
            .env("USERPROFILE", &missing_home)
            .env_remove("LOCALAPPDATA")
            .env_remove("XDG_STATE_HOME"),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    assert!(client.snapshot(&root).await.unwrap().snapshot.is_some());
    assert!(
        !missing_home.exists(),
        "missing home was created: {:?}",
        fs::read_dir(missing_home.join(".local")).map(|entries| entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect::<Vec<_>>())
    );
}

#[cfg(windows)]
#[tokio::test]
async fn standalone_server_reads_index_when_scan_root_is_unreadable() {
    use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let database = fixture.path().join("index.sqlite3");
    let index = Index::open(&database).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();
    drop(index);
    let acl = windows_security::DenyAcl::apply(&root, FILE_LIST_DIRECTORY).unwrap();
    if fs::read_dir(&root).is_ok() {
        eprintln!("process can bypass fixture ACL; skipping access check");
        drop(acl);
        return;
    }
    let (server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--port", "0", "--index-file"])
            .arg(&database),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    assert!(client.snapshot(&root).await.unwrap().snapshot.is_some());
    drop(server);
    drop(acl);
}

#[tokio::test]
async fn server_without_index_reads_existing_database_and_follows_external_commits() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("initial"), b"one").unwrap();
    let root = fs::canonicalize(root).unwrap();
    let database = fixture.path().join("index.sqlite3");
    let index = Index::open(&database).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--port", "0", "--index-file"])
            .arg(&database),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    let initial = client.snapshot(&root).await.unwrap();
    assert!(initial.snapshot.is_some());
    let mut stream = client.subscribe(initial.watermark).await.unwrap();
    assert!(matches!(
        stream.recv().await.unwrap(),
        StreamEvent::Ready { .. }
    ));
    let (_lease, _) = zdirstat::api::WriterLease::acquire_for_index(
        &fixture.path().join("other-state"),
        &database,
    )
    .unwrap();
    fs::write(root.join("new"), b"two").unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let committed = index.commit(&[update]).unwrap().unwrap();
    let delivered = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let StreamEvent::Commit { commit } = stream.recv().await.unwrap() {
                break commit;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(delivered.revision, committed.revision);
    assert_eq!(client.refresh(&root).await.unwrap(), RefreshReply::Busy);
}

#[tokio::test]
async fn separate_server_clears_indexer_root_authority_on_disconnect() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let data = fixture.path().join("state");
    let database = data.join("index.sqlite3");
    let mut indexer = Server(
        binary(fixture.path())
            .args(["index", "--scan-method", "walk", "--root"])
            .arg(&root)
            .arg("--data-dir")
            .arg(&data)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if Index::read_existing(&database)
                .ok()
                .and_then(|read| read.snapshot(&root).ok().flatten())
                .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("indexer did not commit");
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--port", "0", "--index-file"])
            .arg(&database),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = client.status().await.unwrap();
            if status
                .roots
                .iter()
                .any(|entry| entry.root == root && entry.configured == Some(true))
                && status.progress.iter().any(|entry| entry.root == root)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("indexer root was not advertised");
    indexer.0.kill().unwrap();
    indexer.0.wait().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = client.status().await.unwrap();
            if status
                .roots
                .iter()
                .any(|entry| entry.root == root && entry.configured == Some(false))
                && !status.progress.iter().any(|entry| entry.root == root)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("disconnected indexer root stayed configured");
    assert!(client.snapshot(&root).await.unwrap().snapshot.is_some());

    let _restarted = Server(
        binary(fixture.path())
            .args(["index", "--scan-method", "walk", "--root"])
            .arg(&root)
            .arg("--data-dir")
            .arg(&data)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = client.status().await.unwrap();
            if status
                .roots
                .iter()
                .any(|entry| entry.root == root && entry.configured == Some(true))
                && status
                    .progress
                    .iter()
                    .any(|entry| entry.root == root && entry.observed > 0)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("reconnected indexer did not restore root progress");
}

#[tokio::test]
async fn foreground_and_standalone_walk_resume_interrupted_scans() {
    for mode in ["index", "server"] {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        fs::create_dir(&root).unwrap();
        for number in 0..400 {
            fs::write(root.join(format!("file-{number:04}")), b"data").unwrap();
        }
        let root = dunce::canonicalize(root).unwrap();
        let data = fixture.path().join("state");
        let database = data.join("index.sqlite3");
        let start = || {
            let mut command = binary(fixture.path());
            if mode == "server" {
                command.args(["server", "--index", "--port", "0"]);
            } else {
                command.arg("index");
            }
            Server(
                command
                    .args(["--scan-method", "walk", "--root"])
                    .arg(&root)
                    .arg("--data-dir")
                    .arg(&data)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        };
        let mut first = start();
        let victim = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Ok(read) = Index::read_existing(&database)
                    && let Ok(Some(directory)) = read.by_path(&root, &root)
                    && directory.direct_coverage == zdirstat::snapshot::Coverage::Unobserved
                    && let Ok(children) = read.children_after(&root, directory.entry.id, None, 10)
                    && let Some(child) = children
                        .into_iter()
                        .find(|child| child.entry.path != root.join("file-0399"))
                {
                    break child.entry.path;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{mode} did not commit an incremental batch"));
        first.0.kill().unwrap();
        first.0.wait().unwrap();
        fs::remove_file(&victim).unwrap();
        let _resumed = start();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Ok(read) = Index::read_existing(&database)
                    && let Ok(Some(directory)) = read.by_path(&root, &root)
                    && directory.direct_coverage == zdirstat::snapshot::Coverage::Complete
                    && read.by_path(&root, &victim).unwrap().is_none()
                    && read
                        .by_path(&root, &root.join("file-0399"))
                        .unwrap()
                        .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("resumed indexer did not reconcile the deleted file");
    }
}

#[tokio::test]
async fn separate_server_receives_and_clears_multiple_bridge_roots() {
    use zdirstat::{
        api::{
            WriterLease,
            bridge::{IndexerControl, PreviewPublisher, endpoint},
        },
        snapshot::LocalSnapshotProvider,
    };
    struct TwoRoots(Vec<PathBuf>);
    impl IndexerControl for TwoRoots {
        fn roots(&self) -> Vec<PathBuf> {
            self.0.clone()
        }
        fn refresh(&self, _: &Path) -> RefreshReply {
            RefreshReply::Busy
        }
        fn force(&self, _: &Path, _: zdirstat::api::ReconcileCompletion) -> Option<u64> {
            None
        }
    }
    let fixture = tempfile::tempdir().unwrap();
    let roots: Vec<_> = ["first", "second"]
        .into_iter()
        .map(|name| {
            let root = fixture.path().join(name);
            fs::create_dir(&root).unwrap();
            dunce::canonicalize(root).unwrap()
        })
        .collect();
    let database = fixture.path().join("state").join("index.sqlite3");
    let (lease, database) =
        WriterLease::acquire_for_index(database.parent().unwrap(), &database).unwrap();
    drop(Index::open(&database).unwrap());
    let (publisher, receiver) = PreviewPublisher::channel();
    for (index, root) in roots.iter().enumerate() {
        let snapshot = zdirstat::scan::NativeSnapshotProvider.open(root).unwrap();
        publisher.publish(zdirstat::daemon::Preview::Snapshot {
            generation: index as u64 + 1,
            base: Revision(0),
            root: root.clone(),
            snapshot,
        });
    }
    let bridge = endpoint::listen(
        &database,
        Arc::new(lease),
        Arc::new(TwoRoots(roots.clone())),
        receiver,
    )
    .unwrap();
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--port", "0", "--index-file"])
            .arg(&database),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    let mut stream = client.subscribe_preview(Revision(0)).await.unwrap();
    let mut seen = std::collections::BTreeSet::new();
    tokio::time::timeout(Duration::from_secs(8), async {
        while seen.len() < 2 {
            if let StreamEvent::Preview {
                generation,
                root,
                snapshot: Some(_),
                ..
            } = stream.recv().await.unwrap()
                && roots.contains(&root)
            {
                seen.insert(generation);
            }
        }
    })
    .await
    .expect("server did not relay both root previews");
    assert_eq!(seen, std::collections::BTreeSet::from([1, 2]));
    publisher.publish(zdirstat::daemon::Preview::Clear { generation: 1 });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let StreamEvent::Preview {
                generation: 1,
                root,
                snapshot: None,
                paged: None,
                problem: None,
                ..
            } = stream.recv().await.unwrap()
                && root == roots[0]
            {
                break;
            }
        }
    })
    .await
    .expect("server did not relay the first root's clear");
    publisher.publish(zdirstat::daemon::Preview::Snapshot {
        generation: 3,
        base: Revision(0),
        root: roots[0].clone(),
        snapshot: zdirstat::scan::NativeSnapshotProvider
            .open(&roots[0])
            .unwrap(),
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                stream.recv().await.unwrap(),
                StreamEvent::Preview {
                    generation: 3,
                    snapshot: Some(_),
                    ..
                }
            ) {
                break;
            }
        }
    })
    .await
    .expect("replacement preview did not arrive");
    drop(bridge);
    let mut cleared = std::collections::BTreeSet::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while cleared.len() < 2 {
            if let StreamEvent::Preview {
                generation,
                snapshot: None,
                paged: None,
                problem: None,
                ..
            } = stream.recv().await.unwrap()
                && [2, 3].contains(&generation)
            {
                cleared.insert(generation);
            }
        }
    })
    .await
    .expect("bridge disconnect did not clear both active roots");
    assert_eq!(cleared, std::collections::BTreeSet::from([2, 3]));
}

#[tokio::test]
async fn standalone_server_forwards_reconciliation_to_indexer() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"initial").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let database = fixture.path().join("custom").join("index.sqlite3");
    fs::create_dir(database.parent().unwrap()).unwrap();
    let _indexer = Server(
        binary(fixture.path())
            .args(["index", "--scan-method", "walk", "--root"])
            .arg(&root)
            .arg("--data-dir")
            .arg(fixture.path().join("state"))
            .arg("--index-file")
            .arg(&database)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if Index::read_existing(&database).is_ok_and(|read| {
                read.by_path(&root, &root.join("file"))
                    .is_ok_and(|item| item.is_some())
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("indexer did not initialize");
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--port", "0", "--index-file"])
            .arg(&database),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if client
                .status()
                .await
                .unwrap()
                .roots
                .iter()
                .any(|entry| entry.root == root && entry.configured == Some(true))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("bridge did not advertise the root");
    let path = root.join("file");
    fs::write(&path, b"updated content").unwrap();
    client
        .reconcile_path_after_mutation(&root, &path)
        .await
        .unwrap();
    let query = QueryRequest {
        root: root.clone(),
        watermark: None,
        query: Query::ByPath { path: path.clone() },
    };
    let updated = client.query(&query).await.unwrap();
    assert_eq!(updated.entries.len(), 1);
    assert_eq!(
        updated.entries[0].entry.observed_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(15)
    );
    fs::remove_file(path).unwrap();
    client.reconcile_after_mutation(&root).await.unwrap();
    assert!(client.query(&query).await.unwrap().entries.is_empty());
}

#[tokio::test]
async fn standalone_indexer_and_server_share_a_custom_database() {
    check_standalone_indexer_and_server("walk", 80).await;
}

#[cfg(windows)]
#[tokio::test]
async fn standalone_mft_fallback_forwards_fresh_preview() {
    if zdirstat::util::elevation::is_elevated().unwrap() {
        eprintln!(
            "skipped: this test requires an unelevated token; the NTFS provider requires elevation"
        );
        return;
    }
    check_standalone_indexer_and_server("mft", 80).await;
}

async fn check_standalone_indexer_and_server(method: &str, count: usize) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("initial"), b"one").unwrap();
    // Pacing keeps this bounded fixture active long enough for a live frame.
    fs::create_dir(root.join("bulk")).unwrap();
    for number in 0..count {
        fs::write(root.join("bulk").join(format!("fixture-{number:04}")), b"x").unwrap();
    }
    let root = fs::canonicalize(root).unwrap();
    let stored_root = dunce::canonicalize(&root).unwrap();
    let data = fixture.path().join("state");
    let database = fixture.path().join("custom").join("index.sqlite3");
    let mut indexer = binary(fixture.path());
    indexer.env("ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND", "40");
    let _indexer = Server(
        indexer
            .args(["index", "--scan-method", method, "--root"])
            .arg(&root)
            .arg("--data-dir")
            .arg(&data)
            .arg("--index-file")
            .arg(&database)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            if let Ok(read) = Index::read_existing(&database)
                && let Ok(Some(directory)) = read.by_path(&stored_root, &stored_root.join("bulk"))
                && directory.direct_coverage == zdirstat::snapshot::Coverage::Complete
                && read
                    .by_path(&stored_root, &stored_root.join("initial"))
                    .unwrap()
                    .is_some()
                && read
                    .by_path(
                        &stored_root,
                        &stored_root
                            .join("bulk")
                            .join(format!("fixture-{:04}", count - 1)),
                    )
                    .unwrap()
                    .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("standalone indexer did not commit");
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--port", "0", "--index-file"])
            .arg(&database),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = client.status().await.unwrap();
            if status.progress.iter().any(|progress| {
                progress.root == stored_root
                    && progress.phase == zdirstat::api::RefreshPhase::Complete
                    && progress.observed > 0
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("server did not receive the standalone indexer's progress snapshot");
    let initial = client.snapshot(&root).await.unwrap();
    assert!(initial.snapshot.is_some());
    let page = client
        .directory(&zdirstat::api::DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 50,
            watermark: None,
        })
        .await
        .unwrap();
    assert!(
        page.children
            .iter()
            .any(|child| child.entry.path == stored_root.join("initial"))
    );
    let mut stream = client.subscribe(initial.watermark).await.unwrap();
    fs::write(root.join("new"), b"two").unwrap();
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            if let StreamEvent::Commit { commit } = stream.recv().await.unwrap()
                && commit.roots.iter().any(|delta| delta.root == stored_root && delta.entries.iter().any(|entry|
                    matches!(entry, zdirstat::index::EntryDelta::Upsert(value) if value.entry.path == stored_root.join("new"))))
            {
                break;
            }
        }
    })
    .await
    .expect("server did not publish the standalone indexer's commit");
    let snapshot = client
        .snapshot(&root)
        .await
        .unwrap()
        .snapshot
        .unwrap()
        .into_snapshot()
        .unwrap();
    assert!(
        snapshot
            .entries()
            .any(|entry| entry.path == stored_root.join("new"))
    );
    assert!(
        snapshot
            .entries()
            .any(|entry| entry.path == stored_root.join("initial"))
    );
    fs::remove_file(root.join("initial")).unwrap();

    // An independently started server must be able to ask the active writer
    // for a new scan and forward that scan's provisional frames.
    let watermark = client.snapshot(&root).await.unwrap().watermark;
    let mut previews = client.subscribe_preview(watermark).await.unwrap();
    let ticket = client.force_refresh(&root).await.unwrap();
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            if let StreamEvent::Preview {
                generation,
                instance,
                root: source,
                paged: Some(descriptor),
                ..
            } = previews.recv().await.unwrap()
                && generation == ticket.generation
                && instance == ticket.instance
                && source == stored_root
            {
                let page = client
                    .preview_directory(&zdirstat::api::PreviewDirectoryRequest {
                        instance,
                        root: source,
                        generation,
                        epoch: descriptor.epoch,
                        revision: descriptor.revision,
                        directory: None,
                        after: None,
                        before: None,
                        limit: 50,
                    })
                    .await
                    .unwrap();
                assert_eq!(page.page.directory.entry.path, stored_root);
                assert!(
                    page.page.children.iter().all(|entry| !entry.entry.stale),
                    "a fresh cross-process preview must not relabel stale entries as current"
                );
                assert!(
                    page.page
                        .children
                        .iter()
                        .all(|entry| entry.entry.path != stored_root.join("initial")),
                    "a fresh cross-process preview must not contain a deleted entry"
                );
                break;
            }
        }
    })
    .await
    .expect("standalone indexer did not publish the requested preview");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match client.force_refresh_status(&ticket).await.unwrap().state {
                zdirstat::api::ForceRefreshState::Pending => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                zdirstat::api::ForceRefreshState::Complete { .. } => break,
                zdirstat::api::ForceRefreshState::Failed { message } => {
                    panic!("forced scan failed: {message}")
                }
            }
        }
    })
    .await
    .expect("standalone forced refresh did not complete");
    let refreshed = client
        .snapshot(&root)
        .await
        .unwrap()
        .snapshot
        .unwrap()
        .into_snapshot()
        .unwrap();
    assert!(
        !refreshed
            .entries()
            .any(|entry| entry.path == stored_root.join("initial"))
    );
    assert!(
        refreshed
            .entries()
            .any(|entry| entry.path == stored_root.join("new"))
    );
}

#[tokio::test]
async fn standalone_fast_refresh_returns_the_committed_snapshot() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"one").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let database = fixture.path().join("index.sqlite3");
    let _indexer = Server(
        binary(fixture.path())
            .args(["index", "--scan-method", "walk", "--root"])
            .arg(&root)
            .arg("--data-dir")
            .arg(fixture.path().join("state"))
            .arg("--index-file")
            .arg(&database)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            if Index::read_existing(&database)
                .ok()
                .and_then(|read| read.snapshot(&root).ok().flatten())
                .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("standalone indexer did not commit");
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--port", "0", "--index-file"])
            .arg(&database),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    let snapshot = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match zdirstat::api::stream_forced_refresh(&client, &root, |_| {}).await {
                Ok(snapshot) => break snapshot,
                Err(error)
                    if error == "API returned 429: forced refresh is busy or unavailable" =>
                {
                    tokio::time::sleep(Duration::from_millis(100)).await
                }
                Err(error) => panic!("forced refresh failed: {error}"),
            }
        }
    })
    .await
    .expect("fast refresh did not finish");
    assert!(
        snapshot
            .entries()
            .any(|entry| entry.path == root.join("file"))
    );
}

#[tokio::test]
async fn websocket_preview_coalesces_bursts_and_delivers_latest_frame() {
    use zdirstat::{
        daemon::Preview, scan::NativeSnapshotProvider, snapshot::LocalSnapshotProvider,
    };

    let fixture = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(fixture.path()).unwrap();
    let index = Index::open(root.join("index.sqlite")).unwrap();
    let snapshot = NativeSnapshotProvider.open(&root).unwrap();
    let api = Api::new(index, Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let addr = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{addr}"), None, None).unwrap();
    let mut stream = client.subscribe_preview(Revision(0)).await.unwrap();

    api.preview(Preview::Snapshot {
        generation: 1,
        base: Revision(0),
        root: root.clone(),
        snapshot: snapshot.clone(),
    });
    tokio::time::timeout(WAIT, async {
        loop {
            if matches!(
                stream.recv().await.unwrap(),
                StreamEvent::Preview { generation: 1, .. }
            ) {
                break;
            }
        }
    })
    .await
    .expect("first preview did not arrive");
    let first = tokio::time::Instant::now();
    for generation in 2..=121 {
        api.preview(Preview::Snapshot {
            generation,
            base: Revision(0),
            root: root.clone(),
            snapshot: snapshot.clone(),
        });
    }
    let generation = tokio::time::timeout(WAIT, async {
        loop {
            if let StreamEvent::Preview { generation, .. } = stream.recv().await.unwrap() {
                break generation;
            }
        }
    })
    .await
    .expect("coalesced preview did not arrive");
    assert_eq!(generation, 121);
    assert!(first.elapsed() >= Duration::from_millis(400));
    server.abort();
}

#[tokio::test]
async fn foreground_index_streams_a_fresh_forced_refresh() {
    check_foreground_index_streams_a_fresh_forced_refresh("walk").await;
}

#[cfg(windows)]
#[tokio::test]
async fn foreground_mft_fallback_streams_a_fresh_forced_refresh() {
    check_foreground_index_streams_a_fresh_forced_refresh("mft").await;
}

async fn check_foreground_index_streams_a_fresh_forced_refresh(method: &str) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    for number in 0..250 {
        fs::write(root.join(format!("file-{number:04}")), b"test").unwrap();
    }
    let root = dunce::canonicalize(root).unwrap();
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args([
                "server",
                "--index",
                "--scan-method",
                method,
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(fixture.path().join("index"))
            .arg("--root")
            .arg(&root),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    wait_for_initial_scan(&client).await;
    let response = client.snapshot(&root).await.unwrap();
    let revision = response.watermark;
    let committed = response.snapshot.unwrap().into_snapshot().unwrap();
    let mut stream = client.subscribe_preview(revision).await.unwrap();
    let ticket = client.force_refresh(&root).await.unwrap();
    let preview = tokio::time::timeout(Duration::from_secs(20), async {
        let mut poll = tokio::time::interval(Duration::from_millis(50));
        loop {
            tokio::select! {
            event = stream.recv() => {
            if let StreamEvent::Preview {
                root: source,
                base,
                generation,
                instance,
                paged: Some(descriptor),
                ..
            } = event.unwrap()
                && source == root
                && base == revision
                && generation == ticket.generation
                && instance == ticket.instance
            {
                let request = zdirstat::api::PreviewDirectoryRequest {
                    instance,
                    root: source,
                    generation,
                    epoch: descriptor.epoch,
                    revision: descriptor.revision,
                    directory: None,
                    after: None,
                    before: None,
                    limit: 50,
                };
                if let Ok(page) = client.preview_directory(&request).await {
                    break Some(page);
                }
            }
            }
            _ = poll.tick() => {
                match client.force_refresh_status(&ticket).await.unwrap().state {
                    zdirstat::api::ForceRefreshState::Pending => {}
                    zdirstat::api::ForceRefreshState::Complete { .. } => break None,
                    zdirstat::api::ForceRefreshState::Failed { message } => panic!("forced scan failed: {message}"),
                }
            }
            }
        }
    })
    .await
    .expect("refresh did not publish a preview or complete");
    if let Some(preview) = preview {
        assert_eq!(preview.page.directory.entry.id, committed.root().id);
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let status = client.force_refresh_status(&ticket).await.unwrap();
            assert_eq!(dunce::simplified(&status.root), dunce::simplified(&root));
            match status.state {
                zdirstat::api::ForceRefreshState::Pending => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                zdirstat::api::ForceRefreshState::Complete { watermark } => {
                    assert!(watermark >= revision);
                    break;
                }
                zdirstat::api::ForceRefreshState::Failed { message } => {
                    panic!("forced scan failed: {message}")
                }
            }
        }
    })
    .await
    .expect("forced scan did not complete");
    let old_instance = zdirstat::api::ForceRefreshTicket {
        generation: ticket.generation,
        instance: "old-service-instance".into(),
    };
    assert!(matches!(
        client.force_refresh_status(&old_instance).await,
        Err(Error::Response { status: 404, .. })
    ));
    fs::remove_file(root.join("file-0000")).unwrap();
    fs::write(root.join("new-file"), b"new").unwrap();
    let refreshed = tokio::time::timeout(
        Duration::from_secs(30),
        zdirstat::api::stream_forced_refresh_paged(&client, &root, |update| {
            if let zdirstat::api::ForcedRefreshUpdate::Preview(snapshot) = &update {
                assert!(
                    !snapshot
                        .entries()
                        .any(|entry| entry.path == root.join("file-0000"))
                );
            }
            if let zdirstat::api::ForcedRefreshUpdate::Paged {
                page: Some(page), ..
            } = &update
            {
                assert!(
                    !page
                        .page
                        .children
                        .iter()
                        .any(|entry| entry.entry.path == root.join("file-0000"))
                );
            }
        }),
    )
    .await
    .expect("ticketed client refresh timed out")
    .unwrap();
    let zdirstat::api::ForcedRefreshResult::Snapshot {
        snapshot: refreshed,
        ..
    } = refreshed
    else {
        panic!("small fixture unexpectedly required a paged final result");
    };
    assert!(
        refreshed
            .entries()
            .any(|entry| entry.path == root.join("new-file"))
    );
    assert!(
        !refreshed
            .entries()
            .any(|entry| entry.path == root.join("file-0000"))
    );
    fs::write(root.join("cli-refresh-file"), b"new from cli").unwrap();
    let command_dir = fixture.path().to_path_buf();
    let command_root = root.clone();
    let command_endpoint = endpoint.clone();
    let output = tokio::time::timeout(
        Duration::from_secs(45),
        tokio::task::spawn_blocking(move || {
            binary(&command_dir)
                .args([
                    "--server",
                    &command_endpoint,
                    "--indexed",
                    "--refresh-index",
                ])
                .arg(command_root)
                .output()
                .unwrap()
        }),
    )
    .await
    .expect("CLI refresh timed out")
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cli_snapshot = client
        .snapshot(&root)
        .await
        .unwrap()
        .snapshot
        .unwrap()
        .into_snapshot()
        .unwrap();
    assert!(
        cli_snapshot
            .entries()
            .any(|entry| entry.path == root.join("cli-refresh-file"))
    );
    // The refresh endpoint accepts a configured root, while the user may
    // select a directory within it. The CLI must refresh the root and then
    // render only the newly observed subtree.
    let nested = root.join("selected-subtree");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("fresh-scoped-file"), b"scoped bytes").unwrap();
    let command_dir = fixture.path().to_path_buf();
    let command_endpoint = endpoint.clone();
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::task::spawn_blocking(move || {
            binary(&command_dir)
                .args([
                    "--server",
                    &command_endpoint,
                    "--indexed",
                    "--refresh-index",
                    "--metric",
                    "apparent",
                ])
                .arg(nested)
                .output()
                .unwrap()
        }),
    )
    .await
    .expect("scoped CLI refresh timed out")
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("fresh-scoped-file"), "{text}");
    assert!(!text.contains("cli-refresh-file"), "{text}");
}

#[tokio::test]
async fn standalone_mft_index_reports_walk_fallback() {
    #[cfg(windows)]
    if zdirstat::util::elevation::is_elevated().unwrap() {
        eprintln!(
            "skipped: this test requires an unelevated token; the NTFS provider requires elevation"
        );
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let database = fixture.path().join("state").join("index.sqlite3");
    let mut indexer = binary(fixture.path())
        .args(["index", "--scan-method", "mft", "--root"])
        .arg(&root)
        .arg("--data-dir")
        .arg(fixture.path().join("state"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if Index::read_existing(&database)
                .ok()
                .and_then(|read| read.snapshot(&root).ok().flatten())
                .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    indexer.kill().unwrap();
    let output = indexer.wait_with_output().unwrap();
    finished.expect("standalone walk fallback did not finish");
    assert!(String::from_utf8_lossy(&output.stderr).contains("direct MFT unavailable"));
}

#[tokio::test]
async fn foreground_mft_server_selects_direct_or_walk_without_duplicate_indexing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("tree");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("visible"), b"data").unwrap();
    let root = fs::canonicalize(root).unwrap();
    let (_server, endpoint) = Server::start(
        binary(temp.path())
            .args([
                "server",
                "--index",
                "--scan-method",
                "mft",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(temp.path().join("data"))
            .arg("--root")
            .arg(&root),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    let direct = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let direct = client.direct_mft_roots().await.unwrap();
            if direct.iter().any(|item| {
                item.startup.phase == zdirstat::api::direct::mft::DirectStartupPhase::Ready
            }) {
                break true;
            }
            let status = client.status().await.unwrap();
            if status
                .progress
                .iter()
                .any(|item| item.message.as_deref() == Some("Using filesystem walk"))
                || (direct.is_empty()
                    && status
                        .progress
                        .iter()
                        .any(|item| item.phase == zdirstat::api::RefreshPhase::Complete))
            {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("neither direct source nor walk fallback became ready");
    if direct {
        assert!(client.snapshot(&root).await.unwrap().snapshot.is_none());
    } else {
        assert!(client.direct_mft_roots().await.unwrap().is_empty());
        wait_for_initial_scan(&client).await;
        let snapshot = client
            .snapshot(&root)
            .await
            .unwrap()
            .snapshot
            .unwrap()
            .into_snapshot()
            .unwrap();
        assert!(
            snapshot
                .entries()
                .any(|entry| entry.path.ends_with("visible"))
        );
    }
}

#[tokio::test]
async fn foreground_binary_and_indexed_clients_share_committed_state() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let root = dir.join("tree with spaces");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("initial.txt"), b"123456789").unwrap();
    #[cfg(target_os = "linux")]
    let native_name = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(b"native-\xFF".to_vec())
    };
    #[cfg(not(target_os = "linux"))]
    let native_name = std::ffi::OsString::from("native-λ");
    fs::write(root.join(&native_name), b"!").unwrap();
    let state = dir.join("database");
    let start = |command: &mut Command| {
        command
            .args(["server", "--index", "--port", "0", "--data-dir"])
            .arg(&state)
            .arg("--root")
            .arg(&root);
    };
    let mut command = binary(dir);
    start(&mut command);
    let (server, endpoint) = Server::start(&mut command);
    let client = Client::new(&endpoint, None, None).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    let initial = client.status().await.unwrap();
    assert_eq!(initial.pid, server.0.id());
    assert_eq!(
        dunce::simplified(&initial.roots[0].root),
        dunce::simplified(&root)
    );
    wait_for_initial_scan(&client).await;
    assert!(client.snapshot(&root).await.unwrap().snapshot.is_some());
    assert!(matches!(
        client.refresh(dir).await,
        Err(Error::Response { status: 403, .. })
    ));
    let port = url::Url::parse(&endpoint).unwrap().port().unwrap();
    let browser =
        get_status_with_headers(port, "Host: localhost\r\nOrigin: https://example.test\r\n").await;
    assert!(browser.starts_with("HTTP/1.1 403"));
    let rebound = get_status_with_headers(port, "Host: example.test\r\n").await;
    assert!(rebound.starts_with("HTTP/1.1 403"));
    let foreign = if cfg!(windows) { "unix" } else { "utf16le" };
    let mismatched = get_status_with_headers(
        port,
        &format!("Host: localhost\r\nx-zdirstat-path-format: {foreign}\r\n"),
    )
    .await;
    assert!(mismatched.starts_with("HTTP/1.1 400") && mismatched.contains("incompatible_paths"));
    if TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
        let ipv6 = Client::new(&format!("http://[::1]:{port}"), None, None).unwrap();
        assert_eq!(ipv6.status().await.unwrap().pid, initial.pid);
    }

    let config = dir.join("selected.toml");
    fs::write(&config, format!("[api]\nendpoint = {endpoint:?}\n")).unwrap();
    let map = binary(dir)
        .args(["--server", &endpoint, "--api-config"])
        .arg(&config)
        .args(["--metric", "apparent", "--color", "never", "--age", "birth"])
        .arg(
            Path::new("tree with spaces")
                .join("..")
                .join("tree with spaces"),
        )
        .output()
        .unwrap();
    assert!(
        map.status.success(),
        "{}",
        String::from_utf8_lossy(&map.stderr)
    );
    let map = String::from_utf8_lossy(&map.stdout);
    assert!(map.contains("Apparent: 10 B"), "{map}");
    assert!(map.contains("Birth:"), "{map}");
    assert!(map.contains("Earliest known descendant creation"), "{map}");
    let old = client.snapshot(&root).await.unwrap();
    assert!(old.watermark >= Revision(1));
    let snapshot = old.snapshot.unwrap().into_snapshot().unwrap();
    let breakdown = zdirstat::map::ModificationBytes::for_directory(
        &snapshot,
        snapshot.root().id,
        zdirstat::snapshot::ByteMetric::Apparent,
    )
    .unwrap();
    assert_eq!(breakdown.recent, 10);
    assert!(
        snapshot
            .entries()
            .any(|entry| entry.path.file_name() == Some(native_name.as_os_str()))
    );

    // Add a path while no stream is subscribed. A redirected TUI fails the
    // terminal check before starting its live worker.
    fs::write(root.join("added-with-no-subscriber"), b"more bytes").unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            let observed = client
                .snapshot(&root)
                .await
                .unwrap()
                .snapshot
                .and_then(|snapshot| snapshot.into_snapshot().ok())
                .is_some_and(|snapshot| {
                    snapshot
                        .entries()
                        .any(|entry| entry.path.ends_with("added-with-no-subscriber"))
                });
            if observed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("foreground server did not index the watched file");
    let tui = binary(dir)
        .args(["--tui", "--server", &endpoint])
        .arg(&root)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&tui.stderr).contains("interactive terminal"));
    assert!(matches!(
        client.refresh(&root).await.unwrap(),
        RefreshReply::Queued | RefreshReply::AlreadyPending | RefreshReply::Fresh
    ));

    let mut contender = binary(dir);
    start(&mut contender);
    let contention = contender.output().unwrap();
    assert!(!contention.status.success());
    assert!(String::from_utf8_lossy(&contention.stderr).contains("another zdirstat writer"));

    tokio::time::timeout(WAIT, async {
        loop {
            let status = client.status().await.unwrap();
            if status.watermark >= Revision(2)
                && status
                    .progress
                    .iter()
                    .any(|item| item.phase == zdirstat::api::RefreshPhase::Complete)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let latest = client.snapshot(&root).await.unwrap();
    assert!(latest.watermark >= Revision(2));

    drop(server);
    let unavailable = binary(dir)
        .args(["--server", &endpoint])
        .arg(&root)
        .output()
        .unwrap();
    assert!(!unavailable.status.success());
    assert!(String::from_utf8_lossy(&unavailable.stderr).contains("Start zdirstat server"));
    let mut restart = binary(dir);
    start(&mut restart);
    let (_server, endpoint) = Server::start(&mut restart);
    let client = Client::new(&endpoint, None, None).unwrap();
    let mut late = client.subscribe(Revision(0)).await.unwrap();
    assert_eq!(next_commit(&mut late).await.revision, Revision(1));
    let mut found = false;
    loop {
        let caught_up = next_commit(&mut late).await;
        found |= caught_up
            .roots
            .iter()
            .flat_map(|root| &root.entries)
            .any(|delta| {
                matches!(delta, zdirstat::index::EntryDelta::Upsert(entry)
                if entry.entry.path.ends_with("added-with-no-subscriber"))
            });
        if caught_up.revision >= latest.watermark {
            break;
        }
    }
    assert!(found);
    let reopened = client.snapshot(&root).await.unwrap();
    assert!(reopened.watermark >= latest.watermark);
    assert!(
        reopened
            .snapshot
            .unwrap()
            .into_snapshot()
            .unwrap()
            .entries()
            .any(|entry| entry.path.ends_with("added-with-no-subscriber"))
    );
}

#[tokio::test]
async fn deferred_stream_acknowledges_only_the_applied_revision() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("scan");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), "contents").unwrap();
    let root = fs::canonicalize(root).unwrap();
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--index", "--port", "0", "--data-dir"])
            .arg(fixture.path().join("index"))
            .arg("--root")
            .arg(&root),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    let mut stream = client.subscribe(Revision(0)).await.unwrap();
    let commit = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let StreamEvent::Commit { commit } = stream.recv_deferred().await.unwrap() {
                break commit;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(commit.revision, Revision(1));
    assert!(stream.recv_deferred().await.is_err());
    assert!(stream.acknowledge(Revision(2)).await.is_err());
    stream.acknowledge(commit.revision).await.unwrap();
    assert!(stream.acknowledge(commit.revision).await.is_err());
    let mut abandoned = client.subscribe(Revision(0)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let StreamEvent::Commit { commit } = abandoned.recv_deferred().await.unwrap() {
                assert_eq!(commit.revision, Revision(1));
                break;
            }
        }
    })
    .await
    .unwrap();
    // A failed local application must reconnect from its applied watermark,
    // rather than treating a received but unacknowledged revision as applied.
    drop(abandoned);
    let mut replay = client.subscribe(Revision(0)).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(15), next_commit(&mut replay))
            .await
            .unwrap()
            .revision,
        Revision(1)
    );
}

#[tokio::test]
async fn confirmed_cleanup_refreshes_the_committed_map_for_live_subscribers() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("scan");
    fs::create_dir(&root).unwrap();
    let removed = root.join("remove-me");
    fs::write(&removed, "temporary").unwrap();
    fs::write(root.join("keep"), "retained").unwrap();
    let root = dunce::canonicalize(&root).unwrap();
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--index", "--port", "0", "--data-dir"])
            .arg(fixture.path().join("index"))
            .arg("--root")
            .arg(&root),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    wait_for_initial_scan(&client).await;
    let initial = client.snapshot(&root).await.unwrap();
    let removed_id = initial
        .snapshot
        .unwrap()
        .into_snapshot()
        .unwrap()
        .entries()
        .find(|entry| entry.path.ends_with("remove-me"))
        .unwrap()
        .id;
    let mut stream = client.subscribe(initial.watermark).await.unwrap();

    let mut child = binary(fixture.path())
        .args(["cleanup", "--path", "remove-me", "--root"])
        .arg(&root)
        .args([
            "--execute",
            "--permanent",
            "--refresh-index",
            "--endpoint",
            &endpoint,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"DELETE PERMANENTLY\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!removed.exists());
    assert!(root.join("keep").exists());

    let updated = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let commit = next_commit(&mut stream).await;
            if commit.roots.iter().flat_map(|delta| &delta.entries).any(|entry|
                matches!(entry, zdirstat::index::EntryDelta::Remove(id) if *id == removed_id)) {
                break commit;
            }
        }
    })
    .await
    .expect("cleanup removal was not published");
    // Watcher reconciliation can publish another revision between snapshot
    // and page requests. Query the snapshot's own watermark, and retry a
    // changed watermark rather than treating normal concurrent commits as a
    // cleanup failure.
    let children = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let response = client.snapshot(&root).await.unwrap();
            assert!(response.watermark >= updated.revision);
            let snapshot = response.snapshot.unwrap().into_snapshot().unwrap();
            assert_eq!(snapshot.entries().len(), 2);
            assert!(snapshot.entries().any(|entry| entry.path.ends_with("keep")));
            assert!(
                !snapshot
                    .entries()
                    .any(|entry| entry.path.ends_with("remove-me"))
            );
            match client
                .query(&QueryRequest {
                    root: root.clone(),
                    watermark: Some(response.watermark),
                    query: Query::Page {
                        after: None,
                        limit: 1,
                        filter: PageFilter::Children {
                            directory: snapshot.root().id,
                        },
                    },
                })
                .await
            {
                Ok(children) => {
                    assert_eq!(children.watermark, response.watermark);
                    break children;
                }
                Err(Error::Response {
                    status: 409,
                    ref code,
                    ..
                }) if code == "watermark_changed" => tokio::task::yield_now().await,
                Err(error) => panic!("cleanup page query failed: {error}"),
            }
        }
    })
    .await
    .expect("cleanup index never reached a stable revision");
    assert!(children.next.is_none());
    assert_eq!(children.entries.len(), 1);
    assert_eq!(children.entries[0].entry.path, root.join("keep"));
}

struct FakeRefresh(PathBuf);

impl Refresh for FakeRefresh {
    fn roots(&self) -> Vec<PathBuf> {
        vec![self.0.clone()]
    }

    fn request(&self, _: &Path) -> RefreshReply {
        RefreshReply::Fresh
    }
}

struct HeldPreviewRefresh {
    root: PathBuf,
    completion: std::sync::Mutex<Option<zdirstat::api::ReconcileCompletion>>,
}

impl Refresh for HeldPreviewRefresh {
    fn roots(&self) -> Vec<PathBuf> {
        vec![self.root.clone()]
    }

    fn request(&self, _: &Path) -> RefreshReply {
        RefreshReply::Fresh
    }

    fn force(&self, root: &Path, completion: zdirstat::api::ReconcileCompletion) -> Option<u64> {
        if root != self.root {
            return None;
        }
        *self.completion.lock().unwrap() = Some(completion);
        Some(1)
    }
}

#[tokio::test]
async fn forced_preview_survives_another_roots_commit() {
    use zdirstat::{
        api::ForcedRefreshUpdate, daemon::Preview, scan::NativeSnapshotProvider,
        snapshot::LocalSnapshotProvider,
    };

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("root");
    let other = fixture.path().join("other");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(root.join("fresh"), b"data").unwrap();
    let root = fs::canonicalize(root).unwrap();
    let other = fs::canonicalize(other).unwrap();
    let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
    let initial = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    assert_eq!(
        index.commit(&[initial]).unwrap().unwrap().revision,
        Revision(1)
    );
    let snapshot = NativeSnapshotProvider.open(&root).unwrap();
    let refresh = Arc::new(HeldPreviewRefresh {
        root: root.clone(),
        completion: std::sync::Mutex::new(None),
    });
    let api = Api::new(index.clone(), refresh.clone()).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let addr = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{addr}"), None, None).unwrap();
    let (updates, mut received) = tokio::sync::mpsc::unbounded_channel();
    let scan_root = root.clone();
    let task = tokio::spawn(async move {
        zdirstat::api::stream_forced_refresh(&client, &scan_root, |update| match update {
            ForcedRefreshUpdate::Preview(_) => {
                let _ = updates.send(1);
            }
            ForcedRefreshUpdate::Committed {
                watermark: Revision(2),
            } => {
                let _ = updates.send(2);
            }
            _ => {}
        })
        .await
    });
    tokio::time::timeout(WAIT, async {
        loop {
            let admitted = refresh.completion.lock().unwrap().is_some();
            if admitted {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("forced refresh was not admitted");
    api.preview(Preview::Snapshot {
        generation: 1,
        base: Revision(1),
        root: root.clone(),
        snapshot: snapshot.clone(),
    });
    assert_eq!(
        tokio::time::timeout(WAIT, received.recv()).await.unwrap(),
        Some(1)
    );

    fs::write(other.join("change"), b"other root").unwrap();
    let scan = index
        .scan(&other, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let commit = index.commit(&[scan]).unwrap().unwrap();
    assert_eq!(commit.revision, Revision(2));
    api.publish(&[commit]).unwrap();
    assert_eq!(
        tokio::time::timeout(WAIT, received.recv()).await.unwrap(),
        Some(2)
    );
    api.preview(Preview::Snapshot {
        generation: 1,
        base: Revision(1),
        root: root.clone(),
        snapshot,
    });
    assert_eq!(
        tokio::time::timeout(WAIT, received.recv())
            .await
            .expect("preview was lost after an unrelated commit"),
        Some(1)
    );
    refresh
        .completion
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .send(Ok(()))
        .unwrap();
    tokio::time::timeout(WAIT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn query_pins_pages_and_stream_recovers_across_failed_and_delayed_publication() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("tree");
    fs::create_dir(&root).unwrap();
    let file = root.join("initial.TXT");
    fs::write(&file, b"original").unwrap();
    let db = temp.path().join("index.sqlite3");
    let index = Index::open(&db).unwrap();
    let initial = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[initial]).unwrap().unwrap();
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api.clone())
    .await
    .unwrap();
    let addr = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{addr}"), None, None).unwrap();
    let mut stream = client.subscribe(Revision(0)).await.unwrap();
    assert_eq!(next_commit(&mut stream).await.revision, Revision(1));
    let page = |after, watermark, filter| QueryRequest {
        root: root.clone(),
        watermark,
        query: Query::Page {
            after,
            limit: 1,
            filter,
        },
    };
    let first_page = client
        .query(&page(None, None, PageFilter::All))
        .await
        .unwrap();
    assert_eq!(first_page.entries.len(), 1);
    let last_page = client
        .query(&page(first_page.next, Some(Revision(1)), PageFilter::All))
        .await
        .unwrap();
    assert_eq!(last_page.entries[0].entry.path, file);
    assert_eq!(last_page.next, None);
    let directory = client
        .directory(&zdirstat::api::DirectoryRequest {
            root: root.clone(),
            directory: Some(first_page.entries[0].entry.id),
            after: None,
            before: None,
            limit: 1,
            watermark: Some(first_page.watermark),
        })
        .await
        .unwrap();
    assert_eq!(directory.watermark, first_page.watermark);
    assert_eq!(directory.directory.entry.path, root);
    assert_eq!(directory.directory.entry.descendants.files, 1);
    assert_eq!(directory.children, last_page.entries);
    assert_eq!(directory.next, None);
    let chunk = client
        .commit_chunk(zdirstat::api::CommitChunkRequest {
            revision: Revision(1),
            ordinal: 0,
        })
        .await
        .unwrap();
    assert_eq!(chunk.revision, Revision(1));
    assert_eq!(chunk.ordinal, 0);
    assert!(!chunk.data.is_empty());
    assert_eq!(chunk.encoded_bytes, chunk.data.len() as u64);
    assert!(matches!(
        client
            .commit_chunk(zdirstat::api::CommitChunkRequest {
                revision: Revision(1),
                ordinal: 1,
            })
            .await,
        Err(Error::Response { status: 404, .. })
    ));

    let filtered = client
        .query(&page(
            None,
            None,
            PageFilter::Extension {
                suffix: "txt".into(),
            },
        ))
        .await
        .unwrap();
    assert_eq!(filtered.entries, last_page.entries);
    let lookup = |query| QueryRequest {
        root: root.clone(),
        watermark: Some(Revision(1)),
        query,
    };
    let by_path = client
        .query(&lookup(Query::ByPath { path: file.clone() }))
        .await
        .unwrap();
    assert_eq!(by_path.entries, last_page.entries);
    let id = by_path.entries[0].entry.id;
    let by_id = client.query(&lookup(Query::Entry { id })).await.unwrap();
    assert_eq!(by_id.entries, by_path.entries);
    let ancestors = client.query(&lookup(Query::Ancestry { id })).await.unwrap();
    assert_eq!(ancestors.entries[0].entry.id, id);
    assert_eq!(ancestors.entries[1].entry.path, root);

    let summary = client
        .type_summary(&zdirstat::api::TypeSummaryRequest {
            root: root.clone(),
            browse_id: ancestors.entries[1].entry.id,
            watermark: Revision(1),
            after: None,
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(summary.watermark, Revision(1));
    assert_eq!(summary.cohorts.len(), 1);
    assert_eq!(
        summary.cohorts[0].key,
        zdirstat::api::TypeKey::Extension("txt".into())
    );
    assert_eq!(summary.cohorts[0].files, 1);
    let members = client
        .type_members(&zdirstat::api::TypeMembersRequest {
            root: root.clone(),
            browse_id: ancestors.entries[1].entry.id,
            watermark: Revision(1),
            keys: vec![summary.cohorts[0].key.clone()],
            after: None,
            limit: 1,
        })
        .await
        .unwrap();
    assert_eq!(members.entries.len(), 1);
    assert_eq!(members.entries[0].indexed.entry.path, file);
    assert_eq!(members.entries[0].ancestry.last().unwrap().entry.path, root);
    assert!(members.next.is_none());

    let writer = rusqlite::Connection::open(&db).unwrap();
    writer
        .execute_batch("BEGIN IMMEDIATE; DELETE FROM entries;")
        .unwrap();
    // Reads use their committed WAL view even while uncommitted changes exist.
    let cached = tokio::time::timeout(WAIT, client.snapshot(&root))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cached.watermark, Revision(1));
    assert_eq!(cached.snapshot.unwrap().entries.len(), 2);
    writer.execute_batch("ROLLBACK; CREATE TRIGGER refuse_commit BEFORE INSERT ON commits BEGIN SELECT RAISE(ABORT, 'test rollback'); END;").unwrap();
    let remove = Update::changes(
        root.clone(),
        Revision(1),
        vec![Change::Remove {
            path: file,
            at: SystemTime::now(),
        }],
    );
    assert!(index.commit(std::slice::from_ref(&remove)).is_err());
    assert_eq!(client.status().await.unwrap().watermark, Revision(1));
    assert_eq!(
        client
            .query(&page(
                None,
                None,
                PageFilter::Extension {
                    suffix: "txt".into()
                }
            ))
            .await
            .unwrap()
            .entries
            .len(),
        1
    );
    writer.execute_batch("DROP TRIGGER refuse_commit").unwrap();

    let committed = index.commit(&[remove]).unwrap().unwrap();
    assert_eq!(committed.revision, Revision(2));
    let error = client
        .query(&page(first_page.next, Some(Revision(1)), PageFilter::All))
        .await
        .unwrap_err();
    assert!(error.watermark_changed());
    assert_eq!(
        client
            .snapshot(&root)
            .await
            .unwrap()
            .snapshot
            .unwrap()
            .entries
            .len(),
        1
    );
    // SQLite has committed; subscribers wait for the writer's publication stage.
    assert!(
        tokio::time::timeout(Duration::from_millis(80), next_commit(&mut stream))
            .await
            .is_err()
    );
    assert!(api.publish_revisions(&[Revision(3)]).is_err());
    assert!(api.publish_revisions(&[Revision(2), Revision(2)]).is_err());
    api.publish_revisions(&[committed.revision]).unwrap();
    api.publish(std::slice::from_ref(&committed)).unwrap();
    assert_eq!(next_commit(&mut stream).await, committed);
    drop(stream);

    let stale_summary = client
        .type_summary(&zdirstat::api::TypeSummaryRequest {
            root: root.clone(),
            browse_id: ancestors.entries[1].entry.id,
            watermark: Revision(1),
            after: None,
            limit: 10,
        })
        .await
        .unwrap_err();
    assert!(matches!(stale_summary, Error::Response { status: 409, .. }));
    let stale_members = client
        .type_members(&zdirstat::api::TypeMembersRequest {
            root: root.clone(),
            browse_id: ancestors.entries[1].entry.id,
            watermark: Revision(1),
            keys: vec![zdirstat::api::TypeKey::Extension("txt".into())],
            after: None,
            limit: 10,
        })
        .await
        .unwrap_err();
    assert!(matches!(stale_members, Error::Response { status: 409, .. }));

    let mut reconnect = client.subscribe(Revision(1)).await.unwrap();
    assert_eq!(next_commit(&mut reconnect).await.revision, Revision(2));
    let mut ahead = client.subscribe(Revision(99)).await.unwrap();
    assert_eq!(
        ahead.recv().await.unwrap(),
        StreamEvent::Resnapshot {
            watermark: Revision(2),
            reason: Gap::Ahead
        }
    );

    writer
        .execute("DELETE FROM commits WHERE revision = 1", [])
        .unwrap();
    let mut missing = client.subscribe(Revision(0)).await.unwrap();
    loop {
        if let StreamEvent::Resnapshot { watermark, reason } = missing.recv().await.unwrap() {
            assert_eq!((watermark, reason), (Revision(2), Gap::Missing));
            break;
        }
    }
    writer
        .execute(
            "UPDATE commits SET payload_size = 16777217 WHERE revision = 2",
            [],
        )
        .unwrap();
    let mut oversized = client.subscribe(Revision(1)).await.unwrap();
    loop {
        if let StreamEvent::Resnapshot { watermark, reason } = oversized.recv().await.unwrap() {
            assert_eq!((watermark, reason), (Revision(2), Gap::OversizedCommit));
            break;
        }
    }
    server.abort();
}

#[tokio::test]
async fn bounded_websocket_admission_releases_idle_slots() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let index = Index::open(root.join("index.sqlite3")).unwrap();
    let api = Api::new(index, Arc::new(FakeRefresh(root))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let mut idle_subscribers = Vec::new();
    for _ in 0..32 {
        idle_subscribers.push(client.subscribe(Revision(0)).await.unwrap());
    }
    assert!(matches!(
        client.subscribe(Revision(0)).await,
        Err(Error::Response { status: 503, .. })
    ));
    assert_eq!(client.status().await.unwrap().watermark, Revision(0));
    idle_subscribers.clear();
    tokio::time::timeout(WAIT, async {
        loop {
            match client.subscribe(Revision(0)).await {
                Ok(mut stream) => {
                    assert_eq!(
                        stream.recv().await.unwrap(),
                        StreamEvent::Ready {
                            watermark: Revision(0)
                        }
                    );
                    break;
                }
                Err(Error::Response { status: 503, .. }) => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                Err(error) => panic!("{error}"),
            }
        }
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test]
async fn encrypted_tls_startup_authentication_and_trust_use_the_real_binary() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let root = dir.join("source");
    fs::create_dir(&root).unwrap();
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let certfile = dir.join("cert.pem");
    fs::write(&certfile, cert.pem()).unwrap();
    let key = dir.join("key.pem");
    let password = "--throwaway-test-credential";
    let encoded = signing_key.serialize_der();
    let encrypted = PrivateKeyInfoRef::from_der(&encoded)
        .unwrap()
        .to_pkcs8_encrypted_pem(password, LineEnding::LF)
        .unwrap();
    fs::write(&key, encrypted.as_bytes()).unwrap();
    let token = dir.join("token");
    fs::write(&token, "test-bearer-from-file\r\n").unwrap();
    let password_file = dir.join("password");
    fs::write(&password_file, format!("{password}\n")).unwrap();

    let tls = |command: &mut Command, state: &str| {
        command
            .args(["server", "--index"])
            .arg("--data-dir")
            .arg(dir.join(state))
            .arg("--root")
            .arg(&root)
            .arg("--tls-cert")
            .arg(&certfile)
            .arg("--tls-key")
            .arg(&key)
            .arg("--token-file")
            .arg(&token);
    };
    let mut command = binary(dir);
    tls(&mut command, "live");
    let (_live, endpoint) = Server::start(
        command
            .args(["--port", "0", "--tls-key-password-file"])
            .arg(&password_file),
    );
    let address = url::Url::parse(&endpoint).unwrap();
    assert_eq!(address.scheme(), "https");
    let client = Client::new(&endpoint, Some(&token), Some(&certfile)).unwrap();
    let mut wss = client.subscribe(Revision(0)).await.unwrap();
    assert!(matches!(
        wss.recv().await.unwrap(),
        StreamEvent::Ready { .. }
    ));
    let root = fs::canonicalize(root.clone()).unwrap();
    assert_eq!(next_commit(&mut wss).await.revision, Revision(1));
    let unauthenticated = Client::new(&endpoint, None, Some(&certfile)).unwrap();
    assert!(matches!(
        unauthenticated.status().await,
        Err(Error::Response { status: 401, .. })
    ));
    assert!(matches!(
        unauthenticated.subscribe(Revision(0)).await,
        Err(Error::Response { status: 401, .. })
    ));
    let untrusted = Client::new(&endpoint, Some(&token), None).unwrap();
    assert!(matches!(untrusted.status().await, Err(Error::Transport(_))));
    assert!(matches!(
        untrusted.subscribe(Revision(0)).await,
        Err(Error::Transport(_))
    ));
    let mut inline = binary(dir);
    tls(&mut inline, "inline-password");
    let (_inline, inline_endpoint) =
        Server::start(inline.args(["--port", "0", "--tls-key-password", password]));
    let inline = Client::new(&inline_endpoint, Some(&token), Some(&certfile)).unwrap();
    inline.status().await.unwrap();

    let root = root.as_path();
    let separated_secret = "wrong password WITH spaces";
    let mut wrong = binary(dir);
    tls(&mut wrong, "wrong-password");
    let failed = wrong
        .args([
            "--port",
            &address.port().unwrap().to_string(),
            "--tls-key-password",
            separated_secret,
        ])
        .output()
        .unwrap();
    let failure = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success());
    assert!(
        failure.contains("cannot unlock encrypted PKCS#8 TLS key"),
        "{failure}"
    );
    assert!(!failure.contains(separated_secret));
    assert!(failed.stdout.is_empty());

    let other = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let other_cert = dir.join("other.pem");
    fs::write(&other_cert, other.cert.pem()).unwrap();
    let failed = binary(dir)
        .args([
            "server",
            "--index",
            "--port",
            &address.port().unwrap().to_string(),
            "--data-dir",
        ])
        .arg(dir.join("wrong-pair"))
        .arg("--root")
        .arg(root)
        .arg("--tls-cert")
        .arg(other_cert)
        .arg("--tls-key")
        .arg(&key)
        .arg(format!("--tls-key-password={password}"))
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let failure = String::from_utf8_lossy(&failed.stderr);
    assert!(
        failure.contains("invalid TLS certificate and key pair"),
        "{failure}"
    );
    assert!(!failure.contains(password));
}

#[test]
fn explicit_bind_failures_and_argument_errors_are_actionable() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = occupied.local_addr().unwrap().port().to_string();
    let failed = binary(dir)
        .args([
            "server",
            "--index",
            "--address",
            "127.0.0.1",
            "--port",
            &port,
            "--data-dir",
        ])
        .arg(dir.join("occupied"))
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let error = String::from_utf8_lossy(&failed.stderr);
    assert!(
        error.contains(&format!("cannot bind zdirstat API at 127.0.0.1:{port}")),
        "{error}"
    );

    if let Ok(occupied) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)) {
        let port = occupied.local_addr().unwrap().port().to_string();
        let failed = binary(dir)
            .args([
                "server",
                "--index",
                "--address6",
                "::1",
                "--port",
                &port,
                "--data-dir",
            ])
            .arg(dir.join("occupied6"))
            .output()
            .unwrap();
        assert!(!failed.status.success());
        let error = String::from_utf8_lossy(&failed.stderr);
        assert!(
            error.contains(&format!("cannot bind zdirstat API at [::1]:{port}")),
            "{error}"
        );
    }

    for command in [
        vec![
            "--address",
            "0.0.0.0",
            "--port",
            "0",
            "--data-dir",
            "unencrypted",
        ],
        vec!["--tls-cert", "missing.pem"],
        vec!["--tls-key-password=sensitive-value", "--does-not-exist"],
        vec![
            "--tls-key-password",
            "--sensitive-value",
            "--does-not-exist",
        ],
    ] {
        let failed = binary(dir)
            .args(["server", "--index"])
            .args(command)
            .output()
            .unwrap();
        assert!(!failed.status.success());
        assert!(!String::from_utf8_lossy(&failed.stderr).contains("sensitive-value"));
        assert!(failed.stdout.is_empty());
    }
}

#[tokio::test]
async fn sorted_directory_pages_pin_revision_and_cover_large_directories() {
    use zdirstat::api::{DirectorySort, SortedDirectoryRequest};
    use zdirstat::snapshot::ByteMetric;
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("root");
    fs::create_dir(&root).unwrap();
    for i in 0..300 {
        fs::write(root.join(format!("file-{i:03}")), vec![0; i % 7]).unwrap();
    }
    let index = Index::open(temp.path().join("db")).unwrap();
    let observe = || {
        index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap()
    };
    index.commit(&[observe()]).unwrap();
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let address = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let first = client
        .directory(&zdirstat::api::DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 1,
            watermark: Some(Revision(1)),
        })
        .await
        .unwrap();
    let mut request = SortedDirectoryRequest {
        root: root.clone(),
        directory: first.directory.entry.id,
        watermark: Revision(1),
        sort: DirectorySort::Name,
        metric: ByteMetric::Apparent,
        after: None,
        before: None,
        last: false,
        limit: 64,
    };
    for sort in [
        DirectorySort::Name,
        DirectorySort::Size,
        DirectorySort::TreemapWeight,
        DirectorySort::SizeAscending,
        DirectorySort::Modified,
        DirectorySort::ModifiedAscending,
        DirectorySort::Created,
        DirectorySort::CreatedAscending,
    ] {
        request.sort = sort;
        request.after = None;
        let mut entries = Vec::new();
        let mut previous_entry = None;
        loop {
            let page = client.sorted_directory(&request).await.unwrap();
            assert_eq!(page.total, 300);
            assert!(page.children.len() <= 64);
            for child in &page.children {
                if let Some(previous) = &previous_entry {
                    use zdirstat::util::sort::{SortOrder, compare};
                    let order = match sort {
                        DirectorySort::Name => None,
                        DirectorySort::TreemapWeight => None,
                        DirectorySort::Size => Some(SortOrder::SizeLargest),
                        DirectorySort::SizeAscending => Some(SortOrder::SizeSmallest),
                        DirectorySort::Modified => Some(SortOrder::ModifiedNewest),
                        DirectorySort::ModifiedAscending => Some(SortOrder::ModifiedOldest),
                        DirectorySort::Created => Some(SortOrder::CreatedNewest),
                        DirectorySort::CreatedAscending => Some(SortOrder::CreatedOldest),
                    };
                    if let Some(order) = order {
                        assert_ne!(
                            compare(previous, &child.entry, order, request.metric),
                            std::cmp::Ordering::Greater
                        );
                    } else if sort == DirectorySort::TreemapWeight {
                        let weight = |entry: &zdirstat::snapshot::Entry| match entry
                            .subtree_bytes
                            .get(request.metric)
                        {
                            zdirstat::snapshot::Bytes::Known(value)
                            | zdirstat::snapshot::Bytes::Partial(value) => value,
                            zdirstat::snapshot::Bytes::Unknown => 0,
                        };
                        assert!(
                            (std::cmp::Reverse(weight(previous)), previous.id)
                                <= (std::cmp::Reverse(weight(&child.entry)), child.entry.id)
                        );
                    } else {
                        assert!(previous.path <= child.entry.path);
                    }
                }
                previous_entry = Some(child.entry.clone());
            }
            entries.extend(page.children.iter().map(|e| e.entry.id));
            request.after = page.next;
            if request.after.is_none() {
                break;
            }
        }
        assert_eq!(entries.len(), 300);
        let unique: std::collections::HashSet<_> = entries.iter().collect();
        assert_eq!(unique.len(), 300);
        request.after = None;
        request.last = true;
        let last = client.sorted_directory(&request).await.unwrap();
        assert_eq!(
            last.children.iter().map(|e| e.entry.id).collect::<Vec<_>>(),
            entries[236..]
        );
        request.last = false;
        request.before = last.previous;
        let prior = client.sorted_directory(&request).await.unwrap();
        assert_eq!(
            prior
                .children
                .iter()
                .map(|e| e.entry.id)
                .collect::<Vec<_>>(),
            entries[172..236]
        );
        request.before = None;
    }
    let mut scoped = zdirstat::api::ScopedSearchRequest {
        root: root.clone(),
        browse_id: first.directory.entry.id,
        watermark: Revision(1),
        query: zdirstat::query::Query {
            view: zdirstat::query::View::Search,
            text: "file-".into(),
            scope: None,
            metric: ByteMetric::Apparent,
            filters: Default::default(),
        },
        cursor: None,
        limit: 64,
    };
    let mut hits = 0;
    loop {
        let page = client.scoped_search(&scoped).await.unwrap();
        for hit in &page.hits {
            assert_eq!(
                hit.ancestry.first().unwrap().entry.id,
                hit.hit.indexed.entry.id
            );
            assert_eq!(hit.ancestry.last().unwrap().entry.id, scoped.browse_id);
        }
        hits += page.hits.len();
        scoped.cursor = page.next;
        if scoped.cursor.is_none() {
            break;
        }
    }
    assert_eq!(hits, 300);
    fs::write(root.join("new"), b"new").unwrap();
    index.commit(&[observe()]).unwrap();
    assert!(matches!(
        client.sorted_directory(&request).await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client.scoped_search(&scoped).await,
        Err(Error::Response { status: 409, .. })
    ));
    server.abort();
}

#[cfg(windows)]
#[tokio::test]
async fn indexed_endpoints_accept_equivalent_windows_root_spelling_without_widening_scope() {
    use zdirstat::{
        api::{
            DirectorySort, QueryRequest, ScopedSearchRequest, SortedDirectoryRequest,
            TypeSessionStart, TypeSummaryRequest,
        },
        snapshot::ByteMetric,
    };
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file.txt"), b"data").unwrap();
    let alias = dunce::simplified(&root).to_path_buf();
    assert_ne!(root, alias);
    let index = Index::open(temp.path().join("db")).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();
    let snapshot = index.read().unwrap().snapshot(&root).unwrap().unwrap();
    let browse_id = snapshot.root().id;
    let api = Api::new(index, Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let address = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    assert!(client.snapshot(&alias).await.unwrap().snapshot.is_some());
    assert_eq!(
        client
            .directory(&zdirstat::api::DirectoryRequest {
                root: alias.clone(),
                directory: None,
                after: None,
                before: None,
                limit: 10,
                watermark: Some(Revision(1)),
            })
            .await
            .unwrap()
            .children
            .len(),
        1
    );
    let query = |root: PathBuf, path: PathBuf| QueryRequest {
        root,
        watermark: Some(Revision(1)),
        query: Query::ByPath { path },
    };
    assert_eq!(
        client
            .query(&query(alias.clone(), alias.join("file.txt")))
            .await
            .unwrap()
            .entries
            .len(),
        1
    );
    assert!(matches!(
        client
            .query(&query(
                alias.parent().unwrap().to_path_buf(),
                alias.join("file.txt")
            ))
            .await,
        Err(Error::Response { status: 404, .. })
    ));
    let sorted = SortedDirectoryRequest {
        root: alias.clone(),
        directory: browse_id,
        watermark: Revision(1),
        sort: DirectorySort::Name,
        metric: ByteMetric::Apparent,
        after: None,
        before: None,
        last: false,
        limit: 10,
    };
    assert_eq!(
        client
            .sorted_directory(&sorted)
            .await
            .unwrap()
            .children
            .len(),
        1
    );
    let summary = TypeSummaryRequest {
        root: alias.clone(),
        browse_id,
        watermark: Revision(1),
        after: None,
        limit: 10,
    };
    assert!(
        !client
            .type_summary(&summary)
            .await
            .unwrap()
            .cohorts
            .is_empty()
    );
    let session = client
        .type_session_start(&TypeSessionStart {
            root: alias.clone(),
            browse_id,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    client
        .type_session_close(&zdirstat::api::TypeSessionRef {
            session: session.session,
        })
        .await
        .unwrap();
    let scoped = ScopedSearchRequest {
        root: alias,
        browse_id,
        watermark: Revision(1),
        cursor: None,
        limit: 10,
        query: zdirstat::query::Query {
            view: zdirstat::query::View::Search,
            text: "file".into(),
            scope: None,
            metric: ByteMetric::Apparent,
            filters: Default::default(),
        },
    };
    assert_eq!(client.scoped_search(&scoped).await.unwrap().hits.len(), 1);
    server.abort();
}

#[tokio::test]
async fn scoped_search_stays_in_requested_root_and_browse_directory() {
    use zdirstat::{api::ScopedSearchRequest, snapshot::ByteMetric};
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("root");
    let browse = root.join("browse");
    let nested = browse.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(browse.join("needle-a"), b"a").unwrap();
    fs::write(nested.join("needle-b"), b"b").unwrap();
    fs::write(root.join("needle-outside"), b"c").unwrap();
    let index = Index::open(temp.path().join("db")).unwrap();
    let scan = |path: &std::path::Path| {
        index
            .scan(path, |_| std::ops::ControlFlow::Continue(()))
            .unwrap()
    };
    index.commit(&[scan(&root), scan(&nested)]).unwrap();
    let read = index.read().unwrap();
    let browse_id = read.by_path(&root, &browse).unwrap().unwrap().entry.id;
    drop(read);
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let address = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let mut request = ScopedSearchRequest {
        root: root.clone(),
        browse_id,
        watermark: Revision(1),
        query: zdirstat::query::Query {
            view: zdirstat::query::View::Search,
            text: "needle".into(),
            scope: None,
            metric: ByteMetric::Apparent,
            filters: Default::default(),
        },
        cursor: None,
        limit: 10,
    };
    let page = client.scoped_search(&request).await.unwrap();
    assert_eq!(page.hits.len(), 2);
    for hit in page.hits {
        assert_eq!(hit.hit.root, root);
        assert!(hit.hit.indexed.entry.path.starts_with(&browse));
        assert_eq!(hit.ancestry.last().unwrap().entry.id, browse_id);
    }
    request.query.scope = Some(root.clone());
    assert!(matches!(
        client.scoped_search(&request).await,
        Err(Error::Response { status: 400, .. })
    ));
    server.abort();
}

#[tokio::test]
async fn selection_sessions_stage_batches_and_reject_stale_revisions() {
    use zdirstat::{
        api::{SelectionAppend, SelectionPageRequest, SelectionStart},
        index::selection::SelectionMark,
    };
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("root");
    fs::create_dir(&root).unwrap();
    for i in 0..300 {
        fs::write(root.join(format!("file-{i:03}")), b"a").unwrap();
    }
    let index = Index::open(temp.path().join("db")).unwrap();
    let scan = || {
        index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap()
    };
    index.commit(&[scan()]).unwrap();
    let read = index.read().unwrap();
    let identity = read.by_path(&root, &root).unwrap().unwrap().entry.object;
    let rows = read.entries_after(&root, None, 512).unwrap();
    let marks: Vec<_> = rows
        .into_iter()
        .filter(|e| e.entry.path != root)
        .map(|row| SelectionMark {
            path: row.entry.path,
            object: row.entry.object,
            kind: row.entry.kind,
            created: row.entry.created_at,
        })
        .collect();
    assert_eq!(marks.len(), 300);
    drop(read);
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let address = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let session = client
        .selection_start(&SelectionStart {
            root: root.clone(),
            root_identity: identity,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    for (i, chunk) in marks.chunks(100).enumerate() {
        let ack = client
            .selection_append(&SelectionAppend {
                session: session.session.clone(),
                offset: (i * 100) as u64,
                marks: chunk.to_vec(),
            })
            .await
            .unwrap();
        assert_eq!(ack.next, ((i + 1) * 100) as u64);
    }
    let mut finish = SelectionPageRequest {
        session: session.session.clone(),
        offset: 0,
        limit: 64,
    };
    let first_finish = client.selection_finish_page(&finish).await.unwrap();
    assert!(first_finish.result.is_none());
    assert_eq!(first_finish.next, Some(64));
    assert_eq!(
        client.selection_finish_page(&finish).await.unwrap().next,
        Some(64)
    );
    assert!(matches!(
        client
            .selection_append(&SelectionAppend {
                session: session.session.clone(),
                offset: 300,
                marks: vec![marks[0].clone()]
            })
            .await,
        Err(Error::Response { status: 400, .. })
    ));
    assert!(matches!(
        client
            .selection_inventory(&zdirstat::api::SelectionInventoryRequest {
                session: session.session.clone(),
                after: None,
                limit: 64
            })
            .await,
        Err(Error::Response { status: 422, .. })
    ));
    finish.offset = first_finish.next.unwrap();
    let summary = loop {
        let page = client.selection_finish_page(&finish).await.unwrap();
        match page.result {
            Some(summary) => break summary,
            None => finish.offset = page.next.unwrap(),
        }
    };

    assert!(summary.identities_resolved);
    assert_eq!(summary.marks, 300);
    assert_eq!(
        summary.sizes.apparent,
        zdirstat::snapshot::Bytes::Known(300)
    );
    let mut inventory_request = zdirstat::api::SelectionInventoryRequest {
        session: session.session.clone(),
        after: None,
        limit: 64,
    };
    let first_inventory = client
        .selection_inventory(&inventory_request)
        .await
        .unwrap();
    let replay = client
        .selection_inventory(&inventory_request)
        .await
        .unwrap();
    assert_eq!(
        first_inventory
            .entries
            .iter()
            .map(|entry| entry.indexed.entry.id)
            .collect::<Vec<_>>(),
        replay
            .entries
            .iter()
            .map(|entry| entry.indexed.entry.id)
            .collect::<Vec<_>>()
    );
    assert!(!first_inventory.complete);
    let mut inventory_count = first_inventory.entries.len();
    inventory_request.after = first_inventory.next;
    loop {
        let page = client
            .selection_inventory(&inventory_request)
            .await
            .unwrap();
        for member in &page.entries {
            assert_eq!(member.owner, member.indexed.entry.id);
        }
        inventory_count += page.entries.len();
        if page.complete {
            assert!(page.next.is_none());
            break;
        }
        inventory_request.after = page.next;
    }
    assert_eq!(inventory_count, 300);
    inventory_request.after = None;
    assert!(matches!(
        client.selection_inventory(&inventory_request).await,
        Err(Error::Response { status: 400, .. })
    ));
    let mut offset = 0;
    loop {
        let page = client
            .selection_page(&SelectionPageRequest {
                session: session.session.clone(),
                offset,
                limit: 64,
            })
            .await
            .unwrap();
        for member in &page.members {
            assert!(member.indexed.is_some());
            assert_eq!(member.ancestry.last().unwrap().entry.path, root);
        }
        match page.next {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(offset, 256);
    assert!(matches!(
        client
            .selection_append(&SelectionAppend {
                session: session.session.clone(),
                offset: 300,
                marks: vec![marks[0].clone()]
            })
            .await,
        Err(Error::Response { status: 400, .. })
    ));
    let blocked = client
        .selection_start(&SelectionStart {
            root: root.clone(),
            root_identity: identity,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    let mut invalid = marks[0].clone();
    invalid.object = None;
    client
        .selection_append(&SelectionAppend {
            session: blocked.session.clone(),
            offset: 0,
            marks: vec![invalid, marks[1].clone()],
        })
        .await
        .unwrap();
    let blocked_summary = client.selection_finish(&blocked).await.unwrap();
    assert!(matches!(
        client
            .selection_inventory(&zdirstat::api::SelectionInventoryRequest {
                session: blocked.session.clone(),
                after: None,
                limit: 10
            })
            .await,
        Err(Error::Response { status: 422, .. })
    ));
    assert!(!blocked_summary.identities_resolved);
    assert_eq!(blocked_summary.unresolved, 1);
    let blocked_page = client
        .selection_page(&SelectionPageRequest {
            session: blocked.session.clone(),
            offset: 0,
            limit: 10,
        })
        .await
        .unwrap();
    assert!(!blocked_page.identities_resolved);
    assert!(blocked_page.members[0].indexed.is_none());
    assert!(blocked_page.members[1].indexed.is_some());
    client.selection_close(&blocked).await.unwrap();
    let changing = client
        .selection_start(&SelectionStart {
            root: root.clone(),
            root_identity: identity,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    client
        .selection_append(&SelectionAppend {
            session: changing.session.clone(),
            offset: 0,
            marks: marks[..2].to_vec(),
        })
        .await
        .unwrap();
    client.selection_finish(&changing).await.unwrap();
    let pending = client
        .selection_inventory(&zdirstat::api::SelectionInventoryRequest {
            session: changing.session.clone(),
            after: None,
            limit: 1,
        })
        .await
        .unwrap();
    assert!(!pending.complete);
    let unfinished = client
        .selection_start(&SelectionStart {
            root: root.clone(),
            root_identity: identity,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    client
        .selection_append(&SelectionAppend {
            session: unfinished.session.clone(),
            offset: 0,
            marks: marks[..2].to_vec(),
        })
        .await
        .unwrap();
    let partial = client
        .selection_finish_page(&SelectionPageRequest {
            session: unfinished.session.clone(),
            offset: 0,
            limit: 1,
        })
        .await
        .unwrap();
    assert!(partial.result.is_none());
    fs::write(root.join("new"), b"new").unwrap();
    index.commit(&[scan()]).unwrap();
    assert!(matches!(
        client
            .selection_page(&SelectionPageRequest {
                session: session.session.clone(),
                offset: 0,
                limit: 64
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client
            .selection_inventory(&zdirstat::api::SelectionInventoryRequest {
                session: session.session.clone(),
                after: None,
                limit: 10
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client
            .selection_inventory(&zdirstat::api::SelectionInventoryRequest {
                session: changing.session.clone(),
                after: pending.next,
                limit: 1
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client
            .selection_finish_page(&SelectionPageRequest {
                session: unfinished.session.clone(),
                offset: partial.next.unwrap(),
                limit: 1
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    client.selection_close(&unfinished).await.unwrap();
    client.selection_close(&changing).await.unwrap();
    assert!(client.selection_close(&session).await.unwrap());
    server.abort();
}

#[tokio::test]
async fn ranked_type_sessions_page_complete_large_cohorts_and_pin_revision() {
    use zdirstat::{
        api::{
            TypeBuildRequest, TypeKey, TypeLookupRequest, TypeRankRequest, TypeRankStart,
            TypeSessionRef, TypeSessionStart,
        },
        index::type_stage::{RankedTypes, TypeRankSort, TypeRankSpec},
        snapshot::ByteMetric,
    };
    async fn ranked(client: &Client, session: &str, spec: TypeRankSpec) -> RankedTypes {
        let started = client
            .type_rank_start(&TypeRankStart {
                session: session.into(),
                spec,
            })
            .await
            .unwrap();
        assert_eq!(started.watermark, Revision(1));
        let mut request = TypeRankRequest {
            session: session.into(),
            token: started.token,
            offset: 0,
        };
        loop {
            let page = client.type_rank(&request).await.unwrap();
            assert_eq!(page.watermark, Revision(1));
            if let Some(result) = page.result {
                let replay = client.type_rank(&request).await.unwrap();
                assert_eq!(
                    replay
                        .result
                        .unwrap()
                        .cohorts
                        .iter()
                        .map(|row| row.key.clone())
                        .collect::<Vec<_>>(),
                    result
                        .cohorts
                        .iter()
                        .map(|row| row.key.clone())
                        .collect::<Vec<_>>()
                );
                return result;
            }
            let replay = client.type_rank(&request).await.unwrap();
            assert_eq!(replay.next_offset, page.next_offset);
            request.offset = page.next_offset.unwrap();
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("root");
    let browse = root.join("browse");
    fs::create_dir_all(&browse).unwrap();
    for i in 0..1100 {
        fs::write(
            browse.join(format!("item-{i:04}.x{i:04}")),
            vec![0; i % 5 + 1],
        )
        .unwrap();
    }
    fs::write(browse.join("one.txt"), vec![0; 11]).unwrap();
    fs::write(browse.join("two.TXT"), vec![0; 4]).unwrap();
    fs::write(root.join("outside.txt"), b"outside").unwrap();
    let index = Index::open(temp.path().join("db")).unwrap();
    let scan = || {
        index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap()
    };
    index.commit(&[scan()]).unwrap();
    let read = index.read().unwrap();
    let browse_id = read.by_path(&root, &browse).unwrap().unwrap().entry.id;
    drop(read);
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let address = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let session = client
        .type_session_start(&TypeSessionStart {
            root: root.clone(),
            browse_id,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    let mut build = TypeBuildRequest {
        session: session.session.clone(),
        after: None,
    };
    let first = client.type_session_build(&build).await.unwrap();
    assert!(!first.complete && first.summary.is_none());
    assert_eq!(
        client.type_session_build(&build).await.unwrap().next,
        first.next
    );
    build.after = first.next;
    let summary = loop {
        let page = client.type_session_build(&build).await.unwrap();
        if page.complete {
            break page.summary.unwrap();
        }
        build.after = page.next;
    };
    let completed_replay = client.type_session_build(&build).await.unwrap();
    assert!(completed_replay.complete);
    assert_eq!(completed_replay.summary.unwrap().files, summary.files);
    assert_eq!(summary.watermark, Revision(1));
    assert_eq!(summary.files, 1102);
    assert_eq!(summary.directory.entry.path, browse);
    let baseline = client
        .type_summary(&zdirstat::api::TypeSummaryRequest {
            root: root.clone(),
            browse_id,
            watermark: Revision(1),
            after: None,
            limit: 1,
        })
        .await
        .unwrap();
    for (built, expected) in [
        (summary.apparent_age, baseline.apparent_age),
        (summary.allocated_age, baseline.allocated_age),
    ] {
        assert_eq!(built.total, expected.total);
        assert_eq!(built.coverage, expected.coverage);
        assert_eq!(
            (
                built.recent,
                built.middle,
                built.old,
                built.unknown_mtime,
                built.other,
                built.unattributed
            ),
            (
                expected.recent,
                expected.middle,
                expected.old,
                expected.unknown_mtime,
                expected.other,
                expected.unattributed
            )
        );
    }

    let spec = || TypeRankSpec {
        metric: ByteMetric::Apparent,
        sort: TypeRankSort::Type,
        search: String::new(),
        after: None,
        before: None,
        last: false,
        limit: 256,
    };
    let mut request = spec();
    let mut all = Vec::new();
    loop {
        let page = ranked(&client, &session.session, request.clone()).await;
        all.extend(page.cohorts.iter().map(|row| row.key.clone()));
        match page.next {
            Some(next) => request.after = Some(next),
            None => break,
        }
    }
    assert_eq!(all.len(), 1101);
    let mut sorted = all.clone();
    sorted.sort();
    assert_eq!(all, sorted);
    let mut last_spec = spec();
    last_spec.last = true;
    let last = ranked(&client, &session.session, last_spec).await;
    assert_eq!(
        last.cohorts
            .iter()
            .map(|row| row.key.clone())
            .collect::<Vec<_>>(),
        all[845..]
    );
    let mut before_spec = spec();
    before_spec.before = last.previous;
    let before = ranked(&client, &session.session, before_spec).await;
    assert_eq!(
        before
            .cohorts
            .iter()
            .map(|row| row.key.clone())
            .collect::<Vec<_>>(),
        all[589..845]
    );
    let mut size_spec = spec();
    size_spec.sort = TypeRankSort::Size;
    size_spec.limit = 3;
    let by_size = ranked(&client, &session.session, size_spec).await;
    assert_eq!(by_size.cohorts[0].key, TypeKey::Extension("txt".into()));
    assert_eq!(by_size.cohorts[0].files, 2);
    let mut count_spec = spec();
    count_spec.sort = TypeRankSort::Count;
    count_spec.limit = 1;
    assert_eq!(
        ranked(&client, &session.session, count_spec).await.cohorts[0].key,
        TypeKey::Extension("txt".into())
    );
    let mut search = spec();
    search.search = "TEXT/PLAIN".into();
    assert!(
        ranked(&client, &session.session, search)
            .await
            .cohorts
            .iter()
            .any(|row| row.key == TypeKey::Extension("txt".into()))
    );
    let mut label_search = spec();
    label_search.search = "X1099".into();
    let label_result = ranked(&client, &session.session, label_search).await;
    assert_eq!(label_result.cohorts.len(), 1);
    assert_eq!(
        label_result.cohorts[0].key,
        TypeKey::Extension("x1099".into())
    );
    let keys = vec![
        TypeKey::Extension("txt".into()),
        TypeKey::Extension("missing-xyz".into()),
        TypeKey::Extension("x1099".into()),
    ];
    let found = client
        .type_lookup(&TypeLookupRequest {
            session: session.session.clone(),
            keys: keys.clone(),
        })
        .await
        .unwrap();
    assert_eq!(found.watermark, Revision(1));
    assert_eq!(
        found
            .rows
            .iter()
            .map(|row| row.key.clone())
            .collect::<Vec<_>>(),
        keys
    );
    assert!(
        found.rows[0].cohort.is_some()
            && found.rows[1].cohort.is_none()
            && found.rows[2].cohort.is_some()
    );
    let mut invalid = spec();
    invalid.after = Some(TypeKey::Extension("not-present-xyz".into()));
    assert!(matches!(
        client
            .type_rank_start(&TypeRankStart {
                session: session.session.clone(),
                spec: invalid
            })
            .await,
        Err(Error::Response { status: 400, .. })
    ));
    assert!(matches!(
        client
            .type_lookup(&TypeLookupRequest {
                session: session.session.clone(),
                keys: vec![TypeKey::NoExtension; 513]
            })
            .await,
        Err(Error::Response { status: 400, .. })
    ));
    let pending_build_session = client
        .type_session_start(&TypeSessionStart {
            root: root.clone(),
            browse_id,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    let pending_build = client
        .type_session_build(&TypeBuildRequest {
            session: pending_build_session.session.clone(),
            after: None,
        })
        .await
        .unwrap();
    assert!(!pending_build.complete);
    let obsolete = client
        .type_rank_start(&TypeRankStart {
            session: session.session.clone(),
            spec: spec(),
        })
        .await
        .unwrap();
    let active = client
        .type_rank_start(&TypeRankStart {
            session: session.session.clone(),
            spec: spec(),
        })
        .await
        .unwrap();
    assert!(matches!(
        client
            .type_rank(&TypeRankRequest {
                session: session.session.clone(),
                token: obsolete.token,
                offset: 0
            })
            .await,
        Err(Error::Response { status: 404, .. })
    ));
    fs::write(browse.join("new"), b"new").unwrap();
    index.commit(&[scan()]).unwrap();
    assert!(matches!(
        client
            .type_session_build(&TypeBuildRequest {
                session: pending_build_session.session.clone(),
                after: pending_build.next
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client
            .type_rank(&TypeRankRequest {
                session: session.session.clone(),
                token: active.token,
                offset: 0
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    client
        .type_session_close(&TypeSessionRef {
            session: pending_build_session.session,
        })
        .await
        .unwrap();
    assert!(matches!(
        client
            .type_lookup(&TypeLookupRequest {
                session: session.session.clone(),
                keys: vec![TypeKey::NoExtension]
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(
        client
            .type_session_close(&TypeSessionRef {
                session: session.session.clone()
            })
            .await
            .unwrap()
            .closed
    );
    assert!(matches!(
        client
            .type_lookup(&TypeLookupRequest {
                session: session.session,
                keys: vec![]
            })
            .await,
        Err(Error::Response { status: 404, .. })
    ));
    server.abort();
}

#[tokio::test]
async fn candidate_sessions_group_search_and_estimate_from_complete_pinned_report() {
    use zdirstat::{
        api::{
            CandidateBuildRequest, CandidateEstimateAppend, CandidateEstimateRequest,
            CandidateEstimateStart, CandidateLookupRequest, CandidateRankRequest,
            CandidateRankStart, CandidateRules, CandidateSearchRequest, CandidateSearchStart,
            CandidateSessionRef, CandidateSessionStart,
        },
        candidates::{Report, Rules},
        index::candidate_stage::{CandidateRankSpec, CandidateRanked, CandidateSearchSpec},
        snapshot::{ByteMetric, EntryId},
    };
    async fn ranked(client: &Client, session: &str, spec: CandidateRankSpec) -> CandidateRanked {
        let token = client
            .candidate_rank_start(&CandidateRankStart {
                session: session.into(),
                spec,
            })
            .await
            .unwrap();
        let mut request = CandidateRankRequest {
            session: session.into(),
            token: token.token,
            offset: 0,
        };
        loop {
            let page = client.candidate_rank(&request).await.unwrap();
            if let Some(result) = page.result {
                return result;
            }
            let replay = client.candidate_rank(&request).await.unwrap();
            assert_eq!(replay.next_offset, page.next_offset);
            request.offset = page.next_offset.unwrap();
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("root");
    let cache = root.join(".pytest_cache");
    fs::create_dir_all(&cache).unwrap();
    for i in 0..300 {
        fs::write(cache.join(format!("item-{i:04}.pyc")), b"x").unwrap();
    }
    fs::hard_link(cache.join("item-0000.pyc"), root.join("alias.pyc")).unwrap();
    fs::hard_link(cache.join("item-0001.pyc"), temp.path().join("outside.pyc")).unwrap();
    let scoped_dir = cache.join("subdir");
    fs::create_dir_all(scoped_dir.join(".next")).unwrap();
    fs::write(scoped_dir.join("inside.pyc"), b"cache").unwrap();
    fs::write(scoped_dir.join(".next/child.js"), b"build").unwrap();

    fs::write(root.join("ordinary.txt"), b"outside").unwrap();
    let index = Index::open(temp.path().join("db")).unwrap();
    let scan = || {
        index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap()
    };
    index.commit(&[scan()]).unwrap();
    let read = index.read().unwrap();
    let baseline = Report::from_index(&read, &root, &Rules::default())
        .unwrap()
        .unwrap();
    let group = baseline
        .candidates()
        .iter()
        .find(|row| row.path == cache)
        .unwrap()
        .id;
    let alias = baseline
        .candidates()
        .iter()
        .find(|row| row.path == root.join("alias.pyc"))
        .unwrap()
        .id;
    let inside = baseline
        .candidates()
        .iter()
        .find(|row| row.path == scoped_dir.join("inside.pyc"))
        .unwrap()
        .id;
    let nested_group = baseline
        .candidates()
        .iter()
        .find(|row| row.path == scoped_dir.join(".next"))
        .unwrap()
        .id;
    let nested_child = baseline
        .candidates()
        .iter()
        .find(|row| row.path == scoped_dir.join(".next/child.js"))
        .unwrap()
        .id;
    let group_members: Vec<_> = baseline.members(group).iter().map(|row| row.id).collect();
    let filters = zdirstat::query::Filters {
        hidden: true,
        category: Some("cache".into()),
        sort: zdirstat::query::Sort::Path,
        ..Default::default()
    };
    let query = zdirstat::query::Query {
        view: zdirstat::query::View::List,
        text: "".into(),
        scope: Some(cache.clone()),
        metric: ByteMetric::Apparent,
        filters,
    };
    let expected_search = zdirstat::query::page(&read, &query, 1000, None, &|| false)
        .unwrap()
        .hits
        .into_iter()
        .map(|hit| hit.indexed.entry.id)
        .collect::<Vec<_>>();
    drop(read);
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let address = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{address}"), None, None).unwrap();
    let session = client
        .candidate_session_start(&CandidateSessionStart {
            root: root.clone(),
            watermark: Revision(1),
            rules: CandidateRules::default(),
        })
        .await
        .unwrap();
    let spec = |group| CandidateRankSpec {
        group,
        scope: None,
        after: None,
        before: None,
        last: false,
        limit: 64,
    };
    assert!(matches!(
        client
            .candidate_rank_start(&CandidateRankStart {
                session: session.session.clone(),
                spec: spec(None)
            })
            .await,
        Err(Error::Response { status: 400, .. })
    ));
    let mut build = CandidateBuildRequest {
        session: session.session.clone(),
        step: 0,
    };
    let first = client.candidate_session_build(&build).await.unwrap();
    assert!(!first.complete);
    assert_eq!(
        client
            .candidate_session_build(&build)
            .await
            .unwrap()
            .next_step,
        first.next_step
    );
    build.step = first.next_step.unwrap();
    let summary = loop {
        let page = client.candidate_session_build(&build).await.unwrap();
        if page.complete {
            break page.summary.unwrap();
        }
        build.step = page.next_step.unwrap();
    };
    assert_eq!(summary.candidates, baseline.candidates().len() as u64);
    assert_eq!(summary.watermark, Revision(1));
    assert_eq!(
        client
            .candidate_session_build(&build)
            .await
            .unwrap()
            .summary
            .unwrap()
            .candidates,
        summary.candidates
    );
    let top = ranked(&client, &session.session, spec(None)).await;
    assert!(
        top.candidates
            .iter()
            .any(|row| row.indexed.entry.id == group)
    );
    let mut scoped_spec = spec(None);
    scoped_spec.scope = Some(scoped_dir.clone());
    let promoted = ranked(&client, &session.session, scoped_spec.clone()).await;
    let promoted_ids = promoted
        .candidates
        .iter()
        .map(|row| row.indexed.entry.id)
        .collect::<Vec<_>>();
    assert_eq!(promoted_ids.len(), 2);
    assert!(promoted_ids.contains(&inside) && promoted_ids.contains(&nested_group));
    assert!(!promoted_ids.contains(&nested_child));
    assert!(
        promoted
            .candidates
            .iter()
            .all(|row| row.group == Some(group))
    );
    scoped_spec.limit = 1;
    let first_scoped = ranked(&client, &session.session, scoped_spec.clone()).await;
    assert_eq!(first_scoped.total, 2);
    let mut next_scoped = scoped_spec.clone();
    next_scoped.after = first_scoped.next;
    let second_scoped = ranked(&client, &session.session, next_scoped).await;
    assert_eq!(
        [
            first_scoped.candidates[0].indexed.entry.id,
            second_scoped.candidates[0].indexed.entry.id
        ],
        promoted_ids.as_slice()
    );
    let mut last_scoped = scoped_spec.clone();
    last_scoped.last = true;
    let last_scoped = ranked(&client, &session.session, last_scoped).await;
    let mut before_scoped = scoped_spec;
    before_scoped.before = last_scoped.previous;
    assert_eq!(
        ranked(&client, &session.session, before_scoped)
            .await
            .candidates[0]
            .indexed
            .entry
            .id,
        promoted_ids[0]
    );
    let mut members = Vec::new();
    let mut request = spec(Some(group));
    loop {
        let page = ranked(&client, &session.session, request.clone()).await;
        assert_eq!(page.total, group_members.len() as u64);
        members.extend(page.candidates.iter().map(|row| row.indexed.entry.id));
        match page.next {
            Some(next) => request.after = Some(next),
            None => break,
        }
    }
    assert_eq!(members, group_members);
    let mut last = spec(Some(group));
    last.last = true;
    let last = ranked(&client, &session.session, last).await;
    assert_eq!(
        last.candidates
            .iter()
            .map(|row| row.indexed.entry.id)
            .collect::<Vec<_>>(),
        group_members[group_members.len() - 64..]
    );
    let mut before = spec(Some(group));
    before.before = last.previous;
    let preceding = ranked(&client, &session.session, before).await;
    assert_eq!(
        preceding
            .candidates
            .iter()
            .map(|row| row.indexed.entry.id)
            .collect::<Vec<_>>(),
        group_members[group_members.len() - 128..group_members.len() - 64]
    );
    let lookup = client
        .candidate_lookup(&CandidateLookupRequest {
            session: session.session.clone(),
            scope: None,
            entries: vec![group, EntryId(999_999), group_members[0]],
        })
        .await
        .unwrap();
    assert!(
        lookup.rows[0].candidate.is_some()
            && lookup.rows[1].candidate.is_none()
            && lookup.rows[2].candidate.is_some()
    );
    let scoped = client
        .candidate_lookup(&CandidateLookupRequest {
            session: session.session.clone(),
            scope: Some(cache.clone()),
            entries: vec![group, alias, group_members[0]],
        })
        .await
        .unwrap();
    assert!(
        scoped.rows[0].candidate.is_some()
            && scoped.rows[1].candidate.is_none()
            && scoped.rows[2].candidate.is_some()
    );
    assert!(matches!(
        client
            .candidate_lookup(&CandidateLookupRequest {
                session: session.session.clone(),
                scope: Some(root.join("missing")),
                entries: vec![group]
            })
            .await,
        Err(Error::Response { status: 400, .. })
    ));
    let mut search_spec = CandidateSearchSpec {
        query,
        after: None,
        limit: 64,
    };
    let mut search_hits = Vec::new();
    loop {
        let token = client
            .candidate_search_start(&CandidateSearchStart {
                session: session.session.clone(),
                spec: search_spec.clone(),
            })
            .await
            .unwrap();
        let mut req = CandidateSearchRequest {
            session: session.session.clone(),
            token: token.token,
            offset: 0,
        };
        let result = loop {
            let page = client.candidate_search(&req).await.unwrap();
            if let Some(result) = page.result {
                break result;
            }
            req.offset = page.next_offset.unwrap();
        };
        for row in &result.hits {
            assert_eq!(row.ancestry.last().unwrap().entry.path, root);
        }
        search_hits.extend(result.hits.iter().map(|row| row.hit.indexed.entry.id));
        match result.next {
            Some(next) => search_spec.after = Some(next),
            None => break,
        }
    }
    assert_eq!(search_hits, expected_search);
    let estimate = client
        .candidate_estimate_start(&CandidateEstimateStart {
            session: session.session.clone(),
        })
        .await
        .unwrap();
    let selected = vec![group, group_members[0], group];
    let append = CandidateEstimateAppend {
        session: session.session.clone(),
        token: estimate.token,
        offset: 0,
        entries: selected.clone(),
    };
    assert_eq!(
        client
            .candidate_estimate_append(&append)
            .await
            .unwrap()
            .next,
        3
    );
    assert_eq!(
        client
            .candidate_estimate_append(&append)
            .await
            .unwrap()
            .next,
        3
    );
    let mut req = CandidateEstimateRequest {
        session: session.session.clone(),
        token: estimate.token,
        step: 0,
    };
    let actual = loop {
        let page = client.candidate_estimate(&req).await.unwrap();
        let replay = client.candidate_estimate(&req).await.unwrap();
        assert_eq!(page.next_step, replay.next_step);
        if let Some(value) = page.result {
            break value;
        }
        req.step = page.next_step.unwrap();
    };
    assert_eq!(Some(actual), baseline.estimate(selected));
    let pending = client
        .candidate_rank_start(&CandidateRankStart {
            session: session.session.clone(),
            spec: spec(None),
        })
        .await
        .unwrap();
    let pending_build_session = client
        .candidate_session_start(&CandidateSessionStart {
            root: root.clone(),
            watermark: Revision(1),
            rules: CandidateRules::default(),
        })
        .await
        .unwrap();
    let pending_build = client
        .candidate_session_build(&CandidateBuildRequest {
            session: pending_build_session.session.clone(),
            step: 0,
        })
        .await
        .unwrap();
    search_spec.after = None;
    let pending_search = client
        .candidate_search_start(&CandidateSearchStart {
            session: session.session.clone(),
            spec: search_spec.clone(),
        })
        .await
        .unwrap();
    let pending_estimate = client
        .candidate_estimate_start(&CandidateEstimateStart {
            session: session.session.clone(),
        })
        .await
        .unwrap();
    fs::write(root.join("new.tmp"), b"new").unwrap();
    index.commit(&[scan()]).unwrap();
    assert!(matches!(
        client
            .candidate_rank(&CandidateRankRequest {
                session: session.session.clone(),
                token: pending.token,
                offset: 0
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client
            .candidate_session_build(&CandidateBuildRequest {
                session: pending_build_session.session.clone(),
                step: pending_build.next_step.unwrap()
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client
            .candidate_search(&CandidateSearchRequest {
                session: session.session.clone(),
                token: pending_search.token,
                offset: 0
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client
            .candidate_estimate(&CandidateEstimateRequest {
                session: session.session.clone(),
                token: pending_estimate.token,
                step: 0
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    client
        .candidate_session_close(&CandidateSessionRef {
            session: pending_build_session.session,
        })
        .await
        .unwrap();
    client
        .candidate_session_close(&CandidateSessionRef {
            session: session.session,
        })
        .await
        .unwrap();
    let db = rusqlite::Connection::open(temp.path().join("db")).unwrap();
    db.execute("UPDATE roots SET scan=NULL", []).unwrap();
    assert!(
        matches!(client.candidate_session_start(&CandidateSessionStart{root,watermark:Revision(2),rules:CandidateRules::default()}).await,Err(Error::Response{status:422,ref code,..}) if code=="candidate_evidence_unavailable")
    );
    server.abort();
}

mod extensive {
    use super::*;
    use futures_util::StreamExt;
    use zdirstat::utils::batcher::MIN_BATCH_INTERVAL;

    #[tokio::test]
    #[ignore = "extensive"]
    async fn stalled_websocket_disconnects_and_replays_without_blocking_other_clients() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let index = Index::open(temp.path().join("db")).unwrap();
        let observe = || {
            index
                .scan(&root, |_| std::ops::ControlFlow::Continue(()))
                .unwrap()
        };
        index.commit(&[observe()]).unwrap();
        let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound.addresses()[0];
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();

        let socket = tokio::net::TcpStream::connect(address).await.unwrap();
        let (mut stalled, _) =
            tokio_tungstenite::client_async(format!("ws://{address}/v1/stream?after=1"), socket)
                .await
                .unwrap();
        let mut commits = Vec::new();
        for revision in 2..=13 {
            fs::write(root.join(format!("r{revision}")), b"committed").unwrap();
            let commit = index.commit(&[observe()]).unwrap().unwrap();
            assert_eq!(commit.revision, Revision(revision));
            commits.push(commit);
        }
        api.publish(&commits).unwrap();

        let start = tokio::time::Instant::now();
        let mut healthy = client.subscribe(Revision(1)).await.unwrap();
        for revision in 2..=13 {
            assert_eq!(next_commit(&mut healthy).await.revision, Revision(revision));
        }
        assert!(start.elapsed() >= 11 * MIN_BATCH_INTERVAL);
        assert_eq!(client.status().await.unwrap().watermark, Revision(13));

        // The raw peer never acknowledges receipt. It may have data in its OS
        // socket buffer, but it must close after exactly the bounded window.
        let deliveries = tokio::time::timeout(Duration::from_secs(15), async {
            let mut deliveries = Vec::new();
            while let Some(message) = stalled.next().await.transpose().unwrap() {
                if message.is_close() {
                    break;
                }
                if let Ok(text) = message.to_text()
                    && let StreamEvent::Commit { commit } = serde_json::from_str(text).unwrap()
                {
                    deliveries.push(commit.revision);
                }
            }
            deliveries
        })
        .await
        .expect("acknowledgment deadline closed the stalled connection");
        assert_eq!(deliveries, (2..=9).map(Revision).collect::<Vec<_>>());

        // The healthy peer acknowledged receipt through the window but the
        // consumer persisted through revision 3. Acknowledgments never trim replay.
        drop(healthy);
        let mut resumed = client.subscribe(Revision(3)).await.unwrap();
        for revision in 4..=13 {
            assert_eq!(next_commit(&mut resumed).await.revision, Revision(revision));
        }
        server.abort();
    }
}

#[tokio::test]
async fn indexed_cleanup_evidence_collects_a_real_staged_session() {
    use zdirstat::{
        api::{SelectionAppend, SelectionStart},
        cleanup::{CleanupMode, IndexedEvidence, IndexedReview},
        index::selection::SelectionMark,
    };
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("bridge-root");
    fs::create_dir(&root).unwrap();
    for i in 0..520 {
        fs::write(root.join(format!("entry-{i:04}")), b"x").unwrap();
    }
    let index = Index::open(temp.path().join("bridge-index")).unwrap();
    index
        .commit(&[index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap()])
        .unwrap();
    let read = index.read().unwrap();
    let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
    let selected = read
        .by_path(&root, &root.join("entry-0519"))
        .unwrap()
        .unwrap()
        .entry;
    drop(read);
    let api = Api::new(index.clone(), Arc::new(FakeRefresh(root.clone()))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let endpoint = format!("http://{}", bound.addresses()[0]);
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&endpoint, None, None).unwrap();
    let session = client
        .selection_start(&SelectionStart {
            root: root.clone(),
            root_identity: root_entry.object,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    client
        .selection_append(&SelectionAppend {
            session: session.session.clone(),
            offset: 0,
            marks: vec![SelectionMark {
                path: selected.path.clone(),
                object: selected.object,
                kind: selected.kind,
                created: selected.created_at,
            }],
        })
        .await
        .unwrap();
    let summary = client.selection_finish(&session).await.unwrap();
    let evidence = IndexedEvidence::from_session(temp.path(), &client, &session, &summary)
        .await
        .unwrap();
    assert!(evidence.complete());
    assert_eq!(
        evidence.marks_page(0, 1).unwrap()[0].mark.path,
        selected.path
    );
    assert_eq!(
        evidence.inventory_page(None, 1).unwrap()[0]
            .indexed
            .entry
            .id,
        selected.id
    );
    let wrong_root =
        zdirstat::cleanup::NativeCleanupRoot::capture(&fs::canonicalize(temp.path()).unwrap())
            .unwrap();
    let wrong_review = IndexedReview::new(evidence, summary.watermark, Some(&wrong_root)).unwrap();
    assert!(wrong_review.blocked_reason().is_some());
    let evidence = wrong_review.into_evidence();
    let remote_review = IndexedReview::new(evidence, summary.watermark, None).unwrap();
    assert!(remote_review.blocked_reason().is_some());
    {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use zdirstat::{
            snapshot::Bytes,
            tui::{
                cleanup_review::{
                    IndexedCleanupReview, IndexedPage, IndexedPageKind, IndexedReviewEvent,
                    IndexedReviewRow,
                },
                input::{Context, Input},
            },
        };
        let mut view = IndexedCleanupReview::from_plan(&remote_review, Bytes::Unknown, 0).unwrap();
        assert!(
            IndexedReviewRow::target(
                remote_review
                    .evidence()
                    .targets_page(None, 1)
                    .unwrap()
                    .remove(0),
                String::new(),
            )
            .is_err()
        );
        view.set_page(IndexedPage {
            review_id: view.review_id(),
            request_id: 0,
            revision: summary.watermark,
            kind: IndexedPageKind::Targets,
            offset: 0,
            total: 1,
            rows: vec![
                IndexedReviewRow::target(
                    remote_review
                        .evidence()
                        .targets_page(None, 1)
                        .unwrap()
                        .remove(0),
                    "Selected path".into(),
                )
                .unwrap(),
            ],
            has_previous: false,
            has_next: false,
        })
        .unwrap();
        let mut input = Input::new(false);
        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(view.event(&mut input, &enter), IndexedReviewEvent::Redraw);
        assert_eq!(view.context(), Context::IndexedCleanupReview);
    }
    assert!(remote_review.confirm("TRASH").is_err());
    assert!(client.selection_close(&session).await.unwrap());
    let stale_session = client
        .selection_start(&SelectionStart {
            root: root.clone(),
            root_identity: root_entry.object,
            watermark: Revision(1),
        })
        .await
        .unwrap();
    client
        .selection_append(&SelectionAppend {
            session: stale_session.session.clone(),
            offset: 0,
            marks: vec![SelectionMark {
                path: selected.path.clone(),
                object: selected.object,
                kind: selected.kind,
                created: selected.created_at,
            }],
        })
        .await
        .unwrap();
    let stale_summary = client.selection_finish(&stale_session).await.unwrap();
    let stale_evidence =
        IndexedEvidence::from_session(temp.path(), &client, &stale_session, &stale_summary)
            .await
            .unwrap();
    let local = zdirstat::cleanup::NativeCleanupRoot::capture(&root).unwrap();
    let review = IndexedReview::new(stale_evidence, stale_summary.watermark, Some(&local))
        .unwrap()
        .with_mode(CleanupMode::Permanent);
    let confirmed = match review.confirm("DELETE PERMANENTLY") {
        Ok(value) => value,
        Err(_) => panic!("valid local review was blocked"),
    };
    fs::write(root.join("new-entry"), b"new").unwrap();
    index
        .commit(&[index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap()])
        .unwrap();
    assert!(
        IndexedEvidence::from_session(temp.path(), &client, &stale_session, &stale_summary)
            .await
            .is_err()
    );
    assert!(confirmed.execute(|_| Ok(())).await.is_err());
    assert!(selected.path.exists());
    assert!(client.selection_close(&stale_session).await.unwrap());
    server.abort();
}

#[tokio::test]
async fn explicit_server_indexed_reads_snapshot_and_requests_catch_up() {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("cached"), b"1234567").unwrap();
    let index = Index::open(temp.path().join("db")).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();
    let snapshot = index.read().unwrap().snapshot(&root).unwrap().unwrap();
    let response = SnapshotResponse {
        watermark: Revision(1),
        snapshot: Some(SnapshotData {
            root: snapshot.root().id,
            entries: snapshot.entries().cloned().collect(),
            times: snapshot.times(),
            issues: vec![],
            completed_scan: None,
            subtree_scans: vec![],
        }),
        sync: None,
    };
    let unexpected = Arc::new(AtomicUsize::new(0));
    let routes = Router::new()
        .route("/v1/snapshot", post(move || async move { Json(response) }))
        .route(
            "/v1/refresh",
            post({
                let unexpected = unexpected.clone();
                move || {
                    let unexpected = unexpected.clone();
                    async move {
                        unexpected.fetch_add(1, Ordering::SeqCst);
                        Json(RefreshReply::Queued)
                    }
                }
            }),
        )
        .route(
            "/v1/status",
            get({
                let unexpected = unexpected.clone();
                move || {
                    let unexpected = unexpected.clone();
                    async move {
                        unexpected.fetch_add(1, Ordering::SeqCst);
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let current = temp.path().to_owned();
    let output = tokio::task::spawn_blocking(move || {
        binary(&current)
            .args(["--server", &endpoint, "--indexed", "--metric", "apparent"])
            .arg(root)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Apparent: 7 B"));
    assert_eq!(unexpected.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn indexed_client_prioritizes_a_directory_during_the_first_root_scan() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    let requested = root.join("wanted");
    fs::create_dir_all(&requested).unwrap();
    fs::write(requested.join("payload"), b"requested data").unwrap();
    for number in 0..1500 {
        fs::write(root.join(format!("other-{number:04}")), b"other").unwrap();
    }
    let root = dunce::canonicalize(root).unwrap();
    let requested = root.join("wanted");
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args([
                "server",
                "--index",
                "--scan-method",
                "walk",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(fixture.path().join("index"))
            .arg("--root")
            .arg(&root),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    assert!(matches!(
        client.refresh(&root).await.unwrap(),
        RefreshReply::Queued | RefreshReply::AlreadyPending
    ));
    let cli_root = requested.clone();
    let cwd = fixture.path().to_owned();
    let output = tokio::task::spawn_blocking(move || {
        binary(&cwd)
            .env("ZDIRSTAT_ENDPOINT", endpoint)
            .args(["--indexed", "--metric", "apparent"])
            .arg(cli_root)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Apparent: 14 B"));
    assert!(
        client
            .snapshot(&root)
            .await
            .unwrap()
            .snapshot
            .map(|data| data.into_snapshot().unwrap().root().coverage
                != zdirstat::snapshot::Coverage::Complete)
            .unwrap_or(true),
        "the requested directory should finish before the larger root"
    );
    assert!(
        client
            .snapshot(&requested)
            .await
            .unwrap()
            .snapshot
            .is_some()
    );
}

#[tokio::test]
async fn separate_indexer_bridge_prioritizes_a_directory_before_the_first_commit() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    let requested = root.join("wanted");
    fs::create_dir_all(&requested).unwrap();
    fs::write(requested.join("payload"), b"requested data").unwrap();
    for number in 0..1500 {
        fs::write(root.join(format!("other-{number:04}")), b"other").unwrap();
    }
    let root = dunce::canonicalize(root).unwrap();
    let requested = root.join("wanted");
    let data = fixture.path().join("index");
    let _indexer = Server(
        binary(fixture.path())
            .args(["index", "--scan-method", "walk", "--data-dir"])
            .arg(&data)
            .arg("--root")
            .arg(&root)
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(WAIT, async {
        loop {
            if Index::read_existing(data.join("index.sqlite3")).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args(["server", "--port", "0", "--data-dir"])
            .arg(&data),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            if client
                .status()
                .await
                .unwrap()
                .roots
                .iter()
                .any(|item| item.configured == Some(true))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let cwd = fixture.path().to_owned();
    let cli_root = requested.clone();
    let output = tokio::task::spawn_blocking(move || {
        binary(&cwd)
            .args(["--server", &endpoint, "--indexed", "--metric", "apparent"])
            .arg(cli_root)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Apparent: 14 B"));
    assert!(
        client
            .snapshot(&root)
            .await
            .unwrap()
            .snapshot
            .map(|data| data.into_snapshot().unwrap().root().coverage
                != zdirstat::snapshot::Coverage::Complete)
            .unwrap_or(true),
        "the separate indexer should still be scanning the configured root"
    );
    assert!(
        client
            .snapshot(&requested)
            .await
            .unwrap()
            .snapshot
            .is_some()
    );
}

#[tokio::test]
async fn indexed_scoped_search_waits_for_its_demand_scan() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    let requested = root.join("wanted");
    fs::create_dir_all(&requested).unwrap();
    fs::write(requested.join("needle.txt"), b"found").unwrap();
    for number in 0..1500 {
        fs::write(root.join(format!("other-{number:04}")), b"other").unwrap();
    }
    let root = dunce::canonicalize(root).unwrap();
    let requested = root.join("wanted");
    let (_server, endpoint) = Server::start(
        binary(fixture.path())
            .args([
                "server",
                "--index",
                "--scan-method",
                "walk",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(fixture.path().join("index"))
            .arg("--root")
            .arg(&root),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    assert!(matches!(
        client.refresh(&root).await.unwrap(),
        RefreshReply::Queued | RefreshReply::AlreadyPending
    ));
    let cwd = fixture.path().to_owned();
    let output = tokio::task::spawn_blocking(move || {
        binary(&cwd)
            .args(["--server", &endpoint, "--indexed", "--view", "list"])
            .arg(requested)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("needle.txt"),
        "{output:?}"
    );
    assert!(
        client
            .snapshot(&root)
            .await
            .unwrap()
            .snapshot
            .map(|data| data.into_snapshot().unwrap().root().coverage
                != zdirstat::snapshot::Coverage::Complete)
            .unwrap_or(true)
    );
}

#[tokio::test]
async fn nested_snapshot_reads_only_the_requested_subtree() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    let wanted = root.join("wanted");
    let other = root.join("other");
    fs::create_dir_all(&wanted).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::write(wanted.join("needed"), b"needed").unwrap();
    fs::write(other.join("unrelated"), b"other").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let wanted = root.join("wanted");
    let database = fixture.path().join("index.sqlite");
    let index = Index::open(&database).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();
    let unrelated = index
        .read()
        .unwrap()
        .by_path(&root, &root.join("other/unrelated"))
        .unwrap()
        .unwrap()
        .entry
        .id;
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute(
            "UPDATE entries SET data=x'00' WHERE id=?",
            [unrelated.0 as i64],
        )
        .unwrap();
    let api = Api::new(index, Arc::new(FakeRefresh(root))).unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let snapshot = client
        .snapshot(&wanted)
        .await
        .unwrap()
        .snapshot
        .unwrap()
        .into_snapshot()
        .unwrap();
    assert!(
        snapshot
            .entries()
            .any(|entry| entry.path.ends_with("needed"))
    );
    server.abort();
}

#[tokio::test]
async fn requested_directory_cache_reopens_and_catches_up_after_restart() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    let requested = root.join("wanted");
    fs::create_dir_all(&requested).unwrap();
    fs::write(requested.join("payload"), b"old").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let requested = root.join("wanted");
    let data = fixture.path().join("index");
    let start = || {
        Server::start(
            binary(fixture.path())
                .args([
                    "server",
                    "--index",
                    "--scan-method",
                    "walk",
                    "--port",
                    "0",
                    "--data-dir",
                ])
                .arg(&data)
                .arg("--root")
                .arg(&root),
        )
    };
    let (server, endpoint) = start();
    let client = Client::new(&endpoint, None, None).unwrap();
    assert_eq!(
        client.refresh(&requested).await.unwrap(),
        RefreshReply::Queued
    );
    tokio::time::timeout(WAIT, async {
        while !client
            .snapshot(&requested)
            .await
            .unwrap()
            .snapshot
            .is_some_and(|data| {
                data.into_snapshot().unwrap().root().subtree_bytes.apparent
                    == zdirstat::snapshot::Bytes::Known(3)
            })
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    drop(server);
    fs::write(requested.join("payload"), b"updated contents").unwrap();
    let (_server, endpoint) = start();
    let client = Client::new(&endpoint, None, None).unwrap();
    let old = client
        .snapshot(&requested)
        .await
        .unwrap()
        .snapshot
        .unwrap()
        .into_snapshot()
        .unwrap();
    assert_eq!(
        old.root().subtree_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(3)
    );
    assert_eq!(
        client.refresh(&requested).await.unwrap(),
        RefreshReply::Queued
    );
    tokio::time::timeout(WAIT, async {
        loop {
            let response = client
                .snapshot(&requested)
                .await
                .unwrap();
            if response.snapshot.is_none() {
                let read = Index::read_existing(data.join("index.sqlite3")).unwrap();
                let entry = read.by_path(&root, &requested).unwrap();
                let subtree = entry.as_ref().map(|entry| {
                    read.completed_subtree_scan(&root, entry.entry.id).unwrap()
                });
                panic!(
                    "retained requested snapshot disappeared: previous_root={:?}, roots={:?}, direct_root={:?}, direct_report={:?}, root={:?}, entry={entry:?}, root_report={:?}, subtree_report={subtree:?}, watermark={:?}",
                    old.root(),
                    read.roots().unwrap(),
                    read.by_path(&requested, &requested).unwrap(),
                    read.completed_scan(&requested).unwrap(),
                    read.by_path(&root, &root).unwrap(),
                    read.completed_scan(&root).unwrap(),
                    read.watermark(),
                );
            }
            let latest = response.snapshot.unwrap()
                .into_snapshot()
                .unwrap();
            if latest.root().subtree_bytes.apparent == zdirstat::snapshot::Bytes::Known(16) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn automatic_index_detection_uses_service_but_explicit_false_never_probes() {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zdirstat::api::{RootStatus, Status};
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap().join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("cached"), b"1234567").unwrap();
    let index = Index::open(temp.path().join("db")).unwrap();
    let update = index
        .scan(&root, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    index.commit(&[update]).unwrap();
    let snapshot = index.read().unwrap().snapshot(&root).unwrap().unwrap();
    let response = SnapshotResponse {
        watermark: Revision(1),
        snapshot: Some(SnapshotData {
            root: snapshot.root().id,
            entries: snapshot.entries().cloned().collect(),
            times: snapshot.times(),
            issues: vec![],
            completed_scan: None,
            subtree_scans: vec![],
        }),
        sync: None,
    };
    let status = Status {
        pid: 1,
        watermark: Revision(1),
        roots: vec![RootStatus {
            root: root.clone(),
            configured: Some(true),
            revision: Revision(1),
            reference_at: None,
        }],
        progress: vec![],
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let routes = Router::new()
        .route(
            "/v1/status",
            get({
                let calls = calls.clone();
                move || {
                    let calls = calls.clone();
                    let status = status.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(status)
                    }
                }
            }),
        )
        .route(
            "/v1/snapshot",
            post(move || {
                let response = response.clone();
                async move { Json(response) }
            }),
        )
        .route("/v1/refresh", post(|| async { Json(RefreshReply::Fresh) }));
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    fs::write(root.join("cached"), b"new contents").unwrap();
    let current = temp.path().to_owned();
    let root1 = root.clone();
    let endpoint1 = endpoint.clone();
    let current1 = current.clone();
    let auto = tokio::task::spawn_blocking(move || {
        binary(&current1)
            .env("ZDIRSTAT_ENDPOINT", endpoint1)
            .args(["--metric", "apparent"])
            .arg(root1)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(auto.status.success(), "{auto:?}");
    assert!(String::from_utf8_lossy(&auto.stdout).contains("Apparent: 7 B"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let direct = tokio::task::spawn_blocking(move || {
        binary(&current)
            .env("ZDIRSTAT_ENDPOINT", endpoint)
            .args(["--indexed=false", "--metric", "apparent"])
            .arg(root)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(direct.status.success(), "{direct:?}");
    let direct_stdout = String::from_utf8_lossy(&direct.stdout);
    assert!(
        direct_stdout
            .lines()
            .any(|line| line == "Apparent: 12 B" || line == "Apparent: 12+ B"),
        "{direct_stdout}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn foreground_server_uses_its_selected_index_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"data").unwrap();
    let root = fs::canonicalize(root).unwrap();
    let data_dir = temp.path().join("state");
    let database = temp.path().join("index").join("chosen.sqlite3");
    let (_server, endpoint) = Server::start(
        binary(temp.path())
            .args(["server", "--index", "--port", "0", "--data-dir"])
            .arg(&data_dir)
            .arg("--index-file")
            .arg(&database)
            .arg("--root")
            .arg(&root),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    wait_for_initial_scan(&client).await;
    assert!(database.is_file());
    assert!(!data_dir.join("index.sqlite3").exists());
    assert!(client.snapshot(&root).await.unwrap().snapshot.is_some());
}

#[tokio::test]
async fn explicit_server_refresh_waits_for_new_committed_data() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file"), b"old").unwrap();
    let root = fs::canonicalize(root).unwrap();
    let (_server, endpoint) = Server::start(
        binary(temp.path())
            .args(["server", "--index", "--port", "0", "--data-dir"])
            .arg(temp.path().join("state"))
            .arg("--root")
            .arg(&root),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    wait_for_initial_scan(&client).await;
    let first = client.status().await.unwrap().watermark;
    fs::write(root.join("file"), b"new content").unwrap();
    let cwd = temp.path().to_owned();
    let target = root.clone();
    let output = tokio::task::spawn_blocking(move || {
        binary(&cwd)
            .args([
                "--server",
                &endpoint,
                "--indexed",
                "--refresh-index",
                "--metric",
                "apparent",
            ])
            .arg(target)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Apparent: 11 B"),
        "{output:?}"
    );
    assert!(client.status().await.unwrap().watermark > first);
}

#[tokio::test]
async fn explicit_server_indexed_search_requests_catch_up() {
    use axum::{Json, Router, routing::post};
    use std::sync::atomic::{AtomicBool, Ordering};
    let catch_up = Arc::new(AtomicBool::new(false));
    let routes = Router::new().route(
        "/v1/search",
        post({
            let catch_up = catch_up.clone();
            move |Json(request): Json<zdirstat::api::SearchRequest>| {
                let catch_up = catch_up.clone();
                async move {
                    catch_up.store(request.catch_up, Ordering::SeqCst);
                    Json(zdirstat::query::Page {
                        revision: Revision(1),
                        reference_at: SystemTime::UNIX_EPOCH,
                        hits: vec![],
                        next: None,
                    })
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_owned();
    let output = tokio::task::spawn_blocking(move || {
        binary(&cwd)
            .args(["--server", &endpoint, "--indexed", "--view", "list"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(catch_up.load(Ordering::SeqCst));
    server.abort();
}

#[tokio::test]
async fn root_query_and_index_report_stay_valid_across_other_root_commits_and_reject_stale_revision()
 {
    use zdirstat::api::{IndexReportRequest, RootQueryRequest};

    struct MultiRefresh(Vec<PathBuf>);

    impl Refresh for MultiRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            self.0.clone()
        }

        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }

    let fixture = tempfile::tempdir().unwrap();
    let root_a = fixture.path().join("root-a");
    let root_b = fixture.path().join("root-b");
    fs::create_dir_all(root_a.join("sub")).unwrap();
    fs::create_dir(&root_b).unwrap();
    fs::write(root_a.join("alpha.txt"), b"alpha").unwrap();
    fs::write(root_a.join("beta.log"), b"beta-bytes").unwrap();
    fs::write(root_a.join("sub").join("gamma.txt"), b"gamma").unwrap();
    fs::write(root_b.join("other.txt"), b"other").unwrap();
    let root_a = fs::canonicalize(root_a).unwrap();
    let root_b = fs::canonicalize(root_b).unwrap();

    let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
    let scan_a = index
        .scan(&root_a, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let commit_a = index.commit(&[scan_a]).unwrap().unwrap();
    let scan_b = index
        .scan(&root_b, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let commit_b = index.commit(&[scan_b]).unwrap().unwrap();
    assert_eq!(commit_a.revision, Revision(1));
    assert_eq!(commit_b.revision, Revision(2));

    let expected_a = index.read().unwrap().snapshot(&root_a).unwrap().unwrap();
    let expected_paths: Vec<PathBuf> = expected_a
        .entries()
        .map(|entry| entry.path.clone())
        .collect();
    assert_eq!(expected_paths.len(), 5);

    let api = Api::new(
        index.clone(),
        Arc::new(MultiRefresh(vec![root_a.clone(), root_b.clone()])),
    )
    .unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let addr = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{addr}"), None, None).unwrap();

    let status = client.status().await.unwrap();
    assert_eq!(status.watermark, Revision(2));
    let rev_a = status
        .roots
        .iter()
        .find(|entry| entry.root == root_a)
        .expect("root A in status")
        .revision;
    assert_eq!(rev_a, Revision(1));

    // Start paging root A and read its scan report at A's original revision.
    let page1 = client
        .root_query(&RootQueryRequest {
            root: root_a.clone(),
            revision: rev_a,
            query: Query::Page {
                after: None,
                limit: 2,
                filter: PageFilter::All,
            },
        })
        .await
        .unwrap();
    assert_eq!(page1.watermark, Revision(2));
    assert_eq!(page1.entries.len(), 2);
    let after = page1.next.expect("first page has continuation");

    let report1 = client
        .index_report(&IndexReportRequest {
            root: root_a.clone(),
            revision: rev_a,
        })
        .await
        .unwrap();
    assert_eq!(report1.watermark, Revision(2));
    assert_eq!(report1.times, expected_a.times());
    assert_eq!(report1.issues, expected_a.issues());

    // Update root B so the global watermark advances while root A's revision stays unchanged.
    fs::write(root_b.join("later.txt"), b"updated-b").unwrap();
    let scan_b2 = index
        .scan(&root_b, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let commit_b2 = index.commit(&[scan_b2]).unwrap().unwrap();
    assert_eq!(commit_b2.revision, Revision(3));

    // Contrast: global-watermark-fenced /v1/query rejects the prior global watermark.
    assert!(matches!(
        client
            .query(&QueryRequest {
                root: root_a.clone(),
                watermark: Some(Revision(2)),
                query: Query::Page {
                    after: Some(after),
                    limit: 2,
                    filter: PageFilter::All,
                },
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));

    // Root-revision-fenced paging and scan report for A still succeed using A's original revision.
    let mut collected = page1.entries;
    let mut cursor = Some(after);
    while let Some(next_after) = cursor {
        let page = client
            .root_query(&RootQueryRequest {
                root: root_a.clone(),
                revision: rev_a,
                query: Query::Page {
                    after: Some(next_after),
                    limit: 2,
                    filter: PageFilter::All,
                },
            })
            .await
            .unwrap();
        assert_eq!(page.watermark, Revision(3));
        collected.extend(page.entries);
        cursor = page.next;
    }
    let collected_paths: Vec<PathBuf> = collected
        .iter()
        .map(|entry| entry.entry.path.clone())
        .collect();
    assert_eq!(collected_paths, expected_paths);

    let report2 = client
        .index_report(&IndexReportRequest {
            root: root_a.clone(),
            revision: rev_a,
        })
        .await
        .unwrap();
    assert_eq!(report2.watermark, Revision(3));
    assert_eq!(report2.times, report1.times);
    assert_eq!(report2.issues, report1.issues);

    // Now update root A; both endpoints must reject A's stale revision with HTTP 409.
    let added = root_a.join("delta.txt");
    fs::write(&added, b"changed-a").unwrap();
    let scan_a2 = index
        .scan(&root_a, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let commit_a2 = index.commit(&[scan_a2]).unwrap().unwrap();
    assert_eq!(commit_a2.revision, Revision(4));

    assert!(matches!(
        client
            .root_query(&RootQueryRequest {
                root: root_a.clone(),
                revision: rev_a,
                query: Query::Page {
                    after: Some(after),
                    limit: 2,
                    filter: PageFilter::All,
                },
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client
            .index_report(&IndexReportRequest {
                root: root_a.clone(),
                revision: rev_a,
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));

    // Revision(0) is rejected with 409 and unindexed roots return 404.
    assert!(matches!(
        client
            .root_query(&RootQueryRequest {
                root: root_a.clone(),
                revision: Revision(0),
                query: Query::ByPath {
                    path: added.clone(),
                },
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client
            .index_report(&IndexReportRequest {
                root: root_a.clone(),
                revision: Revision(0),
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    let missing = fixture.path().join("unindexed");
    assert!(matches!(
        client
            .root_query(&RootQueryRequest {
                root: missing.clone(),
                revision: Revision(1),
                query: Query::Page {
                    after: None,
                    limit: 2,
                    filter: PageFilter::All,
                },
            })
            .await,
        Err(Error::Response { status: 404, .. })
    ));
    assert!(matches!(
        client
            .index_report(&IndexReportRequest {
                root: missing,
                revision: Revision(1),
            })
            .await,
        Err(Error::Response { status: 404, .. })
    ));

    // Querying and reading the report at A's new revision succeeds with the updated tree.
    let fresh_lookup = client
        .root_query(&RootQueryRequest {
            root: root_a.clone(),
            revision: commit_a2.revision,
            query: Query::ByPath {
                path: added.clone(),
            },
        })
        .await
        .unwrap();
    assert_eq!(fresh_lookup.watermark, Revision(4));
    assert_eq!(fresh_lookup.entries.len(), 1);
    assert_eq!(fresh_lookup.entries[0].entry.path, added);

    let fresh_report = client
        .index_report(&IndexReportRequest {
            root: root_a,
            revision: commit_a2.revision,
        })
        .await
        .unwrap();
    assert_eq!(fresh_report.watermark, Revision(4));

    server.abort();
}

#[tokio::test]
async fn root_sorted_directory_stays_valid_across_other_root_commits_and_rejects_stale_revision() {
    use zdirstat::{
        api::{DirectorySort, RootSortedDirectoryRequest, SortedDirectoryRequest},
        snapshot::ByteMetric,
    };

    struct MultiRefresh(Vec<PathBuf>);

    impl Refresh for MultiRefresh {
        fn roots(&self) -> Vec<PathBuf> {
            self.0.clone()
        }

        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }

    let fixture = tempfile::tempdir().unwrap();
    let root_a = fixture.path().join("root-a");
    let root_b = fixture.path().join("root-b");
    fs::create_dir(&root_a).unwrap();
    fs::create_dir(&root_b).unwrap();
    fs::write(root_a.join("a.txt"), vec![b'a'; 100]).unwrap();
    fs::write(root_a.join("b.txt"), vec![b'b'; 200]).unwrap();
    fs::write(root_a.join("c.txt"), vec![b'c'; 300]).unwrap();
    fs::write(root_b.join("other.txt"), b"other").unwrap();
    let root_a = fs::canonicalize(root_a).unwrap();
    let root_b = fs::canonicalize(root_b).unwrap();

    let index = Index::open(fixture.path().join("index.sqlite")).unwrap();
    let scan_a = index
        .scan(&root_a, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let commit_a = index.commit(&[scan_a]).unwrap().unwrap();
    let scan_b = index
        .scan(&root_b, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let commit_b = index.commit(&[scan_b]).unwrap().unwrap();
    assert_eq!(commit_a.revision, Revision(1));
    assert_eq!(commit_b.revision, Revision(2));

    let api = Api::new(
        index.clone(),
        Arc::new(MultiRefresh(vec![root_a.clone(), root_b.clone()])),
    )
    .unwrap();
    let bound = ListenerConfig {
        port: 0,
        ..Default::default()
    }
    .bind(api)
    .await
    .unwrap();
    let addr = bound.addresses()[0];
    let server = tokio::spawn(bound.serve(std::future::pending()));
    let client = Client::new(&format!("http://{addr}"), None, None).unwrap();

    // existing_root_directory pins to root A's revision (1), even though global watermark is 2.
    let selected = client
        .existing_root_directory(&root_a, &root_a, true, true)
        .await
        .unwrap()
        .expect("root A selected");
    assert_eq!(selected.revision, Revision(1));
    let root_a_id = selected.directory.id;

    // Fetch first sorted page of root A at its root revision.
    let page1 = client
        .root_sorted_directory(&RootSortedDirectoryRequest {
            root: root_a.clone(),
            directory: root_a_id,
            revision: selected.revision,
            sort: DirectorySort::Size,
            metric: ByteMetric::Apparent,
            after: None,
            before: None,
            last: false,
            limit: 2,
        })
        .await
        .unwrap();
    assert_eq!(page1.watermark, Revision(2));
    assert_eq!(page1.total, 3);
    assert_eq!(page1.children.len(), 2);
    let cursor = page1.next.expect("first page has continuation");

    // Advance global watermark via unrelated root B while root A stays unchanged.
    fs::write(root_b.join("later.txt"), b"updated-b").unwrap();
    let scan_b2 = index
        .scan(&root_b, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let commit_b2 = index.commit(&[scan_b2]).unwrap().unwrap();
    assert_eq!(commit_b2.revision, Revision(3));

    // Contrast: global-watermark /v1/sorted-directory rejects watermark 2 with HTTP 409.
    assert!(matches!(
        client
            .sorted_directory(&SortedDirectoryRequest {
                root: root_a.clone(),
                directory: root_a_id,
                watermark: Revision(2),
                sort: DirectorySort::Size,
                metric: ByteMetric::Apparent,
                after: Some(cursor),
                before: None,
                last: false,
                limit: 2,
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));

    // Root-scoped /v1/root-sorted-directory continues seamlessly at root A's original revision.
    let page2 = client
        .root_sorted_directory(&RootSortedDirectoryRequest {
            root: root_a.clone(),
            directory: root_a_id,
            revision: selected.revision,
            sort: DirectorySort::Size,
            metric: ByteMetric::Apparent,
            after: Some(cursor),
            before: None,
            last: false,
            limit: 2,
        })
        .await
        .unwrap();
    assert_eq!(page2.watermark, Revision(3));
    assert_eq!(page2.total, 3);
    assert_eq!(page2.children.len(), 1);
    assert!(page2.next.is_none());
    let names: Vec<_> = page1
        .children
        .iter()
        .chain(page2.children.iter())
        .map(|row| row.entry.path.file_name().unwrap().to_os_string())
        .collect();
    assert_eq!(
        names,
        vec![
            std::ffi::OsString::from("c.txt"),
            std::ffi::OsString::from("b.txt"),
            std::ffi::OsString::from("a.txt"),
        ]
    );

    // Committing a change to root A itself must reject A's stale revision with HTTP 409.
    fs::write(root_a.join("d.txt"), vec![b'd'; 400]).unwrap();
    let scan_a2 = index
        .scan(&root_a, |_| std::ops::ControlFlow::Continue(()))
        .unwrap();
    let commit_a2 = index.commit(&[scan_a2]).unwrap().unwrap();
    assert_eq!(commit_a2.revision, Revision(4));

    assert!(matches!(
        client
            .root_sorted_directory(&RootSortedDirectoryRequest {
                root: root_a.clone(),
                directory: root_a_id,
                revision: selected.revision,
                sort: DirectorySort::Size,
                metric: ByteMetric::Apparent,
                after: None,
                before: None,
                last: false,
                limit: 2,
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));

    // Revision(0) returns 409 and unknown roots return 404.
    assert!(matches!(
        client
            .root_sorted_directory(&RootSortedDirectoryRequest {
                root: root_a.clone(),
                directory: root_a_id,
                revision: Revision(0),
                sort: DirectorySort::Size,
                metric: ByteMetric::Apparent,
                after: None,
                before: None,
                last: false,
                limit: 2,
            })
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(matches!(
        client
            .root_sorted_directory(&RootSortedDirectoryRequest {
                root: fixture.path().join("unindexed"),
                directory: root_a_id,
                revision: Revision(1),
                sort: DirectorySort::Size,
                metric: ByteMetric::Apparent,
                after: None,
                before: None,
                last: false,
                limit: 2,
            })
            .await,
        Err(Error::Response { status: 404, .. })
    ));

    // Reading at A's new revision succeeds and observes the new child.
    let fresh = client
        .root_sorted_directory(&RootSortedDirectoryRequest {
            root: root_a,
            directory: root_a_id,
            revision: commit_a2.revision,
            sort: DirectorySort::Size,
            metric: ByteMetric::Apparent,
            after: None,
            before: None,
            last: false,
            limit: 4,
        })
        .await
        .unwrap();
    assert_eq!(fresh.watermark, Revision(4));
    assert_eq!(fresh.total, 4);
    assert_eq!(fresh.children[0].entry.path.file_name().unwrap(), "d.txt");

    server.abort();
}

async fn wait_for_fresh_snapshot(client: &Client, root: &Path) -> SnapshotResponse {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let response = client.snapshot(root).await.unwrap();
            let complete = response.snapshot.as_ref().is_some_and(|data| {
                data.entries
                    .iter()
                    .find(|entry| entry.id == data.root)
                    .is_some_and(|entry| {
                        entry.coverage == zdirstat::snapshot::Coverage::Complete && !entry.stale
                    })
            });
            let fresh = response.sync.as_ref().is_some_and(|sync| {
                sync.fresh
                    && sync.watched
                    && sync.dirty_paths.is_empty()
                    && sync.incomplete_dirs.is_empty()
            });
            if complete && fresh {
                return response;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("snapshot did not reach fresh complete state")
}

#[tokio::test]
async fn indexed_snapshot_reports_fresh_sync_and_cli_reconciles_uncommitted_local_delta() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let root = dir.join("tree");
    fs::create_dir_all(root.join("a")).unwrap();
    fs::create_dir_all(root.join("b")).unwrap();
    fs::create_dir_all(root.join("c")).unwrap();
    fs::write(root.join("a").join("keep.txt"), vec![b'a'; 10]).unwrap();
    fs::write(root.join("b").join("drop.txt"), vec![b'b'; 25]).unwrap();
    fs::write(root.join("c").join("stay.txt"), vec![b'c'; 40]).unwrap();
    let root = dunce::canonicalize(&root).unwrap();
    let data_dir = dir.join("data");

    let (server, endpoint) = Server::start(
        binary(dir)
            .args([
                "server",
                "--index",
                "--scan-method",
                "walk",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(&data_dir)
            .arg("--root")
            .arg(&root),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    let fresh = wait_for_fresh_snapshot(&client, &root).await;
    assert_eq!(
        fresh.sync,
        Some(zdirstat::api::SnapshotSync {
            fresh: true,
            watched: true,
            dirty_paths: Vec::new(),
            incomplete_dirs: Vec::new(),
        })
    );

    let initial_map = binary(dir)
        .args([
            "--server",
            &endpoint,
            "--indexed=true",
            "--metric",
            "apparent",
            "--color",
            "never",
        ])
        .arg(&root)
        .output()
        .unwrap();
    assert!(
        initial_map.status.success(),
        "{}",
        String::from_utf8_lossy(&initial_map.stderr)
    );
    let initial_stdout = String::from_utf8_lossy(&initial_map.stdout);
    assert!(
        initial_stdout.contains("Apparent: 75 B"),
        "{initial_stdout}"
    );

    // Stop the indexing server and serve the committed index read-only (no active watcher).
    drop(server);
    let (_ro_server, ro_endpoint) = Server::start(
        binary(dir)
            .args(["server", "--port", "0", "--data-dir"])
            .arg(&data_dir),
    );
    let ro_client = Client::new(&ro_endpoint, None, None).unwrap();
    let ro_snapshot = ro_client.snapshot(&root).await.unwrap();
    assert!(ro_snapshot.snapshot.is_some());
    let ro_sync = ro_snapshot
        .sync
        .expect("read-only snapshot includes sync metadata");
    assert!(!ro_sync.fresh);
    assert!(!ro_sync.watched);

    // Ensure directory mtimes advance past coarse filesystem timer ticks.
    tokio::time::sleep(Duration::from_millis(25)).await;
    fs::write(root.join("a").join("added.txt"), vec![b'x'; 100]).unwrap();
    fs::remove_file(root.join("b").join("drop.txt")).unwrap();

    let updated_map = binary(dir)
        .args([
            "--server",
            &ro_endpoint,
            "--indexed=true",
            "--metric",
            "apparent",
            "--color",
            "never",
        ])
        .arg(&root)
        .output()
        .unwrap();
    assert!(
        updated_map.status.success(),
        "{}",
        String::from_utf8_lossy(&updated_map.stderr)
    );
    let updated_stdout = String::from_utf8_lossy(&updated_map.stdout);
    assert!(
        updated_stdout.contains("Apparent: 150 B"),
        "{updated_stdout}"
    );
}

#[tokio::test]
async fn scoped_snapshot_populates_sync_metadata_for_subdirectory() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let root = dir.join("tree");
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("file.txt"), b"hello").unwrap();
    let root = dunce::canonicalize(&root).unwrap();
    let sub = root.join("sub");
    let data_dir = dir.join("data");

    let (server, endpoint) = Server::start(
        binary(dir)
            .args([
                "server",
                "--index",
                "--scan-method",
                "walk",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(&data_dir)
            .arg("--root")
            .arg(&root),
    );
    let client = Client::new(&endpoint, None, None).unwrap();
    wait_for_fresh_snapshot(&client, &root).await;

    let scoped = client.scoped_snapshot(&root, &sub).await.unwrap();
    assert!(scoped.snapshot.is_some());
    assert_eq!(
        scoped.sync,
        Some(zdirstat::api::SnapshotSync {
            fresh: true,
            watched: true,
            dirty_paths: Vec::new(),
            incomplete_dirs: Vec::new(),
        })
    );

    drop(server);
    let (_ro_server, ro_endpoint) = Server::start(
        binary(dir)
            .args(["server", "--port", "0", "--data-dir"])
            .arg(&data_dir),
    );
    let ro_client = Client::new(&ro_endpoint, None, None).unwrap();
    let ro_scoped = ro_client.scoped_snapshot(&root, &sub).await.unwrap();
    assert!(ro_scoped.snapshot.is_some());
    assert_eq!(
        ro_scoped.sync,
        Some(zdirstat::api::SnapshotSync {
            fresh: false,
            watched: false,
            dirty_paths: Vec::new(),
            incomplete_dirs: Vec::new(),
        })
    );
}
