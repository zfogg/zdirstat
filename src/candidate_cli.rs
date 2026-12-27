use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

use clap_builder::{Arg, ArgAction, ArgMatches, builder::PathBufValueParser, value_parser};
use serde_json::{Value, json};
use zdirstat::{
    candidates::{Reason, Report, Rules},
    config::OutputFormat,
    index::Index,
    snapshot::{Bytes, EntryKind, Snapshot, SnapshotTimes},
    tui::FrameError,
};

use crate::local_input;

pub(super) fn arguments() -> [Arg; 7] {
    let flag = |name| Arg::new(name).long(name).requires("candidates");
    let path = |name| {
        flag(name)
            .value_parser(PathBufValueParser::new())
            .value_name("PATH")
    };
    [
        Arg::new("candidates")
            .long("candidates")
            .action(ArgAction::SetTrue)
            .conflicts_with_all([
                "path",
                "docker-list",
                "docker-context",
                "docker-object",
                "preview",
                "execute",
                "permanent",
                "refresh-index",
            ])
            .help("Review read-only filesystem cleanup candidates"),
        path("candidate-index")
            .help("Read a committed root from an existing index instead of scanning"),
        flag("candidate-min-bytes")
            .value_parser(value_parser!(u64))
            .value_name("BYTES")
            .help("Minimum apparent size for large files (default: 1 GiB)"),
        flag("candidate-temp-age")
            .value_parser(value_parser!(u64))
            .value_name("SECONDS")
            .help("Minimum mtime age for temporary files (default: 7 days)"),
        path("candidate-exclude")
            .action(ArgAction::Append)
            .help("Exclude a literal path and its descendants (repeatable)"),
        flag("expand-candidates")
            .action(ArgAction::SetTrue)
            .help("Show individual paths inside proposed directories"),
        path("flag-candidate")
            .action(ArgAction::Append)
            .help("Include a candidate in this report's combined estimate (repeatable)"),
    ]
}

fn paths(options: &ArgMatches, name: &str) -> Result<Vec<PathBuf>, FrameError> {
    options
        .get_many::<PathBuf>(name)
        .into_iter()
        .flatten()
        .map(|path| {
            if path.as_os_str().is_empty()
                || path.components().any(|part| part == Component::ParentDir)
                || (!path.is_absolute() && path.has_root())
                || (!path.is_absolute()
                    && matches!(path.components().next(), Some(Component::Prefix(_))))
            {
                return Err(format!(
                    "--{name} needs an absolute or root-relative path without '..': {path:?}"
                )
                .into());
            }
            Ok(path.clone())
        })
        .collect()
}

pub(super) fn report(
    options: &ArgMatches,
    root: &Path,
    report_scan: impl FnOnce(&Snapshot),
) -> Result<Report, FrameError> {
    let mut rules = Rules {
        exclusions: paths(options, "candidate-exclude")?,
        ..Rules::default()
    };
    if let Some(limit) = options.get_one::<u64>("candidate-min-bytes") {
        rules.large_bytes = *limit;
    }
    if let Some(seconds) = options.get_one::<u64>("candidate-temp-age") {
        rules.temporary_age = Duration::from_secs(*seconds);
    }
    if let Some(database) = options.get_one::<PathBuf>("candidate-index") {
        let read = Index::read_existing(database)
            .map_err(|error| format!("open index {database:?}: {error}"))?;
        let roots = read
            .roots()
            .map_err(|error| format!("read index {database:?}: {error}"))?;
        let root = std::path::absolute(local_input::expand_home(root)?)?;
        let root = roots
            .iter()
            .find(|indexed| dunce::simplified(indexed) == dunce::simplified(&root))
            .ok_or_else(|| {
                format!(
                    "no committed snapshot for {root:?} in {database:?}; choose an indexed root"
                )
            })?;
        return Report::from_index(&read, root, &rules)
            .map_err(|error| format!("read candidates for {root:?}: {error}"))?
            .ok_or_else(|| format!("no committed snapshot for {root:?} in {database:?}").into());
    }
    let mut by_path = HashMap::new();
    let snapshot = local_input::open_observed(root, |observation| {
        if observation.kind == EntryKind::File
            && let Some(links) = observation.links
        {
            by_path.insert(observation.path.clone(), links);
        }
    })?;
    report_scan(&snapshot);
    Ok(Report::from_snapshot(&snapshot, &rules, |id| {
        snapshot
            .entry(id)
            .and_then(|entry| by_path.get(&entry.path).copied())
    }))
}

pub(super) fn write(
    options: &ArgMatches,
    report: &Report,
    writer: &mut impl Write,
    output_format: OutputFormat,
) -> Result<(), FrameError> {
    let by_path: HashMap<_, _> = report
        .candidates()
        .iter()
        .map(|item| (dunce::simplified(&item.path), item.id))
        .collect();
    let mut selected = HashSet::new();
    let mut show_groups = HashSet::new();
    for path in paths(options, "flag-candidate")? {
        let path = report.root.join(path);
        let id = by_path
            .get(dunce::simplified(&path))
            .ok_or_else(|| format!("path has no cleanup candidate in this report: {path:?}"))?;
        selected.insert(*id);
        let mut next = report.candidate(*id).and_then(|item| item.group);
        while let Some(group) = next {
            show_groups.insert(group);
            next = report.candidate(group).and_then(|item| item.group);
        }
    }
    let expanded = options.get_flag("expand-candidates");
    if output_format == OutputFormat::Json {
        let candidates: Vec<Value> = report
            .candidates()
            .iter()
            .filter(|item| {
                !item
                    .group
                    .is_some_and(|group| !expanded && !show_groups.contains(&group))
            })
            .map(|item| {
                let reasons: Vec<&str> = item.reasons.iter().copied().map(Reason::as_str).collect();
                let path = item.path.strip_prefix(&report.root).unwrap_or(&item.path);
                let estimate = report
                    .estimate([item.id])
                    .expect("candidate belongs to report");
                json!({
                    "path": path.to_string_lossy(),
                    "flagged": selected.contains(&item.id),
                    "reasons": reasons,
                    "attributed_bytes": item.attributed_bytes,
                    "observed_bytes": item.observed_bytes,
                    "estimated_reclaim": estimate,
                    "age_seconds": item.age.map(|age| age.as_secs()),
                    "coverage": item.coverage.as_str(),
                    "stale": item.stale,
                    "descendants": item.descendants,
                    "observed_at": item.observed_at.map(timestamp),
                })
            })
            .collect();
        let combined = (!selected.is_empty()).then(|| {
            report
                .estimate(selected.iter().copied())
                .expect("flags were validated")
        });
        serde_json::to_writer(
            &mut *writer,
            &json!({
                "kind": "candidates",
                "root": report.root.to_string_lossy(),
                "coverage": report.coverage.as_str(),
                "reference_at": timestamp(report.reference_at),
                "revision": report.revision.map(|r| r.0),
                "candidates": candidates,
                "flagged_count": selected.len(),
                "combined_estimated_reclaim": combined,
            }),
        )?;
        writeln!(writer)?;
        return Ok(());
    }
    write!(
        writer,
        "Filesystem candidates for {:?} | coverage {} | age reference {}",
        report.root,
        report.coverage.as_str(),
        timestamp(report.reference_at)
    )?;
    if let Some(revision) = report.revision {
        write!(writer, " | index revision {}", revision.0)?;
    }
    writeln!(writer)?;
    if report.candidates().is_empty() {
        writeln!(writer, "No matching candidates.")?;
    }
    for item in report.candidates() {
        if item
            .group
            .is_some_and(|group| !expanded && !show_groups.contains(&group))
        {
            continue;
        }
        let reasons = item
            .reasons
            .iter()
            .copied()
            .map(Reason::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let size = item.attributed_bytes;
        let path = item.path.strip_prefix(&report.root).unwrap_or(&item.path);
        let age = item.age.map_or_else(
            || "unknown".to_owned(),
            |age| format!("{} s", age.as_secs()),
        );
        let state = if selected.contains(&item.id) {
            "[flagged] "
        } else {
            ""
        };
        let estimate = report
            .estimate([item.id])
            .expect("candidate belongs to report");
        writeln!(
            writer,
            "{state}{path:?} | {reasons} | apparent {} B | allocated {} B | estimated reclaim {} B | age {age} | {}{}",
            bytes(size.apparent),
            bytes(size.allocated),
            bytes(estimate),
            item.coverage.as_str(),
            if item.stale { ", stale" } else { "" }
        )?;
        if let Some(parent) = item.group.and_then(|group| report.candidate(group)) {
            writeln!(
                writer,
                "  Member of {:?}",
                parent
                    .path
                    .strip_prefix(&report.root)
                    .unwrap_or(&parent.path)
            )?;
        }
        if let Some(observed_at) = item.observed_at {
            writeln!(writer, "  Observed {}", timestamp(observed_at))?;
        }
        if let Some(grouping) = &item.grouping {
            writeln!(
                writer,
                "  Whole directory: {} files, {} subdirectories. All observed files matched cleanup rules.",
                item.descendants.files, item.descendants.directories
            )?;
            if let Some(marker) = &grouping.marker {
                writeln!(
                    writer,
                    "  Grouping evidence: {} with marker {:?}",
                    grouping.rule,
                    marker.strip_prefix(&report.root).unwrap_or(marker)
                )?;
            } else {
                writeln!(
                    writer,
                    "  Grouping evidence: {} {:?}",
                    grouping.rule,
                    item.path.file_name().unwrap_or_default()
                )?;
            }
        } else {
            if let Some(context) = &item.context_path {
                writeln!(
                    writer,
                    "  Directory context {:?}",
                    context.strip_prefix(&report.root).unwrap_or(context)
                )?;
            }
            if size != item.observed_bytes {
                writeln!(
                    writer,
                    "  Before link attribution: apparent {} B | allocated {} B",
                    bytes(item.observed_bytes.apparent),
                    bytes(item.observed_bytes.allocated)
                )?;
            }
        }
    }
    if !selected.is_empty() {
        let total = report
            .estimate(selected.iter().copied())
            .expect("flags were validated");
        writeln!(
            writer,
            "Flagged {} path(s) | combined estimated reclaim {} B",
            selected.len(),
            bytes(total)
        )?;
    }
    Ok(())
}

pub(super) fn bytes(bytes: Bytes) -> String {
    match bytes {
        Bytes::Known(count) => count.to_string(),
        Bytes::Partial(count) => format!("{count} (partial)"),
        Bytes::Unknown => "unknown".to_owned(),
    }
}

fn timestamp(time: SystemTime) -> String {
    SnapshotTimes {
        started_at: time,
        finished_at: time,
        reference_at: time,
    }
    .format_reference_utc()
}
