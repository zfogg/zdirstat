use std::{fs, ops::ControlFlow, process::Command};

use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    metrics::v1::{metric::Data, number_data_point},
};
use prost::Message;
use ratatui::layout::Rect;
use zdirstat::{
    file_type::{FileTypeIndex, SuffixRules},
    index::{Index, Revision},
    scan::NativeSnapshotProvider,
    snapshot::{ByteMetric, LocalSnapshotProvider},
    telemetry::{self, Mode},
    tui::{
        input::Action,
        types::{TypeIntent, TypePanel},
    },
    util::env::Environment,
};

use super::{Collector, attribute, isolate_otlp};

const CHILD: &str = "ZDIRSTAT_TEST_FILE_TYPES_OTLP_CHILD";
const PRIVATE_PATH: &str = "private-file-type-path-42";
const PRIVATE_SUFFIX: &str = "private-file-type-query-42";
const PRIVATE_QUERY: &str = "PRIVATE-FILE-TYPE-QUERY-42";

#[test]
fn operations_export_bounded_cohorts() {
    if std::env::var_os(CHILD).is_some() {
        exercise_file_types();
        return;
    }
    let collector = Collector::start();
    let mut command = Command::new(std::env::current_exe().unwrap());
    isolate_otlp(&mut command);
    let output = command
        .args([
            "--exact",
            "file_types::operations_export_bounded_cohorts",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let captured = collector.finish();
    for private in [PRIVATE_PATH, PRIVATE_SUFFIX, PRIVATE_QUERY] {
        assert!(
            captured.values().flatten().all(|body| {
                !body
                    .windows(private.len())
                    .any(|bytes| bytes == private.as_bytes())
            }),
            "private type data appeared in OTLP"
        );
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
    let expected_spans = [
        ("build", "local", "root"),
        ("build", "committed_snapshot", "subtree"),
        ("build", "sqlite", "root"),
        ("filter", "committed_snapshot", "subtree"),
        ("mark", "committed_snapshot", "subtree"),
        ("review", "committed_snapshot", "subtree"),
    ];
    for (operation, source, scope) in expected_spans {
        let name = format!("zdirstat-tui.file_types.{operation}");
        assert!(
            spans.iter().any(|span| {
                span.name == name
                    && attribute(&span.attributes, "file_types.source") == Some(source)
                    && attribute(&span.attributes, "file_types.scope") == Some(scope)
                    && attribute(&span.attributes, "operation.outcome") == Some("success")
            }),
            "missing {name} ({source}, {scope})"
        );
    }
    let review = spans
        .iter()
        .find(|span| span.name == "zdirstat-tui.file_types.review")
        .unwrap();
    let logs = captured["/v1/logs"]
        .iter()
        .flat_map(|body| {
            ExportLogsServiceRequest::decode(&body[..])
                .unwrap()
                .resource_logs
        })
        .flat_map(|batch| batch.scope_logs)
        .flat_map(|scope| scope.log_records);
    assert!(logs.into_iter().any(|log| {
        log.event_name == "file_types.review.resolved"
            && log.span_id == review.span_id
            && log.trace_id == review.trace_id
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
    for (name, unit) in [
        ("zdirstat.operation.duration", "s"),
        ("zdirstat.file_types.groups", "{group}"),
        ("zdirstat.file_types.files", "{file}"),
        ("zdirstat.file_types.groups.visible", "{group}"),
        ("zdirstat.file_types.groups.marked", "{group}"),
        ("zdirstat.file_types.review.targets", "{entry}"),
    ] {
        assert!(
            metrics
                .iter()
                .any(|metric| metric.name == name && metric.unit == unit),
            "{name}"
        );
    }
    for operation in [
        "file_types.build",
        "file_types.filter",
        "file_types.mark",
        "file_types.review",
    ] {
        assert!(metrics.iter().any(|metric| {
            metric.name == "zdirstat.operation.duration"
                && matches!(&metric.data, Some(Data::Histogram(histogram)) if histogram.data_points.iter().any(|point|
                    point.count > 0 && attribute(&point.attributes, "operation.name") == Some(operation)))
        }), "missing latency for {operation}");
        assert!(metrics.iter().any(|metric| {
            metric.name == "zdirstat.operation.count"
                && matches!(&metric.data, Some(Data::Sum(sum)) if sum.data_points.iter().any(|point|
                    attribute(&point.attributes, "operation.name") == Some(operation)))
        }), "missing count for {operation}");
    }
    for name in [
        "zdirstat.file_types.groups.visible",
        "zdirstat.file_types.groups.marked",
    ] {
        assert!(metrics.iter().any(|metric| {
            if metric.name != name {
                return false;
            }
            matches!(&metric.data, Some(Data::Gauge(gauge)) if gauge.data_points.iter().any(|point|
                point.value == Some(number_data_point::Value::AsInt(1))
                  && attribute(&point.attributes, "file_types.scope") == Some("subtree")))
        }), "missing latest state for {name}");
    }
}

fn exercise_file_types() {
    let runtime = telemetry::initialize(Mode::Tui, &Environment::capture()).unwrap();
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join(PRIVATE_PATH);
    let nested = root.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join(format!("example.{PRIVATE_SUFFIX}")), b"fixture").unwrap();
    fs::write(nested.join("note.txt"), b"fixture").unwrap();
    let snapshot = NativeSnapshotProvider.open(&root).unwrap();
    FileTypeIndex::new(&snapshot, snapshot.root().id, SuffixRules).unwrap();
    let browse = snapshot
        .entries()
        .find(|entry| entry.path.ends_with("nested"))
        .unwrap()
        .id;
    let types =
        FileTypeIndex::from_snapshot(&snapshot, browse, Some(Revision(1)), SuffixRules).unwrap();
    let mut panel = TypePanel::new(types, ByteMetric::Apparent);
    let area = Rect::new(0, 0, 40, 8);
    panel.action(Action::Filter, false, area);
    assert!(panel.paste(PRIVATE_QUERY));
    panel.action(Action::Activate, false, area);
    assert!(matches!(
        panel.action(Action::ToggleMark, false, area),
        TypeIntent::ToggleMark(_)
    ));
    assert_eq!(panel.review_selection([]).unwrap().entries.len(), 1);

    let index = Index::open(temporary.path().join("index.sqlite")).unwrap();
    let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    index.commit(&[scan]).unwrap().unwrap();
    index
        .read()
        .unwrap()
        .snapshot_with_file_types(&root, None)
        .unwrap()
        .unwrap();
    telemetry::shutdown(Some(runtime));
}
