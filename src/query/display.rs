use std::time::SystemTime;

use crate::{
    map::{Glyphs, escape_label},
    snapshot::{Bytes, EntryKind, SnapshotTimes},
};

use super::Hit;

pub fn time(value: Option<SystemTime>) -> String {
    value.map_or_else(
        || "unknown".into(),
        |value| {
            SnapshotTimes {
                started_at: value,
                finished_at: value,
                reference_at: value,
            }
            .format_reference_utc()
        },
    )
}

pub fn bytes(value: Bytes) -> String {
    match value {
        Bytes::Known(value) => value.to_string(),
        Bytes::Partial(value) => format!("{value}+"),
        Bytes::Unknown => "unknown".into(),
    }
}

impl Hit {
    pub fn kind(&self) -> &'static str {
        match self.indexed.entry.kind {
            EntryKind::File => "file",
            EntryKind::Directory => "directory",
            EntryKind::Symlink => "symlink",
            EntryKind::Other => "other",
        }
    }

    pub fn reason(&self, glyphs: Glyphs) -> String {
        let matched = self.matched.label();
        self.candidate_reason.as_ref().map_or_else(
            || matched.to_string(),
            |evidence| format!("{matched}, {}", escape_label(evidence.as_ref(), glyphs)),
        )
    }

    pub fn freshness(&self) -> String {
        let entry = &self.indexed.entry;
        let state = if entry.stale { "stale" } else { "last known" };
        format!(
            "{state}, {} coverage, observed {}",
            entry.coverage.as_str(),
            time(entry.observed_at)
        )
    }
}
