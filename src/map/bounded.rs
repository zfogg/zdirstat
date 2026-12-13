//! Bounded sibling selection for layouts backed by a paged index.
//!
//! The caller chooses the retained count from the output geometry. Entries
//! outside that set are folded into an exact remainder, so directory size
//! and the number represented by an Other tile do not depend on memory size.

use std::{cmp::Reverse, collections::BTreeMap, io, time::SystemTime};

use super::{AgeSource, age::AgeSummary, treemap::amount};
use crate::snapshot::{ByteMetric, Bytes, Entry, EntryId, EntryKind};

type Rank = (Reverse<u64>, EntryId);

#[derive(Clone)]
pub(super) struct Candidate {
    pub entry: Entry,
    /// Computed over this entry's complete indexed subtree by the caller.
    pub age: AgeSummary,
}

#[derive(Clone)]
pub(super) struct Remainder {
    pub count: u64,
    pub area: u128,
    pub bytes: u64,
    pub complete: bool,
    pub measured: bool,
    pub first: Option<(Rank, EntryId)>,
    pub first_age: Option<AgeSummary>,
    pub age: AgeSummary,
}

impl Default for Remainder {
    fn default() -> Self {
        Self {
            count: 0,
            area: 0,
            bytes: 0,
            complete: true,
            measured: false,
            first: None,
            first_age: None,
            age: AgeSummary::default(),
        }
    }
}

impl Remainder {
    fn add(
        &mut self,
        rank: Rank,
        item: &Candidate,
        metric: ByteMetric,
        source: AgeSource,
        reference: SystemTime,
    ) -> io::Result<()> {
        let value = item.entry.subtree_bytes.get(metric);
        let amount = amount(value);
        self.count = self
            .count
            .checked_add(1)
            .ok_or_else(|| io::Error::other("map sibling count overflow"))?;
        self.area = self
            .area
            .checked_add(u128::from(amount))
            .ok_or_else(|| io::Error::other("map area weight overflow"))?;
        let (sum, overflow) = self.bytes.overflowing_add(amount);
        self.bytes = if overflow { u64::MAX } else { sum };
        self.complete &= !overflow && matches!(value, Bytes::Known(_));
        self.measured |= value != Bytes::Unknown;
        if self.first.as_ref().is_none_or(|(first, _)| rank < *first) {
            self.first = Some((rank, item.entry.id));
            self.first_age = Some(item.age);
        }
        self.age.include(item.age, source);
        if source == AgeSource::Birth && item.entry.kind == EntryKind::Directory {
            self.age.observe(item.entry.created_at, reference, source);
        }
        Ok(())
    }

    pub fn weight(&self) -> Bytes {
        if self.complete {
            Bytes::Known(self.bytes)
        } else if self.measured {
            Bytes::Partial(self.bytes)
        } else {
            Bytes::Unknown
        }
    }
}

/// Retain only the largest potentially visible siblings, using the same
/// weight-descending and entry-ID tie break as the existing treemap.
pub(super) struct BoundedSiblings {
    limit: usize,
    metric: ByteMetric,
    source: AgeSource,
    reference: SystemTime,
    top: BTreeMap<Rank, Candidate>,
    tail: Remainder,
}

impl BoundedSiblings {
    pub fn new(
        limit: usize,
        metric: ByteMetric,
        source: AgeSource,
        reference: SystemTime,
    ) -> io::Result<Self> {
        if limit == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "map sibling limit must be positive",
            ));
        }
        Ok(Self {
            limit,
            metric,
            source,
            reference,
            top: BTreeMap::new(),
            tail: Remainder::default(),
        })
    }

    pub fn push(&mut self, item: Candidate) -> io::Result<()> {
        let rank = (
            Reverse(amount(item.entry.subtree_bytes.get(self.metric))),
            item.entry.id,
        );
        if self.top.contains_key(&rank) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate indexed map sibling",
            ));
        }
        self.top.insert(rank, item);
        if self.top.len() > self.limit {
            let (rank, evicted) = self.top.pop_last().expect("inserted sibling");
            self.tail
                .add(rank, &evicted, self.metric, self.source, self.reference)?;
        }
        Ok(())
    }

    pub fn top(&self) -> impl Iterator<Item = &Candidate> {
        self.top.values()
    }

    pub fn remainder(&self, standalone: usize) -> io::Result<Remainder> {
        if standalone > self.top.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "standalone count exceeds retained siblings",
            ));
        }
        let mut remainder = self.tail.clone();
        for (&rank, item) in self.top.iter().skip(standalone) {
            remainder.add(rank, item, self.metric, self.source, self.reference)?;
        }
        Ok(remainder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Counts, Coverage};

    fn entry(id: u64, bytes: Bytes) -> Candidate {
        Candidate {
            entry: Entry {
                id: EntryId(id),
                parent: Some(EntryId(1)),
                path: format!("root/{id}").into(),
                kind: EntryKind::File,
                object: None,
                observed_bytes: ByteSizes {
                    apparent: bytes,
                    allocated: bytes,
                },
                subtree_bytes: ByteSizes {
                    apparent: bytes,
                    allocated: bytes,
                },
                descendants: Counts::default(),
                observed_at: None,
                modified_at: None,
                created_at: None,
                coverage: Coverage::Complete,
                stale: false,
            },
            age: AgeSummary::default(),
        }
    }

    #[test]
    fn retains_largest_and_combines_remaining_weights_without_losing_uncertainty() {
        let mut siblings = BoundedSiblings::new(
            2,
            ByteMetric::Apparent,
            AgeSource::Modification,
            SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        for (id, bytes) in [
            (7, Bytes::Known(4)),
            (6, Bytes::Unknown),
            (4, Bytes::Known(10)),
            (2, Bytes::Partial(10)),
            (5, Bytes::Known(3)),
        ] {
            siblings.push(entry(id, bytes)).unwrap();
        }
        assert_eq!(
            siblings.top().map(|item| item.entry.id).collect::<Vec<_>>(),
            vec![EntryId(2), EntryId(4)]
        );
        let remainder = siblings.remainder(1).unwrap();
        assert_eq!(remainder.count, 4);
        assert_eq!(remainder.area, 17);
        assert_eq!(remainder.weight(), Bytes::Partial(17));
        assert_eq!(remainder.first.unwrap().1, EntryId(4));
        assert!(siblings.remainder(3).is_err());
    }

    #[test]
    fn remainder_preserves_saturated_and_unknown_totals() {
        let mut siblings = BoundedSiblings::new(
            1,
            ByteMetric::Apparent,
            AgeSource::Modification,
            SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        for (id, bytes) in [
            (2, Bytes::Known(u64::MAX)),
            (3, Bytes::Known(u64::MAX)),
            (4, Bytes::Known(1)),
        ] {
            siblings.push(entry(id, bytes)).unwrap();
        }
        let all = siblings.remainder(0).unwrap();
        assert_eq!(all.area, u128::from(u64::MAX) * 2 + 1);
        assert_eq!(all.weight(), Bytes::Partial(u64::MAX));
        let mut unknown = BoundedSiblings::new(
            1,
            ByteMetric::Apparent,
            AgeSource::Modification,
            SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        unknown.push(entry(2, Bytes::Unknown)).unwrap();
        assert_eq!(unknown.remainder(0).unwrap().weight(), Bytes::Unknown);
    }
}
