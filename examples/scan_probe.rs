//! Machine-readable output for scripts/scan-parity.py's controlled fixture paths.

use std::{env, io, ops::ControlFlow, path::PathBuf, time::Instant};

use zdirstat::{
    scan::{NativeSnapshotProvider, ScanEvent},
    snapshot::{Bytes, EntryKind},
};

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [mode, root] = args.as_slice() else {
        return Err(io::Error::other("usage: scan_probe {entries|summary} ROOT"));
    };
    let entries = match mode.to_str() {
        Some("entries") => true,
        Some("summary") => false,
        _ => return Err(io::Error::other("expected entries or summary")),
    };
    let mut observations = Vec::new();
    let start = Instant::now();
    let snapshot = NativeSnapshotProvider.scan(&PathBuf::from(root), None, |event| {
        if entries && let ScanEvent::Observed(row) = event {
            observations.push((row.path.clone(), row.links));
        }
        ControlFlow::Continue(())
    })?;
    let scan_ns = start.elapsed().as_nanos();
    let root = snapshot.root();
    println!(
        "root\t{}\t{}\t{}\t{}\t{}\t{}\t{scan_ns}",
        root.descendants.files,
        root.descendants.directories,
        bytes(root.subtree_bytes.apparent),
        bytes(root.subtree_bytes.allocated),
        root.coverage.as_str(),
        snapshot.issues().len(),
    );
    if entries {
        let links: std::collections::HashMap<_, _> = observations.into_iter().collect();
        for row in snapshot.entries() {
            let path = row.path.strip_prefix(&root.path).unwrap();
            let relative = path.to_str().expect("fixture paths use UTF-8");
            let object = row
                .object
                .map_or_else(|| "-".to_owned(), |id| format!("{}:{}", id.volume, id.file));
            println!(
                "entry\t{relative}\t{:?}\t{object}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                row.kind,
                links.get(&row.path).and_then(|count| *count).unwrap_or(0),
                bytes(row.observed_bytes.apparent),
                bytes(row.observed_bytes.allocated),
                bytes(row.subtree_bytes.apparent),
                bytes(row.subtree_bytes.allocated),
                row.modified_at.is_some(),
                row.kind == EntryKind::Directory && row.created_at.is_some(),
            );
        }
        for issue in snapshot.issues() {
            let path = issue.path.strip_prefix(&root.path).unwrap();
            println!("issue\t{}\t{:?}", path.display(), issue.kind);
        }
    }
    Ok(())
}

fn bytes(value: Bytes) -> String {
    match value {
        Bytes::Known(n) => n.to_string(),
        Bytes::Partial(n) => format!("{n}+?"),
        Bytes::Unknown => "?".to_owned(),
    }
}
