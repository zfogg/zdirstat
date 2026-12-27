//! Client-side incremental snapshot delta reconciler.
//!
//! Combines a cached [`Snapshot`] from the running index server with the minimal
//! local filesystem observations required to produce an up-to-date snapshot:
//!
//! - **Level 0 (zero-walk fresh)**: single `stat` on the root directory when the
//!   server confirms clean watcher coverage and zero dirty/incomplete paths.
//! - **Level 1 (watched targeted dirty paths)**: mutates an in-memory copy of the
//!   cached tree only for the reported dirty paths without crawling clean subtrees.
//! - **Level 2 (incremental directory diff)**: compares directory `(ObjectId, mtime)`
//!   and coverage to skip `read_dir` and file `stat`s on unchanged complete directories.

#[cfg(not(windows))]
use std::fs;
use std::{
    ffi::OsStr,
    io,
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::SystemTime,
};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::snapshot::{
    ByteAttribution, Counts, Coverage, Entry, EntryId, EntryKind, ObjectId, ScanIssue, Snapshot,
    SnapshotTimes,
};

use super::{DirectoryChild, NativeSnapshotProvider, Node, Observation, ZERO, native};

/// Freshness and delta hints provided by the running index server alongside a cached snapshot.
#[derive(Debug, Clone, Default)]
pub struct ReconcileHints<'a> {
    /// True when the server holds a complete, clean, overflow-free watcher covering the
    /// requested scope, the initial scan is complete, and there are zero pending/dirty
    /// paths in this scope.
    pub fresh: bool,
    /// True when the server's watcher covers the entire scope cleanly so uncommitted
    /// local changes are captured in `dirty_paths`.
    pub watched: bool,
    /// Specific paths within the scope with uncommitted watcher/refresh activity.
    pub dirty_paths: &'a [PathBuf],
    /// Directory EntryIds in the base snapshot whose own direct enumeration was
    /// incomplete (`direct_coverage != Complete`) and therefore must be enumerated.
    pub incomplete_dirs: &'a [EntryId],
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileStats {
    pub zero_walk_fresh: bool,
    pub dirs_checked: u64,
    pub dirs_skipped: u64,
    pub dirs_enumerated: u64,
    pub files_checked: u64,
    pub files_reused: u64,
    pub entries_added: u64,
    pub entries_updated: u64,
    pub entries_removed: u64,
}

impl ReconcileStats {
    fn merge(&mut self, other: &Self) {
        self.dirs_checked += other.dirs_checked;
        self.dirs_skipped += other.dirs_skipped;
        self.dirs_enumerated += other.dirs_enumerated;
        self.files_checked += other.files_checked;
        self.files_reused += other.files_reused;
        self.entries_added += other.entries_added;
        self.entries_updated += other.entries_updated;
        self.entries_removed += other.entries_removed;
    }
}

#[derive(Debug)]
pub struct ReconciledSnapshot {
    pub snapshot: Snapshot,
    pub stats: ReconcileStats,
    /// Verified minimal delta (`Remove` and `Put` changes) between the cached base snapshot
    /// and the reconciled result, ready to write back to the index DB.
    pub changes: Vec<crate::index::Change>,
}

/// Convert a [`Snapshot`] into shallowest-first `(Observation, Coverage)` pairs for DB ingestion.
pub fn snapshot_to_entries(snapshot: &Snapshot) -> Vec<(Observation, Coverage)> {
    let fallback_at = snapshot.times().finished_at;
    let mut entries: Vec<_> = snapshot.entries().filter(|entry| !entry.stale).collect();
    entries.sort_by_key(|entry| entry.path.components().count());
    entries
        .into_iter()
        .map(|entry| {
            (
                Observation {
                    path: entry.path.clone(),
                    kind: entry.kind,
                    object: entry.object,
                    links: None,
                    bytes: entry.observed_bytes,
                    observed_at: entry.observed_at.unwrap_or(fallback_at),
                    modified_at: entry.modified_at,
                    created_at: entry.created_at,
                },
                entry.coverage,
            )
        })
        .collect()
}

/// Compute the minimal verified `Change` list (`Remove`s + shallowest-first `Put`s)
/// transforming `base` into `reconciled`, skipping stale retained entries.
pub fn diff_snapshot_changes(base: &Snapshot, reconciled: &Snapshot) -> Vec<crate::index::Change> {
    let finished_at = reconciled.times().finished_at;
    let base_by_path: FxHashMap<&Path, &Entry> = base
        .entries()
        .map(|entry| (entry.path.as_path(), entry))
        .collect();
    let new_by_path: FxHashMap<&Path, &Entry> = reconciled
        .entries()
        .map(|entry| (entry.path.as_path(), entry))
        .collect();

    // Collect top-most removed paths (skip children of an already-removed parent).
    let mut removed: Vec<&Path> = base
        .entries()
        .filter(|entry| !new_by_path.contains_key(entry.path.as_path()))
        .map(|entry| entry.path.as_path())
        .collect();
    removed.sort_by_key(|path| path.components().count());
    let mut removed_set: FxHashSet<&Path> = FxHashSet::default();
    let mut changes = Vec::new();
    for path in removed {
        if path
            .ancestors()
            .skip(1)
            .any(|ancestor| removed_set.contains(ancestor))
        {
            continue;
        }
        removed_set.insert(path);
        changes.push(crate::index::Change::Remove {
            path: path.to_path_buf(),
            at: finished_at,
        });
    }

    // Collect added or updated entries shallowest-first so parents precede children.
    let mut upserts: Vec<&Entry> = reconciled
        .entries()
        .filter(|entry| {
            if entry.stale {
                return false;
            }
            match base_by_path.get(entry.path.as_path()) {
                None => true,
                Some(old) => {
                    old.stale
                        || old.kind != entry.kind
                        || old.object != entry.object
                        || old.observed_bytes != entry.observed_bytes
                        || old.modified_at != entry.modified_at
                        || old.created_at != entry.created_at
                        || old.coverage != entry.coverage
                }
            }
        })
        .collect();
    upserts.sort_by_key(|entry| entry.path.components().count());
    for entry in upserts {
        changes.push(crate::index::Change::Put {
            observation: Observation {
                path: entry.path.clone(),
                kind: entry.kind,
                object: entry.object,
                links: None,
                bytes: entry.observed_bytes,
                observed_at: entry.observed_at.unwrap_or(finished_at),
                modified_at: entry.modified_at,
                created_at: entry.created_at,
            },
            coverage: entry.coverage,
        });
    }
    changes
}

/// Observe a single filesystem path with 1 `stat` syscall.
pub fn observe_single_path(path: &Path) -> io::Result<(Observation, Vec<io::Error>)> {
    native::observe(path)
}

/// Build a 1-entry [`Snapshot`] from a single cached [`Entry`] without touching the filesystem.
pub fn single_entry_snapshot(mut entry: Entry, reference_at: SystemTime) -> io::Result<Snapshot> {
    entry.parent = None;
    Snapshot::new(
        entry.id,
        vec![entry],
        SnapshotTimes {
            started_at: reference_at,
            finished_at: reference_at,
            reference_at,
        },
        ByteAttribution::OncePerObject,
        Vec::new(),
    )
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

/// Build a live 1-entry [`Snapshot`] for a single non-directory path using 1 `stat` syscall.
pub fn single_file_snapshot(path: &Path) -> io::Result<Snapshot> {
    let started_at = SystemTime::now();
    let (live, live_issues) = native::observe(path)?;
    let mut issues = Vec::new();
    let denied = push_io_issues(&mut issues, path, &live_issues);
    let coverage = if denied {
        Coverage::Partial
    } else {
        Coverage::Complete
    };
    let finished_at = SystemTime::now();
    let entry = Entry {
        id: EntryId(1),
        parent: None,
        path: live.path,
        kind: live.kind,
        object: live.object,
        observed_bytes: live.bytes,
        subtree_bytes: live.bytes,
        descendants: Counts::default(),
        observed_at: Some(live.observed_at),
        modified_at: live.modified_at,
        created_at: live.created_at,
        coverage,
        stale: false,
    };
    Snapshot::new(
        entry.id,
        vec![entry],
        SnapshotTimes {
            started_at,
            finished_at,
            reference_at: finished_at,
        },
        ByteAttribution::OncePerObject,
        issues,
    )
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

/// Fast O(1) check whether the local filesystem at `base.root().path` matches this
/// snapshot's root identity and is locally readable for reconciliation.
pub fn can_reconcile_locally(base: &Snapshot) -> bool {
    if base.archive().is_some() {
        return false;
    }
    let root = base.root();
    let Ok((live, issues)) = native::observe(&root.path) else {
        return false;
    };
    if issues
        .iter()
        .any(|error| error.kind() == io::ErrorKind::PermissionDenied)
    {
        return false;
    }
    if live.kind != root.kind {
        return false;
    }
    let identity_matches = match (root.object, live.object) {
        (Some(expected), Some(actual)) => expected == actual,
        (None, None) => true,
        _ => false,
    };
    if !identity_matches {
        return false;
    }
    if live.kind == EntryKind::Directory {
        return read_directory_entries(&root.path).is_ok();
    }
    true
}

/// Combine a cached snapshot from the index server with ONLY the minimal local
/// filesystem work needed to produce accurate, up-to-date results.
pub fn reconcile_snapshot(
    base: Snapshot,
    hints: &ReconcileHints<'_>,
    prefer_mft: bool,
) -> io::Result<ReconciledSnapshot> {
    let started_at = SystemTime::now();
    let root_entry = base.root();
    let root_path = root_entry.path.clone();
    let root_object = root_entry.object;
    let root_modified_at = root_entry.modified_at;
    let root_coverage = root_entry.coverage;
    let root_stale = root_entry.stale;

    // Observe ONLY the root first (1 single stat syscall).
    let (live_root, live_root_issues) = native::observe(&root_path)?;

    // Non-directory root (e.g., single file/symlink or directory replaced by non-directory).
    if live_root.kind != EntryKind::Directory {
        let mut issues = Vec::new();
        let denied = push_io_issues(&mut issues, &root_path, &live_root_issues);
        let coverage = if denied {
            Coverage::Partial
        } else {
            Coverage::Complete
        };
        let stats = ReconcileStats {
            zero_walk_fresh: false,
            dirs_checked: u64::from(base.root().kind == EntryKind::Directory),
            dirs_skipped: 0,
            dirs_enumerated: 0,
            files_checked: 1,
            files_reused: 0,
            entries_added: 0,
            entries_updated: u64::from(entry_changed(base.root(), &live_root)),
            entries_removed: base.entries().len().saturating_sub(1) as u64,
        };
        let nodes = vec![observation_to_node(live_root, None, coverage)];
        return finalize_snapshot(nodes, &base, issues, started_at, stats);
    }

    let base_all_clean = root_coverage == Coverage::Complete
        && !root_stale
        && !base
            .entries()
            .any(|entry| entry.stale || entry.coverage != Coverage::Complete);

    // Level 0 — Zero-walk fast path.
    if hints.fresh
        && hints.dirty_paths.is_empty()
        && hints.incomplete_dirs.is_empty()
        && base_all_clean
        && live_root_issues.is_empty()
        && live_root.object == root_object
        && live_root.modified_at == root_modified_at
    {
        let files_reused = count_files(&base);
        return Ok(ReconciledSnapshot {
            snapshot: base,
            stats: ReconcileStats {
                zero_walk_fresh: true,
                dirs_checked: 1,
                dirs_skipped: 1,
                dirs_enumerated: 0,
                files_checked: 0,
                files_reused,
                entries_added: 0,
                entries_updated: 0,
                entries_removed: 0,
            },
            changes: Vec::new(),
        });
    }

    let (dirty_set, dirty_ancestors) = build_dirty_sets(&root_path, hints.dirty_paths);
    let root_in_dirty = dirty_set.contains(root_path.as_path());

    // Level 1 — Watched with targeted dirty paths (zero crawling of clean subtrees).
    // When the root itself is dirty (or root's mtime changed without root in dirty_paths),
    // fall through to Level 2: with `watched = true`, Level 2 enumerates root once and
    // reuses every clean child directory subtree with zero syscalls.
    if hints.watched
        && hints.incomplete_dirs.is_empty()
        && base_all_clean
        && live_root_issues.is_empty()
        && live_root.object == root_object
        && !hints.dirty_paths.is_empty()
        && live_root.modified_at == root_modified_at
        && !root_in_dirty
    {
        return reconcile_level1(
            base,
            hints,
            prefer_mft,
            started_at,
            live_root,
            dirty_set,
            dirty_ancestors,
        );
    }

    // Level 2 — Incremental directory-diff reconciliation.
    let incomplete_set: FxHashSet<EntryId> = hints.incomplete_dirs.iter().copied().collect();
    let unclean_ancestors = collect_unclean_ancestors(&base, hints.incomplete_dirs);
    let ctx = ReconcileContext {
        base: &base,
        root_object: live_root.object,
        dirty_set,
        dirty_ancestors,
        incomplete_set,
        unclean_ancestors,
        watched: hints.watched,
        prefer_mft,
    };

    let result = ctx.reconcile_dir_with_live(
        Some(base.root()),
        &root_path,
        live_root,
        live_root_issues,
        &[],
        false,
    );
    finalize_snapshot(result.nodes, &base, result.issues, started_at, result.stats)
}

struct SubtreeResult {
    nodes: Vec<Node>,
    issues: Vec<ScanIssue>,
    stats: ReconcileStats,
}

impl SubtreeResult {
    fn empty(stats: ReconcileStats, issues: Vec<ScanIssue>) -> Self {
        Self {
            nodes: Vec::new(),
            issues,
            stats,
        }
    }
}

fn splice_subtree(
    target_nodes: &mut Vec<Node>,
    target_issues: &mut Vec<ScanIssue>,
    target_stats: &mut ReconcileStats,
    parent_idx: usize,
    mut child: SubtreeResult,
) {
    if !child.nodes.is_empty() {
        let offset = target_nodes.len();
        for node in &mut child.nodes {
            node.parent = match node.parent {
                None => Some(parent_idx),
                Some(local) => Some(offset + local),
            };
        }
        target_nodes.extend(child.nodes);
    }
    target_issues.extend(child.issues);
    target_stats.merge(&child.stats);
}

struct MutableNode {
    entry: Entry,
    links: Option<u64>,
    parent: Option<usize>,
    children: Vec<usize>,
    removed: bool,
    touched: bool,
}

struct MutableTree {
    nodes: Vec<MutableNode>,
    by_path: FxHashMap<PathBuf, usize>,
}

impl MutableTree {
    fn from_snapshot(base: &Snapshot, live_root: &Observation) -> Self {
        let total = base.entries().len();
        let mut nodes = Vec::with_capacity(total);
        let mut by_path = FxHashMap::with_capacity_and_hasher(total, Default::default());

        let mut root_entry = base.root().clone();
        root_entry.observed_bytes = live_root.bytes;
        root_entry.observed_at = Some(live_root.observed_at);
        root_entry.modified_at = live_root.modified_at;
        root_entry.created_at = live_root.created_at;
        root_entry.coverage = Coverage::Complete;
        root_entry.stale = false;

        by_path.insert(root_entry.path.clone(), 0);
        nodes.push(MutableNode {
            entry: root_entry,
            links: live_root.links,
            parent: None,
            children: Vec::new(),
            removed: false,
            touched: true,
        });

        let mut stack = vec![(base.root().id, 0usize)];
        while let Some((base_id, parent_idx)) = stack.pop() {
            for child in base.children(base_id) {
                let child_idx = nodes.len();
                nodes[parent_idx].children.push(child_idx);
                by_path.insert(child.path.clone(), child_idx);
                nodes.push(MutableNode {
                    entry: child.clone(),
                    links: None,
                    parent: Some(parent_idx),
                    children: Vec::new(),
                    removed: false,
                    touched: false,
                });
                if child.kind == EntryKind::Directory {
                    stack.push((child.id, child_idx));
                }
            }
        }

        Self { nodes, by_path }
    }

    fn active_idx(&self, path: &Path) -> Option<usize> {
        let &idx = self.by_path.get(path)?;
        (!self.nodes[idx].removed).then_some(idx)
    }

    fn remove_subtree(&mut self, root_idx: usize) -> u64 {
        if self.nodes[root_idx].removed {
            return 0;
        }
        let mut removed_count = 0u64;
        let mut stack = vec![root_idx];
        while let Some(idx) = stack.pop() {
            if self.nodes[idx].removed {
                continue;
            }
            self.nodes[idx].removed = true;
            self.by_path.remove(&self.nodes[idx].entry.path);
            removed_count += 1;
            let children = self.nodes[idx].children.clone();
            stack.extend(children);
        }
        removed_count
    }

    fn remove_descendants(&mut self, dir_idx: usize) -> u64 {
        let children = self.nodes[dir_idx].children.clone();
        let mut removed = 0u64;
        for child_idx in children {
            removed += self.remove_subtree(child_idx);
        }
        removed
    }

    fn mark_subtree_stale(&mut self, root_idx: usize) {
        let mut stack = vec![root_idx];
        while let Some(idx) = stack.pop() {
            if self.nodes[idx].removed {
                continue;
            }
            self.nodes[idx].entry.stale = true;
            self.nodes[idx].entry.coverage = Coverage::Unobserved;
            self.nodes[idx].touched = true;
            let children = self.nodes[idx].children.clone();
            stack.extend(children);
        }
    }

    fn ancestor_objects(&self, mut idx: usize) -> Vec<ObjectId> {
        let mut objects = Vec::new();
        while let Some(parent_idx) = self.nodes[idx].parent {
            if let Some(obj) = self.nodes[parent_idx].entry.object {
                objects.push(obj);
            }
            idx = parent_idx;
        }
        objects
    }

    fn ancestor_objects_including(&self, idx: usize) -> Vec<ObjectId> {
        let mut objects = self.ancestor_objects(idx);
        if let Some(obj) = self.nodes[idx].entry.object {
            objects.push(obj);
        }
        objects
    }

    fn insert_child(
        &mut self,
        parent_idx: usize,
        observation: Observation,
        coverage: Coverage,
    ) -> usize {
        let node = observation_to_node(observation, None, coverage);
        let idx = self.nodes.len();
        self.by_path.insert(node.entry.path.clone(), idx);
        self.nodes[parent_idx].children.push(idx);
        self.nodes.push(MutableNode {
            entry: node.entry,
            links: node.links,
            parent: Some(parent_idx),
            children: Vec::new(),
            removed: false,
            touched: true,
        });
        idx
    }

    fn splice_subtree(&mut self, parent_idx: usize, subtree_nodes: Vec<Node>) {
        if subtree_nodes.is_empty() {
            return;
        }
        let mut mapping = Vec::with_capacity(subtree_nodes.len());
        for node in subtree_nodes {
            let actual_parent = match node.parent {
                None => parent_idx,
                Some(local) => mapping[local],
            };
            let idx = self.nodes.len();
            self.by_path.insert(node.entry.path.clone(), idx);
            self.nodes[actual_parent].children.push(idx);
            self.nodes.push(MutableNode {
                entry: node.entry,
                links: node.links,
                parent: Some(actual_parent),
                children: Vec::new(),
                removed: false,
                touched: true,
            });
            mapping.push(idx);
        }
    }

    fn flatten(self, stats: &mut ReconcileStats) -> Vec<Node> {
        let mut out = Vec::with_capacity(self.nodes.len());
        let mut nodes: Vec<Option<MutableNode>> = self.nodes.into_iter().map(Some).collect();
        let mut stack: Vec<(usize, Option<usize>)> = vec![(0, None)];

        while let Some((old_idx, mapped_parent)) = stack.pop() {
            let Some(mnode) = nodes[old_idx].take() else {
                continue;
            };
            if mnode.removed {
                continue;
            }
            if !mnode.touched && mnode.entry.kind == EntryKind::File {
                stats.files_reused += 1;
            }
            let new_idx = out.len();
            out.push(Node {
                entry: mnode.entry,
                links: mnode.links,
                parent: mapped_parent,
                retain_missing: false,
            });
            for &child_idx in mnode.children.iter().rev() {
                stack.push((child_idx, Some(new_idx)));
            }
        }
        out
    }
}

fn reconcile_level1<'a>(
    base: Snapshot,
    hints: &ReconcileHints<'a>,
    prefer_mft: bool,
    started_at: SystemTime,
    live_root: Observation,
    dirty_set: FxHashSet<&'a Path>,
    dirty_ancestors: FxHashSet<PathBuf>,
) -> io::Result<ReconciledSnapshot> {
    let root_path = base.root().path.clone();

    // Filter dirty paths to this root and deduplicate nested paths.
    let mut filtered: Vec<&Path> = hints
        .dirty_paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| path.starts_with(&root_path))
        .collect();
    filtered.sort_unstable();
    filtered.dedup();

    let mut top_dirty: Vec<&Path> = Vec::with_capacity(filtered.len());
    for path in filtered {
        if top_dirty
            .last()
            .is_some_and(|ancestor| path.starts_with(ancestor))
        {
            continue;
        }
        top_dirty.push(path);
    }

    // If none of the reported dirty paths fall under this root, nothing changed locally.
    if top_dirty.is_empty() {
        let files_reused = count_files(&base);
        return Ok(ReconciledSnapshot {
            snapshot: base,
            stats: ReconcileStats {
                zero_walk_fresh: false,
                dirs_checked: 1,
                dirs_skipped: 1,
                dirs_enumerated: 0,
                files_checked: 0,
                files_reused,
                entries_added: 0,
                entries_updated: 0,
                entries_removed: 0,
            },
            changes: Vec::new(),
        });
    }

    let mut tree = MutableTree::from_snapshot(&base, &live_root);
    let base_by_path: FxHashMap<&Path, &Entry> = base
        .entries()
        .map(|entry| (entry.path.as_path(), entry))
        .collect();

    let ctx = ReconcileContext {
        base: &base,
        root_object: live_root.object,
        dirty_set,
        dirty_ancestors,
        incomplete_set: FxHashSet::default(),
        unclean_ancestors: FxHashSet::default(),
        watched: true,
        prefer_mft,
    };

    let mut stats = ReconcileStats {
        dirs_checked: 1,
        dirs_skipped: 1,
        ..ReconcileStats::default()
    };
    let mut issues = Vec::new();
    let mut parents_to_refresh: FxHashSet<PathBuf> = FxHashSet::default();
    let mut scanned_new_roots: Vec<PathBuf> = Vec::new();

    for dirty_path in top_dirty {
        if scanned_new_roots
            .iter()
            .any(|scanned| dirty_path.starts_with(scanned))
        {
            continue;
        }

        // Ensure all proper ancestors between root_path and dirty_path exist as directories.
        let mut ancestors_chain = Vec::new();
        let mut cursor = dirty_path.parent();
        while let Some(ancestor) = cursor {
            if ancestor == root_path {
                break;
            }
            if !ancestor.starts_with(&root_path) {
                break;
            }
            ancestors_chain.push(ancestor);
            cursor = ancestor.parent();
        }
        ancestors_chain.reverse();

        let mut handled_by_ancestor = false;
        for ancestor in ancestors_chain {
            let existing = tree.active_idx(ancestor);
            if existing.is_some_and(|idx| tree.nodes[idx].entry.kind == EntryKind::Directory) {
                continue;
            }
            let Some(parent_idx) = ancestor.parent().and_then(|p| tree.active_idx(p)) else {
                handled_by_ancestor = true;
                break;
            };
            match native::observe(ancestor) {
                Ok((obs, obs_issues)) => {
                    if obs.kind == EntryKind::Directory {
                        stats.dirs_checked += 1;
                        let ancestor_objs = tree.ancestor_objects_including(parent_idx);
                        let replaced_existing = if let Some(old_idx) = existing {
                            let desc_removed = tree.remove_descendants(old_idx);
                            stats.entries_removed += desc_removed;
                            tree.remove_subtree(old_idx);
                            stats.entries_updated += 1;
                            true
                        } else {
                            false
                        };
                        let sub = ctx.scan_new_directory(
                            ancestor,
                            obs,
                            obs_issues,
                            &ancestor_objs,
                            replaced_existing,
                        );
                        tree.splice_subtree(parent_idx, sub.nodes);
                        issues.extend(sub.issues);
                        stats.merge(&sub.stats);
                        scanned_new_roots.push(ancestor.to_path_buf());
                        if let Some(p) = ancestor.parent() {
                            parents_to_refresh.insert(p.to_path_buf());
                        }
                    } else {
                        stats.files_checked += 1;
                        let denied = push_io_issues(&mut issues, ancestor, &obs_issues);
                        if denied && tree.nodes[parent_idx].entry.coverage == Coverage::Complete {
                            tree.nodes[parent_idx].entry.coverage = Coverage::Partial;
                        }
                        if let Some(old_idx) = existing {
                            let desc = tree.remove_descendants(old_idx);
                            stats.entries_removed += desc;
                            if entry_changed(&tree.nodes[old_idx].entry, &obs) {
                                stats.entries_updated += 1;
                            }
                            apply_observation(&mut tree.nodes[old_idx], obs, Coverage::Complete);
                        } else {
                            stats.entries_added += 1;
                            tree.insert_child(parent_idx, obs, Coverage::Complete);
                            if let Some(p) = ancestor.parent() {
                                parents_to_refresh.insert(p.to_path_buf());
                            }
                        }
                    }
                    handled_by_ancestor = true;
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if let Some(old_idx) = existing {
                        stats.entries_removed += tree.remove_subtree(old_idx);
                        if let Some(p) = ancestor.parent() {
                            parents_to_refresh.insert(p.to_path_buf());
                        }
                    }
                    handled_by_ancestor = true;
                    break;
                }
                Err(error) => {
                    push_io_issue(&mut issues, ancestor, &error);
                    if let Some(old_idx) = existing {
                        tree.mark_subtree_stale(old_idx);
                    }
                    if tree.nodes[parent_idx].entry.coverage == Coverage::Complete {
                        tree.nodes[parent_idx].entry.coverage = Coverage::Partial;
                    }
                    handled_by_ancestor = true;
                    break;
                }
            }
        }
        if handled_by_ancestor {
            continue;
        }

        let Some(parent_path) = dirty_path.parent() else {
            continue;
        };
        let Some(parent_idx) = tree.active_idx(parent_path) else {
            continue;
        };
        let existing_idx = tree.active_idx(dirty_path);

        match native::observe(dirty_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(old_idx) = existing_idx {
                    stats.entries_removed += tree.remove_subtree(old_idx);
                    parents_to_refresh.insert(parent_path.to_path_buf());
                }
            }
            Err(error) => {
                push_io_issue(&mut issues, dirty_path, &error);
                if let Some(old_idx) = existing_idx {
                    if tree.nodes[old_idx].entry.kind == EntryKind::Directory {
                        stats.dirs_checked += 1;
                    } else {
                        stats.files_checked += 1;
                    }
                    tree.mark_subtree_stale(old_idx);
                }
                if tree.nodes[parent_idx].entry.coverage == Coverage::Complete {
                    tree.nodes[parent_idx].entry.coverage = Coverage::Partial;
                }
            }
            Ok((obs, obs_issues)) => {
                if obs.kind != EntryKind::Directory {
                    stats.files_checked += 1;
                    let denied = push_io_issues(&mut issues, dirty_path, &obs_issues);
                    if denied && tree.nodes[parent_idx].entry.coverage == Coverage::Complete {
                        tree.nodes[parent_idx].entry.coverage = Coverage::Partial;
                    }
                    if let Some(old_idx) = existing_idx {
                        if tree.nodes[old_idx].entry.kind == EntryKind::Directory {
                            stats.entries_removed += tree.remove_descendants(old_idx);
                            stats.entries_updated += 1;
                        } else if entry_changed(&tree.nodes[old_idx].entry, &obs) {
                            stats.entries_updated += 1;
                        }
                        apply_observation(&mut tree.nodes[old_idx], obs, Coverage::Complete);
                    } else {
                        stats.entries_added += 1;
                        tree.insert_child(parent_idx, obs, Coverage::Complete);
                        parents_to_refresh.insert(parent_path.to_path_buf());
                    }
                } else {
                    // Dirty path is a directory.
                    let ancestor_objs = tree.ancestor_objects_including(parent_idx);
                    match existing_idx {
                        Some(old_idx) if tree.nodes[old_idx].entry.kind == EntryKind::Directory => {
                            let indexed_entry = base_by_path.get(dirty_path).copied();
                            let sub = ctx.reconcile_dir_with_live(
                                indexed_entry,
                                dirty_path,
                                obs,
                                obs_issues,
                                &ancestor_objs,
                                false,
                            );
                            // Replace old subtree in MutableTree without counting it as removed
                            // (reconcile_dir_with_live already accounted for adds/updates/removals).
                            tree.remove_subtree(old_idx);
                            tree.splice_subtree(parent_idx, sub.nodes);
                            issues.extend(sub.issues);
                            stats.merge(&sub.stats);
                        }
                        Some(old_idx) => {
                            // Previously a non-directory, now replaced by a directory.
                            stats.dirs_checked += 1;
                            tree.remove_subtree(old_idx);
                            stats.entries_updated += 1;
                            let sub = ctx.scan_new_directory(
                                dirty_path,
                                obs,
                                obs_issues,
                                &ancestor_objs,
                                true,
                            );
                            tree.splice_subtree(parent_idx, sub.nodes);
                            issues.extend(sub.issues);
                            stats.merge(&sub.stats);
                            scanned_new_roots.push(dirty_path.to_path_buf());
                            parents_to_refresh.insert(parent_path.to_path_buf());
                        }
                        None => {
                            // Brand-new directory.
                            stats.dirs_checked += 1;
                            let sub = ctx.scan_new_directory(
                                dirty_path,
                                obs,
                                obs_issues,
                                &ancestor_objs,
                                false,
                            );
                            tree.splice_subtree(parent_idx, sub.nodes);
                            issues.extend(sub.issues);
                            stats.merge(&sub.stats);
                            scanned_new_roots.push(dirty_path.to_path_buf());
                            parents_to_refresh.insert(parent_path.to_path_buf());
                        }
                    }
                }
            }
        }
    }

    // Refresh mtimes of parent directories where children were added or removed.
    let mut refresh_list: Vec<PathBuf> = parents_to_refresh.into_iter().collect();
    // Deepest first so cascading removals propagate upward cleanly.
    refresh_list.sort_unstable_by(|a, b| b.cmp(a));
    for start_parent in refresh_list {
        let mut cursor = Some(start_parent.as_path());
        while let Some(dir_path) = cursor {
            if dir_path == root_path || !dir_path.starts_with(&root_path) {
                break;
            }
            let Some(idx) = tree.active_idx(dir_path) else {
                break;
            };
            if tree.nodes[idx].touched {
                break;
            }
            match native::observe(dir_path) {
                Ok((obs, _)) if obs.kind == EntryKind::Directory => {
                    tree.nodes[idx].entry.observed_bytes = obs.bytes;
                    tree.nodes[idx].entry.modified_at = obs.modified_at;
                    tree.nodes[idx].entry.observed_at = Some(obs.observed_at);
                    tree.nodes[idx].entry.created_at = obs.created_at;
                    tree.nodes[idx].links = obs.links;
                    tree.nodes[idx].touched = true;
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    stats.entries_removed += tree.remove_subtree(idx);
                    cursor = dir_path.parent();
                }
                _ => break,
            }
        }
    }

    let nodes = tree.flatten(&mut stats);
    finalize_snapshot(nodes, &base, issues, started_at, stats)
}

fn apply_observation(node: &mut MutableNode, observation: Observation, coverage: Coverage) {
    node.entry.kind = observation.kind;
    node.entry.object = observation.object;
    node.entry.observed_bytes = observation.bytes;
    node.entry.observed_at = Some(observation.observed_at);
    node.entry.modified_at = observation.modified_at;
    node.entry.created_at = observation.created_at;
    node.entry.coverage = coverage;
    node.entry.stale = false;
    node.links = observation.links;
    node.touched = true;
}

struct ReconcileContext<'a> {
    base: &'a Snapshot,
    root_object: Option<ObjectId>,
    dirty_set: FxHashSet<&'a Path>,
    dirty_ancestors: FxHashSet<PathBuf>,
    incomplete_set: FxHashSet<EntryId>,
    unclean_ancestors: FxHashSet<EntryId>,
    watched: bool,
    prefer_mft: bool,
}

struct NewDirTask {
    path: PathBuf,
    obs: Observation,
    obs_issues: Vec<io::Error>,
    already_counted_self_added: bool,
}

enum DirTask<'a> {
    Existing(&'a Entry),
    New(Box<NewDirTask>),
}

impl<'a> ReconcileContext<'a> {
    fn can_reuse_clean_subtree(&self, dir: &Entry) -> bool {
        self.watched
            && !self.unclean_ancestors.contains(&dir.id)
            && !self.dirty_set.contains(dir.path.as_path())
            && !self.dirty_ancestors.contains(dir.path.as_path())
    }

    fn reuse_subtree(&self, root_entry: &Entry) -> SubtreeResult {
        let mut nodes = Vec::new();
        let mut stats = ReconcileStats {
            dirs_skipped: 1,
            ..ReconcileStats::default()
        };

        let mut stack: Vec<(&Entry, Option<usize>)> = vec![(root_entry, None)];
        while let Some((entry, parent_idx)) = stack.pop() {
            let local_idx = nodes.len();
            if entry.kind == EntryKind::File {
                stats.files_reused += 1;
            }
            nodes.push(Node {
                entry: entry.clone(),
                links: None,
                parent: parent_idx,
                retain_missing: false,
            });
            if entry.kind == EntryKind::Directory {
                let children: Vec<_> = self.base.children(entry.id).collect();
                for child in children.into_iter().rev() {
                    stack.push((child, Some(local_idx)));
                }
            }
        }

        SubtreeResult {
            nodes,
            issues: Vec::new(),
            stats,
        }
    }

    fn retain_stale_subtree(
        &self,
        root_entry: &Entry,
        extra_issue: Option<ScanIssue>,
        stats: ReconcileStats,
    ) -> SubtreeResult {
        let mut nodes = Vec::new();
        let mut issues = Vec::new();
        if let Some(issue) = extra_issue {
            issues.push(issue);
        }

        let mut stack: Vec<(&Entry, Option<usize>)> = vec![(root_entry, None)];
        while let Some((entry, parent_idx)) = stack.pop() {
            let local_idx = nodes.len();
            let mut stale_entry = entry.clone();
            stale_entry.stale = true;
            stale_entry.coverage = Coverage::Unobserved;
            nodes.push(Node {
                entry: stale_entry,
                links: None,
                parent: parent_idx,
                retain_missing: true,
            });
            if entry.kind == EntryKind::Directory {
                let children: Vec<_> = self.base.children(entry.id).collect();
                for child in children.into_iter().rev() {
                    stack.push((child, Some(local_idx)));
                }
            }
        }

        SubtreeResult {
            nodes,
            issues,
            stats,
        }
    }

    fn scan_new_directory(
        &self,
        path: &Path,
        live: Observation,
        live_issues: Vec<io::Error>,
        ancestors: &[ObjectId],
        already_counted_self_added: bool,
    ) -> SubtreeResult {
        let mut stats = ReconcileStats::default();
        let mut issues = Vec::new();
        let denied = push_io_issues(&mut issues, path, &live_issues);

        if let Some(reason) = directory_boundary(self.root_object, ancestors, live.object) {
            issues.push(ScanIssue {
                path: path.to_owned(),
                kind: io::ErrorKind::Other,
                message: reason.into(),
            });
            if !already_counted_self_added {
                stats.entries_added += 1;
            }
            return SubtreeResult {
                nodes: vec![observation_to_node(live, None, Coverage::Unobserved)],
                issues,
                stats,
            };
        }

        if self.prefer_mft
            && crate::scan::ntfs::is_ntfs_path(path)
            && let Ok(sub_snap) =
                NativeSnapshotProvider.scan_with_ntfs(path, None, |_| ControlFlow::Continue(()))
            && sub_snap.root().path == path
            && sub_snap.root().kind == EntryKind::Directory
        {
            let mut result = splice_new_snapshot(&sub_snap, ancestors, already_counted_self_added);
            result.issues.extend(issues);
            return result;
        }

        stats.dirs_enumerated += 1;
        if !already_counted_self_added {
            stats.entries_added += 1;
        }
        let mut dir_coverage = if denied {
            Coverage::Partial
        } else {
            Coverage::Complete
        };

        let listing = match read_directory_entries(path) {
            Ok(listing) => listing,
            Err(error) => {
                push_io_issue(&mut issues, path, &error);
                return SubtreeResult {
                    nodes: vec![observation_to_node(live, None, Coverage::Unobserved)],
                    issues,
                    stats,
                };
            }
        };

        let mut next_ancestors = ancestors.to_vec();
        if let Some(obj) = live.object {
            next_ancestors.push(obj);
        }

        let mut nodes = vec![observation_to_node(live, None, dir_coverage)];
        let mut subdirs = Vec::new();

        for entry_res in listing {
            match entry_res {
                Err(error) => {
                    push_io_issue(&mut issues, path, &error);
                    dir_coverage = Coverage::Partial;
                }
                Ok(dir_child) => {
                    let child_path = path.join(&dir_child.name);
                    match native::observe_with_metadata(&child_path, dir_child.metadata) {
                        Err(error) => {
                            push_io_issue(&mut issues, &child_path, &error);
                            dir_coverage = Coverage::Partial;
                        }
                        Ok((obs, obs_issues)) => {
                            if obs.kind == EntryKind::Directory {
                                stats.dirs_checked += 1;
                                subdirs.push((child_path, obs, obs_issues));
                            } else {
                                if push_io_issues(&mut issues, &child_path, &obs_issues) {
                                    dir_coverage = Coverage::Partial;
                                }
                                stats.files_checked += 1;
                                stats.entries_added += 1;
                                nodes.push(observation_to_node(obs, Some(0), Coverage::Complete));
                            }
                        }
                    }
                }
            }
        }

        let child_results: Vec<SubtreeResult> = if subdirs.len() >= 2 {
            subdirs
                .into_par_iter()
                .map(|(child_path, obs, obs_issues)| {
                    self.scan_new_directory(&child_path, obs, obs_issues, &next_ancestors, false)
                })
                .collect()
        } else {
            subdirs
                .into_iter()
                .map(|(child_path, obs, obs_issues)| {
                    self.scan_new_directory(&child_path, obs, obs_issues, &next_ancestors, false)
                })
                .collect()
        };

        for child in child_results {
            splice_subtree(&mut nodes, &mut issues, &mut stats, 0, child);
        }
        nodes[0].entry.coverage = dir_coverage;

        SubtreeResult {
            nodes,
            issues,
            stats,
        }
    }

    fn reconcile_directory(
        &self,
        indexed: Option<&Entry>,
        path: &Path,
        ancestors: &[ObjectId],
        ancestor_dirty: bool,
    ) -> SubtreeResult {
        match native::observe(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut stats = ReconcileStats {
                    dirs_checked: 1,
                    ..ReconcileStats::default()
                };
                if let Some(old) = indexed {
                    stats.entries_removed += count_subtree_entries(self.base, old.id);
                }
                SubtreeResult::empty(stats, Vec::new())
            }
            Err(error) => {
                let stats = ReconcileStats {
                    dirs_checked: 1,
                    ..ReconcileStats::default()
                };
                let issue = ScanIssue {
                    path: path.to_owned(),
                    kind: error.kind(),
                    message: error.to_string(),
                };
                if let Some(old) = indexed {
                    self.retain_stale_subtree(old, Some(issue), stats)
                } else {
                    SubtreeResult::empty(stats, vec![issue])
                }
            }
            Ok((live, live_issues)) => self.reconcile_dir_with_live(
                indexed,
                path,
                live,
                live_issues,
                ancestors,
                ancestor_dirty,
            ),
        }
    }

    fn reconcile_dir_with_live(
        &self,
        indexed: Option<&Entry>,
        path: &Path,
        live: Observation,
        live_issues: Vec<io::Error>,
        ancestors: &[ObjectId],
        ancestor_dirty: bool,
    ) -> SubtreeResult {
        let mut stats = ReconcileStats {
            dirs_checked: 1,
            ..ReconcileStats::default()
        };
        let mut issues = Vec::new();

        // Directory changed to non-directory on disk.
        if live.kind != EntryKind::Directory {
            let denied = push_io_issues(&mut issues, path, &live_issues);
            stats.files_checked += 1;
            if let Some(old) = indexed {
                stats.entries_updated += 1;
                stats.entries_removed += count_subtree_entries(self.base, old.id).saturating_sub(1);
            } else {
                stats.entries_added += 1;
            }
            let coverage = if denied {
                Coverage::Partial
            } else {
                Coverage::Complete
            };
            return SubtreeResult {
                nodes: vec![observation_to_node(live, None, coverage)],
                issues,
                stats,
            };
        }

        // Cross-volume or ancestor-cycle boundary check.
        if let Some(reason) = directory_boundary(self.root_object, ancestors, live.object) {
            push_io_issues(&mut issues, path, &live_issues);
            issues.push(ScanIssue {
                path: path.to_owned(),
                kind: io::ErrorKind::Other,
                message: reason.into(),
            });
            if let Some(old) = indexed {
                stats.entries_removed += count_subtree_entries(self.base, old.id).saturating_sub(1);
            }
            return SubtreeResult {
                nodes: vec![observation_to_node(live, None, Coverage::Unobserved)],
                issues,
                stats,
            };
        }

        let Some(indexed) = indexed else {
            let mut result = self.scan_new_directory(path, live, live_issues, ancestors, false);
            result.stats.dirs_checked += stats.dirs_checked;
            return result;
        };

        let mut next_ancestors = ancestors.to_vec();
        if let Some(obj) = live.object {
            next_ancestors.push(obj);
        }

        let indexed_children_have_incomplete = self
            .base
            .children(indexed.id)
            .any(|child| child.coverage != Coverage::Complete);
        let direct_incomplete = indexed.coverage == Coverage::Unobserved
            || self.incomplete_set.contains(&indexed.id)
            || (indexed.coverage == Coverage::Partial
                && (self.incomplete_set.is_empty() || !indexed_children_have_incomplete));

        let dir_dirty = ancestor_dirty || self.dirty_set.contains(path);
        let need_read_dir = direct_incomplete
            || indexed.stale
            || dir_dirty
            || indexed.object != live.object
            || indexed.modified_at != live.modified_at;

        let denied = push_io_issues(&mut issues, path, &live_issues);
        let mut dir_coverage = if denied {
            Coverage::Partial
        } else {
            Coverage::Complete
        };

        if !need_read_dir {
            stats.dirs_skipped += 1;
            let mut nodes = vec![observation_to_node(live, None, dir_coverage)];
            let mut dir_tasks: Vec<DirTask<'_>> = Vec::new();

            for child in self.base.children(indexed.id) {
                if child.kind == EntryKind::Directory {
                    if self.can_reuse_clean_subtree(child) {
                        let reused = self.reuse_subtree(child);
                        splice_subtree(&mut nodes, &mut issues, &mut stats, 0, reused);
                    } else {
                        dir_tasks.push(DirTask::Existing(child));
                    }
                } else if self.dirty_set.contains(child.path.as_path()) {
                    stats.files_checked += 1;
                    match native::observe(&child.path) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            stats.entries_removed += 1;
                        }
                        Err(error) => {
                            push_io_issue(&mut issues, &child.path, &error);
                            dir_coverage = Coverage::Partial;
                            let mut stale = child.clone();
                            stale.stale = true;
                            stale.coverage = Coverage::Unobserved;
                            nodes.push(Node {
                                entry: stale,
                                links: None,
                                parent: Some(0),
                                retain_missing: true,
                            });
                        }
                        Ok((obs, obs_issues)) => {
                            if obs.kind == EntryKind::Directory {
                                stats.entries_updated += 1;
                                dir_tasks.push(DirTask::New(Box::new(NewDirTask {
                                    path: child.path.clone(),
                                    obs,
                                    obs_issues,
                                    already_counted_self_added: true,
                                })));
                            } else {
                                if push_io_issues(&mut issues, &child.path, &obs_issues) {
                                    dir_coverage = Coverage::Partial;
                                }
                                if entry_changed(child, &obs) {
                                    stats.entries_updated += 1;
                                }
                                nodes.push(observation_to_node(obs, Some(0), Coverage::Complete));
                            }
                        }
                    }
                } else {
                    if child.kind == EntryKind::File {
                        stats.files_reused += 1;
                    }
                    nodes.push(Node {
                        entry: child.clone(),
                        links: None,
                        parent: Some(0),
                        retain_missing: false,
                    });
                }
            }

            self.run_dir_tasks(
                dir_tasks,
                &next_ancestors,
                dir_dirty,
                &mut nodes,
                &mut issues,
                &mut stats,
            );
            nodes[0].entry.coverage = dir_coverage;
            return SubtreeResult {
                nodes,
                issues,
                stats,
            };
        }

        // need_read_dir == true: enumerate this directory and diff against indexed children.
        stats.dirs_enumerated += 1;
        let listing = match read_directory_entries(path) {
            Ok(listing) => listing,
            Err(error) => {
                let issue = ScanIssue {
                    path: path.to_owned(),
                    kind: error.kind(),
                    message: error.to_string(),
                };
                let mut result = self.retain_stale_subtree(indexed, Some(issue), stats);
                result.issues.extend(issues);
                return result;
            }
        };

        let mut nodes = vec![observation_to_node(live, None, dir_coverage)];
        let mut remaining: FxHashMap<&OsStr, &Entry> = self
            .base
            .children(indexed.id)
            .filter_map(|child| child.path.file_name().map(|name| (name, child)))
            .collect();
        let mut retain_missing = false;
        let mut dir_tasks: Vec<DirTask<'_>> = Vec::new();

        for entry_res in listing {
            match entry_res {
                Err(error) => {
                    push_io_issue(&mut issues, path, &error);
                    dir_coverage = Coverage::Partial;
                    retain_missing = true;
                }
                Ok(dir_child) => {
                    let child_path = path.join(&dir_child.name);
                    match remaining.remove(dir_child.name.as_os_str()) {
                        Some(old) if old.kind == EntryKind::Directory => {
                            if !dir_dirty
                                && self.can_reuse_clean_subtree(old)
                                && dir_child.is_file != Some(true)
                            {
                                let reused = self.reuse_subtree(old);
                                splice_subtree(&mut nodes, &mut issues, &mut stats, 0, reused);
                            } else {
                                dir_tasks.push(DirTask::Existing(old));
                            }
                        }
                        Some(old) => {
                            stats.files_checked += 1;
                            match native::observe_with_metadata(&child_path, dir_child.metadata) {
                                Err(error) => {
                                    push_io_issue(&mut issues, &child_path, &error);
                                    dir_coverage = Coverage::Partial;
                                    let mut stale = old.clone();
                                    stale.stale = true;
                                    stale.coverage = Coverage::Unobserved;
                                    nodes.push(Node {
                                        entry: stale,
                                        links: None,
                                        parent: Some(0),
                                        retain_missing: true,
                                    });
                                }
                                Ok((obs, obs_issues)) => {
                                    if obs.kind == EntryKind::Directory {
                                        stats.entries_updated += 1;
                                        dir_tasks.push(DirTask::New(Box::new(NewDirTask {
                                            path: child_path,
                                            obs,
                                            obs_issues,
                                            already_counted_self_added: true,
                                        })));
                                    } else {
                                        if push_io_issues(&mut issues, &child_path, &obs_issues) {
                                            dir_coverage = Coverage::Partial;
                                        }
                                        if entry_changed(old, &obs) {
                                            stats.entries_updated += 1;
                                        }
                                        nodes.push(observation_to_node(
                                            obs,
                                            Some(0),
                                            Coverage::Complete,
                                        ));
                                    }
                                }
                            }
                        }
                        None => {
                            match native::observe_with_metadata(&child_path, dir_child.metadata) {
                                Err(error) => {
                                    push_io_issue(&mut issues, &child_path, &error);
                                    dir_coverage = Coverage::Partial;
                                }
                                Ok((obs, obs_issues)) => {
                                    if obs.kind == EntryKind::Directory {
                                        stats.dirs_checked += 1;
                                        dir_tasks.push(DirTask::New(Box::new(NewDirTask {
                                            path: child_path,
                                            obs,
                                            obs_issues,
                                            already_counted_self_added: false,
                                        })));
                                    } else {
                                        if push_io_issues(&mut issues, &child_path, &obs_issues) {
                                            dir_coverage = Coverage::Partial;
                                        }
                                        stats.files_checked += 1;
                                        stats.entries_added += 1;
                                        nodes.push(observation_to_node(
                                            obs,
                                            Some(0),
                                            Coverage::Complete,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if retain_missing {
            for old in remaining.into_values() {
                let retained = self.retain_stale_subtree(old, None, ReconcileStats::default());
                splice_subtree(&mut nodes, &mut issues, &mut stats, 0, retained);
            }
        } else {
            for old in remaining.into_values() {
                stats.entries_removed += count_subtree_entries(self.base, old.id);
            }
        }

        self.run_dir_tasks(
            dir_tasks,
            &next_ancestors,
            dir_dirty,
            &mut nodes,
            &mut issues,
            &mut stats,
        );
        nodes[0].entry.coverage = dir_coverage;

        SubtreeResult {
            nodes,
            issues,
            stats,
        }
    }

    fn run_dir_tasks(
        &self,
        tasks: Vec<DirTask<'a>>,
        next_ancestors: &[ObjectId],
        ancestor_dirty: bool,
        nodes: &mut Vec<Node>,
        issues: &mut Vec<ScanIssue>,
        stats: &mut ReconcileStats,
    ) {
        let execute = |task: DirTask<'a>| match task {
            DirTask::Existing(entry) => {
                self.reconcile_directory(Some(entry), &entry.path, next_ancestors, ancestor_dirty)
            }
            DirTask::New(new_dir) => {
                let NewDirTask {
                    path,
                    obs,
                    obs_issues,
                    already_counted_self_added,
                } = *new_dir;
                self.scan_new_directory(
                    &path,
                    obs,
                    obs_issues,
                    next_ancestors,
                    already_counted_self_added,
                )
            }
        };

        let results: Vec<SubtreeResult> = if tasks.len() >= 2 {
            tasks.into_par_iter().map(execute).collect()
        } else {
            tasks.into_iter().map(execute).collect()
        };

        for child in results {
            splice_subtree(nodes, issues, stats, 0, child);
        }
    }
}

fn splice_new_snapshot(
    sub_snap: &Snapshot,
    ancestors: &[ObjectId],
    already_counted_self_added: bool,
) -> SubtreeResult {
    let mut nodes = Vec::with_capacity(sub_snap.entries().len());
    let mut issues = sub_snap.issues().to_vec();
    let mut stats = ReconcileStats::default();

    let root = sub_snap.root();
    let mut stack: Vec<(&Entry, Option<usize>, Vec<ObjectId>)> =
        vec![(root, None, ancestors.to_vec())];

    while let Some((entry, parent_idx, mut cur_ancestors)) = stack.pop() {
        let is_root = parent_idx.is_none();
        if !is_root || !already_counted_self_added {
            stats.entries_added += 1;
        }
        if entry.kind == EntryKind::Directory {
            if !is_root {
                stats.dirs_checked += 1;
                if let Some(obj) = entry.object
                    && cur_ancestors.contains(&obj)
                {
                    issues.push(ScanIssue {
                        path: entry.path.clone(),
                        kind: io::ErrorKind::Other,
                        message: "directory repeats an ancestor filesystem object".into(),
                    });
                    let mut boundary_entry = entry.clone();
                    boundary_entry.coverage = Coverage::Unobserved;
                    nodes.push(Node {
                        entry: boundary_entry,
                        links: None,
                        parent: parent_idx,
                        retain_missing: false,
                    });
                    continue;
                }
            }
            if entry.coverage != Coverage::Unobserved {
                stats.dirs_enumerated += 1;
            }
            let node_idx = nodes.len();
            nodes.push(Node {
                entry: entry.clone(),
                links: None,
                parent: parent_idx,
                retain_missing: false,
            });
            if let Some(obj) = entry.object {
                cur_ancestors.push(obj);
            }
            let children: Vec<_> = sub_snap.children(entry.id).collect();
            for child in children.into_iter().rev() {
                stack.push((child, Some(node_idx), cur_ancestors.clone()));
            }
        } else {
            if entry.kind == EntryKind::File {
                stats.files_checked += 1;
            }
            nodes.push(Node {
                entry: entry.clone(),
                links: None,
                parent: parent_idx,
                retain_missing: false,
            });
        }
    }

    SubtreeResult {
        nodes,
        issues,
        stats,
    }
}

fn read_directory_entries(
    path: &Path,
) -> io::Result<Box<dyn Iterator<Item = io::Result<DirectoryChild>>>> {
    #[cfg(unix)]
    fs::metadata(path.join("."))?;
    #[cfg(windows)]
    {
        native::read_dir(path)
    }
    #[cfg(not(windows))]
    {
        fs::read_dir(path).map(|entries| {
            Box::new(entries.map(|entry| entry.map(DirectoryChild::from_entry)))
                as Box<dyn Iterator<Item = io::Result<DirectoryChild>>>
        })
    }
}

fn directory_boundary(
    root_object: Option<ObjectId>,
    ancestors: &[ObjectId],
    object: Option<ObjectId>,
) -> Option<&'static str> {
    let object = object?;
    if root_object.is_some_and(|root| root.volume != object.volume) {
        return Some("directory is on a different filesystem");
    }
    if ancestors.contains(&object) {
        return Some("directory repeats an ancestor filesystem object");
    }
    None
}

fn observation_to_node(
    observation: Observation,
    parent: Option<usize>,
    coverage: Coverage,
) -> Node {
    Node {
        entry: Entry {
            id: EntryId(0),
            parent: None,
            path: observation.path,
            kind: observation.kind,
            object: observation.object,
            observed_bytes: observation.bytes,
            subtree_bytes: ZERO,
            descendants: Counts::default(),
            observed_at: Some(observation.observed_at),
            modified_at: observation.modified_at,
            created_at: observation.created_at,
            coverage,
            stale: false,
        },
        links: observation.links,
        parent,
        retain_missing: false,
    }
}

fn entry_changed(indexed: &Entry, live: &Observation) -> bool {
    indexed.kind != live.kind
        || indexed.object != live.object
        || indexed.observed_bytes != live.bytes
        || indexed.modified_at != live.modified_at
        || indexed.created_at != live.created_at
}

fn push_io_issue(issues: &mut Vec<ScanIssue>, path: &Path, error: &io::Error) {
    issues.push(ScanIssue {
        path: path.to_owned(),
        kind: error.kind(),
        message: error.to_string(),
    });
}

fn push_io_issues(issues: &mut Vec<ScanIssue>, path: &Path, errors: &[io::Error]) -> bool {
    let mut denied = false;
    for error in errors {
        if error.kind() == io::ErrorKind::PermissionDenied {
            denied = true;
        }
        push_io_issue(issues, path, error);
    }
    denied
}

fn count_files(snapshot: &Snapshot) -> u64 {
    snapshot
        .entries()
        .filter(|entry| entry.kind == EntryKind::File)
        .count() as u64
}

fn count_subtree_entries(snapshot: &Snapshot, root_id: EntryId) -> u64 {
    let mut count = 0u64;
    let mut stack = vec![root_id];
    while let Some(id) = stack.pop() {
        count += 1;
        stack.extend(snapshot.children(id).map(|child| child.id));
    }
    count
}

fn collect_unclean_ancestors(base: &Snapshot, incomplete_dirs: &[EntryId]) -> FxHashSet<EntryId> {
    let mut unclean = FxHashSet::default();
    let mut mark_with_ancestors = |mut id: EntryId| {
        while unclean.insert(id) {
            let Some(parent) = base.entry(id).and_then(|entry| entry.parent) else {
                break;
            };
            id = parent;
        }
    };
    for &id in incomplete_dirs {
        mark_with_ancestors(id);
    }
    for entry in base.entries() {
        if entry.stale || entry.coverage != Coverage::Complete {
            mark_with_ancestors(entry.id);
        }
    }
    unclean
}

fn build_dirty_sets<'a>(
    root_path: &Path,
    dirty_paths: &'a [PathBuf],
) -> (FxHashSet<&'a Path>, FxHashSet<PathBuf>) {
    let mut dirty_set = FxHashSet::default();
    let mut dirty_ancestors = FxHashSet::default();
    for path in dirty_paths {
        if !path.starts_with(root_path) {
            continue;
        }
        dirty_set.insert(path.as_path());
        let mut cursor = path.parent();
        while let Some(ancestor) = cursor {
            if !ancestor.starts_with(root_path) {
                break;
            }
            if !dirty_ancestors.insert(ancestor.to_path_buf()) {
                break;
            }
            if ancestor == root_path {
                break;
            }
            cursor = ancestor.parent();
        }
    }
    (dirty_set, dirty_ancestors)
}

fn finalize_snapshot(
    mut nodes: Vec<Node>,
    base: &Snapshot,
    issues: Vec<ScanIssue>,
    started_at: SystemTime,
    stats: ReconcileStats,
) -> io::Result<ReconciledSnapshot> {
    super::assign_ids(&mut nodes, Some(base))?;
    super::account(&mut nodes);
    let finished_at = SystemTime::now();
    let root = nodes[0].entry.id;
    let snapshot = Snapshot::new(
        root,
        nodes.into_iter().map(|node| node.entry),
        SnapshotTimes {
            started_at,
            finished_at,
            reference_at: finished_at,
        },
        ByteAttribution::OncePerObject,
        issues,
    )
    .map_err(io::Error::other)?;
    let changes = diff_snapshot_changes(base, &snapshot);
    Ok(ReconciledSnapshot {
        snapshot,
        stats,
        changes,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        time::{Duration, Instant},
    };

    use crate::snapshot::{Bytes, LocalSnapshotProvider};

    use super::*;

    /// Wait until the filesystem timestamp clock advances on `probe_dir`
    /// (kept outside the test tree so the test tree's own mtimes are untouched).
    fn wait_for_clock_tick(probe_dir: &Path) {
        let probe = probe_dir.join(".zdirstat-reconcile-tick");
        let _ = fs::write(&probe, b"0");
        let baseline = fs::metadata(&probe).ok().and_then(|m| m.modified().ok());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let _ = fs::write(&probe, b"1");
            let current = fs::metadata(&probe).ok().and_then(|m| m.modified().ok());
            if current != baseline || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = fs::remove_file(&probe);
    }

    fn assert_matches_fresh_scan(reconciled: &Snapshot, fresh: &Snapshot) {
        assert_eq!(reconciled.root().path, fresh.root().path);
        assert_eq!(reconciled.root().coverage, fresh.root().coverage);
        assert_eq!(reconciled.root().subtree_bytes, fresh.root().subtree_bytes);
        assert_eq!(reconciled.root().descendants, fresh.root().descendants);
        assert_eq!(reconciled.entries().len(), fresh.entries().len());

        let by_path: FxHashMap<&Path, &Entry> = reconciled
            .entries()
            .map(|entry| (entry.path.as_path(), entry))
            .collect();
        for expected in fresh.entries() {
            let actual = by_path
                .get(expected.path.as_path())
                .unwrap_or_else(|| panic!("missing reconciled entry {:?}", expected.path));
            assert_eq!(actual.kind, expected.kind, "kind for {:?}", expected.path);
            assert_eq!(
                actual.object, expected.object,
                "object for {:?}",
                expected.path
            );
            assert_eq!(
                actual.observed_bytes, expected.observed_bytes,
                "observed_bytes for {:?}",
                expected.path
            );
            assert_eq!(
                actual.subtree_bytes, expected.subtree_bytes,
                "subtree_bytes for {:?}",
                expected.path
            );
            assert_eq!(
                actual.descendants, expected.descendants,
                "descendants for {:?}",
                expected.path
            );
            assert_eq!(
                actual.coverage, expected.coverage,
                "coverage for {:?}",
                expected.path
            );
            assert_eq!(
                actual.stale, expected.stale,
                "stale for {:?}",
                expected.path
            );
        }
    }

    #[test]
    fn level0_zero_walk_fresh_returns_base_without_walking() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        fs::create_dir_all(root.join("alpha")).unwrap();
        fs::create_dir_all(root.join("beta")).unwrap();
        fs::write(root.join("alpha/one.txt"), b"hello").unwrap();
        fs::write(root.join("alpha/two.txt"), b"world!").unwrap();
        fs::write(root.join("beta/three.txt"), b"1234567890").unwrap();

        let base = NativeSnapshotProvider.open(&root).unwrap();
        let expected_base = base.clone();
        let hints = ReconcileHints {
            fresh: true,
            watched: true,
            dirty_paths: &[],
            incomplete_dirs: &[],
        };

        let result = reconcile_snapshot(base, &hints, false).unwrap();
        assert!(result.stats.zero_walk_fresh);
        assert_eq!(result.stats.dirs_checked, 1);
        assert_eq!(result.stats.dirs_skipped, 1);
        assert_eq!(result.stats.dirs_enumerated, 0);
        assert_eq!(result.stats.files_checked, 0);
        assert_eq!(result.stats.files_reused, 3);
        assert_eq!(result.stats.entries_added, 0);
        assert_eq!(result.stats.entries_updated, 0);
        assert_eq!(result.stats.entries_removed, 0);
        assert_eq!(result.snapshot, expected_base);
    }

    #[test]
    fn level1_watched_dirty_paths_avoids_crawling_clean_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        for dir in ["dir1", "dir2", "dir3"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            for index in 0..3 {
                fs::write(
                    root.join(dir).join(format!("file-{index}.txt")),
                    format!("content-{dir}-{index}"),
                )
                .unwrap();
            }
        }

        let base = NativeSnapshotProvider.open(&root).unwrap();
        let kept_file_path = root.join("dir2/file-0.txt");
        let kept_file_id = base
            .entries()
            .find(|entry| entry.path == kept_file_path)
            .unwrap()
            .id;

        wait_for_clock_tick(temp.path());

        let modified_path = root.join("dir1/file-0.txt");
        let added_path = root.join("dir1/added.txt");
        fs::write(
            &modified_path,
            b"much longer updated file payload for level1",
        )
        .unwrap();
        fs::write(&added_path, b"brand new file").unwrap();

        let dirty = [modified_path, added_path];
        let hints = ReconcileHints {
            fresh: false,
            watched: true,
            dirty_paths: &dirty,
            incomplete_dirs: &[],
        };

        let result = reconcile_snapshot(base, &hints, false).unwrap();
        let fresh = NativeSnapshotProvider.open(&root).unwrap();

        assert!(!result.stats.zero_walk_fresh);
        assert_eq!(result.stats.dirs_enumerated, 0);
        assert_eq!(result.stats.files_checked, 2);
        assert_eq!(result.stats.files_reused, 8);
        assert_eq!(result.stats.entries_added, 1);
        assert_eq!(result.stats.entries_updated, 1);
        assert_eq!(result.stats.entries_removed, 0);
        assert_eq!(
            result.snapshot.entry(kept_file_id).unwrap().path,
            kept_file_path
        );
        assert_matches_fresh_scan(&result.snapshot, &fresh);
    }

    #[test]
    fn level1_watched_dirty_paths_handles_deletes_and_new_subtrees() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        for dir in ["dir1", "dir2", "dir3"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("keep.txt"), b"keep").unwrap();
        }
        let victim = root.join("dir1/remove-me.txt");
        fs::write(&victim, b"goodbye").unwrap();

        let base = NativeSnapshotProvider.open(&root).unwrap();
        wait_for_clock_tick(temp.path());

        fs::remove_file(&victim).unwrap();
        let nested_file = root.join("dir2/fresh_sub/deep.txt");
        fs::create_dir_all(nested_file.parent().unwrap()).unwrap();
        fs::write(&nested_file, b"nested payload").unwrap();

        let dirty = [victim, nested_file];
        let hints = ReconcileHints {
            fresh: false,
            watched: true,
            dirty_paths: &dirty,
            incomplete_dirs: &[],
        };

        let result = reconcile_snapshot(base, &hints, false).unwrap();
        let fresh = NativeSnapshotProvider.open(&root).unwrap();

        assert!(!result.stats.zero_walk_fresh);
        assert_eq!(result.stats.entries_removed, 1);
        assert_eq!(result.stats.entries_added, 2);
        assert_eq!(result.stats.dirs_enumerated, 1);
        assert_eq!(result.stats.files_reused, 3);
        assert_matches_fresh_scan(&result.snapshot, &fresh);
    }

    #[test]
    fn level2_unwatched_dir_diff_skips_unchanged_dirs_and_matches_fresh_scan() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        for index in 1..=5 {
            let dir = root.join(format!("dir{index}"));
            fs::create_dir_all(&dir).unwrap();
            for file_idx in 0..4 {
                fs::write(
                    dir.join(format!("f{file_idx}.dat")),
                    format!("dir{index}-file{file_idx}-payload"),
                )
                .unwrap();
            }
        }

        let base = NativeSnapshotProvider.open(&root).unwrap();
        wait_for_clock_tick(temp.path());

        // Add a file in dir1, delete a file in dir2, add a new dir6, leave dir3/dir4/dir5 untouched.
        fs::write(root.join("dir1/new-file.dat"), b"newly added in dir1").unwrap();
        fs::remove_file(root.join("dir2/f0.dat")).unwrap();
        fs::create_dir_all(root.join("dir6")).unwrap();
        fs::write(root.join("dir6/a.dat"), b"brand new a").unwrap();
        fs::write(root.join("dir6/b.dat"), b"brand new b").unwrap();

        let result = reconcile_snapshot(base, &ReconcileHints::default(), false).unwrap();
        let fresh = NativeSnapshotProvider.open(&root).unwrap();

        assert!(!result.stats.zero_walk_fresh);
        assert!(
            result.stats.dirs_skipped >= 3,
            "expected dir3/dir4/dir5 skipped, got {:?}",
            result.stats
        );
        assert!(
            result.stats.files_reused >= 12,
            "expected untouched files reused, got {:?}",
            result.stats
        );
        assert_eq!(result.stats.entries_removed, 1);
        assert_eq!(result.stats.entries_added, 4);
        assert_matches_fresh_scan(&result.snapshot, &fresh);
    }

    #[test]
    fn level2_partial_incomplete_dir_enumerates_only_incomplete_subdir() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        for dir in ["dir1", "dir2", "dir3"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            for idx in 0..3 {
                fs::write(
                    root.join(dir).join(format!("item-{idx}.txt")),
                    format!("{dir}-item-{idx}"),
                )
                .unwrap();
            }
        }

        let full = NativeSnapshotProvider.open(&root).unwrap();
        let dir1_path = root.join("dir1");
        let dir1_id = full
            .entries()
            .find(|entry| entry.path == dir1_path)
            .unwrap()
            .id;

        // Build a partial base snapshot where dir1 is Unobserved (no children),
        // root is Partial (because dir1 is Unobserved), and dir2/dir3 are Complete.
        let mut nodes = Vec::new();
        let mut stack = vec![(full.root().id, None)];
        while let Some((id, parent_idx)) = stack.pop() {
            let mut entry = full.entry(id).unwrap().clone();
            let node_idx = nodes.len();
            if id == dir1_id {
                entry.coverage = Coverage::Unobserved;
                nodes.push(Node {
                    entry,
                    links: None,
                    parent: parent_idx,
                    retain_missing: true,
                });
                continue;
            }
            nodes.push(Node {
                entry,
                links: None,
                parent: parent_idx,
                retain_missing: false,
            });
            let children: Vec<_> = full.children(id).collect();
            for child in children.into_iter().rev() {
                stack.push((child.id, Some(node_idx)));
            }
        }
        super::super::assign_ids(&mut nodes, Some(&full)).unwrap();
        super::super::account(&mut nodes);
        let partial_base = Snapshot::new(
            nodes[0].entry.id,
            nodes.into_iter().map(|node| node.entry),
            full.times(),
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(partial_base.root().coverage, Coverage::Partial);
        assert_eq!(
            partial_base.entry(dir1_id).unwrap().coverage,
            Coverage::Unobserved
        );

        let incomplete = [dir1_id];
        let hints = ReconcileHints {
            fresh: false,
            watched: false,
            dirty_paths: &[],
            incomplete_dirs: &incomplete,
        };
        let result = reconcile_snapshot(partial_base, &hints, false).unwrap();

        assert!(!result.stats.zero_walk_fresh);
        assert_eq!(
            result.stats.dirs_enumerated, 1,
            "only incomplete dir1 should be enumerated: {:?}",
            result.stats
        );
        assert!(
            result.stats.dirs_skipped >= 3,
            "root, dir2, and dir3 should be skipped: {:?}",
            result.stats
        );
        assert_eq!(result.stats.files_reused, 6);
        assert_eq!(result.stats.entries_added, 3);
        assert_eq!(result.snapshot.root().coverage, Coverage::Complete);
        assert_matches_fresh_scan(&result.snapshot, &full);
    }

    #[test]
    fn hard_link_once_per_object_attribution_preserved_across_reconcile() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        fs::create_dir_all(root.join("dir1")).unwrap();
        fs::create_dir_all(root.join("dir2")).unwrap();

        let original = root.join("dir1/original.bin");
        let alias = root.join("dir2/alias.bin");
        let other = root.join("dir2/other.bin");
        fs::write(&original, vec![b'x'; 4096]).unwrap();
        fs::hard_link(&original, &alias).unwrap();
        fs::write(&other, vec![b'y'; 100]).unwrap();

        let base = NativeSnapshotProvider.open(&root).unwrap();
        assert_eq!(base.root().subtree_bytes.apparent, Bytes::Known(4196));

        // 1) Level 1 watched reconciliation adding another file keeps hard-link deduplication intact.
        wait_for_clock_tick(temp.path());
        let extra = root.join("dir2/extra.bin");
        fs::write(&extra, vec![b'z'; 50]).unwrap();
        let dirty = [extra];
        let level1 = reconcile_snapshot(
            base,
            &ReconcileHints {
                fresh: false,
                watched: true,
                dirty_paths: &dirty,
                incomplete_dirs: &[],
            },
            false,
        )
        .unwrap();
        let fresh_after_add = NativeSnapshotProvider.open(&root).unwrap();
        assert_eq!(
            level1.snapshot.root().subtree_bytes.apparent,
            Bytes::Known(4246)
        );
        assert_matches_fresh_scan(&level1.snapshot, &fresh_after_add);

        // 2) Level 2 reconciliation after removing the charged hard link transfers bytes to the alias.
        wait_for_clock_tick(temp.path());
        fs::remove_file(&original).unwrap();
        let level2 =
            reconcile_snapshot(level1.snapshot, &ReconcileHints::default(), false).unwrap();
        let fresh_after_remove = NativeSnapshotProvider.open(&root).unwrap();
        assert_eq!(
            level2.snapshot.root().subtree_bytes.apparent,
            Bytes::Known(4246)
        );
        let alias_entry = level2
            .snapshot
            .entries()
            .find(|entry| entry.path == alias)
            .unwrap();
        assert_eq!(alias_entry.subtree_bytes.apparent, Bytes::Known(4096));
        assert_matches_fresh_scan(&level2.snapshot, &fresh_after_remove);
    }

    #[test]
    fn can_reconcile_locally_checks_identity_and_existence() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("file.txt"), b"ok").unwrap();

        let base = NativeSnapshotProvider.open(&root).unwrap();
        assert!(can_reconcile_locally(&base));

        // Mismatched root ObjectId should reject local reconciliation.
        let mut wrong_root = base.root().clone();
        wrong_root.object = Some(ObjectId {
            volume: u64::MAX,
            file: u128::MAX,
        });
        let wrong_snap = Snapshot::new(
            wrong_root.id,
            [wrong_root],
            base.times(),
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();
        assert!(!can_reconcile_locally(&wrong_snap));

        // Removing the directory should reject local reconciliation.
        fs::remove_dir_all(&root).unwrap();
        assert!(!can_reconcile_locally(&base));
    }
}
