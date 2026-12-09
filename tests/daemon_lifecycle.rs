use std::{
    fs,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use zdirstat::api::{Client, Status};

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

fn until(mut ready: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(12);
    loop {
        if ready() {
            return;
        }
        assert!(
            Instant::now() < until,
            "timed out waiting for disposable service"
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

#[test]
fn binary_serves_retained_data_during_restart_and_rejects_two_owners() {
    let fixture = Fixture::new();
    let endpoint = format!("http://127.0.0.1:{}", fixture.port);
    let client = Client::new(&endpoint, None, None).unwrap();
    fs::write(fixture.root.join("original.txt"), b"original").unwrap();
    let mut process = fixture.start();
    until(|| fixture.control("probe").status.success());
    assert_eq!(status(&client).unwrap().pid, process.0.id());
    until(|| status(&client).is_some_and(|status| status.watermark.0 > 0));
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
    assert_eq!(status(&client).unwrap().pid, process.0.id());

    expect_success(fixture.control("request-stop"));
    until(|| {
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
    until(|| fixture.control("probe").status.success());
    assert_eq!(status(&client).unwrap().pid, reopened.0.id());
    // Check retained data and its revision in the same response. Indexed stdout
    // also requests catch-up, so a subsequent status call can already see revision 2.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let retained = runtime.block_on(client.snapshot(&fixture.root)).unwrap();
    assert_eq!(retained.watermark.0, 1);
    let retained = retained.snapshot.unwrap().into_snapshot().unwrap();
    assert_eq!(
        retained.root().subtree_bytes.apparent,
        zdirstat::snapshot::Bytes::Known(8)
    );
    until(|| status(&client).is_some_and(|status| status.watermark.0 > 1));
    assert!(expect_success(fixture.indexed_stdout(&endpoint)).contains("99 B"));
    expect_success(fixture.control("request-stop"));
    until(|| {
        reopened
            .0
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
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
    until(|| fixture.control("probe").status.success());
    assert!(status(&Client::new(&endpoint, Some(&token), None).unwrap()).is_none());
    assert!(status(&Client::new(&endpoint, None, Some(&certificate)).unwrap()).is_none());
    let authenticated = Client::new(&endpoint, Some(&token), Some(&certificate)).unwrap();
    assert_eq!(status(&authenticated).unwrap().pid, process.0.id());
    expect_success(fixture.control("request-stop"));
    until(|| {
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
