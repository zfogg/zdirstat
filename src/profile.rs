//! Lightweight JSON execution profiler enabled only when `ZDIRSTAT_PROFILE_OUTPUT` is set.

use std::{
    fs,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::Instant,
};

use serde::{Deserialize, Serialize};

use crate::snapshot::{Bytes, Snapshot};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileReport {
    pub mode: String,
    pub scan_method: String,
    pub db_hit: bool,
    pub o1_fast_path: bool,
    pub server_fetch_ms: f64,
    pub server_entries_transferred: u64,
    pub reconcile_ms: f64,
    pub local_scan_ms: f64,
    pub render_ms: f64,
    pub total_ms: f64,
    pub dirs_stat: u64,
    pub dirs_skipped: u64,
    pub dirs_enumerated: u64,
    pub files_stat: u64,
    pub files_reused: u64,
    pub entries_added: u64,
    pub entries_updated: u64,
    pub entries_removed: u64,
    pub total_entries: u64,
    pub apparent_bytes: Option<u64>,
    pub allocated_bytes: Option<u64>,
    pub writeback_attempted: bool,
    pub writeback_committed: bool,
    pub writeback_entries: u64,
    pub writeback_ms: f64,
}

struct State {
    output: Option<PathBuf>,
    started: Instant,
    report: Mutex<ProfileReport>,
}

static STATE: OnceLock<State> = OnceLock::new();

fn state() -> &'static State {
    STATE.get_or_init(|| State {
        output: std::env::var_os("ZDIRSTAT_PROFILE_OUTPUT")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
        started: Instant::now(),
        report: Mutex::new(ProfileReport::default()),
    })
}

/// Initialize the profiler clock at process startup.
pub fn init() {
    let _ = state();
}

/// Whether profiling output was requested via `ZDIRSTAT_PROFILE_OUTPUT`.
pub fn is_enabled() -> bool {
    state().output.is_some()
}

/// Update the active profile report if profiling is enabled.
pub fn update(f: impl FnOnce(&mut ProfileReport)) {
    let state = state();
    if state.output.is_none() {
        return;
    }
    if let Ok(mut report) = state.report.lock() {
        f(&mut report);
    }
}

/// Record summary totals from a rendered [`Snapshot`].
pub fn record_snapshot_totals(snapshot: &Snapshot) {
    let root = snapshot.root();
    let total_entries = snapshot.entries().len() as u64;
    let apparent = bytes_value(root.subtree_bytes.apparent);
    let allocated = bytes_value(root.subtree_bytes.allocated);
    update(|report| {
        if report.total_entries == 0 {
            report.total_entries = total_entries;
        }
        report.apparent_bytes = apparent;
        report.allocated_bytes = allocated;
    });
}

/// Record summary totals from a root [`crate::snapshot::Entry`].
pub fn record_entry_totals(entry: &crate::snapshot::Entry) {
    let total_entries = 1 + entry.descendants.files + entry.descendants.directories;
    let apparent = bytes_value(entry.subtree_bytes.apparent);
    let allocated = bytes_value(entry.subtree_bytes.allocated);
    update(|report| {
        report.total_entries = total_entries;
        report.apparent_bytes = apparent;
        report.allocated_bytes = allocated;
    });
}

fn bytes_value(bytes: Bytes) -> Option<u64> {
    match bytes {
        Bytes::Known(value) | Bytes::Partial(value) => Some(value),
        Bytes::Unknown => None,
    }
}

/// Flush the profile JSON to `ZDIRSTAT_PROFILE_OUTPUT` when enabled.
pub fn write_if_enabled() {
    let state = state();
    let Some(path) = state.output.as_ref() else {
        return;
    };
    let Ok(mut report) = state.report.lock() else {
        return;
    };
    report.total_ms = state.started.elapsed().as_secs_f64() * 1000.0;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_vec_pretty(&*report) {
        let _ = fs::write(path, json);
    }
}
