//! Identity-backed recovery of a deleted or replaced indexed map directory.
use crate::snapshot::{Entry, EntryId, EntryKind, Snapshot};
use crate::tui::paged_projection::{IdentityChange, MAX_TRACKED};
use std::collections::{BTreeMap, HashSet};

/// Capture every ancestor while the displayed snapshot is still current.
pub(super) fn ancestry(snapshot: &Snapshot, directory: EntryId) -> Option<Vec<Entry>> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut current = Some(directory);
    while let Some(id) = current {
        if !seen.insert(id) || result.len() >= MAX_TRACKED {
            return None;
        }
        let entry = snapshot.entry(id)?;
        if entry.kind != EntryKind::Directory || entry.object.is_none() || entry.stale {
            return None;
        }
        result.push(entry.clone());
        current = entry.parent;
    }
    (result.last()?.id == snapshot.root().id).then_some(result)
}

pub(super) fn affected(
    snapshot: &Snapshot,
    directory: EntryId,
    changes: &[IdentityChange],
) -> bool {
    let mut current = Some(directory);
    let mut seen = HashSet::new();
    while let Some(id) = current {
        if !seen.insert(id) || seen.len() > MAX_TRACKED {
            return true;
        }
        if changes.iter().any(|change| {
            change.id == id
                && (change.disappeared || change.replaced || change.moved || change.unresolved)
        }) {
            return true;
        }
        let Some(entry) = snapshot.entry(id) else {
            return true;
        };
        current = entry.parent;
    }
    false
}

/// Pick the closest ancestor only when its whole chain has ordered postimages
/// and none of those identities was invalidated since the displayed revision.
pub(super) fn nearest_survivor(
    chain: &[Entry],
    postimages: &[Entry],
    changes: &[IdentityChange],
    invalidated: &HashSet<EntryId>,
) -> Option<Entry> {
    let by_id: BTreeMap<_, _> = postimages.iter().map(|entry| (entry.id, entry)).collect();
    if by_id.len() != postimages.len() {
        return None;
    }
    let invalid = |id| {
        invalidated.contains(&id)
            || changes.iter().any(|change| {
                change.id == id
                    && (change.disappeared || change.replaced || change.moved || change.unresolved)
            })
    };
    let same = |old: &Entry, new: &Entry| {
        !old.stale
            && !new.stale
            && old.id == new.id
            && old.path == new.path
            && old.kind == EntryKind::Directory
            && new.kind == EntryKind::Directory
            && old.object.is_some()
            && old.object == new.object
            && old
                .created_at
                .zip(new.created_at)
                .is_none_or(|(a, b)| a == b)
    };
    for (index, candidate) in chain.iter().enumerate() {
        if chain[index..]
            .iter()
            .all(|old| !invalid(old.id) && by_id.get(&old.id).is_some_and(|new| same(old, new)))
        {
            return Some(candidate.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Bytes, Counts, Coverage, ObjectId};
    fn entry(id: u64, parent: Option<u64>, path: &str) -> Entry {
        Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path: path.into(),
            kind: EntryKind::Directory,
            object: Some(ObjectId {
                volume: 1,
                file: id.into(),
            }),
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
        }
    }
    fn changed(id: u64) -> IdentityChange {
        IdentityChange {
            id: EntryId(id),
            disappeared: true,
            replaced: false,
            moved: false,
            unresolved: false,
        }
    }
    #[test]
    fn objectless_intermediate_ancestor_is_not_valid_evidence() {
        use crate::snapshot::{ByteAttribution, SnapshotTimes};
        use std::time::UNIX_EPOCH;
        let root = entry(1, None, "root");
        let mut middle = entry(2, Some(1), "root/a");
        middle.object = None;
        let leaf = entry(3, Some(2), "root/a/b");
        let snapshot = Snapshot::new(
            EntryId(1),
            vec![root, middle, leaf],
            SnapshotTimes {
                started_at: UNIX_EPOCH,
                finished_at: UNIX_EPOCH,
                reference_at: UNIX_EPOCH,
            },
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();
        assert!(ancestry(&snapshot, EntryId(3)).is_none());
    }

    #[test]
    fn nearest_verified_ancestor_skips_deleted_and_replaced_chain() {
        let chain = vec![
            entry(3, Some(2), "root/a/b"),
            entry(2, Some(1), "root/a"),
            entry(1, None, "root"),
        ];
        let evidence = vec![chain[1].clone(), chain[2].clone()];
        assert_eq!(
            nearest_survivor(&chain, &evidence, &[changed(3)], &HashSet::new())
                .unwrap()
                .id,
            EntryId(2)
        );
        assert_eq!(
            nearest_survivor(
                &chain,
                &evidence,
                &[changed(2), changed(3)],
                &HashSet::new()
            )
            .unwrap()
            .id,
            EntryId(1)
        );
        assert!(nearest_survivor(&chain, &evidence, &[changed(1)], &HashSet::new()).is_none());
    }
    #[test]
    fn same_path_replacement_or_unknown_evidence_never_reauthorizes() {
        let chain = vec![entry(2, Some(1), "root/a"), entry(1, None, "root")];
        let mut replacement = chain[0].clone();
        replacement.object.as_mut().unwrap().file = 99;
        assert_eq!(
            nearest_survivor(
                &chain,
                &[replacement, chain[1].clone()],
                &[],
                &HashSet::new()
            )
            .unwrap()
            .id,
            EntryId(1)
        );
        let mut unknown = chain[1].clone();
        unknown.object = None;
        assert!(
            nearest_survivor(&chain, &[chain[0].clone(), unknown], &[], &HashSet::new()).is_none()
        );
        assert_eq!(
            nearest_survivor(&chain, &chain, &[], &HashSet::from([EntryId(2)]))
                .unwrap()
                .id,
            EntryId(1)
        );
    }
}
