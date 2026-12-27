use std::{
    io::{self, Write},
    path::Path,
};

use serde_json::{Value, json};
use zdirstat::{
    map::{AgeSource, PagedTreeLayout},
    snapshot::{ByteMetric, Entry, EntryKind, Snapshot, SnapshotTimes},
    tree::{BoundedTree, TreeLineKind, TreeSort},
    tui::FrameError,
    volumes::{Activity, Compaction, Report as VolumesReport},
};

fn entry_kind_str(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::File => "file",
        EntryKind::Directory => "directory",
        EntryKind::Symlink => "symlink",
        EntryKind::Other => "other",
    }
}

fn metric_str(metric: ByteMetric) -> &'static str {
    match metric {
        ByteMetric::Allocated => "allocated",
        ByteMetric::Apparent => "apparent",
    }
}

fn age_str(age: AgeSource) -> &'static str {
    match age {
        AgeSource::Modification => "mtime",
        AgeSource::Birth => "birth",
    }
}

fn sort_str(sort: TreeSort) -> &'static str {
    match sort {
        TreeSort::Size => "size",
        TreeSort::SizeAscending => "size-asc",
        TreeSort::Name => "name",
        TreeSort::Modified => "modified",
        TreeSort::ModifiedAscending => "modified-asc",
        TreeSort::Created => "created",
        TreeSort::CreatedAscending => "created-asc",
    }
}

fn entry_json(entry: &Entry, display_path: &Path) -> Value {
    json!({
        "id": entry.id.0,
        "parent": entry.parent.map(|id| id.0),
        "path": display_path.to_string_lossy(),
        "name": display_path
            .file_name()
            .map_or_else(|| display_path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned()),
        "kind": entry_kind_str(entry.kind),
        "observed_bytes": entry.observed_bytes,
        "subtree_bytes": entry.subtree_bytes,
        "descendants": entry.descendants,
        "coverage": entry.coverage.as_str(),
        "stale": entry.stale,
    })
}

fn write_json_line(out: &mut impl Write, value: &Value) -> Result<(), FrameError> {
    let result = serde_json::to_writer(&mut *out, value)
        .map_err(|error| io::Error::other(error.to_string()))
        .and_then(|()| writeln!(out))
        .and_then(|()| out.flush());
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(format!("write stdout: {error}").into()),
    }
}

pub(crate) fn write_snapshot_json(
    out: &mut impl Write,
    snapshot: &Snapshot,
    requested_metric: ByteMetric,
    age_source: AgeSource,
) -> Result<(), FrameError> {
    let root = snapshot.root();
    let effective = zdirstat::tree::effective_metric(root, requested_metric);
    let entries: Vec<Value> = snapshot
        .entries()
        .map(|entry| entry_json(entry, snapshot.display_path(entry)))
        .collect();
    let issues: Vec<Value> = snapshot
        .issues()
        .iter()
        .map(|issue| {
            json!({
                "path": issue.path.to_string_lossy(),
                "message": issue.message,
            })
        })
        .collect();
    write_json_line(
        out,
        &json!({
            "kind": "scan",
            "root": snapshot.display_path(root).to_string_lossy(),
            "requested_metric": metric_str(requested_metric),
            "effective_metric": metric_str(effective),
            "age_source": age_str(age_source),
            "coverage": root.coverage.as_str(),
            "stale": root.stale,
            "observed_at": snapshot.times().format_reference_utc(),
            "bytes": root.subtree_bytes,
            "descendants": root.descendants,
            "issues": issues,
            "entries": entries,
        }),
    )
}

pub(crate) fn write_paged_json(
    out: &mut impl Write,
    projection: &PagedTreeLayout,
    requested_metric: ByteMetric,
    age_source: AgeSource,
) -> Result<(), FrameError> {
    let root = &projection
        .entries
        .get(&projection.layout.root)
        .ok_or("paged projection is missing its root entry")?
        .entry;
    let effective = zdirstat::tree::effective_metric(root, requested_metric);
    let mut ordered: Vec<&Entry> = projection
        .entries
        .values()
        .map(|item| &item.entry)
        .collect();
    ordered.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.id.cmp(&right.id))
    });
    let entries: Vec<Value> = ordered
        .into_iter()
        .map(|entry| entry_json(entry, &entry.path))
        .collect();
    let times = SnapshotTimes {
        started_at: projection.reference_at,
        finished_at: projection.reference_at,
        reference_at: projection.reference_at,
    };
    write_json_line(
        out,
        &json!({
            "kind": "scan",
            "root": root.path.to_string_lossy(),
            "requested_metric": metric_str(requested_metric),
            "effective_metric": metric_str(effective),
            "age_source": age_str(age_source),
            "coverage": root.coverage.as_str(),
            "stale": root.stale,
            "observed_at": times.format_reference_utc(),
            "bytes": root.subtree_bytes,
            "descendants": root.descendants,
            "unknown_count": projection.unknown_count,
            "entries": entries,
        }),
    )
}

pub(crate) fn write_tree_json(out: &mut impl Write, tree: &BoundedTree) -> Result<(), FrameError> {
    let lines: Vec<Value> = tree
        .lines
        .iter()
        .map(|line| match &line.kind {
            TreeLineKind::Entry {
                entry,
                display_path,
                expanded,
                child_count,
            } => json!({
                "kind": "entry",
                "depth": line.depth,
                "id": entry.id.0,
                "parent": entry.parent.map(|id| id.0),
                "path": display_path.to_string_lossy(),
                "name": display_path
                    .file_name()
                    .map_or_else(|| display_path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned()),
                "entry_kind": entry_kind_str(entry.kind),
                "expanded": expanded,
                "child_count": child_count,
                "observed_bytes": entry.observed_bytes,
                "subtree_bytes": entry.subtree_bytes,
                "descendants": entry.descendants,
                "coverage": entry.coverage.as_str(),
                "stale": entry.stale,
            }),
            TreeLineKind::More { omitted } => json!({
                "kind": "more",
                "depth": line.depth,
                "omitted": omitted,
            }),
        })
        .collect();
    let max_depth = if tree.max_depth == usize::MAX {
        json!("infinity")
    } else {
        json!(tree.max_depth)
    };
    write_json_line(
        out,
        &json!({
            "kind": "tree",
            "root": tree.root_display_path.to_string_lossy(),
            "requested_metric": metric_str(tree.requested_metric),
            "effective_metric": metric_str(tree.effective_metric),
            "sort": sort_str(tree.sort),
            "max_depth": max_depth,
            "summarize": tree.summarize,
            "coverage": tree.root.coverage.as_str(),
            "stale": tree.root.stale,
            "bytes": tree.root.subtree_bytes,
            "descendants": tree.root.descendants,
            "lines": lines,
        }),
    )
}

pub(crate) fn write_volumes_json(
    out: &mut impl Write,
    report: &VolumesReport,
) -> Result<(), FrameError> {
    let mounts: Vec<Value> = report
        .mounts
        .iter()
        .map(|mount| {
            json!({
                "mount": mount.mount.to_string_lossy(),
                "source": mount.source.to_string_lossy(),
                "filesystem": mount.filesystem,
                "space": mount.space.map(|space| json!({
                    "capacity": space.capacity,
                    "free": space.free,
                    "available": space.available,
                })),
                "issue": mount.issue,
            })
        })
        .collect();
    let images: Vec<Value> = report
        .images
        .iter()
        .map(|image| {
            let activity = match image.activity {
                Activity::Active => "active",
                Activity::Detached => "detached",
                Activity::Unknown => "unknown",
            };
            let compaction = match image.compaction {
                Compaction::MayBenefit => "may_benefit",
                Compaction::Unsupported => "unsupported",
                Compaction::Unknown => "unknown",
            };
            let guest_mounts: Vec<String> = image
                .guest_mounts
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            json!({
                "path": image.path.to_string_lossy(),
                "owner": image.owner,
                "provider": image.provider,
                "format": image.format,
                "logical_capacity": image.logical_capacity,
                "host_allocated": image.host_allocated,
                "guest_mounts": guest_mounts,
                "activity": activity,
                "compaction": compaction,
                "unwritten_extent_upper_bound": image.unwritten_extent_upper_bound,
                "evidence": image.evidence,
                "issues": image.issues,
            })
        })
        .collect();
    write_json_line(
        out,
        &json!({
            "kind": "volumes",
            "mounts": mounts,
            "images": images,
            "issues": report.issues,
        }),
    )
}
