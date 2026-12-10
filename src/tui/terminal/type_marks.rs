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
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

type MarkKey = (PathBuf, PathBuf, TypeKey);
type BorrowedGroup<'a> = (&'a Arc<PagedSnapshot>, BTreeMap<EntryId, &'a Entry>);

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
    generation: u64,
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

// Conservative accounting for the retained snapshot, page, ancestry and
// variable-length paths/messages. Only one Arc is retained per source/revision.
fn frame_bytes(frame: &PagedSnapshot) -> usize {
    let entry_bytes = |entry: &Entry| {
        std::mem::size_of::<Entry>()
            .saturating_add(entry.path.capacity())
            .saturating_add(192)
    };
    let snapshot = frame
        .snapshot
        .entries()
        .fold(0usize, |sum, entry| sum.saturating_add(entry_bytes(entry)));
    let issues = frame.snapshot.issues().iter().fold(0usize, |sum, issue| {
        sum.saturating_add(issue.path.capacity())
            .saturating_add(issue.message.capacity())
            .saturating_add(128)
    });
    let page = frame
        .page
        .children
        .iter()
        .fold(entry_bytes(&frame.page.directory.entry), |sum, entry| {
            sum.saturating_add(entry_bytes(&entry.entry))
        });
    let ancestors = frame.ancestors.iter().fold(0usize, |sum, entry| {
        sum.saturating_add(entry_bytes(&entry.entry))
    });
    snapshot
        .saturating_add(issues)
        .saturating_add(page)
        .saturating_add(ancestors)
        .saturating_add(
            frame
                .page
                .children
                .capacity()
                .saturating_sub(frame.page.children.len())
                .saturating_mul(std::mem::size_of::<crate::index::IndexedEntry>()),
        )
        .saturating_add(
            frame
                .ancestors
                .capacity()
                .saturating_sub(frame.ancestors.len())
                .saturating_mul(std::mem::size_of::<crate::index::IndexedEntry>()),
        )
        .saturating_add(frame.request.root.capacity())
        .saturating_add(frame.effective_request.root.capacity())
        .saturating_add(4096)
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
        browse_id: EntryId,
    ) -> io::Result<()> {
        // Changes are transactional: a rejected toggle leaves every old mark
        // and its original evidence intact.
        let mut staged = self.clone();
        staged.update_inner(source, browse, before, after, frame, browse_id)?;
        *self = staged;
        Ok(())
    }

    /// Record a new mark only when its original identity evidence was captured.
    pub(super) fn update_verified(
        &mut self,
        source: &std::path::Path,
        browse: &std::path::Path,
        before: &BTreeSet<TypeKey>,
        after: &BTreeSet<TypeKey>,
        frame: Option<&Arc<PagedSnapshot>>,
        browse_id: EntryId,
    ) -> io::Result<()> {
        let mut staged = self.clone();
        staged.update_inner(source, browse, before, after, frame, browse_id)?;
        if after.difference(before).any(|key| {
            !staged
                .marks
                .get(&(source.to_owned(), browse.to_owned(), key.clone()))
                .is_some_and(Option::is_some)
        }) {
            return Err(io::Error::other(
                "Index evidence is unavailable; retry marking the file type",
            ));
        }
        *self = staged;
        Ok(())
    }

    fn update_inner(
        &mut self,
        source: &std::path::Path,
        browse: &std::path::Path,
        before: &BTreeSet<TypeKey>,
        after: &BTreeSet<TypeKey>,
        frame: Option<&Arc<PagedSnapshot>>,
        browse_id: EntryId,
    ) -> io::Result<()> {
        if before != after {
            self.generation = self
                .generation
                .checked_add(1)
                .ok_or_else(|| io::Error::other("file-type mark generation exhausted"))?;
        }
        let additions: Vec<_> = after.difference(before).collect();
        if additions.iter().any(|key| {
            self.marks
                .contains_key(&(source.to_owned(), browse.to_owned(), (**key).clone()))
        }) {
            return Err(io::Error::other(
                "an earlier file-type mark at this path must be cleared first",
            ));
        }
        for key in before.difference(after) {
            self.marks
                .remove(&(source.to_owned(), browse.to_owned(), key.clone()));
        }
        let key_bytes = |root: &std::path::Path, path: &std::path::Path, key: &TypeKey| {
            root.as_os_str()
                .len()
                .saturating_add(path.as_os_str().len())
                .saturating_add(match key {
                    TypeKey::NoExtension => 0,
                    TypeKey::Extension(value) => value.len(),
                })
        };
        let bytes = self.marks.keys().fold(0usize, |sum, (root, path, key)| {
            sum.saturating_add(key_bytes(root, path, key))
        });
        let added_bytes = additions.iter().fold(0usize, |sum, key| {
            sum.saturating_add(key_bytes(source, browse, key))
        });
        if self.marks.len().saturating_add(additions.len()) > MAX_TRACKED
            || bytes.saturating_add(added_bytes) > MAX_MARK_KEY_BYTES
        {
            return Err(io::Error::other("too many file-type marks or mark data"));
        }
        for key in additions {
            let baseline = match frame {
                Some(frame) => self.capture_baseline(source, browse, frame, browse_id)?,
                None => None,
            };
            self.marks.insert(
                (source.to_owned(), browse.to_owned(), key.clone()),
                baseline,
            );
        }
        Ok(())
    }

    fn capture_baseline(
        &self,
        source: &std::path::Path,
        browse: &std::path::Path,
        frame: &Arc<PagedSnapshot>,
        browse_id: EntryId,
    ) -> io::Result<Option<TypeMarkBaseline>> {
        if frame.snapshot.root().path != source {
            return Ok(None);
        }
        let revision = frame.page.watermark;
        let mut frames = BTreeMap::<(PathBuf, Revision), Arc<PagedSnapshot>>::new();
        let mut chains = BTreeSet::new();
        let mut ancestry_entries = 0usize;
        let mut ancestry_bytes = 0usize;
        for mark in self.marks.values().filter_map(|mark| mark.as_ref()) {
            frames
                .entry((mark.frame.snapshot.root().path.clone(), mark.revision))
                .or_insert_with(|| Arc::clone(&mark.frame));
            if chains.insert(Arc::as_ptr(&mark.chain) as *const Entry as usize) {
                ancestry_entries = ancestry_entries.saturating_add(mark.chain.len());
                ancestry_bytes = ancestry_bytes.saturating_add(
                    mark.chain
                        .iter()
                        .map(|entry| entry.path.capacity())
                        .sum::<usize>(),
                );
            }
        }
        let frame_key = (source.to_owned(), revision);
        let retained = if let Some(old) = frames.get(&frame_key) {
            Arc::clone(old)
        } else {
            let bytes = frames.values().fold(frame_bytes(frame), |sum, item| {
                sum.saturating_add(frame_bytes(item))
            });
            if frames.len() >= MAX_BASELINES || bytes > MAX_FRAME_BYTES {
                return Err(io::Error::other(
                    "file-type retained page limit reached; unmark an earlier type first",
                ));
            }
            Arc::clone(frame)
        };
        if let Some(chain) = self
            .marks
            .iter()
            .filter_map(|((root, path, _), mark)| {
                let mark = mark.as_ref()?;
                (root == source
                    && path == browse
                    && mark.revision == revision
                    && mark.chain.last().is_some_and(|entry| entry.id == browse_id)
                    && mark
                        .chain
                        .iter()
                        .all(|entry| frame.snapshot.entry(entry.id) == Some(entry)))
                .then(|| Arc::clone(&mark.chain))
            })
            .next()
        {
            return Ok(Some(TypeMarkBaseline {
                frame: retained,
                chain,
                revision,
            }));
        }
        // Check every entry before cloning its path so transient allocations
        // stay within the same limit as retained ancestry.
        let mut current = browse_id;
        let mut chain = Vec::new();
        let mut new_bytes = 0usize;
        loop {
            let Some(entry) = frame.snapshot.entry(current) else {
                return Ok(None);
            };
            if entry.object.is_none() || entry.stale {
                return Ok(None);
            }
            new_bytes = new_bytes.saturating_add(entry.path.capacity());
            if ancestry_entries
                .saturating_add(chain.len())
                .saturating_add(1)
                > MAX_TRACKED
                || ancestry_bytes.saturating_add(new_bytes) > MAX_ANCESTRY_BYTES
            {
                return Err(io::Error::other("file-type ancestry limit reached"));
            }
            let parent = entry.parent;
            chain.push(entry.clone());
            match parent {
                Some(id) => current = id,
                None => break,
            }
        }
        chain.reverse();
        if chain.first().is_none_or(|entry| entry.path != source)
            || chain.last().is_none_or(|entry| entry.path != browse)
        {
            return Ok(None);
        }
        let chain = Arc::from(chain);
        Ok(Some(TypeMarkBaseline {
            frame: retained,
            chain,
            revision,
        }))
    }

    /// Preserve visible marks but discard every proof when continuity is lost.
    pub(super) fn quarantine_all(&mut self) -> io::Result<()> {
        if self.marks.values().any(Option::is_some) {
            let generation = self
                .generation
                .checked_add(1)
                .ok_or_else(|| io::Error::other("file-type mark generation exhausted"))?;
            for mark in self.marks.values_mut() {
                *mark = None;
            }
            self.generation = generation;
        }
        Ok(())
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }
    pub(super) fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    /// Remove discarded recovery entries without deleting a separately live
    /// mark with the same native scope and key.
    pub(super) fn discard_recovered(
        &mut self,
        discarded: &[(PathBuf, PathBuf, TypeKey)],
        live: &BTreeSet<(PathBuf, PathBuf, TypeKey)>,
    ) -> io::Result<()> {
        if discarded.is_empty() {
            return Ok(());
        }
        let generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("file-type mark generation exhausted"))?;
        for key in discarded {
            if !live.contains(key) {
                self.marks.remove(key);
            }
        }
        self.generation = generation;
        Ok(())
    }

    pub(super) fn has_protected_scope(&self) -> bool {
        self.marks
            .keys()
            .any(|(_, browse, _)| super::super::protected_paths::protected(browse))
    }

    pub(super) fn len(&self) -> usize {
        self.marks.len()
    }

    /// Explicitly discard an unresolved cohort without rebuilding evidence.
    pub(super) fn forget(
        &mut self,
        source: &std::path::Path,
        browse: &std::path::Path,
        key: &TypeKey,
    ) -> io::Result<()> {
        let mark = (source.to_owned(), browse.to_owned(), key.clone());
        if self.marks.contains_key(&mark) {
            self.generation = self
                .generation
                .checked_add(1)
                .ok_or_else(|| io::Error::other("file-type mark generation exhausted"))?;
            self.marks.remove(&mark);
        }
        Ok(())
    }

    /// Reject missing and duplicate ledger entries, including an old
    /// quarantined mark and a new mark with the same visible path/key.
    #[allow(dead_code, reason = "Wired when the replay coordinator is activated")]
    pub(super) fn matches_live<'a>(
        &self,
        live: impl IntoIterator<Item = (&'a std::path::Path, &'a std::path::Path, &'a TypeKey)>,
    ) -> bool {
        let mut seen = BTreeSet::new();
        for (source, browse, key) in live {
            let key = (source.to_owned(), browse.to_owned(), key.clone());
            if !self.marks.contains_key(&key) || !seen.insert(key) {
                return false;
            }
        }
        seen.len() == self.marks.len()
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
        // Preflight interest counts and path bytes using borrowed entries;
        // reject before cloning any of the potentially large paths.
        let mut groups: BTreeMap<(PathBuf, Revision), BorrowedGroup<'_>> = BTreeMap::new();
        let mut interest_count = 0usize;
        let mut interest_bytes = 0usize;
        for ((source, _, _), baseline) in marks.iter().copied() {
            let group_key = (source.to_path_buf(), baseline.revision);
            if !groups.contains_key(&group_key) && groups.len() >= MAX_BASELINES {
                return Err(io::Error::other("too many file-type baselines"));
            }
            let (_, interests) = groups
                .entry(group_key)
                .or_insert_with(|| (&baseline.frame, BTreeMap::new()));
            for entry in baseline.chain.iter() {
                if let Some(old) = interests.get(&entry.id) {
                    if *old != entry {
                        return Err(io::Error::other("conflicting file-type scope evidence"));
                    }
                } else {
                    interest_count = interest_count.saturating_add(1);
                    interest_bytes = interest_bytes.saturating_add(entry.path.capacity());
                    if interest_count > MAX_TRACKED || interest_bytes > MAX_ANCESTRY_BYTES {
                        return Err(io::Error::other("too much file-type scope evidence"));
                    }
                    interests.insert(entry.id, entry);
                }
            }
        }
        let mut evidence = TypeScopeEvidence::default();
        let mut keys_by_scope: BTreeMap<(PathBuf, PathBuf), BTreeSet<TypeKey>> = BTreeMap::new();
        for ((source, browse, key), baseline) in marks {
            let keys = keys_by_scope
                .entry((source.clone(), browse.clone()))
                .or_default();
            keys.insert(key.clone());
            evidence.set_keys(&baseline.chain, baseline.revision, keys.clone())?;
        }
        Ok(PreparedTypes {
            evidence,
            groups: groups
                .into_values()
                .map(|(frame, entries)| TypeBaselineGroup {
                    frame: Arc::clone(frame),
                    interests: entries.into_values().cloned().collect(),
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
    fn ledger_rejects_missing_and_duplicate_visible_marks() {
        let mut marks = TypeMarks::default();
        let key = TypeKey::NoExtension;
        let selected = BTreeSet::from([key.clone()]);
        let root = std::path::Path::new("/root");
        marks
            .update(root, root, &BTreeSet::new(), &selected, None, EntryId(1))
            .unwrap();
        assert!(marks.matches_live([(root, root, &key)]));
        assert!(!marks.matches_live(std::iter::empty()));
        assert!(!marks.matches_live([(root, root, &key), (root, root, &key)]));
    }

    #[test]
    fn duplicate_same_path_mark_cannot_replace_existing_evidence() {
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
                EntryId(1),
            )
            .unwrap();
        assert!(
            marks
                .update(
                    "/root".as_ref(),
                    "/root".as_ref(),
                    &empty,
                    &selected,
                    None,
                    EntryId(1)
                )
                .is_err()
        );
        assert!(marks.has_unresolved());
        assert_eq!(marks.revisions(), vec![None]);
        marks
            .update(
                "/root".as_ref(),
                "/root".as_ref(),
                &selected,
                &empty,
                None,
                EntryId(1),
            )
            .unwrap();
        assert!(!marks.has_unresolved());
        marks
            .update(
                "/root".as_ref(),
                "/root".as_ref(),
                &empty,
                &selected,
                None,
                EntryId(1),
            )
            .unwrap();
        assert!(marks.has_unresolved());
    }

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
    fn verified_addition_requires_evidence_and_preserves_unresolved_marks() {
        let mut marks = TypeMarks::default();
        let root = std::path::Path::new("/root");
        let empty = BTreeSet::new();
        let old = BTreeSet::from([TypeKey::NoExtension]);
        let mut both = old.clone();
        both.insert(TypeKey::Extension("tmp".into()));
        marks
            .update(root, root, &empty, &old, None, EntryId(1))
            .unwrap();
        assert!(
            marks
                .update_verified(root, root, &old, &both, None, EntryId(1))
                .is_err()
        );
        assert_eq!(marks.revisions(), vec![None]);
        marks
            .update_verified(root, root, &old, &empty, None, EntryId(1))
            .unwrap();
        assert!(!marks.has_unresolved());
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
    #[test]
    fn discarding_recovery_preserves_live_and_other_scopes() {
        let mut marks = TypeMarks::default();
        let empty = BTreeSet::new();
        let selected = BTreeSet::from([TypeKey::NoExtension]);
        for root in ["/old", "/live", "/other"] {
            marks
                .update(
                    root.as_ref(),
                    root.as_ref(),
                    &empty,
                    &selected,
                    None,
                    EntryId(1),
                )
                .unwrap();
        }
        let discarded = vec![
            ("/old".into(), "/old".into(), TypeKey::NoExtension),
            ("/live".into(), "/live".into(), TypeKey::NoExtension),
        ];
        let live = BTreeSet::from([discarded[1].clone()]);
        let generation = marks.generation;
        marks.discard_recovered(&discarded, &live).unwrap();
        assert_eq!(marks.generation, generation + 1);
        assert!(!marks.marks.contains_key(&discarded[0]));
        assert!(marks.marks.contains_key(&discarded[1]));
        assert_eq!(marks.marks.len(), 2);
        marks.generation = u64::MAX;
        assert!(
            marks
                .discard_recovered(&[discarded[1].clone()], &BTreeSet::new())
                .is_err()
        );
        assert!(marks.marks.contains_key(&discarded[1]));
    }
}
