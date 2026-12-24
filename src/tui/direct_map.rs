//! Bounded directory replays for the provisional direct-MFT map.
use std::{future::Future, io, time::Duration};

use crate::{
    api::{self, direct_traversal_stage::DirectoryPass},
    index::{self, IndexedEntry},
    map::MapDirectorySource,
    snapshot::EntryKind,
};

use super::direct_totals::DirectReadTotals;

fn index_error(error: api::Error) -> index::Error {
    let kind = if matches!(error, api::Error::Cancelled) {
        io::ErrorKind::Interrupted
    } else {
        io::ErrorKind::Other
    };
    index::Error::Scan(io::Error::new(kind, error))
}

/// A replay is complete only if it visits every page and verifies the source
/// generation before and after the read. Implementations must run off the UI thread.
trait DirectoryReplay {
    fn visit(
        &self,
        handle: &api::DirectDirectoryHandle,
        directory: &IndexedEntry,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
    ) -> Result<(), index::Error>;
}

struct ClientReplay<'a> {
    client: &'a api::Client,
}

async fn cancellable<T>(
    cancel: &dyn Fn() -> bool,
    future: impl Future<Output = Result<T, api::Error>>,
) -> Result<T, api::Error> {
    tokio::pin!(future);
    loop {
        if cancel() {
            return Err(api::Error::Cancelled);
        }
        tokio::select! {
            result = &mut future => {
                if cancel() { return Err(api::Error::Cancelled); }
                return result;
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
}

impl DirectoryReplay for ClientReplay<'_> {
    fn visit(
        &self,
        handle: &api::DirectDirectoryHandle,
        directory: &IndexedEntry,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
    ) -> Result<(), index::Error> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(index::Error::Invalid(
                "direct map replay must run outside an async runtime",
            ));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            cancellable(
                cancel,
                self.client
                    .verify_direct_mft_root(&handle.root, &handle.instance),
            )
            .await
            .map_err(index_error)?;
            let mut pager = api::DirectDirectoryPager::new(
                handle.root.clone(),
                Some(directory.entry.id),
                Some(handle.instance.clone()),
                256,
            )
            .map_err(index_error)?;
            while let Some(page) = cancellable(cancel, pager.next_page(self.client))
                .await
                .map_err(index_error)?
            {
                for entry in page.entries {
                    if cancel() {
                        return Err(index_error(api::Error::Cancelled));
                    }
                    visit(entry)?;
                }
            }
            cancellable(
                cancel,
                self.client
                    .verify_direct_mft_root(&handle.root, &handle.instance),
            )
            .await
            .map_err(index_error)?;
            Ok(())
        })
    }
}

struct DirectMapSource<'a, R> {
    totals: &'a DirectReadTotals,
    handle: api::DirectDirectoryHandle,
    generation: (u64, u64),
    replay: R,
}

impl<'a> DirectMapSource<'a, ClientReplay<'a>> {
    fn new(
        totals: &'a DirectReadTotals,
        handle: api::DirectDirectoryHandle,
        client: &'a api::Client,
    ) -> Result<Self, api::Error> {
        let generation = totals.settled_generation()?;
        totals.stage_for_generation(&handle, generation)?;
        Ok(Self {
            totals,
            handle,
            generation,
            replay: ClientReplay { client },
        })
    }
}

impl<R: DirectoryReplay> MapDirectorySource for DirectMapSource<'_, R> {
    fn visit_children(
        &self,
        directory: &IndexedEntry,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
    ) -> Result<(), index::Error> {
        if directory.entry.kind != EntryKind::Directory {
            return Err(index::Error::Invalid(
                "direct map source requires a directory",
            ));
        }
        let projected = self
            .totals
            .project_settled_entry(directory, self.generation, cancel)
            .map_err(index_error)?;
        if projected != *directory {
            return Err(index_error(api::Error::DirectResnapshot));
        }
        let stage = self
            .totals
            .stage_for_generation(&self.handle, self.generation)
            .map_err(index_error)?;
        let mut pass =
            DirectoryPass::begin(stage, directory.entry.id, directory.entry.path.clone())
                .map_err(index_error)?;
        self.replay
            .visit(&self.handle, directory, cancel, &mut |raw| {
                pass.record(&raw.entry, cancel).map_err(index_error)?;
                let entry = self
                    .totals
                    .project_settled_entry(&raw, self.generation, cancel)
                    .map_err(index_error)?;
                visit(entry)
            })?;
        pass.finish(cancel).map_err(index_error)?;
        self.totals
            .stage_for_generation(&self.handle, self.generation)
            .map_err(index_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{
            direct_mft::{DirectContinuity, LinkIdentity, ObservedLink},
            direct_snapshot::DirectReadObserver,
        },
        map::{LayoutRect, LayoutRequest, SourceDirectory, Treemap},
        snapshot::{ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId},
    };
    use std::{
        cell::Cell,
        sync::{Arc, Mutex},
        time::SystemTime,
    };

    struct FakeReplay {
        items: Vec<IndexedEntry>,
        calls: Cell<usize>,
        omit_second: bool,
    }
    impl DirectoryReplay for FakeReplay {
        fn visit(
            &self,
            _: &api::DirectDirectoryHandle,
            _: &IndexedEntry,
            _: &dyn Fn() -> bool,
            visit: &mut dyn FnMut(IndexedEntry) -> Result<(), index::Error>,
        ) -> Result<(), index::Error> {
            let call = self.calls.get();
            self.calls.set(call + 1);
            for item in self.items.iter().take(if self.omit_second && call == 1 {
                0
            } else {
                self.items.len()
            }) {
                visit(item.clone())?;
            }
            Ok(())
        }
    }

    #[test]
    fn map_replays_settled_entries_and_rejects_changed_passes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let protected = crate::index::preview::PreviewDirectory::create(None).unwrap();
        let handle = api::DirectDirectoryHandle {
            root: root.clone(),
            path: root.clone(),
            id: EntryId(1),
            instance: "0123456789abcdef0123456789abcdef".into(),
            continuity: DirectContinuity::Observed,
        };
        let file = ObservedLink {
            id: 2,
            parent_id: 1,
            link: LinkIdentity {
                parent: 1,
                reference: 2,
                name: "file".into(),
            },
            observation: crate::scan::Observation {
                path: root.join("file"),
                kind: EntryKind::File,
                object: None,
                links: Some(1),
                bytes: ByteSizes {
                    apparent: Bytes::Known(10),
                    allocated: Bytes::Known(10),
                },
                observed_at: SystemTime::UNIX_EPOCH,
                modified_at: None,
                created_at: None,
            },
        }
        .into_provisional_indexed();
        let totals = DirectReadTotals::with_hardlink_settlement(&handle);
        totals.begin(&handle).unwrap();
        let mut stage = crate::api::direct_traversal_stage::DirectTraversalStage::new(
            handle.id,
            &root,
            protected.path(),
        )
        .unwrap();
        stage
            .append(handle.id, std::slice::from_ref(&file), 0)
            .unwrap();
        totals.attach_stage(Arc::new(Mutex::new(stage))).unwrap();
        totals.page(std::slice::from_ref(&file)).unwrap();
        assert!(totals.finish_batch(256).unwrap());
        let generation = totals.settled_generation().unwrap();
        let unknown = ByteSizes {
            apparent: Bytes::Unknown,
            allocated: Bytes::Unknown,
        };
        let raw_root = IndexedEntry {
            entry: Entry {
                id: handle.id,
                parent: None,
                path: root,
                kind: EntryKind::Directory,
                object: None,
                observed_bytes: unknown,
                subtree_bytes: unknown,
                descendants: Counts::default(),
                observed_at: None,
                modified_at: None,
                created_at: None,
                coverage: Coverage::Partial,
                stale: false,
            },
            links: None,
            direct_coverage: Coverage::Partial,
            newest_file_mtime: None,
            earliest_file_birth: None,
        };
        let root = totals
            .project_settled_entry(&raw_root, generation, &|| false)
            .unwrap();
        let source = DirectMapSource {
            totals: &totals,
            handle: handle.clone(),
            generation,
            replay: FakeReplay {
                items: vec![file.clone()],
                calls: Cell::new(0),
                omit_second: false,
            },
        };
        let request = LayoutRequest {
            root: handle.id,
            metric: ByteMetric::Apparent,
            bounds: LayoutRect {
                left: 0.0,
                top: 0.0,
                right: 40.0,
                bottom: 20.0,
            },
        };
        let layout = Treemap::with_minimum_footprint(1, 1)
            .one_level()
            .layout_source_directory(
                SourceDirectory {
                    directory: root.clone(),
                    reference_at: SystemTime::now(),
                    source: &source,
                    max_children: 10,
                },
                request,
                10,
                &|| false,
            )
            .unwrap();
        assert!(!layout.layout.tiles.is_empty());
        assert_eq!(source.replay.calls.get(), 2);
        let tree = Treemap::with_minimum_footprint(1, 1)
            .layout_source_tree(
                SourceDirectory {
                    directory: root.clone(),
                    reference_at: SystemTime::now(),
                    source: &source,
                    max_children: 10,
                },
                request,
                10,
                &|| false,
            )
            .unwrap();
        assert!(tree.entries.contains_key(&EntryId(2)));
        assert_eq!(tree.unknown_count, None);
        let changed = DirectMapSource {
            totals: &totals,
            handle,
            generation,
            replay: FakeReplay {
                items: vec![file],
                calls: Cell::new(0),
                omit_second: true,
            },
        };
        assert!(
            Treemap::with_minimum_footprint(1, 1)
                .one_level()
                .layout_source_directory(
                    SourceDirectory {
                        directory: root.clone(),
                        reference_at: SystemTime::now(),
                        source: &changed,
                        max_children: 10
                    },
                    request,
                    10,
                    &|| false
                )
                .is_err()
        );
        totals.invalidate();
        assert!(
            source
                .visit_children(&root, &|| false, &mut |_| Ok(()))
                .is_err()
        );
    }
}
