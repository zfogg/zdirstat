//! Retained type-cohort scopes require ordered identity evidence across views.
//!
//! The terminal owns ordered replay and must deliver every committed revision,
//! including commits affecting other roots. This store never resolves a scope
//! from latest-only data after a gap.

#![allow(dead_code, reason = "Awaiting the indexed workspace integration")]

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Component, Path, PathBuf},
};

use crate::{
    file_type::TypeKey,
    index::Revision,
    snapshot::{Entry, EntryId, EntryKind},
    tui::{
        paged_interest::{InterestFence, InterestSnapshot},
        paged_live::PagedFeed,
        paged_projection::{IdentityChange, MAX_TRACKED},
    },
};

#[derive(Clone)]
struct Scope {
    /// Original root-to-browse identity chain. Keys remain visible if unresolved.
    chain: Vec<Entry>,
    revision: Revision,
    keys: BTreeSet<TypeKey>,
    unresolved: bool,
}

#[derive(Clone)]
pub(super) struct VerifiedTypeScope {
    pub source: Entry,
    pub browse: Entry,
    pub revision: Revision,
    pub keys: BTreeSet<TypeKey>,
}

impl VerifiedTypeScope {
    /// Resolve keys at this exact proven revision on a background worker.
    pub async fn capture(
        &self,
        client: &crate::api::Client,
        directory: PathBuf,
        cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<crate::cleanup::IndexedScopeMarks, String> {
        crate::file_type::capture_proven_type_scope(
            client,
            directory,
            &self.source,
            &self.browse,
            self.revision,
            self.keys.clone(),
            cancelled,
        )
        .await
    }
}

#[derive(Default)]
pub(super) struct TypeScopeEvidence {
    scopes: BTreeMap<(PathBuf, PathBuf, u64), Scope>,
}

/// A receipt bound to one dedicated feed and its exact offered baseline.
pub(super) struct TypeReplayFence {
    interest: InterestSnapshot,
    feed_fence: InterestFence,
    transition_epoch: u64,
    connection_epoch: u64,
    proven: std::sync::Mutex<Option<(Revision, Vec<Entry>)>>,
}

/// A cheap, read-only view of a dedicated proof feed. The feed owner must
/// remain alive for this monitor to be meaningful.
#[derive(Clone)]
pub(super) struct TypeReplayMonitor {
    view: tokio::sync::watch::Receiver<crate::tui::paged_live::PagedView>,
    interest: InterestSnapshot,
    fence: InterestFence,
    transition_epoch: u64,
    connection_epoch: u64,
    target: Revision,
    postimages: Option<Vec<Entry>>,
}

impl TypeReplayMonitor {
    pub fn valid(&self) -> bool {
        let view = self.view.borrow();
        self.view.has_changed().is_ok() && self.valid_view(&view)
    }

    pub(super) fn valid_view(&self, view: &crate::tui::paged_live::PagedView) -> bool {
        self.fence.current(self.interest.token)
            && view.connected
            && !view.refreshing
            && view.problem.is_none()
            && view.connection_epoch == self.connection_epoch
            && view.connection_epoch != u64::MAX
            && view.transition_epoch == self.transition_epoch
            && view.transition_revision.is_none()
            && view.identity_changes.is_empty()
            && view.observed == Some(self.target)
            && view.interest_ready == Some(self.interest.token)
            && view.frame.as_ref().is_some_and(|frame| {
                frame.page.watermark == self.target
                    && frame.request == self.interest.page
                    && frame.snapshot.root().path == self.interest.source
            })
            && (self.target == self.interest.displayed
                || view
                    .interest_evidence
                    .as_ref()
                    .is_some_and(|(revision, entries)| {
                        *revision == self.target && self.postimages.as_ref() == Some(entries)
                    }))
    }
}

impl TypeReplayFence {
    /// Construct only from the same feed instance that supplied the receipt.
    pub fn monitor(&self, feed: &PagedFeed, target: Revision) -> io::Result<TypeReplayMonitor> {
        let (interest, fence) = feed
            .proof_interest()
            .ok_or_else(|| io::Error::other("type proof interest is unavailable"))?;
        if interest != self.interest || !fence.same_instance(&self.feed_fence) {
            return Err(io::Error::other("type proof feed changed"));
        }
        let postimages = self
            .proven
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .filter(|(revision, _)| *revision == target)
            .map(|(_, entries)| entries.clone())
            .ok_or_else(|| io::Error::other("type proof has not been applied"))?;
        Ok(TypeReplayMonitor {
            view: feed.view.clone(),
            interest,
            fence,
            transition_epoch: self.transition_epoch,
            connection_epoch: self.connection_epoch,
            target,
            postimages: Some(postimages),
        })
    }
}

fn same_identity(old: &Entry, new: &Entry) -> bool {
    old.id == new.id
        && old.path == new.path
        && old.parent == new.parent
        && old.kind == EntryKind::Directory
        && new.kind == old.kind
        && old.object.is_some()
        && old.object == new.object
        && old.created_at == new.created_at
        && !old.stale
        && !new.stale
}

impl TypeScopeEvidence {
    /// Explicit unmark works even for quarantined evidence and never reactivates it.
    pub fn unmark(&mut self, source: &Path, browse: &Path, key: &TypeKey) -> bool {
        let mut removed = false;
        self.scopes.retain(|(root, path, _), scope| {
            if root == source && path == browse {
                removed |= scope.keys.remove(key);
            }
            !scope.keys.is_empty()
        });
        removed
    }

    /// Capture the actual source-to-browse chain at the marking watermark.
    /// Updating keys on an existing scope cannot replace its evidence.
    pub fn set_keys(
        &mut self,
        chain: &[Entry],
        revision: Revision,
        keys: BTreeSet<TypeKey>,
    ) -> io::Result<()> {
        if chain.is_empty()
            || chain.len() > MAX_TRACKED
            || keys.len() > MAX_TRACKED
            || chain[0].parent.is_some()
            || !chain[0].path.is_absolute()
            || chain.iter().any(|entry| {
                entry
                    .path
                    .components()
                    .any(|part| part == Component::ParentDir)
            })
            || chain
                .iter()
                .map(|entry| entry.id)
                .collect::<BTreeSet<_>>()
                .len()
                != chain.len()
            || chain.iter().any(|entry| entry.kind != EntryKind::Directory)
            || chain.windows(2).any(|pair| {
                pair[1].parent != Some(pair[0].id)
                    || pair[1].path.parent() != Some(pair[0].path.as_path())
            })
        {
            return Err(io::Error::other("invalid type scope evidence"));
        }
        let source = &chain[0].path;
        let browse = &chain.last().unwrap().path;
        let key = (source.clone(), browse.clone(), revision.0);
        // The caller supplies the complete current key set. Keep each existing
        // mark on its original baseline; only newly marked keys get this one.
        let mut scopes = self.scopes.clone();
        let mut existing = BTreeSet::new();
        for ((root, path, _), scope) in &mut scopes {
            if root == source && path == browse {
                if scope.unresolved {
                    return Err(io::Error::other("type scope is unresolved"));
                }
                scope.keys.retain(|item| keys.contains(item));
                existing.extend(scope.keys.iter().cloned());
            }
        }
        scopes.retain(|_, scope| !scope.keys.is_empty());
        let added: BTreeSet<_> = keys.difference(&existing).cloned().collect();
        if !added.is_empty() {
            if let Some(old) = scopes.get_mut(&key) {
                if old.revision != revision
                    || old.chain.len() != chain.len()
                    || !old
                        .chain
                        .iter()
                        .zip(chain)
                        .all(|(a, b)| same_identity(a, b))
                {
                    return Err(io::Error::other("type scope is unresolved"));
                }
                old.keys.extend(added);
            } else {
                scopes.insert(
                    key,
                    Scope {
                        chain: chain.to_vec(),
                        revision,
                        keys: added,
                        unresolved: chain.iter().any(|entry| !same_identity(entry, entry)),
                    },
                );
            }
        }
        if scopes.len() > MAX_TRACKED
            || scopes
                .values()
                .map(|scope| scope.chain.len())
                .sum::<usize>()
                > MAX_TRACKED
            || scopes.values().map(|scope| scope.keys.len()).sum::<usize>() > MAX_TRACKED
        {
            return Err(io::Error::other("too many type scopes or marks"));
        }
        self.scopes = scopes;
        Ok(())
    }

    /// Exact identities to register as replay interests at each scope's watermark.
    pub fn interests(&self, source: &Path) -> Vec<(Revision, Vec<Entry>)> {
        self.scopes
            .values()
            .filter(|scope| !scope.unresolved && scope.chain[0].path == source)
            .map(|scope| (scope.revision, scope.chain.clone()))
            .collect()
    }

    /// Apply one complete ordered commit with postimages from the pinned reducer.
    /// Missing, replaced, moved or unprovable identities permanently quarantine
    /// the scope, retaining the keys for the user to inspect or clear.
    pub fn advance(
        &mut self,
        source: &Path,
        from: Revision,
        to: Revision,
        changes: &[IdentityChange],
        postimages: &[Entry],
    ) -> io::Result<()> {
        self.apply(source, from, to, changes, postimages, false)
    }

    fn apply(
        &mut self,
        source: &Path,
        from: Revision,
        to: Revision,
        changes: &[IdentityChange],
        postimages: &[Entry],
        replayed: bool,
    ) -> io::Result<()> {
        let valid_batch = (from.0.checked_add(1) == Some(to.0) || (replayed && to >= from))
            && postimages.len() <= MAX_TRACKED
            && changes.len() <= MAX_TRACKED;
        let mut by_id = BTreeMap::<EntryId, &Entry>::new();
        let unique = postimages
            .iter()
            .all(|entry| by_id.insert(entry.id, entry).is_none());
        let mut changed_ids = BTreeSet::new();
        let unique_changes = changes.iter().all(|change| changed_ids.insert(change.id));
        let invalid_ids: BTreeSet<_> = changes
            .iter()
            .filter(|change| {
                change.disappeared || change.replaced || change.moved || change.unresolved
            })
            .map(|change| change.id)
            .collect();
        let bad_batch = !valid_batch || !unique || !unique_changes;
        let mut failed = bad_batch;
        for scope in self
            .scopes
            .values_mut()
            .filter(|scope| scope.chain[0].path == source && !scope.unresolved)
        {
            if replayed && scope.revision != from {
                continue;
            }
            if !bad_batch && scope.revision > from {
                continue;
            }
            let changed = scope
                .chain
                .iter()
                .any(|entry| invalid_ids.contains(&entry.id));
            let verified = scope.chain.iter().all(|old| {
                by_id
                    .get(&old.id)
                    .is_some_and(|new| same_identity(old, new))
            });
            if bad_batch || scope.revision != from || changed || !verified {
                scope.unresolved = true;
                failed = true;
            } else {
                scope.chain = scope
                    .chain
                    .iter()
                    .map(|old| (*by_id[&old.id]).clone())
                    .collect();
                scope.revision = to;
            }
        }
        if failed {
            Err(io::Error::other("type scope replay is unresolved"))
        } else {
            Ok(())
        }
    }

    /// Bind a replay to the feed's current offered baseline and all tracked
    /// scope ancestors. Use a dedicated feed, and do not acknowledge any
    /// transition before consuming it into this store.
    pub fn begin_replay(
        &self,
        feed: &PagedFeed,
        source: &Path,
        from: Revision,
    ) -> io::Result<TypeReplayFence> {
        let (interest, feed_fence) = feed
            .proof_interest()
            .ok_or_else(|| io::Error::other("type replay interest is unavailable"))?;
        let view = feed.view.borrow().clone();
        if interest.source != source
            || interest.displayed != from
            || interest.page.root != source
            || view.transition_revision.is_some()
            || !view.identity_changes.is_empty()
            || interest.entries.len() > MAX_TRACKED
            || (interest.unresolved_marks > 0 && !interest.unresolved_quarantined)
        {
            return Err(io::Error::other("type replay baseline is unavailable"));
        }
        let mut by_id = BTreeMap::new();
        if !interest
            .entries
            .iter()
            .all(|entry| by_id.insert(entry.id, entry).is_none())
        {
            return Err(io::Error::other("duplicate type replay interests"));
        }
        let matching: Vec<_> = self
            .scopes
            .values()
            .filter(|scope| {
                !scope.unresolved && scope.chain[0].path == source && scope.revision == from
            })
            .collect();
        if matching.is_empty()
            || matching.iter().any(|scope| {
                scope
                    .chain
                    .iter()
                    .any(|entry| by_id.get(&entry.id).copied() != Some(entry))
            })
        {
            return Err(io::Error::other(
                "type replay is missing marked scope identities",
            ));
        }
        Ok(TypeReplayFence {
            interest,
            feed_fence,
            transition_epoch: view.transition_epoch,
            connection_epoch: view.connection_epoch,
            proven: std::sync::Mutex::new(None),
        })
    }

    /// Apply a coalesced result only after ordered replay reaches `target`.
    /// A changed token, feed, or transition epoch quarantines the baseline;
    /// latest-only lookups never constitute a replay receipt.
    pub fn apply_replayed(
        &mut self,
        feed: &PagedFeed,
        receipt: &TypeReplayFence,
        target: Revision,
    ) -> io::Result<()> {
        let source = receipt.interest.source.clone();
        let from = receipt.interest.displayed;
        let view = feed.view.borrow().clone();
        let current = feed.proof_interest();
        let valid_interest = current.as_ref().is_some_and(|(interest, fence)| {
            *interest == receipt.interest && fence.same_instance(&receipt.feed_fence)
        });
        if !valid_interest
            || view.connection_epoch != receipt.connection_epoch
            || view.connection_epoch == u64::MAX
            || view.transition_epoch != receipt.transition_epoch
            || view.transition_revision.is_some()
            || !view.identity_changes.is_empty()
            || target < from
        {
            self.quarantine_baseline(&source, from);
            return Err(io::Error::other("type replay continuity is unresolved"));
        }
        if !view.connected
            || view.refreshing
            || view.problem.is_some()
            || view.observed != Some(target)
            || !feed.interest_ready(&view)
            || !view.frame.as_ref().is_some_and(|frame| {
                frame.page.watermark == target
                    && frame.request == receipt.interest.page
                    && frame.snapshot.root().path == source
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "type replay has not reached its target",
            ));
        }
        let postimages = if target == from {
            &receipt.interest.entries
        } else {
            &view
                .interest_evidence
                .as_ref()
                .filter(|(at, _)| *at == target)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "type replay postimages are not ready",
                    )
                })?
                .1
        };
        {
            let proven = receipt
                .proven
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if proven
                .as_ref()
                .is_some_and(|(revision, entries)| *revision != target || entries != postimages)
            {
                drop(proven);
                self.quarantine_baseline(&source, from);
                return Err(io::Error::other("type proof postimages changed"));
            }
        }
        self.apply(&source, from, target, &[], postimages, true)?;
        *receipt
            .proven
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some((target, postimages.clone()));
        Ok(())
    }

    fn quarantine_baseline(&mut self, source: &Path, revision: Revision) {
        for ((root, _, baseline), scope) in &mut self.scopes {
            if root == source && *baseline == revision.0 {
                scope.unresolved = true;
            }
        }
    }

    /// Explicitly quarantine all retained scopes when ordered history is lost.
    pub fn quarantine(&mut self, source: &Path) {
        for scope in self
            .scopes
            .values_mut()
            .filter(|scope| scope.chain[0].path == source)
        {
            scope.unresolved = true;
        }
    }

    pub fn unresolved_count(&self) -> usize {
        self.scopes
            .values()
            .filter(|scope| scope.unresolved)
            .map(|scope| scope.keys.len())
            .sum()
    }

    /// Preserve native keys and their original scope for display and unmarking.
    pub fn unresolved(&self) -> impl Iterator<Item = (&Path, &Path, Revision, &BTreeSet<TypeKey>)> {
        self.scopes
            .iter()
            .filter(|(_, scope)| scope.unresolved)
            .map(|((source, browse, _), scope)| {
                (
                    source.as_path(),
                    browse.as_path(),
                    scope.revision,
                    &scope.keys,
                )
            })
    }

    /// Return only scopes proven through the requested common watermark.
    pub fn verified(&self, target: Revision) -> io::Result<Vec<VerifiedTypeScope>> {
        if self
            .scopes
            .values()
            .any(|scope| scope.unresolved || scope.revision != target)
        {
            return Err(io::Error::other("type scope evidence is unresolved"));
        }
        Ok(self
            .scopes
            .values()
            .map(|scope| VerifiedTypeScope {
                source: scope.chain[0].clone(),
                browse: scope.chain.last().unwrap().clone(),
                revision: target,
                keys: scope.keys.clone(),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Bytes, Counts, Coverage, ObjectId};

    fn chain(root: &Path) -> Vec<Entry> {
        let source = Entry {
            id: EntryId(1),
            parent: None,
            path: root.to_owned(),
            kind: EntryKind::Directory,
            object: Some(ObjectId { volume: 1, file: 1 }),
            observed_bytes: ByteSizes {
                apparent: Bytes::Known(0),
                allocated: Bytes::Known(0),
            },
            subtree_bytes: ByteSizes {
                apparent: Bytes::Known(0),
                allocated: Bytes::Known(0),
            },
            descendants: Counts::default(),
            observed_at: None,
            modified_at: None,
            created_at: None,
            coverage: Coverage::Complete,
            stale: false,
        };
        let browse = Entry {
            id: EntryId(2),
            parent: Some(source.id),
            path: root.join("docs"),
            object: Some(ObjectId { volume: 1, file: 2 }),
            ..source.clone()
        };
        vec![source, browse]
    }

    fn replay_view(
        chain: &[Entry],
        revision: Revision,
        request: &crate::api::DirectoryRequest,
    ) -> crate::tui::paged_live::PagedView {
        use crate::{
            api::DirectoryPage,
            index::IndexedEntry,
            snapshot::{ByteAttribution, Snapshot, SnapshotTimes},
            tui::paged_live::PagedSnapshot,
        };
        use std::{sync::Arc, time::UNIX_EPOCH};
        let snapshot = Snapshot::new(
            chain[0].id,
            chain.to_vec(),
            SnapshotTimes {
                started_at: UNIX_EPOCH,
                finished_at: UNIX_EPOCH,
                reference_at: UNIX_EPOCH,
            },
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();
        let indexed = IndexedEntry {
            entry: chain[0].clone(),
            direct_coverage: chain[0].coverage,
            links: None,
            newest_file_mtime: None,
            earliest_file_birth: None,
        };
        crate::tui::paged_live::PagedView {
            connected: true,
            observed: Some(revision),
            frame: Some(Arc::new(PagedSnapshot {
                snapshot,
                page: DirectoryPage {
                    watermark: revision,
                    reference_at: UNIX_EPOCH,
                    directory: indexed,
                    children: Vec::new(),
                    next: None,
                    previous: None,
                },
                ancestors: Vec::new(),
                request: request.clone(),
                effective_request: request.clone(),
            })),
            ..crate::tui::paged_live::PagedView::default()
        }
    }

    #[test]
    fn same_scope_marks_keep_their_own_revision_and_gap_quarantines() {
        let temp = tempfile::tempdir().unwrap();
        let identities = chain(temp.path());
        let source = &identities[0].path;
        let browse = &identities[1].path;
        let first = TypeKey::NoExtension;
        let second = TypeKey::Extension("txt".into());
        let mut store = TypeScopeEvidence::default();
        store
            .set_keys(&identities, Revision(4), BTreeSet::from([first.clone()]))
            .unwrap();
        store
            .set_keys(
                &identities,
                Revision(5),
                BTreeSet::from([first.clone(), second.clone()]),
            )
            .unwrap();
        assert_eq!(
            store
                .interests(source)
                .iter()
                .map(|(at, _)| *at)
                .collect::<Vec<_>>(),
            vec![Revision(4), Revision(5)]
        );
        store
            .apply(source, Revision(4), Revision(6), &[], &identities, true)
            .unwrap();
        store
            .apply(source, Revision(5), Revision(6), &[], &identities, true)
            .unwrap();
        let scopes = store.verified(Revision(6)).unwrap();
        assert_eq!(scopes.len(), 2);
        assert_eq!(
            scopes
                .iter()
                .flat_map(|scope| scope.keys.iter().cloned())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([first.clone(), second.clone()])
        );
        store.quarantine(source);
        assert!(
            store
                .set_keys(&identities, Revision(7), BTreeSet::new())
                .is_err()
        );
        assert_eq!(store.unresolved_count(), 2);
        assert!(store.verified(Revision(6)).is_err());
        assert!(store.unmark(source, browse, &first));
        assert!(store.unmark(source, browse, &second));
        assert_eq!(store.unresolved_count(), 0);
    }

    #[test]
    fn ordered_scope_evidence_keeps_keys_and_rejects_replacement_and_gap() {
        let temp = tempfile::tempdir().unwrap();
        let original = chain(temp.path());
        let source = &original[0].path;
        let keys = BTreeSet::from([TypeKey::NoExtension]);
        let mut store = TypeScopeEvidence::default();
        store
            .set_keys(&original, Revision(7), keys.clone())
            .unwrap();
        assert_eq!(store.interests(source)[0].0, Revision(7));
        let mut updated = original.clone();
        updated[1].observed_bytes.apparent = Bytes::Known(42);
        store
            .advance(source, Revision(7), Revision(8), &[], &updated)
            .unwrap();
        let result = store.verified(Revision(8)).unwrap();
        assert_eq!(result[0].keys, keys);
        assert_eq!(result[0].browse.id, original[1].id);
        assert_eq!(result[0].browse.observed_bytes.apparent, Bytes::Known(42));
        let changed = IdentityChange {
            id: original[1].id,
            disappeared: true,
            replaced: true,
            moved: false,
            unresolved: false,
        };
        assert!(
            store
                .advance(source, Revision(8), Revision(9), &[changed], &original)
                .is_err()
        );
        assert_eq!(store.unresolved_count(), 1);
        assert!(store.set_keys(&original, Revision(9), keys).is_err());
        assert!(store.verified(Revision(9)).is_err());
        assert!(store.unmark(source, &original[1].path, &TypeKey::NoExtension));
        assert_eq!(store.unresolved_count(), 0);

        store
            .set_keys(
                &original,
                Revision(10),
                BTreeSet::from([TypeKey::NoExtension]),
            )
            .unwrap();
        assert!(
            store
                .advance(source, Revision(10), Revision(12), &[], &original)
                .is_err()
        );
        assert_eq!(store.unresolved_count(), 1);
    }

    #[test]
    fn distinct_sources_need_common_watermark_and_missing_postimage_quarantines() {
        let temp = tempfile::tempdir().unwrap();
        let a = chain(&temp.path().join("a"));
        let b = chain(&temp.path().join("b"));
        let mut store = TypeScopeEvidence::default();
        for chain in [&a, &b] {
            store
                .set_keys(chain, Revision(4), BTreeSet::from([TypeKey::NoExtension]))
                .unwrap();
        }
        store
            .advance(&a[0].path, Revision(4), Revision(5), &[], &a)
            .unwrap();
        assert!(store.verified(Revision(5)).is_err());
        store
            .advance(&b[0].path, Revision(4), Revision(5), &[], &b)
            .unwrap();
        assert_eq!(store.verified(Revision(5)).unwrap().len(), 2);
        assert!(
            store
                .advance(&a[0].path, Revision(5), Revision(6), &[], &a[..1])
                .is_err()
        );
        assert_eq!(store.unresolved_count(), 1);
        assert!(store.verified(Revision(6)).is_err());
    }

    #[test]
    fn recreated_ancestor_and_explicit_partial_unmark_remain_quarantined() {
        let temp = tempfile::tempdir().unwrap();
        let original = chain(temp.path());
        let native_key = TypeKey::Extension("é".into());
        let mut store = TypeScopeEvidence::default();
        store
            .set_keys(
                &original,
                Revision(1),
                BTreeSet::from([TypeKey::NoExtension, native_key.clone()]),
            )
            .unwrap();
        let mut replaced = original.clone();
        replaced[1].created_at = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1));
        assert!(
            store
                .advance(&original[0].path, Revision(1), Revision(2), &[], &replaced)
                .is_err()
        );
        assert_eq!(store.unresolved_count(), 2);
        assert!(store.unmark(&original[0].path, &original[1].path, &TypeKey::NoExtension));
        assert_eq!(store.unresolved_count(), 1);
        assert!(store.verified(Revision(2)).is_err());
        assert!(store.unmark(&original[0].path, &original[1].path, &native_key));
        assert_eq!(store.unresolved_count(), 0);
    }

    #[test]
    fn missing_mark_time_identity_preserves_keys_as_unresolved() {
        let temp = tempfile::tempdir().unwrap();
        for missing in [0, 1] {
            let mut identities = chain(temp.path());
            identities[missing].object = None;
            let mut store = TypeScopeEvidence::default();
            store
                .set_keys(
                    &identities,
                    Revision(1),
                    BTreeSet::from([TypeKey::NoExtension]),
                )
                .unwrap();
            assert_eq!(store.unresolved_count(), 1);
            assert_eq!(
                store.unresolved().next().unwrap().3,
                &BTreeSet::from([TypeKey::NoExtension])
            );
            assert!(store.interests(&identities[0].path).is_empty());
            assert!(store.verified(Revision(1)).is_err());
            assert!(store.unmark(
                &identities[0].path,
                &identities[1].path,
                &TypeKey::NoExtension
            ));
            assert_eq!(store.unresolved_count(), 0);
        }
    }

    #[test]
    fn scopes_captured_at_different_revisions_replay_without_losing_newer_marks() {
        let temp = tempfile::tempdir().unwrap();
        let identities = chain(temp.path());
        let keys = BTreeSet::from([TypeKey::NoExtension]);
        let mut store = TypeScopeEvidence::default();
        store
            .set_keys(&identities[..1], Revision(4), keys.clone())
            .unwrap();
        store.set_keys(&identities, Revision(5), keys).unwrap();
        store
            .advance(
                &identities[0].path,
                Revision(4),
                Revision(5),
                &[],
                &identities,
            )
            .unwrap();
        assert_eq!(store.verified(Revision(5)).unwrap().len(), 2);
        store
            .advance(
                &identities[0].path,
                Revision(5),
                Revision(6),
                &[],
                &identities,
            )
            .unwrap();
        assert_eq!(store.verified(Revision(6)).unwrap().len(), 2);
    }

    #[test]
    fn feed_receipt_accepts_coalesced_replay_and_rejects_acknowledged_transitions() {
        let temp = tempfile::tempdir().unwrap();
        let identities = chain(temp.path());
        let request = crate::api::DirectoryRequest {
            root: identities[0].path.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let (feed, _, updates) = PagedFeed::fixture(request.clone());
        assert!(feed.update_interest(
            request.root.clone(),
            Revision(1),
            request.clone(),
            identities.clone(),
            0,
            true
        ));
        let mut initial = replay_view(&identities, Revision(1), &request);
        initial.interest_ready = feed.interest_token();
        updates.send_replace(initial.clone());
        let mut store = TypeScopeEvidence::default();
        store
            .set_keys(
                &identities,
                Revision(1),
                BTreeSet::from([TypeKey::NoExtension]),
            )
            .unwrap();
        let receipt = store
            .begin_replay(&feed, &request.root, Revision(1))
            .unwrap();
        assert_eq!(
            store
                .apply_replayed(&feed, &receipt, Revision(4))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(store.unresolved_count(), 0);
        let mut latest = replay_view(&identities, Revision(4), &request);
        latest.interest_ready = feed.interest_token();
        latest.interest_evidence = Some((Revision(4), identities.clone()));
        updates.send_replace(latest.clone());
        // A connected view observed by the caller is not proof if the feed
        // disconnects before the receipt reads its own snapshot.
        let stale_connected_view = feed.view.borrow().clone();
        assert!(stale_connected_view.connected);
        let mut disconnected = latest.clone();
        disconnected.connected = false;
        updates.send_replace(disconnected);
        assert_eq!(
            store
                .apply_replayed(&feed, &receipt, Revision(4))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        updates.send_replace(latest.clone());
        store.apply_replayed(&feed, &receipt, Revision(4)).unwrap();
        let monitor = receipt.monitor(&feed, Revision(4)).unwrap();
        assert!(monitor.valid());
        let mut changed_postimage = latest.clone();
        changed_postimage.interest_evidence.as_mut().unwrap().1[0].stale = true;
        updates.send_replace(changed_postimage);
        assert!(!monitor.valid());
        updates.send_replace(latest.clone());
        assert!(monitor.valid());
        let mut disconnected = latest.clone();
        disconnected.connected = false;
        updates.send_replace(disconnected);
        assert!(!monitor.valid());
        updates.send_replace(latest.clone());
        assert!(monitor.valid());
        // A disconnect and reconnect may be coalesced into one watch update.
        // The epoch must make the old proof permanently invalid.
        let mut reconnected = latest.clone();
        reconnected.connection_epoch += 1;
        updates.send_replace(reconnected);
        assert!(!monitor.valid());
        assert!(store.apply_replayed(&feed, &receipt, Revision(4)).is_err());
        updates.send_replace(latest.clone());
        assert_eq!(store.unresolved_count(), 1);
        assert!(store.verified(Revision(4)).is_err());

        let mut store = TypeScopeEvidence::default();
        store
            .set_keys(
                &identities,
                Revision(1),
                BTreeSet::from([TypeKey::NoExtension]),
            )
            .unwrap();
        updates.send_replace(initial.clone());
        let receipt = store
            .begin_replay(&feed, &request.root, Revision(1))
            .unwrap();
        // Even if another caller already acknowledged and cleared the change,
        // the epoch reveals that identity continuity was interrupted.
        latest.transition_epoch = 1;
        updates.send_replace(latest);
        assert!(store.apply_replayed(&feed, &receipt, Revision(4)).is_err());
        assert_eq!(store.unresolved_count(), 1);
    }

    #[test]
    fn feed_receipt_rejects_missing_interest_and_different_feed() {
        let temp = tempfile::tempdir().unwrap();
        let identities = chain(temp.path());
        let request = crate::api::DirectoryRequest {
            root: identities[0].path.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let (feed, _, updates) = PagedFeed::fixture(request.clone());
        assert!(feed.update_interest(
            request.root.clone(),
            Revision(1),
            request.clone(),
            identities[..1].to_vec(),
            0,
            true
        ));
        let mut initial = replay_view(&identities, Revision(1), &request);
        initial.interest_ready = feed.interest_token();
        updates.send_replace(initial.clone());
        let mut store = TypeScopeEvidence::default();
        store
            .set_keys(
                &identities,
                Revision(1),
                BTreeSet::from([TypeKey::NoExtension]),
            )
            .unwrap();
        assert!(
            store
                .begin_replay(&feed, &request.root, Revision(1))
                .is_err()
        );
        assert!(feed.update_interest(
            request.root.clone(),
            Revision(1),
            request.clone(),
            identities.clone(),
            0,
            true
        ));
        initial.interest_ready = feed.interest_token();
        updates.send_replace(initial.clone());
        let receipt = store
            .begin_replay(&feed, &request.root, Revision(1))
            .unwrap();
        let (other, _, other_updates) = PagedFeed::fixture(request.clone());
        assert!(other.update_interest(
            request.root.clone(),
            Revision(1),
            request.clone(),
            identities.clone(),
            0,
            true
        ));
        let mut latest = replay_view(&identities, Revision(2), &request);
        latest.interest_ready = other.interest_token();
        latest.interest_evidence = Some((Revision(2), identities));
        other_updates.send_replace(latest);
        assert!(store.apply_replayed(&other, &receipt, Revision(2)).is_err());
        assert_eq!(store.unresolved_count(), 1);
    }

    #[test]
    fn separate_replay_baselines_for_one_source_do_not_quarantine_each_other() {
        let temp = tempfile::tempdir().unwrap();
        let identities = chain(temp.path());
        let request = crate::api::DirectoryRequest {
            root: identities[0].path.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let (feed, _, updates) = PagedFeed::fixture(request.clone());
        let mut store = TypeScopeEvidence::default();
        let keys = BTreeSet::from([TypeKey::NoExtension]);
        store
            .set_keys(&identities[..1], Revision(1), keys.clone())
            .unwrap();
        store.set_keys(&identities, Revision(2), keys).unwrap();
        assert!(feed.update_interest(
            request.root.clone(),
            Revision(2),
            request.clone(),
            identities.clone(),
            0,
            true
        ));
        let mut initial = replay_view(&identities, Revision(2), &request);
        initial.interest_ready = feed.interest_token();
        updates.send_replace(initial);
        let receipt = store
            .begin_replay(&feed, &request.root, Revision(2))
            .unwrap();
        let mut latest = replay_view(&identities, Revision(4), &request);
        latest.interest_ready = feed.interest_token();
        latest.interest_evidence = Some((Revision(4), identities.clone()));
        updates.send_replace(latest.clone());
        store.apply_replayed(&feed, &receipt, Revision(4)).unwrap();
        assert_eq!(store.unresolved_count(), 0);
        assert!(store.verified(Revision(4)).is_err());
        assert!(feed.update_interest(
            request.root.clone(),
            Revision(1),
            request.clone(),
            identities[..1].to_vec(),
            0,
            true
        ));
        let mut initial = replay_view(&identities, Revision(1), &request);
        initial.interest_ready = feed.interest_token();
        updates.send_replace(initial);
        let receipt = store
            .begin_replay(&feed, &request.root, Revision(1))
            .unwrap();
        latest.interest_ready = feed.interest_token();
        latest.interest_evidence = Some((Revision(4), identities[..1].to_vec()));
        updates.send_replace(latest);
        store.apply_replayed(&feed, &receipt, Revision(4)).unwrap();
        assert_eq!(store.verified(Revision(4)).unwrap().len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proven_scope_captures_ranked_members_at_pinned_revision() {
        use crate::api::{Api, Client, ListenerConfig, Refresh, RefreshReply};
        use crate::index::Index;
        use std::{fs, ops::ControlFlow, sync::Arc};
        struct Fresh(PathBuf);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("docs")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let target = root.join("docs").join("sample.txt");
        fs::write(&target, b"selected").unwrap();
        fs::write(root.join("docs").join("other.rs"), b"other").unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let revision = index.commit(&[scan]).unwrap().unwrap().revision;
        let read = index.read().unwrap();
        let source = read.by_path(&root, &root).unwrap().unwrap().entry;
        let browse = read
            .by_path(&root, &root.join("docs"))
            .unwrap()
            .unwrap()
            .entry;
        drop(read);
        let api = Api::new(index.clone(), Arc::new(Fresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api)
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let server =
            tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let mut store = TypeScopeEvidence::default();
        store
            .set_keys(
                &[source, browse],
                revision,
                BTreeSet::from([TypeKey::Extension("txt".into())]),
            )
            .unwrap();
        let scope = store.verified(revision).unwrap().pop().unwrap();
        let (_stop, cancelled) = tokio::sync::watch::channel(false);
        let captured = scope
            .capture(&client, temp.path().to_owned(), cancelled)
            .await
            .unwrap();
        assert_eq!(captured.marks.watermark(), revision);
        let marks = captured.marks.page(0, 128).unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].path, target);
        assert!(
            captured
                .marks
                .reasons(&target)
                .unwrap()
                .iter()
                .any(|reason| reason.contains("Marked file type"))
        );
        fs::write(root.join("docs").join("new.txt"), b"new").unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap().unwrap();
        let (_stop, cancelled) = tokio::sync::watch::channel(false);
        assert!(
            scope
                .capture(&client, temp.path().to_owned(), cancelled)
                .await
                .is_err(),
            "a stale proof must not capture latest membership"
        );
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn feed_receipt_replays_real_commits_before_scope_capture() {
        use crate::api::{Api, Client, DirectoryRequest, ListenerConfig, Refresh, RefreshReply};
        use crate::index::Index;
        use std::{fs, ops::ControlFlow, sync::Arc, time::Duration};
        struct Fresh(PathBuf);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("docs")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        fs::write(root.join("docs").join("sample.txt"), b"one").unwrap();
        fs::write(root.join("docs").join("sample.bin"), b"two").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let initial = db.commit(&[scan]).unwrap().unwrap().revision;
        let read = db.read().unwrap();
        let source = read.by_path(&root, &root).unwrap().unwrap().entry;
        let browse = read
            .by_path(&root, &root.join("docs"))
            .unwrap()
            .unwrap()
            .entry;
        drop(read);
        let api = Api::new(db.clone(), Arc::new(Fresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let server =
            tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let mut feed =
            PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let view = feed.view.borrow_and_update().clone();
                if let Some(frame) = view.frame {
                    break frame;
                }
                feed.view.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(first.page.watermark, initial);
        let identities = vec![source, browse];
        let mut store = TypeScopeEvidence::default();
        store
            .set_keys(
                &identities,
                initial,
                BTreeSet::from([TypeKey::Extension("txt".into())]),
            )
            .unwrap();
        assert!(feed.update_interest(
            root.clone(),
            initial,
            first.request.clone(),
            identities.clone(),
            0,
            true
        ));
        let receipt = store.begin_replay(&feed, &root, initial).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                feed.poll_stage();
                let view = feed.view.borrow_and_update().clone();
                if feed.interest_ready(&view) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        fs::write(root.join("unrelated.bin"), b"two").unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let commit = db.commit(&[scan]).unwrap().unwrap();
        let target = commit.revision;
        api.publish(&[commit]).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                feed.poll_stage();
                let view = feed.view.borrow_and_update().clone();
                if view.observed == Some(target)
                    && view
                        .frame
                        .as_ref()
                        .is_some_and(|frame| frame.page.watermark == target)
                    && feed.interest_ready(&view)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        // A later mark in the same scope retains a second baseline. Keep
        // both feeds alive and replay each through another real commit.
        let read = db.read().unwrap();
        let later = vec![
            read.by_path(&root, &root).unwrap().unwrap().entry,
            read.by_path(&root, &root.join("docs"))
                .unwrap()
                .unwrap()
                .entry,
        ];
        drop(read);
        store
            .set_keys(
                &later,
                target,
                BTreeSet::from([
                    TypeKey::Extension("txt".into()),
                    TypeKey::Extension("bin".into()),
                ]),
            )
            .unwrap();
        let mut second = PagedFeed::start(
            client.clone(),
            first.request.clone(),
            Duration::from_millis(16),
        )
        .unwrap();
        let second_frame = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let view = second.view.borrow_and_update().clone();
                if let Some(frame) = view.frame {
                    break frame;
                }
                second.view.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(second_frame.page.watermark, target);
        assert!(second.update_interest(
            root.clone(),
            target,
            second_frame.request.clone(),
            later.clone(),
            0,
            true
        ));
        let second_receipt = store.begin_replay(&second, &root, target).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                second.poll_stage();
                if second.interest_ready(&second.view.borrow().clone()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        fs::write(root.join("another.bin"), b"three").unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let commit = db.commit(&[scan]).unwrap().unwrap();
        let final_revision = commit.revision;
        api.publish(&[commit]).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                feed.poll_stage();
                second.poll_stage();
                let a = feed.view.borrow().clone();
                let b = second.view.borrow().clone();
                let ready = |v: &crate::tui::paged_live::PagedView| {
                    v.observed == Some(final_revision)
                        && v.frame
                            .as_ref()
                            .is_some_and(|f| f.page.watermark == final_revision)
                };
                if ready(&a) && ready(&b) && feed.interest_ready(&a) && second.interest_ready(&b) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        store
            .apply_replayed(&feed, &receipt, final_revision)
            .unwrap();
        store
            .apply_replayed(&second, &second_receipt, final_revision)
            .unwrap();
        let scopes = store.verified(final_revision).unwrap();
        assert_eq!(scopes.len(), 2);
        let bin_scope = scopes
            .iter()
            .find(|scope| scope.keys.contains(&TypeKey::Extension("bin".into())))
            .unwrap();
        let (_cancel_bin, receiver_bin) = tokio::sync::watch::channel(false);
        let bin = bin_scope
            .capture(&client, temp.path().to_owned(), receiver_bin)
            .await
            .unwrap();
        assert_eq!(
            bin.marks.page(0, 128).unwrap()[0].path,
            root.join("docs").join("sample.bin")
        );
        let scope = scopes
            .into_iter()
            .find(|scope| scope.keys.contains(&TypeKey::Extension("txt".into())))
            .unwrap();
        let target = final_revision;
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let result = scope
            .capture(&client, temp.path().to_owned(), receiver)
            .await
            .unwrap();
        assert_eq!(result.marks.watermark(), target);
        assert_eq!(
            result.marks.page(0, 128).unwrap()[0].path,
            root.join("docs").join("sample.txt")
        );
        drop(feed);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_ranked_capture_closes_session_and_surfaces_close_failure() {
        use axum::{Json, Router, http::StatusCode, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        for fail_close in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let source = chain(temp.path()).remove(0);
            let started = Arc::new(tokio::sync::Notify::new());
            let closes = Arc::new(AtomicUsize::new(0));
            let routes = Router::new()
                .route(
                    "/v1/type-session/start",
                    post(|| async {
                        Json(crate::api::TypeSession {
                            session: "fixture".into(),
                            watermark: Revision(1),
                        })
                    }),
                )
                .route(
                    "/v1/type-session/build",
                    post({
                        let started = started.clone();
                        move || {
                            let started = started.clone();
                            async move {
                                started.notify_one();
                                std::future::pending::<Json<()>>().await
                            }
                        }
                    }),
                )
                .route(
                    "/v1/type-session/close",
                    post({
                        let closes = closes.clone();
                        move || {
                            let closes = closes.clone();
                            async move {
                                closes.fetch_add(1, Ordering::SeqCst);
                                if fail_close {
                                    (
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        Json(crate::api::TypeClosed {
                                            watermark: Revision(1),
                                            closed: false,
                                        }),
                                    )
                                } else {
                                    (
                                        StatusCode::OK,
                                        Json(crate::api::TypeClosed {
                                            watermark: Revision(1),
                                            closed: true,
                                        }),
                                    )
                                }
                            }
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
            let client = crate::api::Client::new(&format!("http://{address}"), None, None).unwrap();
            let (cancel, receiver) = tokio::sync::watch::channel(false);
            let scope = VerifiedTypeScope {
                source: source.clone(),
                browse: source,
                revision: Revision(1),
                keys: BTreeSet::from([TypeKey::NoExtension]),
            };
            let directory = temp.path().to_owned();
            let task =
                tokio::spawn(async move { scope.capture(&client, directory, receiver).await });
            tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
                .await
                .unwrap();
            cancel.send(true).unwrap();
            let error = tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .err()
                .unwrap();
            assert!(error.contains("cancelled"), "{error}");
            assert_eq!(error.contains("close failed"), fail_close, "{error}");
            assert_eq!(closes.load(Ordering::SeqCst), 1);
            server.abort();
        }
    }
}
