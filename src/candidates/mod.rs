//! Read-only filesystem cleanup evidence shared by reports, search and plan review.

pub(crate) mod metrics;
pub(crate) mod rules;

use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::{
    accounting::sum,
    index::{self, Read, Revision},
    operation_metrics::{Size, measured_as},
    snapshot::{ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind, ObjectId, Snapshot},
    telemetry::{self, KeyValue, Outcome},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Large,
    Temporary,
    Cache,
    Build,
}

impl Reason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Large => "large",
            Self::Temporary => "temporary",
            Self::Cache => "cache",
            Self::Build => "build",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Large => "meets the apparent-size threshold",
            Self::Temporary => "matches a temporary filename or artifact rule",
            Self::Cache => "matches a cache filename or directory rule",
            Self::Build => "matches a build artifact or directory rule",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Rules {
    /// Inclusive apparent-size threshold for individual files.
    pub large_bytes: u64,
    /// Inclusive mtime age for temporary files with usable timestamp evidence.
    pub temporary_age: Duration,
    /// Literal native paths, absolute or relative to the selected root.
    pub exclusions: Vec<PathBuf>,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            large_bytes: 1024 * 1024 * 1024,
            temporary_age: Duration::from_secs(7 * 24 * 60 * 60),
            exclusions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct GroupEvidence {
    pub rule: &'static str,
    /// The observed project manifest or output marker used by the rule.
    pub marker: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: EntryId,
    pub path: PathBuf,
    pub object: Option<ObjectId>,
    pub kind: EntryKind,
    pub reasons: Vec<Reason>,
    /// Directory whose naming and context contribute to the match, when applicable.
    pub context: Option<EntryId>,
    pub context_path: Option<PathBuf>,
    /// Nearest proposed whole directory, if collapsed in the default view.
    pub group: Option<EntryId>,
    /// The rule and observed marker qualifying this whole-directory proposal.
    pub grouping: Option<GroupEvidence>,
    pub attributed_bytes: ByteSizes,
    pub observed_bytes: ByteSizes,
    pub descendants: Counts,
    /// Directory age uses the newest descendant file mtime.
    pub age: Option<Duration>,
    pub observed_at: Option<SystemTime>,
    pub coverage: Coverage,
    pub stale: bool,
    pub links: Option<u64>,
}

#[derive(Debug)]
pub struct Report {
    pub root: PathBuf,
    pub reference_at: SystemTime,
    pub coverage: Coverage,
    /// Scope candidate IDs to this root and committed revision for indexed results.
    pub revision: Option<Revision>,
    candidates: Vec<Candidate>,
    positions: HashMap<EntryId, usize>,
    inconsistent_links: HashSet<ObjectId>,
    /// Exclusive end of each candidate's contiguous range in preorder.
    ends: Vec<usize>,
}

struct Node<'a> {
    entry: &'a Entry,
    parent: Option<usize>,
    context: Option<(Reason, &'a Entry)>,
    directory_rule: Option<rules::DirectoryMatch<'a>>,
    file_rule: Option<Reason>,
    large: bool,
    complete: bool,
    explained: bool,
    file_count: usize,
    newest: Option<SystemTime>,
    age_known: bool,
    end: usize,
}

impl Report {
    /// Use link counts from the same observations as the snapshot. Missing link counts
    /// leave reclaimability unknown. Archive members are never filesystem candidates.
    pub fn from_snapshot(
        snapshot: &Snapshot,
        rules: &Rules,
        links: impl Fn(EntryId) -> Option<u64>,
    ) -> Self {
        Self::build(snapshot, rules, links, &|| false).expect("no cancellation requested")
    }

    fn build(
        snapshot: &Snapshot,
        rules: &Rules,
        links: impl Fn(EntryId) -> Option<u64>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, index::Error> {
        static MATCHES: Size = Size::new("zdirstat.candidates.matches", "{candidate}");
        static GROUPS: Size = Size::new("zdirstat.candidates.groups", "{group}");
        measured_as(
            "candidates.discover",
            || {
                let report = Self::build_report(snapshot, rules, links, cancelled)?;
                if telemetry::enabled() {
                    let labels = [KeyValue::new("scan.coverage", report.coverage.as_str())];
                    MATCHES.record(report.candidates.len() as u64, &labels);
                    GROUPS.record(
                        report
                            .candidates
                            .iter()
                            .filter(|candidate| {
                                candidate.grouping.is_some() && candidate.group.is_none()
                            })
                            .count() as u64,
                        &labels,
                    );
                }
                Ok(report)
            },
            |result| match result {
                Ok(_) => Outcome::Success,
                Err(index::Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted => {
                    Outcome::Cancelled
                }
                Err(_) => Outcome::Error,
            },
        )
    }

    fn build_report(
        snapshot: &Snapshot,
        rules: &Rules,
        links: impl Fn(EntryId) -> Option<u64>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, index::Error> {
        check_cancelled(cancelled)?;
        let root = snapshot.root();
        let mut report = Self {
            root: root.path.clone(),
            reference_at: snapshot.times().reference_at,
            coverage: root.coverage,
            revision: None,
            candidates: Vec::new(),
            positions: HashMap::new(),
            inconsistent_links: HashSet::new(),
            ends: Vec::new(),
        };
        if snapshot.archive().is_some() || root.kind != EntryKind::Directory {
            return Ok(report);
        }

        let mut children = HashMap::<EntryId, Vec<&Entry>>::new();
        let mut known = HashSet::new();
        let mut objects = HashMap::<ObjectId, ObjectEstimate>::new();
        for entry in snapshot.entries() {
            check_cancelled(cancelled)?;
            known.insert(entry.path.as_path());
            if let Some(parent) = entry.parent {
                children.entry(parent).or_default().push(entry);
            }
            if entry.kind == EntryKind::File
                && !entry.stale
                && entry.coverage == Coverage::Complete
                && let (Some(object), Some(count), Bytes::Known(bytes)) = (
                    entry.object,
                    links(entry.id),
                    entry.observed_bytes.allocated,
                )
            {
                let evidence = Some((count, bytes));
                let observed = objects
                    .entry(object)
                    .or_insert(ObjectEstimate { names: 0, evidence });
                observed.names += 1;
                if observed.evidence != evidence || observed.names > count {
                    report.inconsistent_links.insert(object);
                }
            }
        }
        drop(objects);
        for siblings in children.values_mut() {
            check_cancelled(cancelled)?;
            siblings.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        }
        // When a failed path is missing from the snapshot, its nearest known ancestor
        // carries the gap. Independent complete branches can still be proposed.
        let issues: HashSet<_> = snapshot
            .issues()
            .iter()
            .filter_map(|issue| {
                issue
                    .path
                    .ancestors()
                    .find(|ancestor| known.contains(ancestor))
            })
            .collect();
        let exclusions: HashSet<_> = rules
            .exclusions
            .iter()
            .map(|path| dunce::simplified(&root.path.join(path)).to_owned())
            .collect();
        let mut nodes: Vec<Node<'_>> = Vec::new();
        let mut pending = vec![(root, None)];
        while let Some((entry, parent)) = pending.pop() {
            check_cancelled(cancelled)?;
            let siblings = entry
                .parent
                .and_then(|parent| children.get(&parent))
                .map_or(&[][..], Vec::as_slice);
            let branches = children.get(&entry.id).map_or(&[][..], Vec::as_slice);
            let name = entry.path.file_name().unwrap_or_default();
            let excluded = exclusions.contains(dunce::simplified(&entry.path))
                || (parent.is_some()
                    && entry.kind == EntryKind::Directory
                    && rules::protected(name));
            let inherited = parent.and_then(|index: usize| nodes[index].context);
            let directory_rule = (entry.kind == EntryKind::Directory && !excluded)
                .then(|| {
                    rules::directory(name, |scope, markers| {
                        let (entries, kind) = match scope {
                            rules::MarkerScope::ProjectFile => (siblings, EntryKind::File),
                            rules::MarkerScope::OutputFile => (branches, EntryKind::File),
                            rules::MarkerScope::OutputDirectory => (branches, EntryKind::Directory),
                        };
                        entries
                            .iter()
                            .find(|marker| {
                                marker.id != entry.id
                                    && !marker.stale
                                    && marker.coverage == Coverage::Complete
                                    && marker.observed_at.is_some()
                                    && marker.kind == kind
                                    && !issues.contains(marker.path.as_path())
                                    && !exclusions.contains(dunce::simplified(&marker.path))
                                    && rules::marker(
                                        marker.path.file_name().unwrap_or_default(),
                                        markers,
                                    )
                            })
                            .map(|marker| marker.path.as_path())
                    })
                })
                .flatten();
            let context = directory_rule
                .map(|matched| (matched.reason, entry))
                .or(inherited);
            let is_file = entry.kind == EntryKind::File && !excluded;
            let age = entry
                .modified_at
                .and_then(|mtime| report.reference_at.duration_since(mtime).ok());
            let file_rule = is_file
                .then(|| {
                    rules::file(
                        name,
                        context.map(|(reason, anchor)| {
                            (reason, anchor.path.file_name().unwrap_or_default())
                        }),
                    )
                })
                .flatten()
                .filter(|reason| {
                    *reason != Reason::Temporary || age.is_none_or(|age| age >= rules.temporary_age)
                });
            let complete = entry.coverage == Coverage::Complete
                && !entry.stale
                && entry.observed_at.is_some()
                && !issues.contains(entry.path.as_path());
            let explained = !excluded
                && complete
                && match entry.kind {
                    EntryKind::Directory => !branches.is_empty() && context.is_some(),
                    EntryKind::File => {
                        file_rule.is_some()
                            && (file_rule != Some(Reason::Temporary) || age.is_some())
                    }
                    _ => false,
                };
            let index = nodes.len();
            nodes.push(Node {
                entry, parent, context, directory_rule, file_rule,
                large: is_file && matches!(entry.observed_bytes.apparent, Bytes::Known(bytes) if bytes >= rules.large_bytes),
                complete,
                explained,
                file_count: usize::from(is_file),
                newest: if is_file { entry.modified_at } else { None },
                age_known: !is_file || age.is_some(),
                end: index + 1,
            });
            if !excluded {
                pending.extend(branches.iter().rev().map(|child| (*child, Some(index))));
            }
        }
        for index in (0..nodes.len()).rev() {
            check_cancelled(cancelled)?;
            let node = &nodes[index];
            if let Some(parent) = node.parent {
                let (explained, count, newest, age_known, end) = (
                    node.explained,
                    node.file_count,
                    node.newest,
                    node.age_known,
                    node.end,
                );
                let parent = &mut nodes[parent];
                parent.explained &= explained;
                parent.file_count += count;
                parent.newest = parent.newest.max(newest);
                parent.age_known &= age_known;
                parent.end = parent.end.max(end);
            }
        }
        report.collect(nodes, links, cancelled)?;
        Ok(report)
    }

    /// Analyze one root of a pinned index read, preserving the committed path IDs.
    pub fn from_index(
        read: &Read,
        root: &Path,
        rules: &Rules,
    ) -> Result<Option<Self>, index::Error> {
        Self::from_index_cancellable(read, root, rules, &|| false)
    }

    /// As with indexed search, cancellation discards the whole result. An interruption
    /// is reported as `index::Error::Scan` with `io::ErrorKind::Interrupted`.
    pub fn from_index_cancellable(
        read: &Read,
        root: &Path,
        rules: &Rules,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, index::Error> {
        check_cancelled(cancelled)?;
        let mut links = HashMap::new();
        let Some(snapshot) = read.snapshot_with(root, |indexed| {
            check_cancelled(cancelled)?;
            if let Some(count) = indexed.links {
                links.insert(indexed.entry.id, count);
            }
            Ok(())
        })?
        else {
            return Ok(None);
        };
        let mut report = Self::build(&snapshot, rules, |id| links.get(&id).copied(), cancelled)?;
        report.revision = Some(read.root_revision(root)?);
        Ok(Some(report))
    }

    fn collect(
        &mut self,
        nodes: Vec<Node<'_>>,
        links: impl Fn(EntryId) -> Option<u64>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), index::Error> {
        let mut groups = Vec::<(usize, usize)>::new();
        for (index, node) in nodes.into_iter().enumerate() {
            check_cancelled(cancelled)?;
            while groups.last().is_some_and(|&(_, end)| index == end) {
                let (position, _) = groups.pop().expect("open group");
                self.ends[position] = self.candidates.len();
            }
            let group_rule = node
                .directory_rule
                .filter(|_| node.parent.is_some() && node.explained && node.file_count > 0);
            let reasons: Vec<_> = group_rule
                .map(|matched| matched.reason)
                .into_iter()
                .chain(node.file_rule)
                .chain(node.large.then_some(Reason::Large))
                .collect();
            if reasons.is_empty() {
                continue;
            }
            let entry = node.entry;
            let position = self.candidates.len();
            let group = groups.last().map(|&(parent, _)| self.candidates[parent].id);
            self.positions.insert(entry.id, position);
            self.ends.push(position + 1);
            self.candidates.push(Candidate {
                id: entry.id,
                path: entry.path.clone(),
                object: entry.object,
                kind: entry.kind,
                reasons,
                context: node.context.map(|(_, entry)| entry.id),
                context_path: node.context.map(|(_, entry)| entry.path.clone()),
                group,
                grouping: group_rule.map(|matched| GroupEvidence {
                    rule: matched.rule,
                    marker: matched.marker.map(Path::to_owned),
                }),
                attributed_bytes: entry.subtree_bytes,
                observed_bytes: entry.observed_bytes,
                descendants: entry.descendants,
                age: node
                    .newest
                    .filter(|_| node.age_known)
                    .and_then(|mtime| self.reference_at.duration_since(mtime).ok()),
                observed_at: entry.observed_at,
                coverage: if node.complete {
                    Coverage::Complete
                } else if entry.stale {
                    Coverage::Unobserved
                } else if entry.coverage == Coverage::Complete {
                    Coverage::Partial
                } else {
                    entry.coverage
                },
                stale: entry.stale,
                links: links(entry.id),
            });
            if group_rule.is_some() {
                groups.push((position, node.end));
            }
        }
        for (position, _) in groups {
            self.ends[position] = self.candidates.len();
        }
        Ok(())
    }

    /// Includes grouped descendants and ambiguous matches for path-level search.
    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    pub fn candidate(&self, entry: EntryId) -> Option<&Candidate> {
        self.positions
            .get(&entry)
            .map(|&position| &self.candidates[position])
    }

    /// Every visible or collapsed candidate below the proposed directory in native path order.
    pub fn members(&self, entry: EntryId) -> &[Candidate] {
        self.positions.get(&entry).map_or(&[], |&position| {
            &self.candidates[position + 1..self.ends[position]]
        })
    }

    /// Estimated allocated file data for a union of proposals in this report. Unknown
    /// IDs reject the selection. Directory metadata and unverified observations do
    /// not contribute. Link counts must account for every name of a selected object.
    pub fn estimate(&self, selected: impl IntoIterator<Item = EntryId>) -> Option<Bytes> {
        let mut positions = selected
            .into_iter()
            .map(|id| self.positions.get(&id).copied())
            .collect::<Option<Vec<_>>>()?;
        positions.sort_unstable();
        let mut objects = HashMap::<ObjectId, ObjectEstimate>::new();
        let mut total = None;
        let mut end = 0;
        for position in positions {
            if position < end {
                continue;
            }
            end = self.ends[position];
            for item in &self.candidates[position..end] {
                if item.kind != EntryKind::File {
                    continue;
                }
                let bytes = item.observed_bytes.allocated;
                let mut evidence = match (item.links, bytes, item.coverage) {
                    (Some(links), Bytes::Known(bytes), Coverage::Complete) if links > 0 => {
                        Some((links, bytes))
                    }
                    _ => None,
                };
                if let Some(object) = item.object {
                    if self.inconsistent_links.contains(&object) {
                        evidence = None;
                    }
                    let object = objects
                        .entry(object)
                        .or_insert(ObjectEstimate { names: 0, evidence });
                    object.names += 1;
                    if object.evidence != evidence {
                        object.evidence = None;
                    }
                } else {
                    add_estimate(&mut total, Bytes::Unknown);
                }
            }
        }
        for object in objects.into_values() {
            let estimate = match object.evidence {
                Some((links, bytes)) if links == object.names => Bytes::Known(bytes),
                Some((links, _)) if links > object.names => Bytes::Known(0),
                _ => Bytes::Unknown,
            };
            add_estimate(&mut total, estimate);
        }
        Some(total.unwrap_or(Bytes::Known(0)))
    }
}

/// Return effective issue paths after applying committed subtree scan overlays.
/// Existing scan report limits are enforced; errors mean evidence is unavailable.
pub fn effective_index_issue_paths(
    read: &Read,
    root: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<PathBuf>, index::Error> {
    check_cancelled(cancelled)?;
    let initial = read
        .completed_scan(root)?
        .ok_or(index::Error::Invalid("candidate scan evidence unavailable"))?
        .issues;
    if initial.iter().any(|issue| {
        dunce::simplified(&issue.path) == dunce::simplified(root)
            && issue.message == index::ROOT_IDENTITY_UNVERIFIED_ISSUE
    }) {
        return Err(index::Error::Invalid(
            "candidate root identity requires a complete scan",
        ));
    }
    let scans = read.completed_subtree_scans_with(root, cancelled)?;
    let mut resets = HashMap::<PathBuf, usize>::new();
    for (index, scan) in scans.iter().enumerate() {
        check_cancelled(cancelled)?;
        resets.insert(scan.path.clone(), index + 1);
    }
    let mut result = Vec::new();
    let mut add =
        |issues: Vec<crate::snapshot::ScanIssue>, source: usize| -> Result<(), index::Error> {
            for issue in issues {
                check_cancelled(cancelled)?;
                let mut replaced = false;
                for ancestor in issue.path.ancestors() {
                    check_cancelled(cancelled)?;
                    if resets.get(ancestor).is_some_and(|&later| later > source) {
                        replaced = true;
                        break;
                    }
                }
                if !replaced {
                    result.push(issue.path);
                }
            }
            Ok(())
        };
    add(initial, 0)?;
    for (index, scan) in scans.into_iter().enumerate() {
        check_cancelled(cancelled)?;
        add(scan.scan.issues, index + 1)?;
    }
    Ok(result)
}

/// Resolve the effective issue overlay to its nearest committed ancestors.
/// Existing scan report limits are enforced; an error means evidence is unavailable.
pub fn indexed_issue_ancestors(
    read: &Read,
    root: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<HashSet<PathBuf>, index::Error> {
    let mut known = HashSet::new();
    for issue in effective_index_issue_paths(read, root, cancelled)? {
        check_cancelled(cancelled)?;
        for path in issue.ancestors() {
            if !path.starts_with(root) {
                break;
            }
            if !path.is_absolute()
                || path
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
            {
                continue;
            }
            if read
                .by_path(root, path)?
                .is_some_and(|row| row.entry.path == path)
            {
                known.insert(path.to_path_buf());
                break;
            }
        }
    }
    Ok(known)
}

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<(), index::Error> {
    if cancelled() {
        return Err(
            io::Error::new(io::ErrorKind::Interrupted, "candidate discovery cancelled").into(),
        );
    }
    Ok(())
}

struct ObjectEstimate {
    names: u64,
    evidence: Option<(u64, u64)>,
}

fn add_estimate(total: &mut Option<Bytes>, value: Bytes) {
    *total = Some(total.map_or(value, |current| sum(current, value)));
}
