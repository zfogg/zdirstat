//! Process-owned OTLP providers and source-owned operation instrumentation.

use std::{
    borrow::Borrow,
    sync::OnceLock,
    time::{Duration, SystemTime},
};

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use gotel::{
    ApplicationConfig, DeliveryConfig, OperationMetrics,
    opentelemetry::{
        ContextGuard, Value,
        logs::{AnyValue, LogRecord, Logger, LoggerProvider},
        metrics::{Meter, MeterProvider, noop::NoopMeterProvider},
        propagation::{Injector, TextMapPropagator},
        trace::TraceContextExt,
    },
    process::{self, Runtime},
};
use opentelemetry_sdk::{logs::SdkLogger, propagation::TraceContextPropagator};

pub use gotel::{
    Outcome, extract_trace_context,
    opentelemetry::{Context, KeyValue, logs::Severity, trace::SpanKind},
};

use crate::util::env::Environment;

mod process_metrics;

const HTTP_LOCAL: &str = "http://127.0.0.1:29462";
const GRPC_LOCAL: &str = "http://127.0.0.1:29463";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_millis(2500);

static STATE: OnceLock<State> = OnceLock::new();

struct State {
    meter: Meter,
    logger: SdkLogger,
    operations: OperationMetrics,
}

/// Identity shared by the process's three OTLP signals.
#[derive(Clone, Copy)]
pub enum Mode {
    Cli,
    Tui,
    ForegroundServer,
    Daemon,
}

impl Mode {
    fn service(self) -> &'static str {
        match self {
            Self::Cli => "zdirstat-cli",
            Self::Tui => "zdirstat-tui",
            Self::ForegroundServer | Self::Daemon => "zdirstat-server",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Tui => "tui",
            Self::ForegroundServer => "foreground",
            Self::Daemon => "daemon",
        }
    }
}

/// Initializes providers once before dispatching the selected route.
/// Invalid exporter configuration leaves the application running as usual.
pub fn initialize(mode: Mode, environment: &Environment) -> Option<Runtime> {
    let value = |key| {
        environment
            .process(key)
            .and_then(|value| value.to_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let mut config = ApplicationConfig::new(mode.service());
    config.bypass_proxy = [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    ]
    .iter()
    .all(|&key| value(key).is_none());
    config.resources = vec![
        KeyValue::new("service.name", mode.service()),
        KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
        KeyValue::new("zdirstat.mode", mode.label()),
    ];
    let timeout_overridden = [
        "OTEL_EXPORTER_OTLP_TIMEOUT",
        "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT",
        "OTEL_EXPORTER_OTLP_METRICS_TIMEOUT",
        "OTEL_EXPORTER_OTLP_LOGS_TIMEOUT",
    ]
    .iter()
    .any(|&key| value(key).is_some());
    let delivery = DeliveryConfig {
        request_timeout: (!timeout_overridden).then_some(DEFAULT_REQUEST_TIMEOUT),
        ..DeliveryConfig::default()
    };
    let fallback_grpc = value("OTEL_EXPORTER_OTLP_PROTOCOL") == Some("grpc");
    let fallback = if fallback_grpc {
        GRPC_LOCAL
    } else {
        HTTP_LOCAL
    };
    let mut missing_endpoint = Vec::new();
    if value("OTEL_EXPORTER_OTLP_ENDPOINT").is_none() {
        for (name, enabled, protocol, endpoint, exporter) in [
            (
                "traces",
                &mut config.signals.traces,
                "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "OTEL_TRACES_EXPORTER",
            ),
            (
                "metrics",
                &mut config.signals.metrics,
                "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
                "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
                "OTEL_METRICS_EXPORTER",
            ),
            (
                "logs",
                &mut config.signals.logs,
                "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
                "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
                "OTEL_LOGS_EXPORTER",
            ),
        ] {
            let matches_fallback = match value(protocol) {
                Some("grpc") => fallback_grpc,
                Some("http/protobuf" | "http/json") => !fallback_grpc,
                _ => true,
            };
            if !matches_fallback && value(endpoint).is_none() {
                *enabled = false;
                if !value(exporter).is_some_and(|value| value.eq_ignore_ascii_case("none")) {
                    missing_endpoint.push(name);
                }
            }
        }
    }
    let runtime = Runtime::start_with_delivery(config, delivery, Some(fallback)).ok()??;
    let app = process::application()?;
    STATE.get_or_init(|| {
        let meter = app.meter_provider().meter("zdirstat");
        if matches!(mode, Mode::ForegroundServer | Mode::Daemon) {
            process_metrics::register(&meter);
        }
        let logger = app.logger_provider().logger("zdirstat");
        let operations = OperationMetrics::new(
            &meter,
            "zdirstat.operation.count",
            "zdirstat.operation.duration",
        );
        State {
            meter,
            logger,
            operations,
        }
    });
    for signal in missing_endpoint {
        event(
            Severity::Warn,
            "telemetry.signal.endpoint_required",
            &[KeyValue::new("telemetry.signal", signal)],
        );
    }
    Some(runtime)
}

fn state() -> Option<&'static State> {
    STATE.get()
}

pub(crate) fn axum_tracer() -> Option<gotel::tracers::axum::Tracer> {
    gotel::tracers::axum::Tracer::new(process::application()?).ok()
}

pub(crate) fn sqlite<C: Borrow<rusqlite::Connection>>(
    connection: C,
) -> Option<gotel::tracers::rusqlite::Connection<C>> {
    use gotel::tracers::{SqlPolicy, rusqlite::Connection};
    Connection::new(connection, process::application()?, "zdirstat", "index")
        .ok()
        .map(|tracer| {
            tracer.with_policy(SqlPolicy {
                omit_query_text: true,
                ..SqlPolicy::default()
            })
        })
}

/// Whether providers are available for application instruments.
pub fn enabled() -> bool {
    state().is_some()
}

/// Returns the process meter, or a no-op meter when collection is disabled.
/// Initialize lazy instruments only after checking [`enabled`].
pub fn meter() -> Meter {
    state().map_or_else(
        || NoopMeterProvider::new().meter("zdirstat"),
        |state| state.meter.clone(),
    )
}

/// Drain after application work and terminal restoration. A nonresponsive
/// exporter cannot hold up process exit beyond the application deadline.
pub fn shutdown(runtime: Option<Runtime>) {
    if let Some(runtime) = runtime {
        runtime.shutdown(SHUTDOWN_TIMEOUT);
    }
}

/// A scope with explicit completion and an owned, transferable span context.
pub struct Operation {
    inner: Option<gotel::Operation>,
    parent: Context,
    name: &'static str,
}

/// Start an internal operation from the active synchronous scope.
pub fn operation(name: &'static str) -> Operation {
    operation_with_parent(name, &Context::current())
}

/// Record bounded dimensions on the span and the shared operation instruments.
pub fn operation_with_attributes(name: &'static str, attributes: &[KeyValue]) -> Operation {
    start_operation(name, &Context::current(), SpanKind::Internal, attributes)
}

/// Start an internal operation with an explicit parent, including across threads.
pub fn operation_with_parent(name: &'static str, parent: &Context) -> Operation {
    operation_with_kind(name, parent, SpanKind::Internal)
}

/// Start an operation with an explicit parent and OpenTelemetry span kind.
pub fn operation_with_kind(name: &'static str, parent: &Context, kind: SpanKind) -> Operation {
    start_operation(name, parent, kind, &[])
}

fn start_operation(
    name: &'static str,
    parent: &Context,
    kind: SpanKind,
    attributes: &[KeyValue],
) -> Operation {
    let inner = state().and_then(|state| {
        let op = process::application()?.operation(parent, name, kind).ok()?;
        let mut labels = Vec::with_capacity(attributes.len() + 1);
        labels.push(KeyValue::new("operation.name", name));
        labels.extend_from_slice(attributes);
        if !attributes.is_empty() {
            op.context()
                .span()
                .set_attributes(attributes.iter().cloned());
        }
        Some(op.with_metrics(&state.operations, labels))
    });
    Operation {
        inner,
        parent: parent.clone(),
        name,
    }
}

impl Operation {
    pub fn context(&self) -> &Context {
        self.inner
            .as_ref()
            .map_or(&self.parent, gotel::Operation::context)
    }

    /// Attach for synchronous work only. Async callers pass the context explicitly.
    pub fn attach(&self) -> ContextGuard {
        self.context().clone().attach()
    }

    pub fn attribute(&self, key: &'static str, value: impl Into<Value>) {
        if let Some(inner) = &self.inner {
            inner
                .context()
                .span()
                .set_attribute(KeyValue::new(key, value));
        }
    }

    pub fn finish(mut self, outcome: Outcome) {
        if let Some(inner) = self.inner.take() {
            if outcome == Outcome::Error {
                write_event(
                    inner.context(),
                    Severity::Error,
                    "operation.failed",
                    &[
                        KeyValue::new("operation.name", self.name),
                        KeyValue::new("operation.outcome", outcome.as_str()),
                    ],
                );
            }
            inner.finish(
                outcome,
                (outcome == Outcome::Error).then_some("operation_failed"),
            );
        }
    }

    pub fn finish_result<T, E>(self, result: &Result<T, E>) {
        self.finish(if result.is_ok() {
            Outcome::Success
        } else {
            Outcome::Error
        });
    }

    pub fn event(&self, severity: Severity, name: &'static str, attributes: &[KeyValue]) {
        write_event(self.context(), severity, name, attributes);
    }
}

/// Emit a source-owned log name and bounded fields under the active scope.
pub fn event(severity: Severity, name: &'static str, attributes: &[KeyValue]) {
    write_event(&Context::current(), severity, name, attributes);
}

fn write_event(context: &Context, severity: Severity, name: &'static str, attributes: &[KeyValue]) {
    let Some(state) = state() else { return };
    let mut record = state.logger.create_log_record();
    let now = SystemTime::now();
    record.set_timestamp(now);
    record.set_observed_timestamp(now);
    record.set_severity_number(severity);
    record.set_event_name(name);
    record.set_body(AnyValue::from(name));
    let span = context.span();
    let span_context = span.span_context();
    if span_context.is_valid() {
        record.set_trace_context(
            span_context.trace_id(),
            span_context.span_id(),
            Some(span_context.trace_flags()),
        );
    }
    for attribute in attributes {
        let value = match &attribute.value {
            Value::Bool(value) => AnyValue::from(*value),
            Value::I64(value) => AnyValue::from(*value),
            Value::F64(value) => AnyValue::from(*value),
            value => AnyValue::from(value.as_str().into_owned()),
        };
        record.add_attribute(attribute.key.clone(), value);
    }
    state.logger.emit(record);
}

/// Inject the W3C trace parent into actual HTTP or WebSocket upgrade headers.
pub fn inject_trace_context(context: &Context, headers: &mut HeaderMap) {
    struct Headers<'a>(&'a mut HeaderMap);
    impl Injector for Headers<'_> {
        fn set(&mut self, key: &str, value: String) {
            if let (Ok(name), Ok(value)) = (HeaderName::try_from(key), HeaderValue::try_from(value))
            {
                self.0.insert(name, value);
            }
        }
    }
    TraceContextPropagator::new().inject_context(context, &mut Headers(headers));
}
