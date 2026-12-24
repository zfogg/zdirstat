use std::{
    fs,
    io::Write,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use zdirstat::api::{Client, RefreshPhase, RefreshReply, Status, StreamEvent};

const BINARY: &str = env!("CARGO_BIN_EXE_zdirstat");

struct Fixture {
    _temporary: tempfile::TempDir,
    directory: PathBuf,
    root: PathBuf,
    config: PathBuf,
    data: PathBuf,
    port: u16,
}

impl Fixture {
    fn command(&self) -> Command {
        let mut command = Command::new(BINARY);
        command
            .env("APPDATA", self.directory.join("appdata"))
            .env("LOCALAPPDATA", self.directory.join("localappdata"))
            .env("PROGRAMDATA", self.directory.join("programdata"));
        command
    }

    fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let directory = dunce::canonicalize(temporary.path()).unwrap();
        let root = directory.join("scan fixture");
        fs::create_dir(&root).unwrap();
        let config = directory.join("managed config.toml");
        let data = directory.join("service state");
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let fixture = Self {
            _temporary: temporary,
            directory,
            root,
            config,
            data,
            port,
        };
        fixture.write_config(1000, "");
        fixture
    }

    fn write_config(&self, rate: u32, api: &str) {
        // JSON escaped strings have the same syntax for the paths in this
        // generated fixture, including Windows backslashes and spaces.
        let root = serde_json::to_string(self.root.to_str().unwrap()).unwrap();
        fs::write(&self.config, format!(
            "[daemon]\nroots = [{root}]\nntfs_mft = false\nobservations_per_second = {rate}\n\n[api]\nport = {}\n{api}",
            self.port,
        )).unwrap();
    }

    fn daemon(&self, data: &Path) -> Command {
        let mut command = self.command();
        command
            .arg("daemon")
            .arg("--service-scope=user")
            .args(["--service-name", "fixture"])
            .arg("--config")
            .arg(&self.config)
            .arg("--data-dir")
            .arg(data)
            .env_remove("ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND");
        command
    }

    fn control(&self, arg: &str) -> Output {
        let mut command = self.command();
        command
            .arg("daemon")
            .arg(arg)
            .arg("--data-dir")
            .arg(&self.data);
        if arg == "probe" {
            command.arg("--config").arg(&self.config);
        }
        command.output().unwrap()
    }

    fn start(&self) -> Process {
        let child = self
            .daemon(&self.data)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        Process(child)
    }

    fn indexed_stdout(&self, endpoint: &str) -> Output {
        self.command()
            .args([
                "--server", endpoint, "--metric", "apparent", "--color", "never",
            ])
            .arg(&self.root)
            .env("PROGRAMDATA", self.directory.join("programdata"))
            .env("APPDATA", self.directory.join("appdata"))
            .env_remove("ZDIRSTAT_ENDPOINT")
            .env_remove("ZDIRSTAT_API_CA_FILE")
            .env_remove("ZDIRSTAT_API_TOKEN_FILE")
            .output()
            .unwrap()
    }
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[track_caller]
fn until(description: &str, mut ready: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        if ready() {
            return;
        }
        assert!(
            Instant::now() < until,
            "timed out waiting for {description}"
        );
        thread::sleep(Duration::from_millis(30));
    }
}

fn expect_success(output: Output) -> String {
    assert!(
        output.status.success(),
        "stderr: {}\nstdout: {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn status(client: &Client) -> Option<Status> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(1), client.status())
                .await
                .ok()?
                .ok()
        })
}

#[track_caller]
fn wait_for_pid(client: &Client, pid: u32) {
    until(&format!("status from daemon PID {pid}"), || {
        status(client).is_some_and(|status| {
            assert_eq!(status.pid, pid, "unexpected daemon on the fixture port");
            true
        })
    });
}

#[test]
fn managed_mft_selects_direct_or_walk_without_duplicate_indexing() {
    use zdirstat::api::direct_mft::{DirectContinuity, DirectStartupPhase};
    let fixture = Fixture::new();
    fs::write(fixture.root.join("file"), b"data").unwrap();
    let mut command = fixture.daemon(&fixture.data);
    command
        .args(["--scan-method", "mft"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut process = Process(command.spawn().unwrap());
    let endpoint = format!("http://127.0.0.1:{}", fixture.port);
    let client = Client::new(&endpoint, None, None).unwrap();
    wait_for_pid(&client, process.0.id());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let direct = loop {
        if let Ok(roots) = runtime.block_on(client.direct_mft_roots())
            && let Some(root) = roots
                .iter()
                .find(|root| root.startup.phase == DirectStartupPhase::Ready)
        {
            assert_eq!(root.startup.continuity, DirectContinuity::Observed);
            break true;
        }
        if status(&client).is_some_and(|status| status.watermark.0 > 0) {
            break false;
        }
        assert!(
            Instant::now() < deadline,
            "MFT classification did not finish"
        );
        thread::sleep(Duration::from_millis(30));
    };
    eprintln!(
        "managed MFT fixture selected {}",
        if direct { "direct" } else { "walk fallback" }
    );
    if direct {
        let tracker = zdirstat::loading::LoadingTracker::new(
            zdirstat::loading::LoadingKind::RemoteMftDirectory,
        );
        let snapshot = runtime
            .block_on(zdirstat::api::direct_snapshot::load(
                &client,
                &fixture.root,
                &tracker,
            ))
            .unwrap();
        assert!(snapshot.entries().any(|entry| entry.path.ends_with("file")));
        assert!(!snapshot.issues().is_empty());
        let index =
            zdirstat::index::Index::open_existing(fixture.data.join("index.sqlite3")).unwrap();
        assert!(
            index.read().unwrap().roots().unwrap().is_empty(),
            "direct root was also persisted in the walk index"
        );
    } else {
        // Incremental walk indexing can publish a root-only revision before
        // the first child. Wait for the requested observation rather than
        // treating any nonzero watermark as a completed traversal.
        until("the walk fallback to index the file", || {
            runtime
                .block_on(client.snapshot(&fixture.root))
                .ok()
                .and_then(|response| response.snapshot)
                .and_then(|snapshot| snapshot.into_snapshot().ok())
                .is_some_and(|snapshot| {
                    snapshot.entries().any(|entry| entry.path.ends_with("file"))
                })
        });
    }
    expect_success(fixture.control("request-stop"));
    until("the classified daemon to stop", || {
        process
            .0
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
}

#[cfg(unix)]
#[test]
fn foreground_service_starts_without_a_config_using_the_user_home() {
    // This command intentionally uses its standard port. Avoid interfering
    // with an existing service or scanning the host root under a root token.
    let uid = Command::new("id").arg("-u").output().unwrap();
    if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
        return;
    }
    let Ok(port) = TcpListener::bind((Ipv4Addr::LOCALHOST, 8118)) else {
        return;
    };
    drop(port);
    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path().join("home");
    let data = fixture.path().join("state");
    fs::create_dir(&home).unwrap();
    fs::write(home.join("visible"), b"fresh").unwrap();
    let home = dunce::canonicalize(home).unwrap();
    let mut process = Process(
        Command::new(BINARY)
            .arg("service")
            .arg("--data-dir")
            .arg(&data)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", fixture.path().join("config"))
            .env("XDG_STATE_HOME", fixture.path().join("xdg-state"))
            .env_remove("ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = Client::new("http://127.0.0.1:8118", None, None).unwrap();
    wait_for_pid(&client, process.0.id());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    until("the default service root to be indexed", || {
        runtime
            .block_on(client.snapshot(&home))
            .ok()
            .and_then(|response| response.snapshot)
            .and_then(|snapshot| snapshot.into_snapshot().ok())
            .is_some_and(|snapshot| {
                snapshot
                    .entries()
                    .any(|entry| entry.path == home.join("visible"))
            })
    });
    let output = Command::new(BINARY)
        .args(["service", "request-stop", "--data-dir"])
        .arg(&data)
        .output()
        .unwrap();
    expect_success(output);
    until("the foreground service to stop", || {
        process
            .0
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
}

#[test]
fn foreground_service_indexes_and_serves_a_configured_root() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("visible"), b"data").unwrap();
    let mut process = Process(
        Command::new(BINARY)
            .arg("service")
            .arg("--config")
            .arg(&fixture.config)
            .arg("--data-dir")
            .arg(&fixture.data)
            .arg("--log-dir")
            .arg(fixture.directory.join("logs"))
            .env_remove("ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let endpoint = format!("http://127.0.0.1:{}", fixture.port);
    let client = Client::new(&endpoint, None, None).unwrap();
    wait_for_pid(&client, process.0.id());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    until("the service to index its configured root", || {
        runtime
            .block_on(client.snapshot(&fixture.root))
            .ok()
            .and_then(|response| response.snapshot)
            .and_then(|snapshot| snapshot.into_snapshot().ok())
            .is_some_and(|snapshot| {
                snapshot
                    .entries()
                    .any(|entry| entry.path.ends_with("visible"))
            })
    });
    let output = Command::new(BINARY)
        .args(["service", "request-stop", "--data-dir"])
        .arg(&fixture.data)
        .output()
        .unwrap();
    expect_success(output);
    until("the foreground service to stop", || {
        process
            .0
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
}

#[test]
fn foreground_service_reports_log_directory_creation_failure() {
    let fixture = Fixture::new();
    let log_path = fixture.directory.join("not-a-log-directory");
    fs::write(&log_path, b"existing file").unwrap();
    let output = Command::new(BINARY)
        .arg("service")
        .arg("--config")
        .arg(&fixture.config)
        .arg("--data-dir")
        .arg(&fixture.data)
        .arg("--log-dir")
        .arg(&log_path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("could not open service logs"), "{error}");
    assert!(error.contains("not-a-log-directory"), "{error}");
    assert_eq!(fs::read(&log_path).unwrap(), b"existing file");
}

#[test]
fn binary_serves_retained_data_during_restart_and_rejects_two_owners() {
    let fixture = Fixture::new();
    let endpoint = format!("http://127.0.0.1:{}", fixture.port);
    let client = Client::new(&endpoint, None, None).unwrap();
    fs::write(fixture.root.join("original.txt"), b"original").unwrap();
    let mut process = fixture.start();
    until("the daemon startup probe", || {
        fixture.control("probe").status.success()
    });
    wait_for_pid(&client, process.0.id());
    until("the initial committed revision", || {
        status(&client).is_some_and(|status| status.watermark.0 > 0)
    });
    let shown = expect_success(fixture.indexed_stdout(&endpoint));
    assert!(shown.contains("8 B"), "{shown}");

    assert!(
        !fixture
            .daemon(&fixture.data)
            .output()
            .unwrap()
            .status
            .success()
    );
    let other_scope = fixture.directory.join("other scope");
    assert!(
        !fixture
            .daemon(&other_scope)
            .output()
            .unwrap()
            .status
            .success()
    );
    wait_for_pid(&client, process.0.id());

    expect_success(fixture.control("request-stop"));
    until("the daemon to stop", || {
        process
            .0
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
    expect_success(fixture.control("stopped"));
    let unreachable = fixture.indexed_stdout(&endpoint);
    assert!(!unreachable.status.success());
    assert!(String::from_utf8_lossy(&unreachable.stderr).contains("installed zdirstat daemon"));
    fs::write(fixture.root.join("original.txt"), b"now changed offline").unwrap();
    for n in 0..8 {
        fs::write(fixture.root.join(format!("more-{n}")), b"other data").unwrap();
    }
    fixture.write_config(4, "");
    let mut reopened = fixture.start();
    until("the restarted daemon probe", || {
        fixture.control("probe").status.success()
    });
    wait_for_pid(&client, reopened.0.id());
    // A fast restart scan can publish before this request. In either case the
    // snapshot's data must agree with its watermark.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let reopened_snapshot = runtime.block_on(client.snapshot(&fixture.root)).unwrap();
    let snapshot = reopened_snapshot.snapshot.unwrap().into_snapshot().unwrap();
    // A restart can now publish multiple incremental revisions. Every
    // committed snapshot must still reconcile its own file measurements.
    let expected_bytes: u64 = snapshot
        .entries()
        .filter(|entry| entry.kind == zdirstat::snapshot::EntryKind::File)
        .map(|entry| match entry.observed_bytes.apparent {
            zdirstat::snapshot::Bytes::Known(bytes) => bytes,
            other => panic!("unexpected file measurement: {other:?}"),
        })
        .sum();
    assert_eq!(
        snapshot.root().subtree_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(expected_bytes)
    );
    until("the completed restart scan", || {
        runtime
            .block_on(client.snapshot(&fixture.root))
            .ok()
            .and_then(|response| response.snapshot)
            .and_then(|snapshot| snapshot.into_snapshot().ok())
            .is_some_and(|snapshot| {
                snapshot.root().coverage == zdirstat::snapshot::Coverage::Complete
                    && snapshot.root().subtree_bytes.apparent
                        == zdirstat::snapshot::Bytes::Known(99)
                    && snapshot.entries().any(|entry| {
                        entry.path == fixture.root.join("original.txt")
                            && entry.observed_bytes.apparent == zdirstat::snapshot::Bytes::Known(19)
                    })
                    && (0..8).all(|number| {
                        snapshot.entries().any(|entry| {
                            entry.path == fixture.root.join(format!("more-{number}"))
                                && entry.observed_bytes.apparent
                                    == zdirstat::snapshot::Bytes::Known(10)
                        })
                    })
            })
    });
    assert!(expect_success(fixture.indexed_stdout(&endpoint)).contains("99 B"));
    expect_success(fixture.control("request-stop"));
    until("the restarted daemon to stop", || {
        reopened
            .0
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
}

#[test]
fn cleanup_forces_a_committed_refresh_when_watchers_ignore_the_mutation() {
    let mut fixture = Fixture::new();
    // The real managed watcher intentionally ignores events below its state
    // directory. These two regular files model dropped watcher hints.
    fixture.data = fixture.root.join("service state");
    fs::create_dir(&fixture.data).unwrap();
    let first = fixture.data.join("fixture-old");
    let second = fixture.data.join("fixture-new");
    fs::write(&first, "first").unwrap();
    fs::write(&second, "second").unwrap();
    let endpoint = format!("http://127.0.0.1:{}", fixture.port);
    let client = Client::new(&endpoint, None, None).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _daemon = fixture.start();
    until("the initial cleanup fixture scan", || {
        status(&client).is_some_and(|status| {
            status
                .progress
                .iter()
                .any(|progress| progress.phase == RefreshPhase::Complete)
        })
    });
    assert_eq!(
        runtime.block_on(client.refresh(&fixture.root)).unwrap(),
        RefreshReply::Fresh
    );
    let read_index = || runtime.block_on(client.snapshot(&fixture.root)).unwrap();
    let initial = read_index();
    let before = initial.watermark;
    let mut stream = runtime.block_on(client.subscribe(before)).unwrap();
    let initial = initial.snapshot.unwrap().into_snapshot().unwrap();
    assert!(initial.entries().any(|entry| entry.path == first));
    assert!(initial.entries().any(|entry| entry.path == second));

    fs::remove_file(&first).unwrap();
    assert_eq!(
        runtime.block_on(client.refresh(&fixture.root)).unwrap(),
        RefreshReply::Fresh
    );
    let cached = read_index().snapshot.unwrap().into_snapshot().unwrap();
    assert!(cached.entries().any(|entry| entry.path == first));

    let mut child = fixture
        .command()
        .current_dir(&fixture.directory)
        .args(["cleanup", "--root"])
        .arg(&fixture.root)
        .arg("--path")
        .arg(&second)
        .args([
            "--permanent",
            "--execute",
            "--refresh-index",
            "--endpoint",
            &endpoint,
        ])
        .env("PROGRAMDATA", fixture.directory.join("programdata"))
        .env("APPDATA", fixture.directory.join("appdata"))
        .env_remove("ZDIRSTAT_API_TOKEN_FILE")
        .env_remove("ZDIRSTAT_API_CA_FILE")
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
    let text = expect_success(output);
    assert!(text.contains("reconciled the committed index"), "{text}");
    assert!(!second.exists());
    let published = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match stream.recv().await.expect("committed cleanup stream") {
                    StreamEvent::Commit { commit } if commit.revision > before => {
                        break commit.revision;
                    }
                    StreamEvent::Resnapshot { reason, .. } => {
                        panic!("cleanup stream gap: {reason:?}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for the cleanup commit")
    });
    let committed = read_index();
    assert!(committed.watermark >= published);
    assert!(committed.watermark > before);
    let committed = committed.snapshot.unwrap().into_snapshot().unwrap();
    assert!(
        !committed
            .entries()
            .any(|entry| entry.path == first || entry.path == second)
    );
}

#[test]
fn indexed_worker_cleanup_publishes_a_real_daemon_revision() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use zdirstat::{
        cleanup::{IndexedMarkWithReasons, IndexedMarks},
        docker::DockerEngine,
        index::selection::SelectionMark,
        tui::{
            cleanup_review::{
                MixedDockerInput, MixedReviewWorker, MixedWorkerReply, UnstagedMixedWorkerConfig,
                indexed_refresh_callback,
            },
            input::Input,
        },
    };
    let mut fixture = Fixture::new();
    fixture.data = fixture.root.join("service state");
    fs::create_dir(&fixture.data).unwrap();
    let file = fixture.data.join("worker disposable");
    fs::write(&file, b"worker fixture").unwrap();
    let endpoint = format!("http://127.0.0.1:{}", fixture.port);
    let client = Client::new(&endpoint, None, None).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _daemon = fixture.start();
    until("the initial indexed worker scan", || {
        status(&client).is_some_and(|status| {
            status
                .progress
                .iter()
                .any(|progress| progress.phase == RefreshPhase::Complete)
        })
    });
    let initial = runtime.block_on(client.snapshot(&fixture.root)).unwrap();
    let revision = initial.watermark;
    let snapshot = initial.snapshot.unwrap().into_snapshot().unwrap();
    let root = snapshot.root();
    let entry = snapshot.entries().find(|entry| entry.path == file).unwrap();
    let mut stream = runtime.block_on(client.subscribe(revision)).unwrap();
    let mut marks = IndexedMarks::new(&fixture.directory, &root.path, revision).unwrap();
    marks
        .append_with_reasons(
            &root.path,
            revision,
            &[IndexedMarkWithReasons {
                mark: SelectionMark {
                    path: entry.path.clone(),
                    object: entry.object,
                    kind: entry.kind,
                    created: entry.created_at,
                },
                reasons: vec!["disposable worker fixture".into()],
            }],
        )
        .unwrap();
    let worker = MixedReviewWorker::start_from_local_marks(
        UnstagedMixedWorkerConfig {
            directory: fixture.directory.clone(),
            client: client.clone(),
            marks,
            root_identity: root.object,
            local_root: None,
            docker: MixedDockerInput::Owned(Vec::new()),
            expected_docker: 0,
            engine: DockerEngine::default(),
            refresh: indexed_refresh_callback(client.clone()),
            reason: Box::new(|_| "selected".into()),
        },
        fixture.root.clone(),
    )
    .unwrap();
    let next = || {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(reply) = worker.try_reply().unwrap() {
                break reply;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for indexed cleanup worker"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    let mut widget = match next() {
        MixedWorkerReply::Ready(widget) => widget,
        _ => panic!("expected review"),
    };
    worker.submit(widget.initial_request()).unwrap();
    let page = match next() {
        MixedWorkerReply::Page(page) => page,
        _ => panic!("expected review page"),
    };
    widget.set_page(page).unwrap();
    let mut input = Input::new(false);
    let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
    worker
        .submit(widget.event(&mut input, &key(KeyCode::Char('p'))))
        .unwrap();
    match next() {
        MixedWorkerReply::Mode {
            review_id,
            request_id,
            mode,
            estimate,
        } => widget
            .set_mode(review_id, request_id, mode, estimate)
            .unwrap(),
        _ => panic!("expected permanent mode"),
    }
    widget.event(&mut input, &key(KeyCode::Enter));
    widget.event(&mut input, &key(KeyCode::Enter));
    assert!(file.exists(), "default No must preserve the file");
    widget.event(&mut input, &key(KeyCode::Enter));
    widget.event(&mut input, &key(KeyCode::Char('y')));
    widget.event(&mut input, &key(KeyCode::Enter));
    widget.event(&mut input, &Event::Paste("DELETE PERMANENTLY".into()));
    worker
        .submit(widget.event(&mut input, &key(KeyCode::Enter)))
        .unwrap();
    match next() {
        MixedWorkerReply::Results {
            execution_error: None,
            refresh_error: None,
            docker_error: None,
            close_error: None,
            ..
        } => {}
        _ => panic!("expected successful cleanup and committed refresh"),
    }
    assert!(!file.exists());
    let published = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match stream.recv().await.expect("worker cleanup stream") {
                    StreamEvent::Commit { commit } if commit.revision > revision => {
                        break commit.revision;
                    }
                    StreamEvent::Resnapshot { reason, .. } => {
                        panic!("worker cleanup stream gap: {reason:?}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for worker cleanup commit")
    });
    let after = runtime.block_on(client.snapshot(&fixture.root)).unwrap();
    assert!(after.watermark >= published);
    assert!(
        !after
            .snapshot
            .unwrap()
            .into_snapshot()
            .unwrap()
            .entries()
            .any(|entry| entry.path == file)
    );
    worker.cancel();
}

#[test]
fn managed_probe_connects_with_tls_ca_and_token() {
    let fixture = Fixture::new();
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let certificate = fixture.directory.join("server certificate.pem");
    let private_key = fixture.directory.join("server key.pem");
    let token = fixture.directory.join("client token.txt");
    fs::write(&certificate, certified.cert.pem()).unwrap();
    fs::write(&private_key, certified.signing_key.serialize_pem()).unwrap();
    fs::write(&token, "disposable-test-token").unwrap();
    let endpoint = format!("https://localhost:{}", fixture.port);
    fixture.write_config(1000, &format!(
        "endpoint = '{endpoint}'\ntls_cert = 'server certificate.pem'\ntls_key = 'server key.pem'\nca_file = 'server certificate.pem'\ntoken_file = 'client token.txt'\n"
    ));
    let mut process = fixture.start();
    until("the authenticated daemon probe", || {
        fixture.control("probe").status.success()
    });
    assert!(status(&Client::new(&endpoint, Some(&token), None).unwrap()).is_none());
    assert!(status(&Client::new(&endpoint, None, Some(&certificate)).unwrap()).is_none());
    let authenticated = Client::new(&endpoint, Some(&token), Some(&certificate)).unwrap();
    wait_for_pid(&authenticated, process.0.id());
    expect_success(fixture.control("request-stop"));
    until("the authenticated daemon to stop", || {
        process
            .0
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
    fixture.write_config(1000, "tls_cert = 'server certificate.pem'\n");
    assert!(
        !fixture
            .daemon(&fixture.data)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(TcpListener::bind((Ipv4Addr::LOCALHOST, fixture.port)).is_ok());
}
