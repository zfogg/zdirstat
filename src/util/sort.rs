//! Shared deterministic sorting for filesystem entries and reviewed selections.

use std::{cmp::Ordering, path::Path, time::SystemTime};

use crate::snapshot::{ByteMetric, Bytes, Entry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    SelectedFirst,
    SelectedLast,
    SizeLargest,
    SizeSmallest,
    ModifiedNewest,
    ModifiedOldest,
    CreatedNewest,
    CreatedOldest,
}

impl SortOrder {
    pub fn next_review(self) -> Self {
        match self {
            Self::SelectedFirst => Self::SelectedLast,
            Self::SelectedLast => Self::SizeLargest,
            Self::SizeLargest => Self::SizeSmallest,
            Self::SizeSmallest => Self::ModifiedNewest,
            Self::ModifiedNewest => Self::ModifiedOldest,
            Self::ModifiedOldest => Self::CreatedNewest,
            Self::CreatedNewest => Self::CreatedOldest,
            Self::CreatedOldest => Self::SelectedFirst,
        }
    }

    pub fn next_files(self) -> Self {
        match self {
            Self::SelectedFirst | Self::SelectedLast | Self::CreatedOldest => Self::SizeLargest,
            other => other.next_review(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SelectedFirst => "Selected first",
            Self::SelectedLast => "Selected last",
            Self::SizeLargest => "Size largest",
            Self::SizeSmallest => "Size smallest",
            Self::ModifiedNewest => "Modified newest",
            Self::ModifiedOldest => "Modified oldest",
            Self::CreatedNewest => "Created newest",
            Self::CreatedOldest => "Created oldest",
        }
    }
}

/// Values used by both the tree and the frozen cleanup review.
pub trait SortableEntry {
    fn sort_path(&self) -> &Path;
    fn sort_size(&self, metric: ByteMetric) -> Bytes;
    fn sort_modified(&self) -> Option<SystemTime>;
    fn sort_created(&self) -> Option<SystemTime>;
    fn sort_selected(&self) -> Option<usize> {
        None
    }
}

impl SortableEntry for Entry {
    fn sort_path(&self) -> &Path {
        &self.path
    }
    fn sort_size(&self, metric: ByteMetric) -> Bytes {
        self.subtree_bytes.get(metric)
    }
    fn sort_modified(&self) -> Option<SystemTime> {
        self.modified_at
    }
    fn sort_created(&self) -> Option<SystemTime> {
        self.created_at
    }
}

fn optional<T: Ord>(left: Option<T>, right: Option<T>, descending: bool) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => {
            if descending {
                right.cmp(&left)
            } else {
                left.cmp(&right)
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

pub fn compare<T: SortableEntry + ?Sized>(
    left: &T,
    right: &T,
    order: SortOrder,
    metric: ByteMetric,
) -> Ordering {
    let measured = |value| match value {
        Bytes::Known(value) | Bytes::Partial(value) => Some(value),
        Bytes::Unknown => None,
    };
    let result = match order {
        SortOrder::SelectedFirst => optional(left.sort_selected(), right.sort_selected(), false),
        SortOrder::SelectedLast => optional(left.sort_selected(), right.sort_selected(), true),
        SortOrder::SizeLargest => optional(
            measured(left.sort_size(metric)),
            measured(right.sort_size(metric)),
            true,
        ),
        SortOrder::SizeSmallest => optional(
            measured(left.sort_size(metric)),
            measured(right.sort_size(metric)),
            false,
        ),
        SortOrder::ModifiedNewest => optional(left.sort_modified(), right.sort_modified(), true),
        SortOrder::ModifiedOldest => optional(left.sort_modified(), right.sort_modified(), false),
        SortOrder::CreatedNewest => optional(left.sort_created(), right.sort_created(), true),
        SortOrder::CreatedOldest => optional(left.sort_created(), right.sort_created(), false),
    };
    result.then_with(|| left.sort_path().cmp(right.sort_path()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Item(&'static str, Option<u64>, Option<u64>, Option<usize>);

    impl SortableEntry for Item {
        fn sort_path(&self) -> &Path {
            Path::new(self.0)
        }
        fn sort_size(&self, _: ByteMetric) -> Bytes {
            self.1.map_or(Bytes::Unknown, Bytes::Known)
        }
        fn sort_modified(&self) -> Option<SystemTime> {
            self.2
                .map(|n| SystemTime::UNIX_EPOCH + Duration::from_secs(n))
        }
        fn sort_created(&self) -> Option<SystemTime> {
            self.sort_modified()
        }
        fn sort_selected(&self) -> Option<usize> {
            self.3
        }
    }

    #[test]
    fn cycles_keep_unknown_values_last_and_selection_order_explicit() {
        let mut items = [
            Item("unknown", None, None, None),
            Item("first", Some(1), Some(1), Some(0)),
            Item("second", Some(2), Some(2), Some(1)),
        ];
        for (order, expected) in [
            (SortOrder::SelectedFirst, ["first", "second", "unknown"]),
            (SortOrder::SelectedLast, ["second", "first", "unknown"]),
            (SortOrder::SizeLargest, ["second", "first", "unknown"]),
            (SortOrder::SizeSmallest, ["first", "second", "unknown"]),
            (SortOrder::ModifiedNewest, ["second", "first", "unknown"]),
            (SortOrder::ModifiedOldest, ["first", "second", "unknown"]),
            (SortOrder::CreatedNewest, ["second", "first", "unknown"]),
            (SortOrder::CreatedOldest, ["first", "second", "unknown"]),
        ] {
            items.sort_by(|a, b| compare(a, b, order, ByteMetric::Apparent));
            assert_eq!(items.each_ref().map(|item| item.0), expected);
        }
        assert_eq!(
            SortOrder::CreatedOldest.next_review(),
            SortOrder::SelectedFirst
        );
        assert_eq!(
            SortOrder::CreatedOldest.next_files(),
            SortOrder::SizeLargest
        );
    }
}
