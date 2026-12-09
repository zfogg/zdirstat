//! Identity checks for refreshing an indexed map from a partial directory page.
//!
//! Keep the displayed frame while a decision is pending. A page's absence of an
//! entry does not establish deletion. Index evidence must use the same revision
//! as the candidate page.

use crate::{
    index::Revision,
    map::TileId,
    snapshot::{Entry, EntryId, EntryKind, ObjectId, Snapshot},
    tui::MapState,
};
use std::path::PathBuf;

#[derive(Debug, Clone)]
struct Identity {
    id: EntryId,
    path: PathBuf,
    kind: EntryKind,
    object: Option<ObjectId>,
}

impl Identity {
    fn from_entry(entry: &Entry) -> Self {
        Self {
            id: entry.id,
            path: entry.path.clone(),
            kind: entry.kind,
            object: entry.object,
        }
    }

    fn matches(&self, entry: &Entry) -> bool {
        self.id == entry.id
            && self.path == entry.path
            && self.kind == entry.kind
            && (self.object.is_none() || self.object == entry.object)
    }
}

/// An immutable description of the view that was displayed before a refresh.
pub struct PagedRefresh {
    revision: Revision,
    scan_root: Identity,
    directory: Identity,
    browse_root: Identity,
    selection: Option<Identity>,
    group_members: Vec<Identity>,
}

/// Evidence from an indexed lookup performed at the candidate page's revision.
pub enum SelectionEvidence<'a> {
    Unchecked,
    Missing {
        revision: Revision,
    },
    Found {
        revision: Revision,
        entry: &'a Entry,
    },
}

/// What the host can safely do with a candidate page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshDecision {
    /// The page and selection validate and the saved view can be preserved.
    Apply,
    /// The selected item still needs a pinned lookup or a page containing it.
    Seek {
        directory: EntryId,
        selection: EntryId,
    },
    /// Pinned evidence confirms that the selection disappeared or changed.
    ApplyWithoutSelection,
    /// A root or open group is missing or changed. Retain the displayed frame.
    Unavailable,
    /// The candidate or lookup belongs to another revision.
    Stale,
}

impl PagedRefresh {
    /// Capture identities before accepting a candidate page for this revision.
    pub fn capture(state: &MapState, snapshot: &Snapshot, revision: Revision) -> Option<Self> {
        let identity = |id| snapshot.entry(id).map(Identity::from_entry);
        let selection = match state.selection() {
            Some(TileId::Entry(id)) => Some(identity(id)?),
            Some(TileId::Group(group)) => Some(identity(group.anchor)?),
            None => None,
        };
        let group_members = state
            .group()
            .map(|(_, members)| members.iter().map(|id| identity(*id)).collect())
            .unwrap_or_else(|| Some(Vec::new()))?;
        Some(Self {
            revision,
            scan_root: Identity::from_entry(snapshot.root()),
            directory: identity(state.root())?,
            browse_root: identity(state.browse_root())?,
            selection,
            group_members,
        })
    }

    /// Check a candidate and optional pinned lookup without changing the view.
    pub fn decide(
        &self,
        candidate: &Snapshot,
        revision: Revision,
        evidence: SelectionEvidence<'_>,
    ) -> RefreshDecision {
        if revision != self.revision {
            return RefreshDecision::Stale;
        }
        if candidate.root().id != self.scan_root.id
            || !self.scan_root.matches(candidate.root())
            || [&self.directory, &self.browse_root]
                .into_iter()
                .any(|identity| {
                    !candidate
                        .entry(identity.id)
                        .is_some_and(|entry| identity.matches(entry))
                })
            || self.group_members.iter().any(|identity| {
                !candidate
                    .entry(identity.id)
                    .is_some_and(|entry| identity.matches(entry))
            })
        {
            return RefreshDecision::Unavailable;
        }
        let Some(selected) = &self.selection else {
            return RefreshDecision::Apply;
        };
        let seek = || RefreshDecision::Seek {
            directory: self.directory.id,
            selection: selected.id,
        };
        let belongs = |entry: &Entry| {
            entry.id == self.directory.id || entry.parent == Some(self.directory.id)
        };
        match evidence {
            SelectionEvidence::Missing { revision: seen }
            | SelectionEvidence::Found { revision: seen, .. }
                if seen != self.revision =>
            {
                return RefreshDecision::Stale;
            }
            SelectionEvidence::Missing { .. } => {
                return if candidate.entry(selected.id).is_none() {
                    RefreshDecision::ApplyWithoutSelection
                } else {
                    RefreshDecision::Unavailable
                };
            }
            SelectionEvidence::Found { entry, .. } if entry.id != selected.id => {
                return RefreshDecision::Unavailable;
            }
            SelectionEvidence::Found { entry, .. }
                if !selected.matches(entry) || !belongs(entry) =>
            {
                return if candidate.entry(selected.id).is_none_or(|candidate_entry| {
                    !selected.matches(candidate_entry) || !belongs(candidate_entry)
                }) {
                    RefreshDecision::ApplyWithoutSelection
                } else {
                    RefreshDecision::Unavailable
                };
            }
            _ => {}
        }
        match candidate.entry(selected.id) {
            Some(entry) if selected.matches(entry) && belongs(entry) => RefreshDecision::Apply,
            Some(_) => RefreshDecision::ApplyWithoutSelection,
            None => seek(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ByteAttribution, ByteSizes, Bytes, Counts, Coverage, SnapshotTimes};
    use std::time::UNIX_EPOCH;

    fn entry(id: u64, parent: Option<u64>, path: &str, kind: EntryKind) -> Entry {
        let sizes = ByteSizes {
            apparent: Bytes::Known(1),
            allocated: Bytes::Known(1),
        };
        Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path: path.into(),
            kind,
            object: Some(ObjectId {
                volume: 1,
                file: u128::from(id),
            }),
            observed_bytes: sizes,
            subtree_bytes: sizes,
            descendants: Counts::default(),
            observed_at: None,
            modified_at: None,
            created_at: None,
            coverage: Coverage::Complete,
            stale: false,
        }
    }

    fn page(children: impl IntoIterator<Item = Entry>) -> Snapshot {
        let root = entry(1, None, "root", EntryKind::Directory);
        Snapshot::new(
            root.id,
            std::iter::once(root).chain(children),
            SnapshotTimes {
                started_at: UNIX_EPOCH,
                finished_at: UNIX_EPOCH,
                reference_at: UNIX_EPOCH,
            },
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap()
    }

    #[test]
    fn displacement_requires_seek_and_only_matching_pinned_page_applies() {
        let children: Vec<_> = (0..300)
            .map(|n| entry(n + 2, Some(1), &format!("root/file{n}"), EntryKind::File))
            .collect();
        let selected = children[10].clone();
        let old = page(children[..256].iter().cloned());
        let displaced = page(children[44..].iter().cloned());
        let selected_page = page(children[..256].iter().cloned());
        let mut state = MapState::new(&old);
        state.select(TileId::Entry(selected.id));
        state.viewport_mut().zoom(true, (0.5, 0.5));
        let viewport = state.viewport();
        let refresh = PagedRefresh::capture(&state, &old, Revision(8)).unwrap();
        let seek = RefreshDecision::Seek {
            directory: EntryId(1),
            selection: selected.id,
        };
        assert_eq!(
            refresh.decide(&displaced, Revision(8), SelectionEvidence::Unchecked),
            seek
        );
        assert_eq!(
            refresh.decide(
                &displaced,
                Revision(8),
                SelectionEvidence::Found {
                    revision: Revision(8),
                    entry: &selected
                }
            ),
            seek
        );
        assert_eq!(
            refresh.decide(
                &selected_page,
                Revision(8),
                SelectionEvidence::Found {
                    revision: Revision(8),
                    entry: &selected
                }
            ),
            RefreshDecision::Apply
        );
        assert_eq!(state.selection(), Some(TileId::Entry(selected.id)));
        assert_eq!(state.viewport(), viewport);
        assert_eq!(state.root(), EntryId(1));
    }

    #[test]
    fn deletion_replacement_and_stale_evidence_are_distinguished() {
        let selected = entry(2, Some(1), "root/file", EntryKind::File);
        let old = page([selected.clone()]);
        let missing = page([]);
        let mut state = MapState::new(&old);
        state.select(TileId::Entry(selected.id));
        let refresh = PagedRefresh::capture(&state, &old, Revision(4)).unwrap();
        assert_eq!(
            refresh.decide(&missing, Revision(5), SelectionEvidence::Unchecked),
            RefreshDecision::Stale
        );
        assert_eq!(
            refresh.decide(
                &missing,
                Revision(4),
                SelectionEvidence::Missing {
                    revision: Revision(3)
                }
            ),
            RefreshDecision::Stale
        );
        assert_eq!(
            refresh.decide(
                &missing,
                Revision(4),
                SelectionEvidence::Missing {
                    revision: Revision(4)
                }
            ),
            RefreshDecision::ApplyWithoutSelection
        );
        let mut replacement = selected.clone();
        replacement.object = Some(ObjectId {
            volume: 1,
            file: 999,
        });
        assert_eq!(
            refresh.decide(
                &missing,
                Revision(4),
                SelectionEvidence::Found {
                    revision: Revision(4),
                    entry: &replacement
                }
            ),
            RefreshDecision::ApplyWithoutSelection
        );
        assert_eq!(
            refresh.decide(
                &old,
                Revision(4),
                SelectionEvidence::Found {
                    revision: Revision(4),
                    entry: &replacement
                }
            ),
            RefreshDecision::Unavailable
        );
        let mut moved = selected.clone();
        moved.parent = Some(EntryId(9));
        assert_eq!(
            refresh.decide(
                &missing,
                Revision(4),
                SelectionEvidence::Found {
                    revision: Revision(4),
                    entry: &moved,
                }
            ),
            RefreshDecision::ApplyWithoutSelection
        );
    }

    #[test]
    fn promoted_root_and_open_group_must_be_present() {
        let directory = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let file = entry(3, Some(2), "root/dir/file", EntryKind::File);
        let old = page([directory.clone(), file.clone()]);
        let mut state = MapState::new(&old);
        assert!(state.promote(&old, directory.id));
        state.select(TileId::Entry(file.id));
        let refresh = PagedRefresh::capture(&state, &old, Revision(4)).unwrap();
        assert_eq!(
            refresh.decide(&page([]), Revision(4), SelectionEvidence::Unchecked),
            RefreshDecision::Unavailable
        );
        assert_eq!(state.root(), directory.id);
        assert_eq!(state.browse_root(), directory.id);

        let mut grouped = MapState::new(&old);
        let group = crate::map::GroupId {
            parent: EntryId(1),
            anchor: directory.id,
        };
        grouped.open_group(TileId::Group(group), vec![directory.id, file.id]);
        let group_refresh = PagedRefresh::capture(&grouped, &old, Revision(4)).unwrap();
        assert_eq!(
            group_refresh.decide(
                &page([directory]),
                Revision(4),
                SelectionEvidence::Unchecked
            ),
            RefreshDecision::Unavailable
        );
    }
}
