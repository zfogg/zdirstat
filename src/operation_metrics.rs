//! zdirstat's measurement helpers and latency bucket policy.

use gotel::process::metrics::{
    InFlight as ProcessInFlight, InFlightGuard, ProcessCounter, ProcessF64Histogram, ProcessGauge,
    ProcessU64Histogram,
};

use crate::telemetry::{INSTRUMENTATION, INSTRUMENTATION_SCOPE, KeyValue, Outcome};

const LATENCY_BUCKETS: &[f64] = &[
    0.000_01, 0.000_05, 0.000_1, 0.000_25, 0.000_5, 0.001, 0.002, 0.004, 0.008, 0.016, 0.033,
    0.066, 0.125, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0,
];

pub(crate) struct Count(ProcessCounter);

impl Count {
    pub(crate) const fn new(name: &'static str, unit: &'static str) -> Self {
        Self(ProcessCounter::new(INSTRUMENTATION_SCOPE, name, unit))
    }

    pub(crate) fn add(&self, value: u64, attributes: &[KeyValue]) {
        self.0.add(value, attributes);
    }
}

pub(crate) struct Size(ProcessU64Histogram);

impl Size {
    pub(crate) const fn new(name: &'static str, unit: &'static str) -> Self {
        Self(ProcessU64Histogram::new(INSTRUMENTATION_SCOPE, name, unit))
    }

    pub(crate) fn record(&self, value: u64, attributes: &[KeyValue]) {
        self.0.record(value, attributes);
    }
}

pub(crate) struct Distribution(ProcessF64Histogram);

impl Distribution {
    pub(crate) const fn new(name: &'static str, unit: &'static str) -> Self {
        Self(ProcessF64Histogram::new(INSTRUMENTATION_SCOPE, name, unit))
    }

    pub(crate) const fn seconds(name: &'static str) -> Self {
        Self(
            ProcessF64Histogram::new(INSTRUMENTATION_SCOPE, name, "s")
                .with_boundaries(LATENCY_BUCKETS),
        )
    }

    pub(crate) fn record(&self, value: f64, attributes: &[KeyValue]) {
        self.0.record(value, attributes);
    }
}

pub(crate) struct Level(ProcessGauge);

impl Level {
    pub(crate) const fn new(name: &'static str, unit: &'static str) -> Self {
        Self(ProcessGauge::new(INSTRUMENTATION_SCOPE, name, unit))
    }

    pub(crate) fn record(&self, value: u64, attributes: &[KeyValue]) {
        self.0.record(value, attributes);
    }
}

pub(crate) struct InFlight(ProcessInFlight);

pub(crate) type Active<'a> = InFlightGuard<'a>;

impl InFlight {
    pub(crate) const fn new(name: &'static str, unit: &'static str) -> Self {
        Self(ProcessInFlight::new(INSTRUMENTATION_SCOPE, name, unit))
    }

    pub(crate) fn enter(&self) -> Active<'_> {
        self.0.enter()
    }
}

pub(crate) fn measured<T, E>(
    name: &'static str,
    run: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    measured_as(name, run, |result| {
        if result.is_ok() {
            Outcome::Success
        } else {
            Outcome::Error
        }
    })
}

pub(crate) fn measured_as<T, E>(
    name: &'static str,
    run: impl FnOnce() -> Result<T, E>,
    outcome: impl FnOnce(&Result<T, E>) -> Outcome,
) -> Result<T, E> {
    if crate::telemetry::tracing_suppressed() {
        return run();
    }
    INSTRUMENTATION.measure(name, run, outcome)
}
