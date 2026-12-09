//! Application-owned instruments for filesystem, interface and service work.

use std::sync::OnceLock;

use opentelemetry::metrics::{Counter, Gauge, Histogram, UpDownCounter};

use crate::telemetry::{self, KeyValue, Outcome};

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
    if !telemetry::enabled() {
        return run();
    }
    let operation = telemetry::operation(name);
    let attached = operation.attach();
    let result = run();
    drop(attached);
    operation.finish(outcome(&result));
    result
}

pub(crate) struct Count {
    name: &'static str,
    unit: &'static str,
    instrument: OnceLock<Counter<u64>>,
}

impl Count {
    pub(crate) const fn new(name: &'static str, unit: &'static str) -> Self {
        Self {
            name,
            unit,
            instrument: OnceLock::new(),
        }
    }

    pub(crate) fn add(&self, value: u64, attributes: &[KeyValue]) {
        if telemetry::enabled() {
            self.instrument
                .get_or_init(|| {
                    telemetry::meter()
                        .u64_counter(self.name)
                        .with_unit(self.unit)
                        .build()
                })
                .add(value, attributes);
        }
    }
}

pub(crate) struct Size {
    name: &'static str,
    unit: &'static str,
    instrument: OnceLock<Histogram<u64>>,
}

impl Size {
    pub(crate) const fn new(name: &'static str, unit: &'static str) -> Self {
        Self {
            name,
            unit,
            instrument: OnceLock::new(),
        }
    }

    pub(crate) fn record(&self, value: u64, attributes: &[KeyValue]) {
        if telemetry::enabled() {
            self.instrument
                .get_or_init(|| {
                    telemetry::meter()
                        .u64_histogram(self.name)
                        .with_unit(self.unit)
                        .build()
                })
                .record(value, attributes);
        }
    }
}

pub(crate) struct Distribution {
    name: &'static str,
    unit: &'static str,
    buckets: Option<&'static [f64]>,
    instrument: OnceLock<Histogram<f64>>,
}

impl Distribution {
    pub(crate) const fn new(name: &'static str, unit: &'static str) -> Self {
        Self {
            name,
            unit,
            buckets: None,
            instrument: OnceLock::new(),
        }
    }

    pub(crate) const fn seconds(name: &'static str) -> Self {
        const SECONDS: &[f64] = &[
            0.000_01, 0.000_05, 0.000_1, 0.000_25, 0.000_5, 0.001, 0.002, 0.004, 0.008, 0.016,
            0.033, 0.066, 0.125, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0,
        ];
        Self {
            name,
            unit: "s",
            buckets: Some(SECONDS),
            instrument: OnceLock::new(),
        }
    }

    pub(crate) fn record(&self, value: f64, attributes: &[KeyValue]) {
        if telemetry::enabled() {
            self.instrument
                .get_or_init(|| {
                    let meter = telemetry::meter();
                    let builder = meter.f64_histogram(self.name).with_unit(self.unit);
                    if let Some(buckets) = self.buckets {
                        builder.with_boundaries(buckets.to_vec()).build()
                    } else {
                        builder.build()
                    }
                })
                .record(value, attributes);
        }
    }
}

pub(crate) struct Level {
    name: &'static str,
    unit: &'static str,
    instrument: OnceLock<Gauge<u64>>,
}

impl Level {
    pub(crate) const fn new(name: &'static str, unit: &'static str) -> Self {
        Self {
            name,
            unit,
            instrument: OnceLock::new(),
        }
    }

    pub(crate) fn record(&self, value: u64, attributes: &[KeyValue]) {
        if telemetry::enabled() {
            self.instrument
                .get_or_init(|| {
                    telemetry::meter()
                        .u64_gauge(self.name)
                        .with_unit(self.unit)
                        .build()
                })
                .record(value, attributes);
        }
    }
}

pub(crate) struct InFlight {
    name: &'static str,
    unit: &'static str,
    instrument: OnceLock<UpDownCounter<i64>>,
}

impl InFlight {
    pub(crate) const fn new(name: &'static str, unit: &'static str) -> Self {
        Self {
            name,
            unit,
            instrument: OnceLock::new(),
        }
    }

    pub(crate) fn enter(&self) -> Active<'_> {
        Active(telemetry::enabled().then(|| {
            let instrument = self.instrument.get_or_init(|| {
                telemetry::meter()
                    .i64_up_down_counter(self.name)
                    .with_unit(self.unit)
                    .build()
            });
            instrument.add(1, &[]);
            instrument
        }))
    }
}

pub(crate) struct Active<'a>(Option<&'a UpDownCounter<i64>>);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        if let Some(instrument) = self.0 {
            instrument.add(-1, &[]);
        }
    }
}
