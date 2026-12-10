//! Identity checks for refreshing an indexed map from a partial directory page.
//!
//! Keep the displayed frame while a decision is pending. A page's absence of an
//! entry does not establish deletion. Index evidence must use the same revision
//! as the candidate page.

use crate::{
    index::Revision,
    map::TileId,
    snapshot::{Entry, EntryId, EntryKind, ObjectId, Snapshot},
    tui::{MapState, Viewport},
};
use std::path::PathBuf;

#[derive(Debug, Clone)]
struct Identity {
    id: EntryId,
    path: PathBuf,
    kind: EntryKind,
    object: Option<ObjectId>,
    created_at: Option<std::time::SystemTime>,
}

impl Identity {
    fn from_entry(entry: &Entry) -> Self {
        Self {
            id: entry.id,
            path: entry.path.clone(),
            kind: entry.kind,
            object: entry.object,
            created_at: entry.created_at,
        }
    }

    fn matches(&self, entry: &Entry) -> bool {
        self.id == entry.id
            && self.path == entry.path
            && self.kind == entry.kind
            && (self.object.is_none() || self.object == entry.object)
            && !self
                .created_at
                .zip(entry.created_at)
                .is_some_and(|(old, new)| old != new)
    }
}

/// An immutable description of the view that was displayed before a refresh.
pub struct PagedRefresh {
    revision: Revision,
    scan_root: Identity,
    directory: Identity,
    browse_root: Identity,
    selected_tile: Option<TileId>,
    selection: Option<Identity>,
    group: Option<(TileId, Vec<EntryId>)>,
    group_members: Vec<Identity>,
    fallback_pivot: Option<EntryId>,
    viewport: Viewport,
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
    /// The old group cannot be reconstructed from this page; leave it safely.
    ApplyOutsideGroup { selection: Option<EntryId> },
    /// A root is missing or changed. Retain the displayed frame.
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
            selected_tile: state.selection(),
            selection,
            group: state.group().map(|(id, members)| (id, members.to_vec())),
            group_members,
            fallback_pivot: None,
            viewport: state.viewport(),
        })
    }

    pub fn set_group_fallback_pivot(&mut self, selected: EntryId) {
        if self
            .group_members
            .iter()
            .any(|member| member.id == selected)
        {
            self.fallback_pivot = Some(selected);
        }
    }

    /// Check that input or another update has not changed the displayed view
    /// while a pinned lookup was in flight. This does not inspect modal input.
    pub fn still_matches(&self, state: &MapState, snapshot: &Snapshot) -> bool {
        let group = state.group();
        let group_matches = match (&self.group, group) {
            (None, None) => true,
            (Some((expected_id, expected_members)), Some((id, members))) => {
                *expected_id == id && expected_members.as_slice() == members
            }
            _ => false,
        };
        let matches = |identity: &Identity| {
            snapshot
                .entry(identity.id)
                .is_some_and(|entry| identity.matches(entry))
        };
        snapshot.root().id == self.scan_root.id
            && self.scan_root.matches(snapshot.root())
            && state.root() == self.directory.id
            && state.browse_root() == self.browse_root.id
            && state.selection() == self.selected_tile
            && state.viewport() == self.viewport
            && group_matches
            && matches(&self.directory)
            && matches(&self.browse_root)
            && self.selection.as_ref().is_none_or(matches)
            && self.group_members.iter().all(matches)
    }

    /// Check a candidate and optional pinned lookup without changing the view.
    pub fn decide(
        &self,
        candidate: &Snapshot,
        revision: Revision,
        evidence: SelectionEvidence<'_>,
    ) -> RefreshDecision {
        self.decide_with_invalidated(candidate, revision, evidence, |_| false)
    }

    pub fn decide_with_invalidated(
        &self,
        candidate: &Snapshot,
        revision: Revision,
        evidence: SelectionEvidence<'_>,
        invalidated: impl Fn(EntryId) -> bool,
    ) -> RefreshDecision {
        if revision != self.revision {
            return RefreshDecision::Stale;
        }
        if matches!(&evidence, SelectionEvidence::Missing { revision: seen } | SelectionEvidence::Found { revision: seen, .. } if *seen != self.revision)
        {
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
        {
            return RefreshDecision::Unavailable;
        }
        if self.group_members.iter().any(|identity| {
            invalidated(identity.id)
                || identity.object.is_none()
                || !candidate.entry(identity.id).is_some_and(|entry| {
                    identity.matches(entry) && entry.parent == Some(self.directory.id)
                })
        }) {
            let pivot = self
                .selection
                .as_ref()
                .map(|selected| selected.id)
                .or(self.fallback_pivot)
                .and_then(|selected| {
                    self.group_members
                        .iter()
                        .position(|member| member.id == selected)
                })
                .unwrap_or(0);
            let selection = self
                .group_members
                .iter()
                .enumerate()
                .filter(|(_, identity)| {
                    !invalidated(identity.id)
                        && identity.object.is_some()
                        && candidate.entry(identity.id).is_some_and(|entry| {
                            identity.matches(entry) && entry.parent == Some(self.directory.id)
                        })
                })
                .min_by_key(|(index, _)| (index.abs_diff(pivot), *index))
                .map(|(_, identity)| identity.id);
            return RefreshDecision::ApplyOutsideGroup { selection };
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
                &page([directory.clone()]),
                Revision(4),
                SelectionEvidence::Unchecked
            ),
            RefreshDecision::ApplyOutsideGroup {
                selection: Some(directory.id)
            }
        );
    }

    #[test]
    fn changed_group_selects_nearest_verified_member_and_preserves_viewport() {
        let entries: Vec<_> = (2..=5)
            .map(|id| entry(id, Some(1), &format!("root/{id}"), EntryKind::File))
            .collect();
        let old = page(entries.clone());
        let mut state = MapState::new(&old);
        state.open_group(
            TileId::Group(crate::map::GroupId {
                parent: EntryId(1),
                anchor: EntryId(2),
            }),
            entries.iter().map(|entry| entry.id).collect(),
        );
        state.select(TileId::Entry(EntryId(4)));
        state.viewport_mut().zoom(true, (0.5, 0.5));
        let viewport = state.viewport();
        let refresh = PagedRefresh::capture(&state, &old, Revision(2)).unwrap();
        let mut replaced = entries[2].clone();
        replaced.object = Some(ObjectId {
            volume: 1,
            file: 999,
        });
        let candidate = page([
            entries[0].clone(),
            entries[1].clone(),
            replaced,
            entries[3].clone(),
        ]);
        let decision = refresh.decide(&candidate, Revision(2), SelectionEvidence::Unchecked);
        assert_eq!(
            decision,
            RefreshDecision::ApplyOutsideGroup {
                selection: Some(EntryId(3))
            }
        );
        if let RefreshDecision::ApplyOutsideGroup { selection } = decision {
            state.leave_group_for_refresh(selection);
        }
        assert!(state.group().is_none());
        assert_eq!(state.viewport(), viewport);
        assert_eq!(state.selection(), Some(TileId::Entry(EntryId(3))));
        assert_eq!(
            refresh.decide(&page([]), Revision(2), SelectionEvidence::Unchecked),
            RefreshDecision::ApplyOutsideGroup { selection: None }
        );
        assert_eq!(
            refresh.decide_with_invalidated(
                &old,
                Revision(2),
                SelectionEvidence::Unchecked,
                |id| id == EntryId(4)
            ),
            RefreshDecision::ApplyOutsideGroup {
                selection: Some(EntryId(3))
            }
        );
        let mut unknown = entries[2].clone();
        unknown.object = None;
        let old_unknown = page([
            entries[0].clone(),
            entries[1].clone(),
            unknown.clone(),
            entries[3].clone(),
        ]);
        let mut unknown_state = MapState::new(&old_unknown);
        unknown_state.open_group(
            TileId::Group(crate::map::GroupId {
                parent: EntryId(1),
                anchor: EntryId(2),
            }),
            entries.iter().map(|entry| entry.id).collect(),
        );
        unknown_state.select(TileId::Entry(unknown.id));
        let unknown_refresh =
            PagedRefresh::capture(&unknown_state, &old_unknown, Revision(2)).unwrap();
        assert_eq!(
            unknown_refresh.decide(&old_unknown, Revision(2), SelectionEvidence::Unchecked),
            RefreshDecision::ApplyOutsideGroup {
                selection: Some(EntryId(3))
            }
        );
        let mut born = entries[2].clone();
        born.created_at = Some(UNIX_EPOCH);
        let old_born = page([
            entries[0].clone(),
            entries[1].clone(),
            born.clone(),
            entries[3].clone(),
        ]);
        let born_refresh = PagedRefresh::capture(
            &state_for_group(&old_born, &entries),
            &old_born,
            Revision(2),
        )
        .unwrap();
        born.created_at = Some(UNIX_EPOCH + std::time::Duration::from_secs(1));
        let replacement = page([
            entries[0].clone(),
            entries[1].clone(),
            born,
            entries[3].clone(),
        ]);
        assert_eq!(
            born_refresh.decide(&replacement, Revision(2), SelectionEvidence::Unchecked),
            RefreshDecision::ApplyOutsideGroup {
                selection: Some(EntryId(3))
            }
        );
    }

    fn state_for_group(snapshot: &Snapshot, entries: &[Entry]) -> MapState {
        let mut state = MapState::new(snapshot);
        state.open_group(
            TileId::Group(crate::map::GroupId {
                parent: EntryId(1),
                anchor: EntryId(2),
            }),
            entries.iter().map(|entry| entry.id).collect(),
        );
        state.select(TileId::Entry(EntryId(4)));
        state
    }

    #[test]
    fn pending_refresh_rejects_cursor_viewport_root_group_and_identity_changes() {
        let directory = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let first = entry(3, Some(1), "root/first", EntryKind::File);
        let second = entry(4, Some(1), "root/second", EntryKind::File);
        let snapshot = page([directory.clone(), first.clone(), second.clone()]);
        let mut original = MapState::new(&snapshot);
        original.select(TileId::Entry(first.id));
        let refresh = PagedRefresh::capture(&original, &snapshot, Revision(4)).unwrap();
        assert!(refresh.still_matches(&original, &snapshot));

        let mut changed = original.clone();
        changed.select(TileId::Entry(second.id));
        assert!(!refresh.still_matches(&changed, &snapshot));
        let mut changed = original.clone();
        changed.viewport_mut().zoom(true, (0.5, 0.5));
        assert!(!refresh.still_matches(&changed, &snapshot));
        let mut changed = original.clone();
        assert!(changed.open_directory(&snapshot, directory.id));
        assert!(!refresh.still_matches(&changed, &snapshot));
        let mut changed = original.clone();
        let group = crate::map::GroupId {
            parent: EntryId(1),
            anchor: first.id,
        };
        changed.open_group(TileId::Group(group), vec![first.id, second.id]);
        assert!(!refresh.still_matches(&changed, &snapshot));
        let grouped_refresh = PagedRefresh::capture(&changed, &snapshot, Revision(4)).unwrap();
        let mut changed_members = changed.clone();
        changed_members.open_group(TileId::Group(group), vec![first.id]);
        assert!(!grouped_refresh.still_matches(&changed_members, &snapshot));
        let mut replacement = first.clone();
        replacement.object = Some(ObjectId {
            volume: 1,
            file: 999,
        });
        assert!(!refresh.still_matches(&original, &page([directory, replacement, second])));
        assert!(refresh.still_matches(&original, &snapshot));
    }
}
