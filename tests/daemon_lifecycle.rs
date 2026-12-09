use std::{
    fs,
    io::Write,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use zdirstat::api::{Client, RefreshPhase, RefreshReply, Status};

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
            "[daemon]\nroots = [{root}]\nobservations_per_second = {rate}\n\n[api]\nport = {}\n{api}",
            self.port,
        )).unwrap();
    }

    fn daemon(&self, data: &Path) -> Command {
        let mut command = Command::new(BINARY);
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
        let mut command = Command::new(BINARY);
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
        Command::new(BINARY)
            .args([
                "--indexed",
                "--endpoint",
                endpoint,
                "--metric",
                "apparent",
                "--color",
                "never",
            ])
            .arg(&self.root)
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
        "{}",
        String::from_utf8_lossy(&output.stderr)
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
    let expected_bytes = match reopened_snapshot.watermark.0 {
        1 => 8,
        2 => 99,
        revision => panic!("unexpected revision after restart: {revision}"),
    };
    assert_eq!(
        snapshot.root().subtree_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(expected_bytes)
    );
    until("a committed revision after restart", || {
        status(&client).is_some_and(|status| status.watermark.0 > 1)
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

    let mut child = Command::new(BINARY)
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
    let committed = read_index();
    assert!(committed.watermark > before);
    let committed = committed.snapshot.unwrap().into_snapshot().unwrap();
    assert!(
        !committed
            .entries()
            .any(|entry| entry.path == first || entry.path == second)
    );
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
