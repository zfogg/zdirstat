use std::time::Instant;

use opentelemetry::metrics::Meter;

pub(super) fn register(meter: &Meter) {
    let started = Instant::now();
    meter
        .f64_observable_gauge("zdirstat.process.uptime")
        .with_unit("s")
        .with_callback(move |gauge| gauge.observe(started.elapsed().as_secs_f64(), &[]))
        .build();

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        use opentelemetry::KeyValue;

        meter
            .f64_observable_counter("zdirstat.process.cpu.time")
            .with_unit("s")
            .with_callback(|counter| {
                if let Some((user, system)) = cpu_seconds() {
                    counter.observe(user, &[KeyValue::new("cpu.mode", "user")]);
                    counter.observe(system, &[KeyValue::new("cpu.mode", "system")]);
                }
            })
            .build();
        meter
            .u64_observable_gauge("zdirstat.process.memory.peak")
            .with_unit("By")
            .with_callback(|gauge| {
                if let Some(bytes) = peak_memory() {
                    gauge.observe(bytes, &[]);
                }
            })
            .build();
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn usage() -> Option<libc::rusage> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // getrusage initializes the supplied struct on success.
    (unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } == 0)
        .then(|| unsafe { usage.assume_init() })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cpu_seconds() -> Option<(f64, f64)> {
    let usage = usage()?;
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    Some((seconds(usage.ru_utime), seconds(usage.ru_stime)))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn peak_memory() -> Option<u64> {
    let maximum = u64::try_from(usage()?.ru_maxrss).ok()?;
    #[cfg(target_os = "linux")]
    return maximum.checked_mul(1024);
    #[cfg(target_os = "macos")]
    Some(maximum)
}

#[cfg(windows)]
fn cpu_seconds() -> Option<(f64, f64)> {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentProcess, GetProcessTimes},
    };

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut user = FILETIME::default();
    let mut system = FILETIME::default();
    // The pseudo-handle belongs to this process. All outputs are writable.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut system,
            &mut user,
        )
    };
    let seconds = |time: FILETIME| {
        let units = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        units as f64 / 1e7
    };
    (ok != 0).then(|| (seconds(user), seconds(system)))
}

#[cfg(windows)]
fn peak_memory() -> Option<u64> {
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };

    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size,
        ..Default::default()
    };
    // The pseudo-handle belongs to this process and the struct matches its ABI.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    (ok != 0).then_some(counters.PeakWorkingSetSize as u64)
}
