use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    common::v1::{KeyValue, any_value::Value},
    metrics::v1::metric,
};
use prost::Message;

#[path = "telemetry/file_types.rs"]
mod file_types;

type Requests = BTreeMap<String, Vec<Vec<u8>>>;

struct Collector {
    url: String,
    stopped: Arc<AtomicBool>,
    requests: Arc<Mutex<Requests>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Collector {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Requests::new()));
        let worker = {
            let stopped = stopped.clone();
            let requests = requests.clone();
            thread::spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let (path, body) = accept_export(stream);
                            requests.lock().unwrap().entry(path).or_default().push(body);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("accept OTLP request: {error}"),
                    }
                }
            })
        };
        Self {
            url,
            stopped,
            requests,
            worker: Some(worker),
        }
    }

    fn finish(mut self) -> Requests {
        self.stop();
        std::mem::take(&mut *self.requests.lock().unwrap())
    }

    fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(thread) = self.worker.take() {
            thread.join().unwrap();
        }
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_export(stream: TcpStream) -> (String, Vec<u8>) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let path = line.split_whitespace().nth(1).unwrap().to_owned();
    let mut size = None;
    let mut content_type = None;
    loop {
        line.clear();
        assert_ne!(
            reader.read_line(&mut line).unwrap(),
            0,
            "incomplete HTTP headers"
        );
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.to_ascii_lowercase().as_str() {
                "content-length" => size = Some(value.trim().parse::<usize>().unwrap()),
                "content-type" => content_type = Some(value.trim().to_owned()),
                _ => {}
            }
        }
    }
    assert_eq!(content_type.as_deref(), Some("application/x-protobuf"));
    let mut body = vec![0; size.unwrap()];
    reader.read_exact(&mut body).unwrap();
    reader.get_mut().write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    ).unwrap();
    (path, body)
}

fn zdirstat() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_zdirstat"));
    clear_otel(&mut command);
    command
}

fn clear_otel(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("OTEL_")
        {
            command.env_remove(name);
        }
    }
    command.env("NO_PROXY", "*");
}

fn cli(root: &Path) -> Command {
    let mut command = zdirstat();
    command
        .args(["--color=never", "--indexed=false", "--scan-method", "walk"])
        .arg(root);
    command
}

fn attribute<'a>(attributes: &'a [KeyValue], name: &str) -> Option<&'a str> {
    let item = attributes.iter().find(|item| item.key == name)?;
    match item.value.as_ref()?.value.as_ref()? {
        Value::StringValue(value) => Some(value),
        _ => None,
    }
}

fn assert_service(resource: &Option<opentelemetry_proto::tonic::resource::v1::Resource>) {
    let attributes = &resource.as_ref().unwrap().attributes;
    assert_eq!(attribute(attributes, "service.name"), Some("zdirstat-cli"));
    assert_eq!(attribute(attributes, "zdirstat.mode"), Some("cli"));
}

fn run(command: &mut Command) -> Output {
    command.output().unwrap()
}

#[test]
fn tui_exports_qualified_nested_operations() {
    const CHILD: &str = "ZDIRSTAT_TELEMETRY_TUI_CHILD";
    if std::env::var_os(CHILD).is_some() {
        use zdirstat::{
            telemetry::{self, Mode, Outcome},
            util::env::Environment,
        };
        let runtime = telemetry::initialize(Mode::Tui, &Environment::capture()).unwrap();
        let parent = telemetry::operation("tui.session");
        let child = telemetry::operation_with_parent("zdirstat.tui.render", parent.context());
        child.finish(Outcome::Success);
        parent.finish(Outcome::Success);
        telemetry::shutdown(Some(runtime));
        return;
    }
    let collector = Collector::start();
    let mut command = Command::new(std::env::current_exe().unwrap());
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("OTEL_")
        {
            command.env_remove(name);
        }
    }
    let output = command
        .args(["--exact", "tui_exports_qualified_nested_operations"])
        .env(CHILD, "1")
        .env("NO_PROXY", "*")
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let captured = collector.finish();
    let batches = captured["/v1/traces"].iter().flat_map(|body| {
        ExportTraceServiceRequest::decode(&body[..])
            .unwrap()
            .resource_spans
    });
    let spans: Vec<_> = batches
        .flat_map(|batch| {
            assert_eq!(
                attribute(&batch.resource.unwrap().attributes, "service.name"),
                Some("zdirstat-tui")
            );
            batch.scope_spans
        })
        .flat_map(|scope| scope.spans)
        .collect();
    let parent = spans
        .iter()
        .find(|span| span.name == "zdirstat.tui.session")
        .unwrap();
    let child = spans
        .iter()
        .find(|span| span.name == "zdirstat.tui.render")
        .unwrap();
    assert_eq!(parent.trace_id, child.trace_id);
    assert_eq!(child.parent_span_id, parent.span_id);
}

#[test]
fn short_commands_export_correlated_redacted_signals_and_units() {
    const PRIVATE_NAME: &str = "local-filename-must-stay-private-59";
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join(PRIVATE_NAME), vec![42; 8192]).unwrap();
    let collector = Collector::start();
    let configure = |mut command: Command| {
        command
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
            .env(
                "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
                format!("{}/custom/logs", collector.url),
            )
            .env("OTEL_SERVICE_NAME", "ignored-external-service-name")
            .env(
                "OTEL_RESOURCE_ATTRIBUTES",
                "service.name=ignored-resource-name",
            );
        command
    };
    let successful = run(&mut configure(cli(root.path())));
    assert!(successful.status.success());
    assert!(successful.stderr.is_empty());
    let missing = root.path().join(format!("missing-{PRIVATE_NAME}"));
    let failed = run(&mut configure(cli(&missing)));
    assert!(!failed.status.success());
    assert!(!failed.stderr.is_empty());

    let captured = collector.finish();
    for body in captured.values().flatten() {
        assert!(
            !body
                .windows(PRIVATE_NAME.len())
                .any(|part| part == PRIVATE_NAME.as_bytes())
        );
    }
    let mut commands = BTreeMap::new();
    let mut scans = Vec::new();
    for body in &captured["/v1/traces"] {
        for batch in ExportTraceServiceRequest::decode(&body[..])
            .unwrap()
            .resource_spans
        {
            assert_service(&batch.resource);
            for span in batch.scope_spans.into_iter().flat_map(|scope| scope.spans) {
                if span.name == "zdirstat.scan" {
                    scans.push((span.trace_id.clone(), span.parent_span_id.clone()));
                }
                if span.name == "zdirstat.cli.command" {
                    let outcome = attribute(&span.attributes, "operation.outcome")
                        .unwrap()
                        .to_owned();
                    commands.insert(span.trace_id, (span.span_id, outcome));
                }
            }
        }
    }
    assert_eq!(commands.len(), 2);
    assert!(commands.values().any(|(_, outcome)| outcome == "success"));
    assert!(commands.values().any(|(_, outcome)| outcome == "error"));
    assert!(scans.iter().any(|(trace, parent)| {
        commands
            .get(trace)
            .is_some_and(|(command, outcome)| command == parent && outcome == "success")
    }));

    let mut correlated = 0;
    for body in &captured["/custom/logs"] {
        for batch in ExportLogsServiceRequest::decode(&body[..])
            .unwrap()
            .resource_logs
        {
            assert_service(&batch.resource);
            for log in batch
                .scope_logs
                .into_iter()
                .flat_map(|scope| scope.log_records)
            {
                assert!(log.time_unix_nano > 0);
                assert!(log.observed_time_unix_nano >= log.time_unix_nano);
                if let Some((span, outcome)) = commands.get(&log.trace_id)
                    && &log.span_id == span
                    && attribute(&log.attributes, "operation.outcome") == Some(outcome.as_str())
                {
                    correlated += 1;
                }
            }
        }
    }
    assert!(correlated >= 2);

    let mut saw_duration = false;
    let mut saw_bytes = false;
    let mut saw_scan_entries = false;
    for body in &captured["/v1/metrics"] {
        for batch in ExportMetricsServiceRequest::decode(&body[..])
            .unwrap()
            .resource_metrics
        {
            assert_service(&batch.resource);
            for metric in batch
                .scope_metrics
                .into_iter()
                .flat_map(|scope| scope.metrics)
            {
                if metric.name == "zdirstat.operation.duration" {
                    assert_eq!(metric.unit, "s");
                    saw_duration = true;
                }
                if metric.name == "zdirstat.output.size" {
                    assert_eq!(metric.unit, "By");
                    let Some(metric::Data::Histogram(histogram)) = metric.data else {
                        panic!("output size must be a histogram");
                    };
                    assert!(
                        histogram
                            .data_points
                            .iter()
                            .any(|point| { point.sum == Some(successful.stdout.len() as f64) })
                    );
                    saw_bytes = true;
                }
                if metric.name == "zdirstat.scan.entries" {
                    saw_scan_entries = true;
                }
            }
        }
    }
    assert!(saw_duration && saw_bytes && saw_scan_entries);
}

#[test]
fn ntfs_scan_exports_bounded_provider_metrics_without_paths() {
    const PRIVATE: &str = "ntfs-private-filename-telemetry-73";
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join(PRIVATE), b"data").unwrap();
    let collector = Collector::start();
    let mut command = zdirstat();
    command
        .args(["--color=never", "--indexed=false", "--scan-method", "mft"])
        .arg(root.path())
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url);
    let output = run(&mut command);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = collector.finish();
    let root_text = root.path().to_string_lossy();
    for body in requests.values().flatten() {
        assert!(
            !body
                .windows(PRIVATE.len())
                .any(|bytes| bytes == PRIVATE.as_bytes())
        );
        assert!(
            !body
                .windows(root_text.len())
                .any(|bytes| bytes == root_text.as_bytes())
        );
    }
    let mut provider = None;
    let mut fallback_provider = None;
    let mut duration = false;
    let mut counted_file = false;
    for body in &requests["/v1/metrics"] {
        for metric in ExportMetricsServiceRequest::decode(&body[..])
            .unwrap()
            .resource_metrics
            .into_iter()
            .flat_map(|batch| batch.scope_metrics)
            .flat_map(|scope| scope.metrics)
        {
            if metric.name == "zdirstat.scan.ntfs.attempts" {
                let Some(metric::Data::Sum(sum)) = metric.data else {
                    panic!("attempts must be a counter")
                };
                provider = sum.data_points.iter().find_map(|point| {
                    let provider = attribute(&point.attributes, "scan.provider")?;
                    (matches!(provider, "ntfs-mft" | "windows-directory" | "walk")
                        && attribute(&point.attributes, "scan.outcome") == Some("success"))
                    .then(|| provider.to_owned())
                });
            } else if metric.name == "zdirstat.scan.ntfs.fallbacks" {
                let Some(metric::Data::Sum(sum)) = metric.data else {
                    panic!("fallbacks must be a counter")
                };
                for point in &sum.data_points {
                    assert!(matches!(
                        attribute(&point.attributes, "scan.fallback_reason"),
                        Some(
                            "Windows MFT scan consistency is unverified"
                                | "raw volume access was denied"
                                | "volume or capability is unsupported"
                                | "MFT access or validation failed"
                                | "unknown"
                        )
                    ));
                }
                fallback_provider = sum.data_points.iter().find_map(|point| {
                    attribute(&point.attributes, "scan.provider").map(str::to_owned)
                });
            } else if metric.name == "zdirstat.scan.ntfs.duration" {
                assert_eq!(metric.unit, "s");
                duration = true;
            } else if metric.name == "zdirstat.scan.ntfs.entries" {
                let Some(metric::Data::Sum(sum)) = metric.data else {
                    panic!("entries must be a counter")
                };
                counted_file |= sum.data_points.iter().any(|point| {
                    attribute(&point.attributes, "entry.kind") == Some("file")
                        && point.value == Some(opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsInt(1))
                });
            }
        }
    }
    let provider = provider.expect("successful provider metric");
    assert!(duration && counted_file);
    if provider != "ntfs-mft" {
        assert_eq!(fallback_provider.as_deref(), Some(provider.as_str()));
    }
}

#[cfg(windows)]
#[tokio::test]
async fn daemon_mft_fallback_reports_provider_reason_and_metrics() {
    use zdirstat::api::Client;
    if zdirstat::util::elevation::is_elevated().unwrap() {
        eprintln!(
            "skipped: this test requires an unelevated token; the NTFS provider requires elevation"
        );
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("scan-root");
    let state = fixture.path().join("state");
    let config = fixture.path().join("daemon.toml");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("private-entry"), b"data").unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let encoded_root = serde_json::to_string(root.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!("[daemon]\nroots = [{encoded_root}]\n\n[api]\nport = {port}\n"),
    )
    .unwrap();
    let collector = Collector::start();
    let diagnostics = fixture.path().join("daemon-stderr.log");
    let mut child = ChildGuard(
        zdirstat()
            .args([
                "daemon",
                "--service-scope=user",
                "--service-name",
                "mft-fallback-fixture",
                "--scan-method",
                "mft",
            ])
            .arg("--config")
            .arg(config)
            .arg("--data-dir")
            .arg(&state)
            .env("PROGRAMDATA", fixture.path().join("programdata"))
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&diagnostics).unwrap()))
            .spawn()
            .unwrap(),
    );
    let client = Client::new(&format!("http://127.0.0.1:{port}"), None, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let last_status = match client.status().await {
            Ok(status) => {
                if status.progress.iter().any(|progress| {
                    progress.message.as_deref().is_some_and(|message| {
                        message.contains("Backend: walk; direct MFT unavailable")
                    })
                }) {
                    break;
                }
                format!("{status:?}")
            }
            Err(error) => format!("status request failed: {error}"),
        };
        assert!(
            Instant::now() < deadline,
            "daemon did not report fallback and provider; last status: {last_status}; stderr: {}",
            std::fs::read_to_string(&diagnostics).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        run(zdirstat()
            .args(["daemon", "request-stop", "--data-dir"])
            .arg(&state)
            .env("PROGRAMDATA", fixture.path().join("programdata"))
            .env("OTEL_SDK_DISABLED", "true"))
        .status
        .success()
    );
    assert!(wait_for(|| child.0.try_wait().unwrap()).success());
    let captured = collector.finish();
    let mut found = false;
    for body in &captured["/v1/metrics"] {
        assert!(
            !body
                .windows(b"private-entry".len())
                .any(|part| part == b"private-entry")
        );
        for metric in ExportMetricsServiceRequest::decode(&body[..])
            .unwrap()
            .resource_metrics
            .into_iter()
            .flat_map(|batch| batch.scope_metrics)
            .flat_map(|scope| scope.metrics)
        {
            if metric.name == "zdirstat.daemon.ntfs.fallbacks"
                && let Some(metric::Data::Sum(sum)) = metric.data
            {
                found |= sum.data_points.iter().any(|point| {
                    attribute(&point.attributes, "backend.selected") == Some("walk")
                        && attribute(&point.attributes, "fallback.reason")
                            == Some("direct MFT unavailable")
                });
            }
        }
    }
    assert!(found, "missing staged MFT fallback metric");
}

#[test]
fn tree_exports_bounded_actions_viewport_search_and_marks() {
    const WORKER: &str = "ZDIRSTAT_TEST_TREE_TELEMETRY";
    const PRIVATE: &str = "local-tree-path-and-query-must-stay-private-41";
    if std::env::var_os(WORKER).is_some() {
        exercise_tree_telemetry(PRIVATE);
        return;
    }

    let collector = Collector::start();
    let mut child = Command::new(std::env::current_exe().unwrap());
    clear_otel(&mut child);
    let output = run(child
        .args([
            "--exact",
            "tree_exports_bounded_actions_viewport_search_and_marks",
        ])
        .env(WORKER, "1")
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );

    let requests = collector.finish();
    for body in requests.values().flatten() {
        assert!(
            !body
                .windows(PRIVATE.len())
                .any(|bytes| bytes == PRIVATE.as_bytes())
        );
    }
    let spans: Vec<_> = requests["/v1/traces"]
        .iter()
        .flat_map(|body| {
            ExportTraceServiceRequest::decode(&body[..])
                .unwrap()
                .resource_spans
        })
        .flat_map(|resource| resource.scope_spans)
        .flat_map(|scope| scope.spans)
        .collect();
    let mut logs = requests["/v1/logs"]
        .iter()
        .flat_map(|body| {
            ExportLogsServiceRequest::decode(&body[..])
                .unwrap()
                .resource_logs
        })
        .flat_map(|resource| resource.scope_logs)
        .flat_map(|scope| scope.log_records);
    assert!(logs.any(|log| {
        log.event_name == "tui.tree.query.finished"
            && spans.iter().any(|span| {
                span.name == "zdirstat.tui.tree.query"
                    && span.trace_id == log.trace_id
                    && span.span_id == log.span_id
                    && attribute(&span.attributes, "tree.action") == Some("search_literal")
            })
    }));

    let metrics: Vec<_> = requests["/v1/metrics"]
        .iter()
        .flat_map(|body| {
            ExportMetricsServiceRequest::decode(&body[..])
                .unwrap()
                .resource_metrics
        })
        .flat_map(|resource| resource.scope_metrics)
        .flat_map(|scope| scope.metrics)
        .collect();
    let instruments = |suffix: &str| {
        let name = format!("zdirstat.tui.tree.{suffix}");
        metrics.iter().filter(move |metric| metric.name == name)
    };
    let actions: Vec<_> = instruments("actions")
        .filter_map(|metric| match &metric.data {
            Some(metric::Data::Sum(sum)) => Some(&sum.data_points),
            _ => None,
        })
        .flatten()
        .collect();
    for (action, outcome) in [
        ("boundary", "unchanged"),
        ("expand_all", "applied"),
        ("mark", "intent"),
        ("search_literal", "applied"),
        ("search_pattern", "invalid"),
    ] {
        assert!(
            actions.iter().any(
                |point| attribute(&point.attributes, "tree.action") == Some(action)
                    && attribute(&point.attributes, "tree.outcome") == Some(outcome)
            ),
            "{action} {outcome}"
        );
    }
    for (name, unit, sum) in [
        ("rebuild.duration", "s", None),
        ("search.duration", "s", None),
        ("viewport.duration", "s", None),
        ("rebuild.rows", "{row}", None),
        ("search.scanned", "{entry}", None),
        ("search.matches", "{entry}", Some(1.0)),
        ("viewport.rows", "{row}", Some(2.0)),
    ] {
        assert!(
            instruments(name).any(|metric| metric.unit == unit
                && matches!(&metric.data, Some(metric::Data::Histogram(histogram))
                if histogram.data_points.iter().any(|point| point.count > 0
                    && sum.is_none_or(|sum| point.sum == Some(sum))))),
            "{name}"
        );
    }
    use opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsInt;
    assert!(instruments("marks").any(|metric| {
        let Some(metric::Data::Gauge(gauge)) = &metric.data else {
            return false;
        };
        gauge.data_points.iter().any(|point| {
            point.value == Some(AsInt(0))
                && attribute(&point.attributes, "tree.mark.state") == Some("resolved")
        }) && gauge.data_points.iter().any(|point| {
            point.value == Some(AsInt(1))
                && attribute(&point.attributes, "tree.mark.state") == Some("unresolved")
        })
    }));
}

fn exercise_tree_telemetry(private: &str) {
    use ratatui::{buffer::Buffer, layout::Rect, style::Style};
    use zdirstat::{
        map::Glyphs,
        scan::NativeSnapshotProvider,
        snapshot::{ByteMetric, LocalSnapshotProvider},
        telemetry::{self, Mode},
        tui::tree::{
            Expansion, TreeAction, TreeMotion, TreeQuery, TreeState, TreeWidget, record_mark_state,
        },
        util::env::Environment,
    };

    let fixture = tempfile::tempdir().unwrap();
    let nested = fixture.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join(private), b"tree fixture").unwrap();
    let snapshot = NativeSnapshotProvider.open(fixture.path()).unwrap();
    let runtime = telemetry::initialize(Mode::Tui, &Environment::capture());
    assert!(runtime.is_some());
    let mut tree = TreeState::new(&snapshot, snapshot.root().id, ByteMetric::Allocated);
    for action in [
        TreeAction::Move(TreeMotion::First),
        TreeAction::SetExpanded(Expansion::ExpandRecursively),
        TreeAction::Move(TreeMotion::PageDown),
        TreeAction::ToggleMark,
        TreeAction::SetQuery(TreeQuery {
            text: private.into(),
            pattern: false,
        }),
    ] {
        tree.action(&snapshot, action, 2).unwrap();
    }
    let invalid = TreeQuery {
        text: format!("{private}\\").into(),
        pattern: true,
    };
    assert!(
        tree.action(&snapshot, TreeAction::SetQuery(invalid), 2)
            .is_err()
    );
    let widget = TreeWidget {
        state: &tree,
        snapshot: &snapshot,
        glyphs: Glyphs::Ascii,
        focused: true,
        base: Style::default(),
        focus: Style::default(),
        marked: &|_| false,
        highlighted: &|_| false,
    };
    let area = Rect::new(0, 0, 40, 4);
    widget.render_at(area, &mut Buffer::empty(area), std::time::UNIX_EPOCH);
    record_mark_state(1, 0);
    record_mark_state(0, 1);
    telemetry::shutdown(runtime);
}

#[test]
fn disabled_signals_and_unavailable_collector_preserve_cli_output() {
    let root = tempfile::tempdir().unwrap();
    let collector = Collector::start();
    let disabled = run(cli(root.path())
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
        .env("OTEL_SDK_DISABLED", "true"));
    assert!(disabled.status.success());
    assert!(collector.finish().is_empty());

    let collector = Collector::start();
    let logs_only = run(cli(root.path())
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
        .env("OTEL_TRACES_EXPORTER", "none")
        .env("OTEL_METRICS_EXPORTER", "none"));
    let captured = collector.finish();
    assert_eq!(captured.keys().collect::<Vec<_>>(), vec!["/v1/logs"]);

    let offline = TcpListener::bind("127.0.0.1:0").unwrap();
    let start = Instant::now();
    let unavailable = run(cli(root.path()).env(
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        format!("http://{}", offline.local_addr().unwrap()),
    ));
    assert!(start.elapsed() < Duration::from_secs(7));
    let content = |output: &Output| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.trim_start().starts_with("Snapshot time:"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    for output in [logs_only, unavailable] {
        assert!(output.status.success());
        assert_eq!(content(&output), content(&disabled));
        assert_eq!(output.stderr, disabled.stderr);
    }
}

#[test]
fn disabled_signal_ignores_its_transport_override() {
    let root = tempfile::tempdir().unwrap();
    let collector = Collector::start();
    let output = run(cli(root.path())
        .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "grpc")
        .env("OTEL_TRACES_EXPORTER", "none")
        .env("OTEL_METRICS_EXPORTER", "none")
        .env(
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
            format!("{}/v1/logs", collector.url),
        ));
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let captured = collector.finish();
    assert_eq!(captured.keys().collect::<Vec<_>>(), vec!["/v1/logs"]);
    assert!(
        captured["/v1/logs"]
            .iter()
            .flat_map(|body| {
                ExportLogsServiceRequest::decode(&body[..])
                    .unwrap()
                    .resource_logs
            })
            .flat_map(|batch| batch.scope_logs)
            .flat_map(|scope| scope.log_records)
            .any(|log| log.event_name == "command.completed")
    );
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn localhost_request(
    port: u16,
    verb: &str,
    route: &str,
    body: &str,
    parent: Option<&str>,
) -> std::io::Result<String> {
    let mut client = TcpStream::connect(("127.0.0.1", port))?;
    client.set_read_timeout(Some(Duration::from_secs(2)))?;
    write!(
        client,
        "{verb} {route} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    )?;
    if let Some(parent) = parent {
        write!(client, "traceparent: {parent}\r\n")?;
    }
    write!(client, "\r\n{body}")?;
    let mut response = String::new();
    client.read_to_string(&mut response)?;
    Ok(response)
}

fn wait_for<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the disposable daemon"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn daemon_adapters_keep_private_input_out_of_exports_and_record_cancelled_scan() {
    const PRIVATE: &str = "private-input-must-stay-out-of-otlp-59";
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join(PRIVATE);
    let state = fixture.path().join("state");
    let config = fixture.path().join("daemon.toml");
    std::fs::create_dir(&root).unwrap();
    for file in 0..64 {
        std::fs::write(root.join(format!("{PRIVATE}-{file}")), b"fixture").unwrap();
    }
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let encoded_root = serde_json::to_string(root.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!(
            "[daemon]\nroots = [{encoded_root}]\nobservations_per_second = 4\n\n[api]\nport = {port}\n"
        ),
    )
    .unwrap();
    let collector = Collector::start();
    let mut child = ChildGuard(
        zdirstat()
            .args([
                "daemon",
                "--service-scope=user",
                "--service-name",
                "telemetry-fixture",
            ])
            .arg("--config")
            .arg(config)
            .arg("--data-dir")
            .arg(&state)
            .env("PROGRAMDATA", fixture.path().join("programdata"))
            .env_remove("ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND")
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // Scanning can be advertised before the cancellable scan operation starts.
    // Wait for observed work so shutdown exercises a real in-flight operation.
    wait_for(|| {
        let response = localhost_request(port, "GET", "/v1/status", "", None).ok()?;
        let (_, json) = response.split_once("\r\n\r\n")?;
        let value: serde_json::Value = serde_json::from_str(json).ok()?;
        value["progress"]
            .as_array()?
            .iter()
            .any(|progress| {
                progress["phase"] == "scanning"
                    && progress["observed"].as_u64().is_some_and(|count| count > 0)
            })
            .then_some(())
    });
    let unmatched = localhost_request(
        port,
        "GET",
        &format!("/unknown/{PRIVATE}?path={PRIVATE}"),
        "",
        None,
    )
    .unwrap();
    assert!(unmatched.starts_with("HTTP/1.1 404"));
    let trace_id = "12345678123456781234567812345678";
    let parent_id = "abcdef1234567890";
    let parent = format!("00-{trace_id}-{parent_id}-01");
    let malformed = localhost_request(
        port,
        "POST",
        "/v1/snapshot",
        &format!("{{{PRIVATE}"),
        Some(&parent),
    )
    .unwrap();
    assert!(malformed.starts_with("HTTP/1.1 400"));
    assert!(
        run(zdirstat()
            .args(["daemon", "request-stop", "--data-dir"])
            .arg(&state)
            .env("PROGRAMDATA", fixture.path().join("programdata"))
            .env("OTEL_SDK_DISABLED", "true"))
        .status
        .success()
    );
    assert!(wait_for(|| child.0.try_wait().unwrap()).success());

    let captured = collector.finish();
    for body in captured.values().flatten() {
        assert!(
            !body
                .windows(PRIVATE.len())
                .any(|part| part == PRIVATE.as_bytes())
        );
        assert!(
            !body
                .windows(b"SELECT revision FROM state".len())
                .any(|part| part == b"SELECT revision FROM state")
        );
    }
    let spans: Vec<_> = captured["/v1/traces"]
        .iter()
        .flat_map(|body| {
            ExportTraceServiceRequest::decode(&body[..])
                .unwrap()
                .resource_spans
        })
        .flat_map(|batch| {
            let resource = batch.resource.unwrap();
            assert_eq!(
                attribute(&resource.attributes, "service.name"),
                Some("zdirstat-server")
            );
            assert_eq!(
                attribute(&resource.attributes, "zdirstat.mode"),
                Some("daemon")
            );
            batch.scope_spans
        })
        .flat_map(|scope| scope.spans)
        .collect();
    assert!(spans.iter().any(|span| {
        attribute(&span.attributes, "http.route") == Some("unmatched")
            && span.name == "zdirstat.http.server.GET unmatched"
            && span.parent_span_id.is_empty()
    }));
    assert!(spans.iter().any(|span| {
        span.name == "zdirstat.http.server.POST /v1/snapshot"
            && attribute(&span.attributes, "http.route") == Some("/v1/snapshot")
            && span.trace_id == hex::decode(trace_id).unwrap()
            && span.parent_span_id == hex::decode(parent_id).unwrap()
    }));
    assert!(spans.iter().any(|span| {
        span.name.starts_with("zdirstat.")
            && attribute(&span.attributes, "db.system.name") == Some("sqlite")
            && span
                .attributes
                .iter()
                .all(|field| field.key != "db.query.text")
    }));
    assert!(spans.iter().any(|span| {
        span.name == "zdirstat.scan"
            && attribute(&span.attributes, "operation.outcome") == Some("cancelled")
    }));

    let metric_units: std::collections::BTreeMap<_, _> = captured["/v1/metrics"]
        .iter()
        .flat_map(|body| {
            ExportMetricsServiceRequest::decode(&body[..])
                .unwrap()
                .resource_metrics
        })
        .flat_map(|batch| batch.scope_metrics)
        .flat_map(|scope| scope.metrics)
        .map(|metric| (metric.name, metric.unit))
        .collect();
    assert_eq!(metric_units["zdirstat.process.uptime"], "s");
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        assert_eq!(metric_units["zdirstat.process.cpu.time"], "s");
        assert_eq!(metric_units["zdirstat.process.memory.peak"], "By");
    }
}

#[test]
fn cleanup_exports_bounded_decisions_targets_and_correlated_errors() {
    const PRIVATE_NAME: &str = "private-cleanup-file-12";
    const PRIVATE_INPUT: &str = "private-confirmation-input-12";
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join(PRIVATE_NAME);
    std::fs::write(&file, vec![42; 8192]).unwrap();
    let collector = Collector::start();

    for (phrase, remains) in [
        (PRIVATE_INPUT, true),
        ("", true),
        ("DELETE PERMANENTLY", false),
    ] {
        let mut child = zdirstat()
            .args(["cleanup", "--root"])
            .arg(root.path())
            .args(["--path", PRIVATE_NAME, "--permanent", "--execute"])
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{phrase}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(file.exists(), remains);
    }

    let captured = collector.finish();
    for body in captured.values().flatten() {
        for private in [PRIVATE_NAME, PRIVATE_INPUT, "DELETE PERMANENTLY"] {
            assert!(
                !body
                    .windows(private.len())
                    .any(|part| part == private.as_bytes())
            );
        }
    }
    let mut decisions = BTreeMap::new();
    let mut removed = false;
    let mut durations = BTreeMap::new();
    for body in &captured["/v1/metrics"] {
        for batch in ExportMetricsServiceRequest::decode(&body[..])
            .unwrap()
            .resource_metrics
        {
            assert_service(&batch.resource);
            for metric in batch
                .scope_metrics
                .into_iter()
                .flat_map(|scope| scope.metrics)
            {
                if metric.name.ends_with(".duration")
                    && metric.name.starts_with("zdirstat.cleanup.")
                {
                    assert_eq!(metric.unit, "s");
                    durations.insert(metric.name, ());
                    continue;
                }
                let Some(metric::Data::Sum(sum)) = metric.data else {
                    continue;
                };
                for point in sum.data_points {
                    if metric.name == "zdirstat.cleanup.confirmation.count" {
                        assert_eq!(
                            attribute(&point.attributes, "cleanup.mode"),
                            Some("permanent")
                        );
                        let label = attribute(&point.attributes, "cleanup.outcome").unwrap();
                        decisions.insert(label.to_owned(), point.value);
                    } else if metric.name == "zdirstat.cleanup.target.count" {
                        assert_eq!(
                            attribute(&point.attributes, "cleanup.target.kind"),
                            Some("filesystem")
                        );
                        assert_eq!(
                            attribute(&point.attributes, "cleanup.outcome"),
                            Some("removed")
                        );
                        removed = true;
                    }
                }
            }
        }
    }
    assert_eq!(
        decisions.keys().map(String::as_str).collect::<Vec<_>>(),
        ["accepted", "cancelled", "rejected"]
    );
    assert!(removed);
    assert_eq!(durations.len(), 3);

    let mut rejected = None;
    let mut execution = None;
    for body in &captured["/v1/traces"] {
        for batch in ExportTraceServiceRequest::decode(&body[..])
            .unwrap()
            .resource_spans
        {
            for span in batch.scope_spans.into_iter().flat_map(|scope| scope.spans) {
                if span.name == "zdirstat.cleanup.confirmation"
                    && attribute(&span.attributes, "cleanup.outcome") == Some("rejected")
                {
                    rejected = Some((span.trace_id, span.span_id));
                } else if span.name == "zdirstat.cleanup.execute" {
                    assert_eq!(
                        attribute(&span.attributes, "cleanup.outcome"),
                        Some("success")
                    );
                    assert_eq!(
                        attribute(&span.attributes, "cleanup.mode"),
                        Some("permanent")
                    );
                    assert!(execution.is_none());
                    execution = span.attributes.into_iter().find_map(|item| {
                        (item.key == "cleanup.failed_targets").then_some(item.value?.value?)
                    });
                }
            }
        }
    }
    assert_eq!(execution, Some(Value::IntValue(0)));
    let rejected = rejected.expect("rejected cleanup confirmation span");
    assert!(captured["/v1/logs"].iter().any(|body| {
        ExportLogsServiceRequest::decode(&body[..])
            .unwrap()
            .resource_logs
            .into_iter()
            .flat_map(|batch| batch.scope_logs)
            .flat_map(|scope| scope.log_records)
            .any(|log| {
                log.event_name == "operation.failed"
                    && log.trace_id == rejected.0
                    && log.span_id == rejected.1
            })
    }));
}

#[test]
fn indexed_cleanup_exports_bounded_outcomes_without_paths() {
    const WORKER: &str = "ZDIRSTAT_TEST_INDEXED_CLEANUP_TELEMETRY";
    const PRIVATE: &str = "private-indexed-cleanup-fixture";
    if std::env::var_os(WORKER).is_some() {
        use std::{
            fs,
            ops::ControlFlow,
            path::{Path, PathBuf},
            sync::Arc,
        };
        use zdirstat::{
            api::{
                Api, Client, ListenerConfig, Refresh, RefreshReply, SelectionAppend, SelectionStart,
            },
            cleanup::{CleanupMode, IndexedEvidence, IndexedReview, NativeCleanupRoot},
            index::{Index, Revision, selection::SelectionMark},
            telemetry::{self, Mode},
            util::env::Environment,
        };
        struct FixtureRefresh(PathBuf);
        impl Refresh for FixtureRefresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let file = root.join(PRIVATE);
        fs::write(&file, b"disposable").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let entry = read.by_path(&root, &file).unwrap().unwrap().entry;
        drop(read);
        let telemetry = telemetry::initialize(Mode::Tui, &Environment::capture());
        assert!(telemetry.is_some());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let api = Api::new(index, Arc::new(FixtureRefresh(root.clone()))).unwrap();
            let bound = ListenerConfig {
                port: 0,
                ..Default::default()
            }
            .bind(api)
            .await
            .unwrap();
            let client =
                Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
            let server = tokio::spawn(bound.serve(std::future::pending()));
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
                        path: file.clone(),
                        object: entry.object,
                        kind: entry.kind,
                        created: entry.created_at,
                    }],
                })
                .await
                .unwrap();
            let summary = client.selection_finish(&session).await.unwrap();
            let evidence = IndexedEvidence::from_session(temp.path(), &client, &session, &summary)
                .await
                .unwrap();
            let local = NativeCleanupRoot::capture(&root).unwrap();
            let review = IndexedReview::new(evidence, summary.watermark, Some(&local))
                .unwrap()
                .with_mode(CleanupMode::Permanent);
            let review = match review.confirm("") {
                Ok(_) => panic!("blank confirmation"),
                Err(review) => review,
            };
            let confirmed = match review.confirm("DELETE PERMANENTLY") {
                Ok(value) => value,
                Err(_) => panic!("valid confirmation was blocked"),
            };
            let result = confirmed.execute(|_| Ok(())).await.unwrap();
            assert!(result.execution_error.is_none());
            assert!(!file.exists());
            assert!(client.selection_close(&session).await.unwrap());
            server.abort();
        });
        drop(runtime);
        telemetry::shutdown(telemetry);
        return;
    }

    let collector = Collector::start();
    let mut child = Command::new(std::env::current_exe().unwrap());
    clear_otel(&mut child);
    let output = run(child
        .args([
            "--exact",
            "indexed_cleanup_exports_bounded_outcomes_without_paths",
        ])
        .env(WORKER, "1")
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let requests = collector.finish();
    for body in requests.values().flatten() {
        assert!(
            !body
                .windows(PRIVATE.len())
                .any(|bytes| bytes == PRIVATE.as_bytes())
        );
        assert!(
            !body
                .windows("DELETE PERMANENTLY".len())
                .any(|bytes| bytes == b"DELETE PERMANENTLY")
        );
    }
    let spans: Vec<_> = requests["/v1/traces"]
        .iter()
        .flat_map(|body| {
            ExportTraceServiceRequest::decode(&body[..])
                .unwrap()
                .resource_spans
        })
        .flat_map(|resource| resource.scope_spans)
        .flat_map(|scope| scope.spans)
        .collect();
    assert!(
        spans
            .iter()
            .any(|span| span.name == "zdirstat.cleanup.execute"
                && attribute(&span.attributes, "cleanup.outcome") == Some("success"))
    );
    let metrics: Vec<_> = requests["/v1/metrics"]
        .iter()
        .flat_map(|body| {
            ExportMetricsServiceRequest::decode(&body[..])
                .unwrap()
                .resource_metrics
        })
        .flat_map(|resource| resource.scope_metrics)
        .flat_map(|scope| scope.metrics)
        .collect();
    assert!(metrics.iter().any(|metric| metric.name == "zdirstat.cleanup.target.count"
        && matches!(&metric.data, Some(metric::Data::Sum(sum))
            if sum.data_points.iter().any(|point| attribute(&point.attributes, "cleanup.outcome") == Some("removed")
                && attribute(&point.attributes, "cleanup.target.kind") == Some("filesystem")))));
}

#[tokio::test]
async fn candidate_sessions_export_correlated_bounded_redacted_telemetry() {
    use zdirstat::{
        api::{
            CandidateBuildRequest, CandidateEstimateAppend, CandidateEstimateRequest,
            CandidateEstimateStart, CandidateLookupRequest, CandidatePath, CandidateRankRequest,
            CandidateRankStart, CandidateRules, CandidateSearchRequest, CandidateSearchStart,
            CandidateSessionRef, CandidateSessionStart, Client,
        },
        index::candidate_stage::{CandidateRankSpec, CandidateSearchSpec},
        snapshot::ByteMetric,
    };
    const PRIVATE: &str = "private-candidate-root-74681";
    const PRIVATE_SEARCH: &str = "private-candidate-search-74681";
    const PRIVATE_EXCLUSION: &str = "private-candidate-exclusion-74681";
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join(PRIVATE);
    std::fs::create_dir_all(root.join(".pytest_cache")).unwrap();
    for i in 0..5 {
        std::fs::write(root.join(format!(".pytest_cache/item-{i}.pyc")), b"fixture").unwrap();
    }
    std::fs::write(root.join(PRIVATE_EXCLUSION), b"private").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let state = fixture.path().join("state");
    let config = fixture.path().join("daemon.toml");
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let encoded_root = serde_json::to_string(root.to_str().unwrap()).unwrap();
    std::fs::write(
        &config,
        format!("[daemon]\nroots = [{encoded_root}]\n\n[api]\nport = {port}\n"),
    )
    .unwrap();
    let collector = Collector::start();
    let mut child = ChildGuard(
        zdirstat()
            .args([
                "daemon",
                "--service-scope=user",
                "--service-name",
                "candidate-telemetry-fixture",
            ])
            .arg("--config")
            .arg(config)
            .arg("--data-dir")
            .arg(&state)
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = Client::new(&format!("http://127.0.0.1:{port}"), None, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    // A nonzero watermark can be an incremental root-only commit, which does
    // not yet carry the completed scan evidence required by candidate queries.
    let watermark = loop {
        if let Ok(status) = client.status().await
            && status.watermark.0 > 0
            && status.progress.iter().any(|progress| {
                progress.root == root && progress.phase == zdirstat::api::RefreshPhase::Complete
            })
        {
            break status.watermark;
        }
        assert!(Instant::now() < deadline, "daemon did not commit fixture");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let session = client
        .candidate_session_start(&CandidateSessionStart {
            root: root.clone(),
            watermark,
            rules: CandidateRules {
                exclusions: vec![CandidatePath {
                    path: root.join(PRIVATE_EXCLUSION),
                }],
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let mut build = CandidateBuildRequest {
        session: session.session.clone(),
        step: 0,
    };
    loop {
        let page = client.candidate_session_build(&build).await.unwrap();
        if page.complete {
            break;
        }
        build.step = page.next_step.unwrap();
    }
    let bad = client
        .candidate_session_build(&CandidateBuildRequest {
            session: session.session.clone(),
            step: u64::MAX,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        bad,
        zdirstat::api::Error::Response { status: 400, .. }
    ));
    let rank = client
        .candidate_rank_start(&CandidateRankStart {
            session: session.session.clone(),
            spec: CandidateRankSpec {
                group: None,
                scope: None,
                after: None,
                before: None,
                last: false,
                limit: 8,
            },
        })
        .await
        .unwrap();
    let mut rank_req = CandidateRankRequest {
        session: session.session.clone(),
        token: rank.token,
        offset: 0,
    };
    let rank_result = loop {
        let page = client.candidate_rank(&rank_req).await.unwrap();
        if let Some(result) = page.result {
            break result;
        }
        rank_req.offset = page.next_offset.unwrap();
    };
    let entry = rank_result.candidates.first().unwrap().indexed.entry.id;
    client
        .candidate_lookup(&CandidateLookupRequest {
            session: session.session.clone(),
            scope: None,
            entries: vec![entry],
        })
        .await
        .unwrap();
    let filters = zdirstat::query::Filters {
        hidden: true,
        category: Some("cache".into()),
        ..Default::default()
    };
    let search = client
        .candidate_search_start(&CandidateSearchStart {
            session: session.session.clone(),
            spec: CandidateSearchSpec {
                query: zdirstat::query::Query {
                    view: zdirstat::query::View::Search,
                    text: PRIVATE_SEARCH.into(),
                    scope: Some(root.clone()),
                    metric: ByteMetric::Apparent,
                    filters,
                },
                after: None,
                limit: 8,
            },
        })
        .await
        .unwrap();
    let mut search_req = CandidateSearchRequest {
        session: session.session.clone(),
        token: search.token,
        offset: 0,
    };
    loop {
        let page = client.candidate_search(&search_req).await.unwrap();
        if page.result.is_some() {
            break;
        }
        search_req.offset = page.next_offset.unwrap();
    }
    let estimate = client
        .candidate_estimate_start(&CandidateEstimateStart {
            session: session.session.clone(),
        })
        .await
        .unwrap();
    client
        .candidate_estimate_append(&CandidateEstimateAppend {
            session: session.session.clone(),
            token: estimate.token,
            offset: 0,
            entries: vec![entry],
        })
        .await
        .unwrap();
    let mut estimate_req = CandidateEstimateRequest {
        session: session.session.clone(),
        token: estimate.token,
        step: 0,
    };
    loop {
        let page = client.candidate_estimate(&estimate_req).await.unwrap();
        if page.result.is_some() {
            break;
        }
        estimate_req.step = page.next_step.unwrap();
    }
    std::fs::write(root.join("new.tmp"), b"new").unwrap();
    client.refresh(&root).await.unwrap();
    let revision_deadline = Instant::now() + Duration::from_secs(20);
    let changed = loop {
        if let Ok(status) = client.status().await
            && status.watermark > watermark
        {
            break status.watermark;
        }
        assert!(
            Instant::now() < revision_deadline,
            "daemon did not publish changed revision"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(changed > watermark);
    let stale = client
        .candidate_lookup(&CandidateLookupRequest {
            session: session.session.clone(),
            scope: None,
            entries: vec![entry],
        })
        .await
        .unwrap_err();
    assert!(matches!(
        stale,
        zdirstat::api::Error::Response { status: 409, .. }
    ));
    client
        .candidate_session_close(&CandidateSessionRef {
            session: session.session.clone(),
        })
        .await
        .unwrap();
    assert!(
        run(zdirstat()
            .args(["daemon", "request-stop", "--data-dir"])
            .arg(&state)
            .env("OTEL_SDK_DISABLED", "true"))
        .status
        .success()
    );
    assert!(wait_for(|| child.0.try_wait().unwrap()).success());
    let captured = collector.finish();
    #[cfg(windows)]
    let native_hex = |value: &str| {
        use std::os::windows::ffi::OsStrExt;
        hex::encode(
            std::ffi::OsStr::new(value)
                .encode_wide()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
    };
    #[cfg(unix)]
    let native_hex = |value: &str| {
        use std::os::unix::ffi::OsStrExt;
        hex::encode(std::ffi::OsStr::new(value).as_bytes())
    };
    let encoded_private = [PRIVATE, PRIVATE_SEARCH, PRIVATE_EXCLUSION].map(native_hex);

    for body in captured.values().flatten() {
        for private in [
            PRIVATE,
            PRIVATE_SEARCH,
            PRIVATE_EXCLUSION,
            session.session.as_str(),
        ] {
            assert!(
                !body
                    .windows(private.len())
                    .any(|part| part == private.as_bytes()),
                "private candidate input appeared in OTLP"
            );
        }
    }
    for body in captured.values().flatten() {
        for encoded in &encoded_private {
            assert!(
                !body
                    .windows(encoded.len())
                    .any(|part| part == encoded.as_bytes()),
                "native candidate input appeared in OTLP"
            );
        }
    }
    let spans: Vec<_> = captured["/v1/traces"]
        .iter()
        .flat_map(|body| {
            ExportTraceServiceRequest::decode(&body[..])
                .unwrap()
                .resource_spans
        })
        .flat_map(|batch| batch.scope_spans)
        .flat_map(|scope| scope.spans)
        .collect();
    for span in spans
        .iter()
        .filter(|span| span.name.starts_with("zdirstat.candidates.session."))
    {
        for field in span
            .attributes
            .iter()
            .filter(|field| field.key.starts_with("candidate."))
        {
            assert!(matches!(
                field.key.as_str(),
                "candidate.operation" | "candidate.phase" | "candidate.result"
            ));
        }
    }
    for operation in ["start", "build", "rank", "search", "estimate", "lookup"] {
        let expected = format!("zdirstat.candidates.session.{operation}");
        assert!(
            spans.iter().any(|span| span.name == expected),
            "missing {expected}"
        );
    }
    assert!(
        spans
            .iter()
            .any(|span| span.name == "zdirstat.candidates.session.build"
                && attribute(&span.attributes, "candidate.result") == Some("invalid"))
    );
    assert!(
        spans
            .iter()
            .any(|span| span.name == "zdirstat.candidates.session.lookup"
                && attribute(&span.attributes, "candidate.result") == Some("changed"))
    );
    let logs: Vec<_> = captured["/v1/logs"]
        .iter()
        .flat_map(|body| {
            ExportLogsServiceRequest::decode(&body[..])
                .unwrap()
                .resource_logs
        })
        .flat_map(|batch| batch.scope_logs)
        .flat_map(|scope| scope.log_records)
        .collect();
    assert!(logs.iter().any(|log| {
        log.event_name == "candidates.session.phase"
            && spans.iter().any(|span| {
                span.name == "zdirstat.candidates.session.build"
                    && span.trace_id == log.trace_id
                    && span.span_id == log.span_id
            })
    }));
    let metrics: Vec<_> = captured["/v1/metrics"]
        .iter()
        .flat_map(|body| {
            ExportMetricsServiceRequest::decode(&body[..])
                .unwrap()
                .resource_metrics
        })
        .flat_map(|batch| batch.scope_metrics)
        .flat_map(|scope| scope.metrics)
        .collect();
    for name in [
        "zdirstat.candidates.session.operations",
        "zdirstat.candidates.session.duration",
        "zdirstat.candidates.session.items",
        "zdirstat.candidates.sessions",
        "zdirstat.candidates.session.lifecycle",
    ] {
        assert!(
            metrics.iter().any(|metric| metric.name == name),
            "missing {name}"
        );
    }
    let duration = metrics
        .iter()
        .find(|metric| metric.name == "zdirstat.candidates.session.duration" && metric.unit == "s")
        .unwrap();
    let Some(metric::Data::Histogram(histogram)) = &duration.data else {
        panic!("candidate duration must be a histogram")
    };
    for kind in ["build", "rank", "search", "estimate"] {
        assert!(
            histogram
                .data_points
                .iter()
                .any(|point| attribute(&point.attributes, "candidate.operation") == Some(kind)),
            "missing duration for {kind}"
        );
    }
    assert!(
        histogram
            .data_points
            .iter()
            .any(|point| attribute(&point.attributes, "candidate.result") == Some("progress"))
    );
    assert!(
        histogram
            .data_points
            .iter()
            .any(|point| attribute(&point.attributes, "candidate.result") == Some("invalid"))
    );
    assert!(
        histogram
            .data_points
            .iter()
            .any(|point| attribute(&point.attributes, "candidate.result") == Some("changed"))
    );
    let lifecycle = metrics
        .iter()
        .find(|metric| metric.name == "zdirstat.candidates.session.lifecycle")
        .unwrap();
    let Some(metric::Data::Sum(lifecycle_sum)) = &lifecycle.data else {
        panic!("candidate lifecycle must be a counter")
    };
    for state in ["opened", "closed"] {
        assert!(
            lifecycle_sum
                .data_points
                .iter()
                .any(
                    |point| attribute(&point.attributes, "candidate.session_state") == Some(state)
                ),
            "missing lifecycle state {state}"
        );
    }
    let sessions = metrics
        .iter()
        .find(|metric| metric.name == "zdirstat.candidates.sessions")
        .unwrap();
    let Some(metric::Data::Sum(sum)) = &sessions.data else {
        panic!("candidate sessions must be an up-down sum")
    };
    assert!(sum.data_points.iter().any(|point| matches!(
        point.value,
        Some(opentelemetry_proto::tonic::metrics::v1::number_data_point::Value::AsInt(0))
    )));

    assert!(
        metrics
            .iter()
            .filter(|metric| metric.name == "zdirstat.candidates.session.items")
            .any(|metric| match &metric.data {
                Some(metric::Data::Histogram(histogram)) => histogram.data_points.iter().any(
                    |point| attribute(&point.attributes, "candidate.size") == Some("fetched")
                        && point.max.is_some_and(|max| max <= 512.0)
                ),
                _ => false,
            })
    );
}
