//! Mark-time evidence for sparse file-type selections.
//!
//! Each key retains its own revision and page. In particular, a later mark in
//! the same directory must not replace an older key's original evidence.
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::PathBuf,
    sync::Arc,
};

use crate::{
    file_type::TypeKey,
    index::Revision,
    snapshot::{Entry, EntryId},
    tui::{
        paged_live::PagedSnapshot, paged_projection::MAX_TRACKED, types_evidence::TypeScopeEvidence,
    },
};

const MAX_BASELINES: usize = 16;
const MAX_ANCESTRY_BYTES: usize = 4 * 1024 * 1024;
const MAX_MARK_KEY_BYTES: usize = 4 * 1024 * 1024;

type MarkKey = (PathBuf, PathBuf, TypeKey);

#[allow(
    dead_code,
    reason = "Read by the forthcoming ordered replay coordinator"
)]
#[derive(Clone)]
pub(super) struct TypeMarkBaseline {
    pub(super) frame: Arc<PagedSnapshot>,
    pub(super) chain: Arc<[Entry]>,
    pub(super) revision: Revision,
}

#[derive(Clone, Default)]
pub(super) struct TypeMarks {
    marks: BTreeMap<MarkKey, Option<TypeMarkBaseline>>,
}

/// All scope ancestors offered together for one source and mark-time revision.
#[allow(dead_code, reason = "Wired when the replay coordinator is activated")]
pub(super) struct TypeBaselineGroup {
    pub(super) frame: Arc<PagedSnapshot>,
    pub(super) interests: Vec<Entry>,
}

#[allow(dead_code, reason = "Wired when the replay coordinator is activated")]
pub(super) struct PreparedTypes {
    pub(super) evidence: TypeScopeEvidence,
    pub(super) groups: Vec<TypeBaselineGroup>,
}

impl TypeMarks {
    /// Update only the keys whose explicit mark state changed. Existing keys
    /// retain the original page and cannot be reauthenticated by this call.
    pub(super) fn update(
        &mut self,
        source: &std::path::Path,
        browse: &std::path::Path,
        before: &BTreeSet<TypeKey>,
        after: &BTreeSet<TypeKey>,
        frame: Option<&Arc<PagedSnapshot>>,
        browse_id: crate::snapshot::EntryId,
    ) -> io::Result<()> {
        let removed = before
            .difference(after)
            .filter(|key| {
                self.marks
                    .contains_key(&(source.to_owned(), browse.to_owned(), (**key).clone()))
            })
            .count();
        let additions: Vec<_> = after
            .difference(before)
            .filter(|key| {
                !self
                    .marks
                    .contains_key(&(source.to_owned(), browse.to_owned(), (**key).clone()))
            })
            .collect();
        let key_bytes = |root: &std::path::Path, path: &std::path::Path, key: &TypeKey| {
            root.as_os_str()
                .len()
                .saturating_add(path.as_os_str().len())
                .saturating_add(match key {
                    TypeKey::NoExtension => 0,
                    TypeKey::Extension(value) => value.len(),
                })
        };
        let bytes = self
            .marks
            .keys()
            .filter(|(root, path, key)| {
                !(root == source && path == browse && before.contains(key) && !after.contains(key))
            })
            .fold(0usize, |sum, (root, path, key)| {
                sum.saturating_add(key_bytes(root, path, key))
            });
        let added_bytes = additions.iter().fold(0usize, |sum, key| {
            sum.saturating_add(key_bytes(source, browse, key))
        });
        if self
            .marks
            .len()
            .saturating_sub(removed)
            .saturating_add(additions.len())
            > MAX_TRACKED
            || bytes.saturating_add(added_bytes) > MAX_MARK_KEY_BYTES
        {
            return Err(io::Error::other("too many file-type marks or mark data"));
        }
        for key in before.difference(after) {
            self.marks
                .remove(&(source.to_owned(), browse.to_owned(), key.clone()));
        }
        for key in additions {
            let baseline = frame.and_then(|frame| {
                if frame.snapshot.root().path != source {
                    return None;
                }
                let mut current = browse_id;
                let mut chain = Vec::new();
                loop {
                    let entry = frame.snapshot.entry(current)?.clone();
                    if entry.object.is_none() || entry.stale || chain.len() >= MAX_TRACKED {
                        return None;
                    }
                    let parent = entry.parent;
                    chain.push(entry);
                    match parent {
                        Some(id) => current = id,
                        None => break,
                    }
                }
                chain.reverse();
                if chain.first()?.path != source || chain.last()?.path != browse {
                    return None;
                }
                let revision = frame.page.watermark;
                let unique: BTreeSet<_> = self
                    .marks
                    .values()
                    .filter_map(|mark| mark.as_ref())
                    .map(|mark| (mark.frame.snapshot.root().path.clone(), mark.revision))
                    .collect();
                if !unique.contains(&(source.to_owned(), revision)) && unique.len() >= MAX_BASELINES
                {
                    return None;
                }
                let retained = self
                    .marks
                    .values()
                    .filter_map(|mark| mark.as_ref())
                    .find(|mark| {
                        mark.frame.snapshot.root().path == source && mark.revision == revision
                    })
                    .map_or_else(|| Arc::clone(frame), |mark| Arc::clone(&mark.frame));
                let existing_chain = self
                    .marks
                    .iter()
                    .filter_map(|((root, path, _), mark)| {
                        let mark = mark.as_ref()?;
                        (root == source
                            && path == browse
                            && mark.revision == revision
                            && mark.chain.as_ref() == chain.as_slice())
                        .then(|| Arc::clone(&mark.chain))
                    })
                    .next();
                let chain = if let Some(chain) = existing_chain {
                    chain
                } else {
                    let mut seen = BTreeSet::new();
                    let mut entries = 0usize;
                    let mut bytes = 0usize;
                    for mark in self.marks.values().filter_map(|mark| mark.as_ref()) {
                        if seen.insert(Arc::as_ptr(&mark.chain) as *const Entry as usize) {
                            entries = entries.saturating_add(mark.chain.len());
                            bytes = bytes.saturating_add(
                                mark.chain
                                    .iter()
                                    .map(|entry| entry.path.as_os_str().len())
                                    .sum::<usize>(),
                            );
                        }
                    }
                    let next_bytes = chain
                        .iter()
                        .map(|entry| entry.path.as_os_str().len())
                        .sum::<usize>();
                    if entries.saturating_add(chain.len()) > MAX_TRACKED
                        || bytes.saturating_add(next_bytes) > MAX_ANCESTRY_BYTES
                    {
                        return None;
                    }
                    Arc::from(chain)
                };
                Some(TypeMarkBaseline {
                    frame: retained,
                    chain,
                    revision,
                })
            });
            self.marks.insert(
                (source.to_owned(), browse.to_owned(), key.clone()),
                baseline,
            );
        }
        Ok(())
    }

    /// Build proof inputs off the terminal thread. An unresolved mark never
    /// becomes eligible merely because another mark has newer evidence.
    #[allow(dead_code, reason = "Wired when the replay coordinator is activated")]
    pub(super) fn prepare(&self) -> io::Result<PreparedTypes> {
        if self.has_unresolved() {
            return Err(io::Error::other("file-type marks have unresolved history"));
        }
        let mut marks: Vec<_> = self
            .marks
            .iter()
            .map(|(key, value)| (key, value.as_ref().expect("unresolved checked")))
            .collect();
        marks.sort_by_key(|(_, baseline)| baseline.revision);
        let mut evidence = TypeScopeEvidence::default();
        let mut keys_by_scope: BTreeMap<(PathBuf, PathBuf), BTreeSet<TypeKey>> = BTreeMap::new();
        let mut groups: BTreeMap<
            (PathBuf, Revision),
            (Arc<PagedSnapshot>, BTreeMap<EntryId, Entry>),
        > = BTreeMap::new();
        for ((source, browse, key), baseline) in marks {
            let keys = keys_by_scope
                .entry((source.clone(), browse.clone()))
                .or_default();
            keys.insert(key.clone());
            evidence.set_keys(&baseline.chain, baseline.revision, keys.clone())?;
            let (_, interests) = groups
                .entry((source.clone(), baseline.revision))
                .or_insert_with(|| (Arc::clone(&baseline.frame), BTreeMap::new()));
            for entry in baseline.chain.iter() {
                if interests
                    .insert(entry.id, entry.clone())
                    .is_some_and(|old| old != *entry)
                {
                    return Err(io::Error::other("conflicting file-type scope evidence"));
                }
            }
        }
        if groups.len() > MAX_BASELINES
            || groups
                .values()
                .map(|(_, entries)| entries.len())
                .sum::<usize>()
                > MAX_TRACKED
        {
            return Err(io::Error::other("too much file-type scope evidence"));
        }
        Ok(PreparedTypes {
            evidence,
            groups: groups
                .into_values()
                .map(|(frame, entries)| TypeBaselineGroup {
                    frame,
                    interests: entries.into_values().collect(),
                })
                .collect(),
        })
    }

    #[cfg(test)]
    pub(super) fn revisions(&self) -> Vec<Option<Revision>> {
        self.marks
            .values()
            .map(|mark| mark.as_ref().map(|mark| mark.revision))
            .collect()
    }

    #[allow(
        dead_code,
        reason = "Read by the forthcoming ordered replay coordinator"
    )]
    pub(super) fn has_unresolved(&self) -> bool {
        self.marks.values().any(Option::is_none)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_mark_store_rejects_addition_and_accepts_it_after_unmark() {
        let mut marks = TypeMarks::default();
        let empty = BTreeSet::new();
        let full: BTreeSet<_> = (0..MAX_TRACKED)
            .map(|index| TypeKey::Extension(format!("x{index}").into()))
            .collect();
        marks
            .update(
                "/root".as_ref(),
                "/root".as_ref(),
                &empty,
                &full,
                None,
                EntryId(1),
            )
            .unwrap();
        let extra = TypeKey::Extension("extra".into());
        let mut over = full.clone();
        over.insert(extra.clone());
        assert!(
            marks
                .update(
                    "/root".as_ref(),
                    "/root".as_ref(),
                    &full,
                    &over,
                    None,
                    EntryId(1)
                )
                .is_err()
        );
        assert_eq!(marks.marks.len(), MAX_TRACKED);
        let mut reduced = full.clone();
        reduced.remove(full.first().unwrap());
        marks
            .update(
                "/root".as_ref(),
                "/root".as_ref(),
                &full,
                &reduced,
                None,
                EntryId(1),
            )
            .unwrap();
        let mut replaced = reduced.clone();
        replaced.insert(extra);
        marks
            .update(
                "/root".as_ref(),
                "/root".as_ref(),
                &reduced,
                &replaced,
                None,
                EntryId(1),
            )
            .unwrap();
        assert_eq!(marks.marks.len(), MAX_TRACKED);
    }

    #[test]
    fn unproved_marks_remain_unresolved_until_explicitly_removed() {
        let mut marks = TypeMarks::default();
        let empty = BTreeSet::new();
        let selected = BTreeSet::from([TypeKey::NoExtension]);
        marks
            .update(
                "/root".as_ref(),
                "/root".as_ref(),
                &empty,
                &selected,
                None,
                crate::snapshot::EntryId(1),
            )
            .unwrap();
        assert!(marks.has_unresolved());
        marks
            .update(
                "/root".as_ref(),
                "/root".as_ref(),
                &selected,
                &empty,
                None,
                crate::snapshot::EntryId(1),
            )
            .unwrap();
        assert!(!marks.has_unresolved());
    }
}
