//! Mark-time evidence for sparse file-type selections.
//!
//! Each key retains its own revision and page. In particular, a later mark in
//! the same directory must not replace an older key's original evidence.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use crate::{
    file_type::TypeKey,
    index::Revision,
    snapshot::Entry,
    tui::{paged_live::PagedSnapshot, paged_projection::MAX_TRACKED},
};

const MAX_BASELINES: usize = 16;

type MarkKey = (PathBuf, PathBuf, TypeKey);

#[allow(
    dead_code,
    reason = "Read by the forthcoming ordered replay coordinator"
)]
pub(super) struct TypeMarkBaseline {
    pub(super) frame: Arc<PagedSnapshot>,
    pub(super) chain: Vec<Entry>,
    pub(super) revision: Revision,
}

#[derive(Default)]
pub(super) struct TypeMarks {
    marks: BTreeMap<MarkKey, Option<TypeMarkBaseline>>,
    overflow: bool,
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
    ) {
        for key in before.difference(after) {
            self.marks
                .remove(&(source.to_owned(), browse.to_owned(), key.clone()));
        }
        for key in after.difference(before) {
            if self.marks.len() >= MAX_TRACKED {
                self.overflow = true;
                continue;
            }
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
        self.overflow || self.marks.values().any(Option::is_none)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unproved_marks_remain_unresolved_until_explicitly_removed() {
        let mut marks = TypeMarks::default();
        let empty = BTreeSet::new();
        let selected = BTreeSet::from([TypeKey::NoExtension]);
        marks.update(
            "/root".as_ref(),
            "/root".as_ref(),
            &empty,
            &selected,
            None,
            crate::snapshot::EntryId(1),
        );
        assert!(marks.has_unresolved());
        marks.update(
            "/root".as_ref(),
            "/root".as_ref(),
            &selected,
            &empty,
            None,
            crate::snapshot::EntryId(1),
        );
        assert!(!marks.has_unresolved());
    }
}
