use crate::{
    operation_metrics::{Level, Size},
    telemetry::{self, KeyValue, Operation, Severity},
};

static GROUPS: Size = Size::new("zdirstat.file_types.groups", "{group}");
static FILES: Size = Size::new("zdirstat.file_types.files", "{file}");
static VISIBLE_GROUPS: Level = Level::new("zdirstat.file_types.groups.visible", "{group}");
static MARKED_GROUPS: Level = Level::new("zdirstat.file_types.groups.marked", "{group}");
static TARGETS: Size = Size::new("zdirstat.file_types.review.targets", "{entry}");

/// The fixed vocabulary for input sources on file type instruments.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Source {
    Local,
    CommittedSnapshot,
    Archive,
    Sqlite,
    LegacySqlite,
    Remote,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Dimensions {
    pub(super) source: Source,
    pub(super) subtree: bool,
}

impl Dimensions {
    fn attributes(self) -> [KeyValue; 2] {
        let source = match self.source {
            Source::Local => "local",
            Source::CommittedSnapshot => "committed_snapshot",
            Source::Archive => "archive",
            Source::Sqlite => "sqlite",
            Source::LegacySqlite => "sqlite_legacy",
            Source::Remote => "remote",
        };
        [
            KeyValue::new("file_types.source", source),
            KeyValue::new(
                "file_types.scope",
                if self.subtree { "subtree" } else { "root" },
            ),
        ]
    }

    pub(crate) fn operation(self, name: &'static str) -> Option<Operation> {
        telemetry::enabled().then(|| telemetry::operation_with_attributes(name, &self.attributes()))
    }

    pub(super) fn built(self, groups: usize, files: usize) {
        let attributes = self.attributes();
        GROUPS.record(groups as u64, &attributes);
        FILES.record(files as u64, &attributes);
    }

    pub(crate) fn panel_groups(self, visible: usize, marked: usize) {
        let attributes = self.attributes();
        VISIBLE_GROUPS.record(visible as u64, &attributes);
        MARKED_GROUPS.record(marked as u64, &attributes);
    }

    pub(crate) fn review_targets(self, operation: &Operation, count: usize) {
        let attributes = self.attributes();
        TARGETS.record(count as u64, &attributes);
        let [source, scope] = attributes;
        operation.event(
            Severity::Info,
            "file_types.review.resolved",
            &[
                source,
                scope,
                KeyValue::new("file_types.target_count", count as i64),
            ],
        );
    }
}
