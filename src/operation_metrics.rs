//! zdirstat's measurement helpers and latency bucket policy.

pub(crate) use gotel::process::metrics::{
    InFlight, ProcessCounter as Count, ProcessF64Histogram as Distribution, ProcessGauge as Level,
    ProcessU64Histogram as Size,
};

use crate::telemetry::{INSTRUMENTATION, Outcome};

pub(crate) const LATENCY_BUCKETS: &[f64] = &[
    0.000_01, 0.000_05, 0.000_1, 0.000_25, 0.000_5, 0.001, 0.002, 0.004, 0.008, 0.016, 0.033,
    0.066, 0.125, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0,
];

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
    INSTRUMENTATION.measure(name, run, outcome)
}
