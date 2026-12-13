//! zdirstat telemetry policy and public instrumentation facade.

use std::{borrow::Borrow, time::Duration};

use gotel::{
    ApplicationConfig, DeliveryConfig,
    process::{self, Instrumentation, Runtime},
};

pub use gotel::{
    Outcome, extract_trace_context,
    opentelemetry::{Context, KeyValue, logs::Severity, metrics::Meter, trace::SpanKind},
    process::{Operation, enabled},
    propagation::inject_trace_context,
};

use crate::util::env::Environment;

/// OpenTelemetry instrumentation scope for zdirstat instruments and events.
pub const INSTRUMENTATION_SCOPE: &str = "zdirstat";
pub(crate) static INSTRUMENTATION: Instrumentation = Instrumentation::new(
    INSTRUMENTATION_SCOPE,
    "zdirstat.operation.count",
    "zdirstat.operation.duration",
);

const HTTP_LOCAL: &str = "http://127.0.0.1:29462";
const GRPC_LOCAL: &str = "http://127.0.0.1:29463";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_millis(2500);

// OTLP defaults to HTTP. If a protocol override is present, retain both
// probes because signals can select their transports independently.
fn collector_defaults(environment: &Environment) -> &'static [&'static str] {
    const PROTOCOL_SETTINGS: [&str; 4] = [
        "OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
        "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
        "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
    ];
    if PROTOCOL_SETTINGS
        .iter()
        .any(|key| environment.process(key).is_some())
    {
        &[HTTP_LOCAL, GRPC_LOCAL]
    } else {
        &[HTTP_LOCAL]
    }
}

#[cfg(test)]
mod collector_defaults_tests {
    use super::*;

    #[test]
    fn default_http_probe_ignores_unselected_grpc_port() {
        let environment = Environment::from_process([]);
        assert_eq!(collector_defaults(&environment), &[HTTP_LOCAL]);
        for key in [
            "OTEL_EXPORTER_OTLP_PROTOCOL",
            "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
            "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
            "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
        ] {
            let environment = Environment::from_process([(key.into(), "grpc".into())]);
            assert_eq!(collector_defaults(&environment), &[HTTP_LOCAL, GRPC_LOCAL]);
        }
    }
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

/// Initialize telemetry for the selected route unless launch settings disabled it.
pub fn initialize(mode: Mode, environment: &Environment) -> Option<Runtime> {
    if environment
        .process("OTEL_SDK_DISABLED")
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
    {
        return None;
    }
    let mut config = ApplicationConfig::new(mode.service());
    config.span_namespace = Some(INSTRUMENTATION_SCOPE.into());
    if matches!(mode, Mode::Cli)
        && !process::collector_available(
            &config,
            collector_defaults(environment),
            Duration::from_millis(25),
        )
    {
        return None;
    }
    config.resources = vec![
        KeyValue::new("service.name", mode.service()),
        KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
        KeyValue::new("zdirstat.mode", mode.label()),
    ];
    let delivery = DeliveryConfig::default().with_default_request_timeout(DEFAULT_REQUEST_TIMEOUT);
    let runtime =
        Runtime::start_with_transport_defaults(config, delivery, HTTP_LOCAL, GRPC_LOCAL).ok()??;
    if matches!(mode, Mode::ForegroundServer | Mode::Daemon) {
        gotel::process_metrics::register(
            &meter(),
            "zdirstat.process.uptime",
            "zdirstat.process.cpu.time",
            "zdirstat.process.memory.peak",
        );
    }
    Some(runtime)
}

pub(crate) fn axum_tracer() -> Option<gotel::tracers::axum::Tracer> {
    gotel::tracers::axum::Tracer::for_application(process::application()?).ok()
}

pub(crate) fn sqlite<C: Borrow<rusqlite::Connection>>(
    connection: C,
) -> Option<gotel::tracers::rusqlite::Connection<C>> {
    use gotel::tracers::{SqlPolicy, rusqlite::Connection};
    Connection::for_application(connection, process::application()?, "index")
        .ok()
        .map(|tracer| {
            tracer.with_policy(SqlPolicy {
                omit_query_text: true,
                ..SqlPolicy::default()
            })
        })
}

/// Get the zdirstat meter or a no-op meter before provider startup.
pub fn meter() -> Meter {
    INSTRUMENTATION.meter()
}

/// Give exporters a bounded period to finish after application work.
pub fn shutdown(runtime: Option<Runtime>) {
    if let Some(runtime) = runtime {
        runtime.shutdown(SHUTDOWN_TIMEOUT);
    }
}

/// Start an internal operation from the active synchronous scope.
pub fn operation(name: &'static str) -> Operation {
    operation_with_parent(name, &Context::current())
}

/// Record bounded dimensions on the span and the shared operation instruments.
pub fn operation_with_attributes(name: &'static str, attributes: &[KeyValue]) -> Operation {
    INSTRUMENTATION.operation(name, &Context::current(), SpanKind::Internal, attributes)
}

/// Start an internal operation with an explicit parent, including across threads.
pub fn operation_with_parent(name: &'static str, parent: &Context) -> Operation {
    operation_with_kind(name, parent, SpanKind::Internal)
}

/// Start an operation with an explicit parent and OpenTelemetry span kind.
pub fn operation_with_kind(name: &'static str, parent: &Context, kind: SpanKind) -> Operation {
    INSTRUMENTATION.operation(name, parent, kind, &[])
}

/// Emit a zdirstat event under the active operation.
pub fn event(severity: Severity, name: &'static str, attributes: &[KeyValue]) {
    INSTRUMENTATION.event(severity, name, attributes);
}
