use std::io;

use ratatui::buffer::Buffer;
use zdirstat::snapshot::{ByteSizes, Bytes, Entry, EntryKind, InvalidSnapshot, Snapshot};

const GROWTH: u64 = 1024;

/// Apply ordered size changes in place, then freeze a snapshot for each draw batch.
pub struct RevisionModel<'a> {
    fixture: &'a Snapshot,
    entries: Vec<Entry>,
    file_and_ancestors: Vec<usize>,
    latest: u32,
}

impl<'a> RevisionModel<'a> {
    pub fn new(fixture: &'a Snapshot) -> io::Result<Self> {
        let entries: Vec<_> = fixture.entries().cloned().collect();
        let index = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let Bytes::Known(allocated) = entry.subtree_bytes.allocated else {
                    return None;
                };
                (entry.kind == EntryKind::File
                    && entry.object.is_none()
                    && matches!(entry.subtree_bytes.apparent, Bytes::Known(_)))
                .then_some((index, allocated))
            })
            .max_by_key(|&(_, allocated)| allocated)
            .map(|(index, _)| index)
            .ok_or_else(|| io::Error::other("fixture needs a measured, unlinked file"))?;
        let mut file_and_ancestors = vec![index];
        let mut parent = entries[index].parent;
        while let Some(id) = parent {
            let index = entries
                .iter()
                .position(|entry| entry.id == id)
                .expect("fixture ancestry");
            file_and_ancestors.push(index);
            parent = entries[index].parent;
        }
        Ok(Self {
            fixture,
            entries,
            file_and_ancestors,
            latest: 0,
        })
    }

    pub fn latest(&self) -> u32 {
        self.latest
    }

    pub fn apply(&mut self, revision: u32) -> io::Result<()> {
        if revision != self.latest + 1 {
            return Err(io::Error::other("out-of-order revision"));
        }
        let delta = GROWTH + u64::from(revision);
        let file = &mut self.entries[self.file_and_ancestors[0]];
        file.observed_bytes = grow(file.observed_bytes, delta);
        for &index in &self.file_and_ancestors {
            let entry = &mut self.entries[index];
            entry.subtree_bytes = grow(entry.subtree_bytes, delta);
        }
        self.latest = revision;
        Ok(())
    }

    pub fn snapshot(&self) -> Result<Snapshot, InvalidSnapshot> {
        Snapshot::new(
            self.fixture.root().id,
            self.entries.iter().cloned(),
            self.fixture.times(),
            self.fixture.attribution(),
            self.fixture.issues().to_vec(),
        )
    }

    pub fn verify_visible_totals(&self, buffer: &Buffer) -> io::Result<()> {
        // Sum the scheduled deltas independently of the in-place model updates.
        let n = u64::from(self.latest);
        let expected = grow(
            self.fixture.root().subtree_bytes,
            GROWTH * n + n * (n + 1) / 2,
        );
        let caption = match expected.apparent {
            Bytes::Known(bytes) => format!("App {bytes} B |"),
            Bytes::Partial(bytes) => format!("App {bytes} B partial |"),
            Bytes::Unknown => return Err(io::Error::other("fixture needs apparent root bytes")),
        };
        let area = buffer.area;
        let visible = (area.top()..area.bottom()).any(|row| {
            let line: String = (area.left()..area.right())
                .map(|column| buffer[(column, row)].symbol())
                .collect();
            line.contains(&caption)
        });
        if !visible {
            return Err(io::Error::other(format!(
                "revision {} was drawn without the expected root details: {caption}",
                self.latest
            )));
        }
        Ok(())
    }
}

fn grow(sizes: ByteSizes, amount: u64) -> ByteSizes {
    let increase = |bytes| match bytes {
        Bytes::Known(total) => Bytes::Known(total + amount),
        Bytes::Partial(total) => Bytes::Partial(total + amount),
        Bytes::Unknown => Bytes::Unknown,
    };
    ByteSizes {
        apparent: increase(sizes.apparent),
        allocated: increase(sizes.allocated),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ratatui::{Terminal, backend::TestBackend};
    use zdirstat::{
        palette::{ColorDepth, TerminalPalette, Theme},
        snapshot::Bytes,
        tui::{MapApp, Options, TerminalMapSource},
    };

    use super::RevisionModel;
    use crate::scenarios;

    #[test]
    fn coalesced_changes_update_file_rollups_and_visible_details() {
        let fixture = scenarios::crowded_snapshot(Path::new("crowded-fixture"));
        let mut model = RevisionModel::new(&fixture).unwrap();
        assert!(model.apply(2).is_err());
        model.apply(1).unwrap();
        assert!(model.apply(1).is_err());
        model.apply(2).unwrap();
        model.apply(3).unwrap();
        let snapshot = model.snapshot().unwrap();
        let file = model.entries[model.file_and_ancestors[0]].id;
        assert_eq!(
            snapshot.entry(file).unwrap().subtree_bytes.allocated,
            Bytes::Known(19_462)
        );
        assert_eq!(
            snapshot.root().subtree_bytes.allocated,
            Bytes::Known(39_942)
        );

        let source = TerminalMapSource::new(TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::Monochrome,
        });
        let mut app = MapApp::new(&snapshot, Options::default(), source);
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        terminal
            .draw(|frame| app.draw(frame, 2.0).unwrap())
            .unwrap();
        model
            .verify_visible_totals(terminal.backend().buffer())
            .unwrap();
    }
}
