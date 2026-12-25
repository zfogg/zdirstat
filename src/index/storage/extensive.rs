use super::*;
use crate::{candidates::effective_index_issue_paths, index::Index, snapshot::ScanIssue};
use std::{
    cell::Cell,
    fs,
    ops::ControlFlow,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(windows)]
fn working_set() -> u64 {
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size,
        ..Default::default()
    };
    // The pseudo-handle and counters describe this test process.
    assert_ne!(
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) },
        0
    );
    counters.WorkingSetSize as u64
}

#[cfg(not(windows))]
fn working_set() -> u64 {
    0
}

#[test]
#[ignore = "extensive"]
fn candidate_overlay_near_legacy_limits_is_cancellable_and_measured() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    for i in 0..4096 {
        fs::create_dir(root.join(format!("d{i:04}"))).unwrap();
    }
    let database = temp.path().join("db");
    let index = Index::open(&database).unwrap();
    index
        .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
        .unwrap();
    let read = index.read().unwrap();
    let times = read.completed_scan(&root).unwrap().unwrap().times;
    let mut after = None;
    let mut dirs = Vec::new();
    loop {
        let rows = read.entries_after(&root, after, 512).unwrap();
        if rows.is_empty() {
            break;
        }
        after = rows.last().map(|row| row.entry.id);
        dirs.extend(rows.into_iter().filter(|row| row.entry.path != root));
    }
    drop(read);
    assert_eq!(dirs.len(), 4096);
    let mut db = Connection::open(&database).unwrap();
    let tx = db.transaction().unwrap();
    let text = "x".repeat(7000);
    let mut root_issues = Vec::new();
    let mut total_bytes = 0usize;
    for row in &dirs {
        let issue = ScanIssue {
            path: row.entry.path.join("missing-subtree"),
            kind: std::io::ErrorKind::PermissionDenied,
            message: text.clone(),
        };
        let blob = bincode::serialize(&Scan::new(times, &[issue])).unwrap();
        total_bytes += blob.len();
        tx.execute(
            "INSERT INTO subtree_scans(root,entry,path,scan) VALUES (?1,?2,?3,?4)",
            rusqlite::params![
                NativePath::new(&root).0,
                row.entry.id.0 as i64,
                NativePath::new(&row.entry.path).0,
                blob
            ],
        )
        .unwrap();
        root_issues.push(ScanIssue {
            path: row.entry.path.join("missing-root"),
            kind: std::io::ErrorKind::PermissionDenied,
            message: text.clone(),
        });
    }
    assert!(total_bytes > 28 * 1024 * 1024 && total_bytes < MAX_PAYLOAD_BYTES as usize);
    let root_blob = bincode::serialize(&Scan::new(times, &root_issues)).unwrap();
    let root_bytes = root_blob.len();
    assert!(root_bytes > 28 * 1024 * 1024 && root_bytes < MAX_PAYLOAD_BYTES as usize);
    tx.execute(
        "UPDATE roots SET scan=?1 WHERE path=?2",
        rusqlite::params![root_blob, NativePath::new(&root).0],
    )
    .unwrap();
    tx.commit().unwrap();
    drop(root_issues);
    drop(db);
    let read = index.read().unwrap();
    let before = working_set();
    let peak = Arc::new(AtomicU64::new(before));
    let done = Arc::new(AtomicBool::new(false));
    let sampler = {
        let peak = Arc::clone(&peak);
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                peak.fetch_max(working_set(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    };
    let started = Instant::now();
    let paths = effective_index_issue_paths(&read, &root, &|| false).unwrap();
    let elapsed = started.elapsed();
    done.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    assert_eq!(paths.len(), 4096);
    assert!(
        paths
            .iter()
            .all(|path| path.file_name().unwrap() == "missing-subtree")
    );
    let calls = Cell::new(0usize);
    let cancelled = effective_index_issue_paths(&read, &root, &|| {
        calls.set(calls.get() + 1);
        calls.get() > 32
    });
    assert!(
        matches!(cancelled,Err(Error::Scan(error)) if error.kind()==std::io::ErrorKind::Interrupted)
    );
    eprintln!(
        "candidate overlay reports=4096 root_bytes={root_bytes} subtree_bytes={total_bytes} elapsed_ms={} baseline_working_set={} peak_sampled_working_set={}",
        elapsed.as_millis(),
        before,
        peak.load(Ordering::Relaxed)
    );
    drop(paths);
    drop(read);
    // Exercise the same byte limit with many short issues, not only long messages.
    let sample = ScanIssue {
        path: dirs[0].entry.path.join("x000"),
        kind: std::io::ErrorKind::PermissionDenied,
        message: String::new(),
    };
    let empty = bincode::serialize(&Scan::new(times, &[])).unwrap().len();
    let one = bincode::serialize(&Scan::new(times, &[sample]))
        .unwrap()
        .len()
        - empty;
    let per_report =
        (((MAX_PAYLOAD_BYTES as usize - 2 * 1024 * 1024) / 4096).saturating_sub(empty) / one)
            .clamp(2, 128);
    let mut db = Connection::open(&database).unwrap();
    let tx = db.transaction().unwrap();
    let mut small_bytes = 0usize;
    for row in &dirs {
        let issues = (0..per_report)
            .map(|i| ScanIssue {
                path: row.entry.path.join(format!("x{i:03}")),
                kind: std::io::ErrorKind::PermissionDenied,
                message: String::new(),
            })
            .collect::<Vec<_>>();
        let blob = bincode::serialize(&Scan::new(times, &issues)).unwrap();
        small_bytes += blob.len();
        tx.execute(
            "UPDATE subtree_scans SET scan=?1 WHERE entry=?2",
            rusqlite::params![blob, row.entry.id.0 as i64],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(db);
    assert!(small_bytes < MAX_PAYLOAD_BYTES as usize);
    let read = index.read().unwrap();
    let before = working_set();
    let peak = Arc::new(AtomicU64::new(before));
    let done = Arc::new(AtomicBool::new(false));
    let sampler = {
        let peak = Arc::clone(&peak);
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                peak.fetch_max(working_set(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    };
    let started = Instant::now();
    let mut stage = crate::index::candidate_stage::CandidateStage::new(
        temp.path(),
        &read,
        root.clone(),
        crate::candidates::Rules::default(),
        &|| false,
    )
    .unwrap()
    .unwrap();
    let stage_elapsed = started.elapsed();
    done.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    let first = stage.build(&read, 0, &|| false).unwrap();
    assert_eq!(
        first.phase,
        crate::index::candidate_stage::CandidatePhase::Issues
    );
    assert!(!first.complete);
    let calls = Cell::new(0usize);
    let cancelled = crate::index::candidate_stage::CandidateStage::new(
        temp.path(),
        &read,
        root.clone(),
        crate::candidates::Rules::default(),
        &|| {
            calls.set(calls.get() + 1);
            calls.get() > 32
        },
    );
    assert!(
        matches!(cancelled,Err(Error::Scan(error)) if error.kind()==std::io::ErrorKind::Interrupted)
    );
    let late_calls = Cell::new(0usize);
    let cancellation_at = Cell::new(None::<Instant>);
    let late_cancel = effective_index_issue_paths(&read, &root, &|| {
        late_calls.set(late_calls.get() + 1);
        if late_calls.get() > 8300 {
            cancellation_at.set(Some(Instant::now()));
            true
        } else {
            false
        }
    });
    let cancel_delay = cancellation_at.get().unwrap().elapsed();
    assert!(
        matches!(late_cancel,Err(Error::Scan(error)) if error.kind()==std::io::ErrorKind::Interrupted)
    );
    eprintln!(
        "candidate overlay cancellation_checks={} cancellation_return_us={}",
        late_calls.get(),
        cancel_delay.as_micros()
    );
    eprintln!(
        "candidate short issues reports=4096 issues={} root_bytes={root_bytes} subtree_bytes={small_bytes} stage_start_ms={} baseline_working_set={} peak_sampled_working_set={}",
        4096 * per_report,
        stage_elapsed.as_millis(),
        before,
        peak.load(Ordering::Relaxed)
    );
}
