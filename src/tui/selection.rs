use std::collections::HashSet;

use crate::{
    accounting::{incomplete, sum},
    cleanup::CleanupSelection,
    snapshot::{ByteMetric, ByteSizes, Bytes, Counts, Coverage, EntryId, EntryKind, Snapshot},
    util::format::{ByteUnits, format_pretty_bytes},
};

#[derive(Clone, Copy)]
pub(super) struct SelectionSummary {
    files: u64,
    directories: u64,
    other: u64,
    type_groups: u64,
    unresolved: usize,
    sizes: ByteSizes,
}

impl SelectionSummary {
    pub(super) fn bytes(self, metric: ByteMetric) -> Bytes {
        self.sizes.get(metric)
    }

    pub(super) fn pending(selection: &CleanupSelection, type_groups: usize) -> Option<Self> {
        let marks = selection.filesystem();
        if marks.is_empty() && type_groups == 0 {
            return None;
        }
        let files = marks
            .iter()
            .filter(|mark| mark.kind() == EntryKind::File)
            .count();
        let directories = marks
            .iter()
            .filter(|mark| mark.kind() == EntryKind::Directory)
            .count();
        Some(Self {
            files: files as u64,
            directories: directories as u64,
            other: (marks.len() - files - directories) as u64,
            type_groups: type_groups as u64,
            unresolved: 0,
            sizes: ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
        })
    }

    pub(super) fn untrusted(
        selection: &CleanupSelection,
        type_groups: usize,
        unresolved: usize,
    ) -> Option<Self> {
        Self::pending(selection, type_groups).map(|mut summary| {
            summary.unresolved = unresolved;
            summary
        })
    }

    pub(super) fn indexed(result: &crate::index::selection::SelectionResult) -> Self {
        Self {
            files: result.files,
            directories: result.directories,
            other: result.other,
            type_groups: 0,
            unresolved: usize::try_from(result.unresolved).unwrap_or(usize::MAX),
            sizes: result.sizes,
        }
    }

    pub(super) fn from_counts(counts: Counts, sizes: ByteSizes) -> Self {
        Self {
            files: counts.files,
            directories: counts.directories,
            other: 0,
            type_groups: 0,
            unresolved: 0,
            sizes,
        }
    }

    pub fn new(
        snapshot: &Snapshot,
        selection: &CleanupSelection,
        resolved: &HashSet<EntryId>,
    ) -> Option<Self> {
        let marks = selection.filesystem();
        if marks.is_empty() {
            return None;
        }
        let files = marks
            .iter()
            .filter(|mark| mark.kind() == EntryKind::File)
            .count();
        let directories = marks
            .iter()
            .filter(|mark| mark.kind() == EntryKind::Directory)
            .count();
        let unresolved = marks.len().saturating_sub(resolved.len());
        // Snapshot subtree totals already account for hard links. Summing only
        // the outermost marked paths gives the same accounting over their union.
        let sizes = resolved
            .iter()
            .filter_map(|id| snapshot.entry(*id))
            .filter(|entry| {
                !std::iter::successors(entry.parent, |id| snapshot.entry(*id)?.parent)
                    .any(|id| resolved.contains(&id))
            })
            .map(|entry| {
                if entry.stale || entry.coverage != Coverage::Complete {
                    incomplete(entry.subtree_bytes)
                } else {
                    entry.subtree_bytes
                }
            })
            .reduce(|left, right| ByteSizes {
                apparent: sum(left.apparent, right.apparent),
                allocated: sum(left.allocated, right.allocated),
            })
            .unwrap_or(ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            });
        let sizes = if unresolved == 0 {
            sizes
        } else {
            incomplete(sizes)
        };
        Some(Self {
            files: files as u64,
            directories: directories as u64,
            other: (marks.len() - files - directories) as u64,
            type_groups: 0,
            unresolved,
            sizes,
        })
    }

    pub fn counts(self) -> String {
        let others = if self.other > 0 {
            format!(" | {} other", self.other)
        } else {
            String::new()
        };
        let groups = if self.type_groups > 0 {
            let label = if self.type_groups == 1 {
                "file type"
            } else {
                "file types"
            };
            format!(" | {} {label}", self.type_groups)
        } else {
            String::new()
        };
        let files = if self.files == 1 { "file" } else { "files" };
        let directories = if self.directories == 1 {
            "directory"
        } else {
            "directories"
        };
        format!(
            "{} {files} | {} {directories}{others}{groups}",
            self.files, self.directories
        )
    }

    pub(super) fn bytes(self, metric: ByteMetric) -> Bytes {
        self.sizes.get(metric)
    }

    pub fn size(self, metric: ByteMetric, compact: bool) -> String {
        let (short, long) = match metric {
            ByteMetric::Apparent => ("App", "Apparent"),
            ByteMetric::Allocated => ("Alloc", "Allocated"),
        };
        let metric_label = if compact { short } else { long };
        match self.sizes.get(metric) {
            Bytes::Known(bytes) => format!(
                "{metric_label} {}",
                format_pretty_bytes(bytes.into(), ByteUnits::Iec)
            ),
            Bytes::Partial(bytes) => {
                let size = format_pretty_bytes(bytes.into(), ByteUnits::Iec);
                let suffix = if compact { "+" } else { " (partial)" };
                format!("{metric_label} {size}{suffix}")
            }
            Bytes::Unknown => format!("{metric_label} unavailable"),
        }
    }

    pub fn unresolved(self) -> Option<String> {
        (self.unresolved > 0).then(|| format!("{} unresolved", self.unresolved))
    }

    pub fn compact(self, metric: ByteMetric) -> String {
        let other = if self.other > 0 {
            format!(" {} other", self.other)
        } else {
            String::new()
        };
        let groups = if self.type_groups > 0 {
            format!(" {} types", self.type_groups)
        } else {
            String::new()
        };
        format!(
            "Selection {}f {}d{other}{groups} | {}",
            self.files,
            self.directories,
            self.size(metric, true)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{fs, ops::ControlFlow, sync::Arc};

    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend, layout::Rect};

    use crate::{
        map::TileId,
        palette::{ColorDepth, TerminalPalette, Theme},
        scan::NativeSnapshotProvider,
        snapshot::ByteAttribution,
        tui::{
            MapApp, Options, Outcome, TerminalMapSource,
            cleanup::toggle_path,
            input::{Action, Context},
        },
    };

    #[test]
    fn pending_types_only_stays_visible_with_unknown_bytes() {
        let summary = SelectionSummary::pending(&CleanupSelection::default(), 2).unwrap();
        assert!(summary.counts().contains("2 file types"));
        assert!(
            summary
                .size(ByteMetric::Apparent, false)
                .contains("unavailable")
        );
        assert!(SelectionSummary::pending(&CleanupSelection::default(), 0).is_none());
        let untrusted = SelectionSummary::untrusted(&CleanupSelection::default(), 2, 2).unwrap();
        assert_eq!(untrusted.unresolved().as_deref(), Some("2 unresolved"));
        assert_eq!(
            untrusted.size(ByteMetric::Allocated, false),
            "Allocated unavailable"
        );
        let partly_unresolved =
            SelectionSummary::untrusted(&CleanupSelection::default(), 2, 1).unwrap();
        assert_eq!(
            partly_unresolved.unresolved().as_deref(),
            Some("1 unresolved")
        );
        assert_eq!(
            partly_unresolved.size(ByteMetric::Apparent, false),
            "Apparent unavailable"
        );
    }

    fn render(app: &mut MapApp<'_, TerminalMapSource>, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| app.draw(frame, 2.0).unwrap())
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(usize::from(width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn mark(app: &mut MapApp<'_, TerminalMapSource>, selection: &mut CleanupSelection) {
        let key = if app.input.key_label(Context::Map, Action::ToggleMark) == "Tab" {
            KeyCode::Tab
        } else {
            KeyCode::Char(' ')
        };
        let outcome = app
            .event(
                Event::Key(KeyEvent::new(key, KeyModifiers::NONE)),
                Rect::new(0, 0, 120, 40),
                2.0,
            )
            .unwrap();
        assert_eq!(outcome, Outcome::Flag);
        let entry = app.active_entry().unwrap();
        toggle_path(selection, &app.snapshot, entry.id, vec![]);
        app.sync_selection(selection);
    }

    #[test]
    fn selection_sizes_use_iec_units_without_losing_partial_or_unknown_states() {
        let summary = SelectionSummary {
            files: 1,
            directories: 0,
            other: 0,
            type_groups: 0,
            unresolved: 0,
            sizes: ByteSizes {
                apparent: Bytes::Known(1536),
                allocated: Bytes::Partial(1024 * 1024),
            },
        };
        assert_eq!(
            summary.size(ByteMetric::Apparent, false),
            "Apparent 1.5 KiB"
        );
        assert_eq!(
            summary.compact(ByteMetric::Allocated),
            "Selection 1f 0d | Alloc 1.0 MiB+"
        );
        assert_eq!(
            summary.size(ByteMetric::Allocated, false),
            "Allocated 1.0 MiB (partial)"
        );
    }

    #[test]
    fn marks_show_the_union_in_wide_and_narrow_details_across_navigation_and_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let folder_path = root.join("a-marked");
        let other_path = root.join("z-elsewhere");
        fs::create_dir(&folder_path).unwrap();
        fs::create_dir(&other_path).unwrap();
        let child_path = folder_path.join("file");
        fs::write(&child_path, b"12345").unwrap();
        let alias_path = other_path.join("alias");
        fs::hard_link(&child_path, &alias_path).unwrap();
        let scanner = NativeSnapshotProvider;
        let snapshot = Arc::new(
            scanner
                .scan(&root, None, |_| ControlFlow::Continue(()))
                .unwrap(),
        );
        let at =
            |path: &std::path::Path| snapshot.entries().find(|entry| entry.path == path).unwrap();
        let (folder, child, alias) = (at(&folder_path), at(&child_path), at(&alias_path));
        assert_eq!(alias.subtree_bytes.apparent, Bytes::Known(0));
        let Bytes::Known(folder_size) = folder.subtree_bytes.apparent else {
            panic!("marked subtree has usable sizes")
        };
        let options = Options {
            metric: ByteMetric::Apparent,
            ..Options::default()
        };
        let renderer = TerminalMapSource::new(TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::Monochrome,
        });
        let mut app = MapApp::shared(snapshot.clone(), options, renderer);
        app.input.set_workspace_available(true, true);
        let mut selection = CleanupSelection::default();
        app.select(TileId::Entry(folder.id));
        mark(&mut app, &mut selection);
        for id in [child.id, alias.id] {
            app.jump(id);
            mark(&mut app, &mut selection);
        }
        assert_eq!(app.state().root(), at(&other_path).id);
        let wide = render(&mut app, 120, 40);
        assert!(
            wide.contains("Selection") && wide.contains("2 files | 1 directory"),
            "{wide}"
        );
        assert!(
            wide.contains(&format!("Apparent {folder_size} B")),
            "{wide}"
        );
        let narrow = render(&mut app, 40, 12);
        assert!(narrow.contains("Selection 2f 1d | App"), "{narrow}");

        fs::write(&child_path, b"12345678").unwrap();
        let refreshed = scanner
            .scan(&root, Some(&snapshot), |_| ControlFlow::Continue(()))
            .unwrap();
        app.replace_snapshot(Arc::new(refreshed));
        app.sync_selection(&selection);
        let wide = render(&mut app, 120, 40);
        assert!(
            wide.contains(&format!("Apparent {} B", folder_size + 3)),
            "{wide}"
        );
        for id in [alias.id, child.id] {
            app.jump(id);
            mark(&mut app, &mut selection);
        }
        app.jump(snapshot.root().id);
        app.select(TileId::Entry(folder.id));
        mark(&mut app, &mut selection);
        assert!(selection.filesystem().is_empty());
        assert!(!render(&mut app, 120, 40).contains("Selection"));

        let mut marked = CleanupSelection::default();
        toggle_path(&mut marked, &snapshot, child.id, vec![]);
        let mut entries: Vec<_> = snapshot.entries().cloned().collect();
        let unmeasured = entries
            .iter_mut()
            .find(|entry| entry.id == child.id)
            .unwrap();
        unmeasured.subtree_bytes.apparent = Bytes::Unknown;
        let partial = Snapshot::new(
            snapshot.root().id,
            entries,
            snapshot.times(),
            ByteAttribution::OncePerObject,
            vec![],
        )
        .unwrap();
        let resolved = HashSet::from([child.id]);
        let summary = SelectionSummary::new(&partial, &marked, &resolved).unwrap();
        assert_eq!(
            summary.size(ByteMetric::Apparent, false),
            "Apparent unavailable"
        );
        let mut mixed = marked;
        toggle_path(&mut mixed, &snapshot, alias.id, vec![]);
        let summary = SelectionSummary::new(&snapshot, &mixed, &resolved).unwrap();
        assert_eq!(
            summary.size(ByteMetric::Apparent, false),
            "Apparent 5 B (partial)"
        );
        assert_eq!(summary.unresolved().as_deref(), Some("1 unresolved"));
    }
}
