use super::*;

use std::{fs, ops::ControlFlow};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;

use crate::{
    palette::{ColorDepth, Theme},
    scan::NativeSnapshotProvider,
    tui::Glyphs,
};

#[test]
fn paged_scan_preview_renders_separately_from_the_interactive_map() {
    use crate::snapshot::LocalSnapshotProvider;
    let temp = tempfile::tempdir().unwrap();
    let committed_root = temp.path().join("committed");
    let preview_root = temp.path().join("preview");
    fs::create_dir(&committed_root).unwrap();
    fs::create_dir(committed_root.join("nested")).unwrap();
    fs::create_dir(&preview_root).unwrap();
    fs::write(committed_root.join("existing"), b"old").unwrap();
    fs::write(preview_root.join("discovered"), b"new").unwrap();
    let committed = Arc::new(NativeSnapshotProvider.open(&committed_root).unwrap());
    let preview = Arc::new(
        NativeSnapshotProvider
            .open(&preview_root)
            .unwrap()
            .with_issue(crate::snapshot::ScanIssue {
                path: preview_root.clone(),
                kind: io::ErrorKind::Other,
                message: super::super::local_scan::PREVIEW_PAGE_LIMIT_MESSAGE.into(),
            }),
    );
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut committed_app = MapApp::shared(
        committed.clone(),
        Options::default(),
        TerminalMapSource::new(palette),
    );
    let options = Options {
        read_only: true,
        ..Options::default()
    };
    let mut preview_app = MapApp::shared(preview, options, TerminalMapSource::new(palette));
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let (left, label, right) = paged_preview_layout(Rect::new(0, 0, 100, 30)).unwrap();
    terminal
        .draw(|frame| {
            draw_paged_preview(
                frame,
                &mut committed_app,
                &mut preview_app,
                left,
                label,
                right,
                2.0,
            )
            .unwrap()
        })
        .unwrap();
    assert_eq!(committed_app.painted.area, Some(left));
    assert_eq!(preview_app.painted.area, Some(right));
    assert_eq!(committed_app.snapshot.root().path, committed.root().path);
    let selected = committed_app.state.selection();
    committed_app
        .event(
            Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: right.x + right.width / 2,
                row: right.y + right.height / 2,
                modifiers: KeyModifiers::NONE,
            }),
            left,
            2.0,
        )
        .unwrap();
    assert_eq!(committed_app.state.selection(), selected);
    assert!(committed_app.drag.is_none());
    let text: String = (label.x..label.right())
        .map(|x| terminal.backend().buffer()[(x, label.y)].symbol())
        .collect();
    assert!(text.contains("Scanning preview"));
    assert!(text.contains("partial directory"));
    for y in right.bottom() - 2..right.bottom() {
        assert!(
            (right.x..right.right()).all(|x| terminal.backend().buffer()[(x, y)].symbol() == " ")
        );
    }
    assert!(preview_matches_displayed_directory(
        &committed_app,
        &committed
    ));
    assert!(!preview_matches_displayed_directory(
        &committed_app,
        &preview_app.snapshot
    ));
    let nested = committed
        .entries()
        .find(|entry| entry.path.ends_with("nested"))
        .unwrap()
        .id;
    let nested_preview = committed.subtree(nested).unwrap();
    assert!(committed_app.state.open_directory(&committed, nested));
    assert!(!preview_matches_displayed_directory(
        &committed_app,
        &committed
    ));
    assert!(preview_matches_displayed_directory(
        &committed_app,
        &nested_preview
    ));
    let (top, title, bottom) = paged_preview_layout(Rect::new(0, 0, 35, 14)).unwrap();
    assert!(top.bottom() <= title.y && title.bottom() <= bottom.y);
    assert!(paged_preview_layout(Rect::new(0, 0, 20, 5)).is_none());
}

#[test]
fn stale_local_view_revokes_cleanup_authority_and_quarantines_marks() {
    use crate::snapshot::LocalSnapshotProvider;
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("item"), b"data").unwrap();
    let snapshot = NativeSnapshotProvider.open(temp.path()).unwrap();
    let entry = snapshot
        .entries()
        .find(|entry| entry.path.ends_with("item"))
        .unwrap();
    let mark = FilesystemMark::from_snapshot(&snapshot, entry.id, vec![]).unwrap();
    let authority = crate::cleanup::NativeCleanupRoot::capture(temp.path()).unwrap();
    let mut workspace = Workspace {
        trusted_cleanup_roots: vec![authority.clone()],
        local_scan_authority: Some(LocalScanAuthority {
            root: authority,
            ntfs_mft: false,
        }),
        ..Workspace::default()
    };
    workspace.selection.flag_filesystem(mark);
    invalidate_stale_local_authority(&mut workspace);
    assert!(workspace.local_scan_authority.is_none());
    assert!(workspace.trusted_cleanup_roots.is_empty());
    assert!(workspace.mark_evidence.is_empty());
    assert!(workspace.quarantine_all_marks);
    assert_eq!(workspace.selection.filesystem().len(), 1);
    assert!(workspace.flags_changed);
    let stale = snapshot.stale_copy();
    let plan = workspace
        .selection
        .plan(Some(&stale), CleanupMode::Permanent);
    assert!(plan.rows()[0].blocked.is_some());
}

mod paged_host_races {
    use super::*;
    use crate::{
        api::{DirectoryPage, DirectoryRequest},
        index::IndexedEntry,
        snapshot::{
            ByteAttribution, ByteMetric, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId,
            EntryKind, ObjectId, SnapshotTimes,
        },
        tui::{HistoryDirection, paged_refresh::PagedRefresh},
    };
    use std::{sync::mpsc, time::UNIX_EPOCH};

    pub(super) struct IoTestBackend(pub(super) TestBackend);
    impl ratatui::backend::Backend for IoTestBackend {
        type Error = io::Error;
        fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            self.0.draw(content).unwrap();
            Ok(())
        }
        fn hide_cursor(&mut self) -> io::Result<()> {
            self.0.hide_cursor().unwrap();
            Ok(())
        }
        fn show_cursor(&mut self) -> io::Result<()> {
            self.0.show_cursor().unwrap();
            Ok(())
        }
        fn get_cursor_position(&mut self) -> io::Result<ratatui::layout::Position> {
            Ok(self.0.get_cursor_position().unwrap())
        }
        fn set_cursor_position<P: Into<ratatui::layout::Position>>(
            &mut self,
            p: P,
        ) -> io::Result<()> {
            self.0.set_cursor_position(p).unwrap();
            Ok(())
        }
        fn clear(&mut self) -> io::Result<()> {
            self.0.clear().unwrap();
            Ok(())
        }
        fn clear_region(&mut self, kind: ratatui::backend::ClearType) -> io::Result<()> {
            self.0.clear_region(kind).unwrap();
            Ok(())
        }
        fn size(&self) -> io::Result<ratatui::layout::Size> {
            Ok(self.0.size().unwrap())
        }
        fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
            Ok(self.0.window_size().unwrap())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush().unwrap();
            Ok(())
        }
    }

    fn entry(id: u64, parent: Option<u64>, path: &str, kind: EntryKind) -> Entry {
        let sizes = ByteSizes {
            apparent: Bytes::Known(1),
            allocated: Bytes::Known(1),
        };
        Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path: path.into(),
            kind,
            object: Some(ObjectId {
                volume: 1,
                file: u128::from(id),
            }),
            observed_bytes: sizes,
            subtree_bytes: sizes,
            descendants: Counts::default(),
            observed_at: None,
            modified_at: None,
            created_at: None,
            coverage: Coverage::Complete,
            stale: false,
        }
    }

    fn snapshot(include_file: bool) -> Arc<Snapshot> {
        let root = entry(1, None, "root", EntryKind::Directory);
        let dir = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let mut entries = vec![root, dir];
        if include_file {
            entries.push(entry(3, Some(1), "root/file", EntryKind::File));
        }
        Arc::new(
            Snapshot::new(
                EntryId(1),
                entries,
                SnapshotTimes {
                    started_at: UNIX_EPOCH,
                    finished_at: UNIX_EPOCH,
                    reference_at: UNIX_EPOCH,
                },
                ByteAttribution::OncePerObject,
                Vec::new(),
            )
            .unwrap(),
        )
    }

    fn request(directory: EntryId) -> DirectoryRequest {
        DirectoryRequest {
            root: "root".into(),
            directory: Some(directory),
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        }
    }

    fn frame(
        snapshot: &Arc<Snapshot>,
        directory: EntryId,
        revision: u64,
    ) -> Arc<paged_live::PagedSnapshot> {
        let value = snapshot.entry(directory).unwrap().clone();
        let indexed = IndexedEntry {
            direct_coverage: value.coverage,
            entry: value,
            links: None,
            newest_file_mtime: None,
            earliest_file_birth: None,
        };
        let request = request(directory);
        Arc::new(paged_live::PagedSnapshot {
            snapshot: (**snapshot).clone(),
            ancestors: Vec::new(),
            page: DirectoryPage {
                watermark: Revision(revision),
                reference_at: UNIX_EPOCH,
                directory: indexed,
                children: Vec::new(),
                next: None,
                previous: None,
            },
            effective_request: request.clone(),
            request,
        })
    }

    #[test]
    fn verified_type_mark_rejects_missing_ancestor_or_object() {
        let root = std::path::Path::new("root");
        let empty = std::collections::BTreeSet::new();
        let selected = std::collections::BTreeSet::from([crate::file_type::TypeKey::NoExtension]);
        let valid = frame(&snapshot(false), EntryId(2), 1);
        let mut marks = super::super::type_marks::TypeMarks::default();
        assert!(
            marks
                .update_verified(
                    root,
                    root.join("dir").as_path(),
                    &empty,
                    &selected,
                    Some(&valid),
                    EntryId(999)
                )
                .is_err()
        );
        let mut root_entry = entry(1, None, "root", EntryKind::Directory);
        root_entry.object = None;
        let dir = entry(2, Some(1), "root/dir", EntryKind::Directory);
        let incomplete = Arc::new(
            Snapshot::new(
                EntryId(1),
                vec![root_entry, dir],
                SnapshotTimes {
                    started_at: UNIX_EPOCH,
                    finished_at: UNIX_EPOCH,
                    reference_at: UNIX_EPOCH,
                },
                ByteAttribution::OncePerObject,
                Vec::new(),
            )
            .unwrap(),
        );
        let missing_object = frame(&incomplete, EntryId(2), 1);
        assert!(
            marks
                .update_verified(
                    root,
                    root.join("dir").as_path(),
                    &empty,
                    &selected,
                    Some(&missing_object),
                    EntryId(2)
                )
                .is_err()
        );
        assert!(!marks.has_unresolved());
    }

    #[test]
    fn degraded_epoch_quarantines_type_marks_until_explicit_unmark() {
        let root = std::path::Path::new("root");
        let frame = frame(&snapshot(true), EntryId(1), 1);
        let empty = std::collections::BTreeSet::new();
        let selected = std::collections::BTreeSet::from([crate::file_type::TypeKey::NoExtension]);
        let mut marks = super::super::type_marks::TypeMarks::default();
        marks
            .update_verified(root, root, &empty, &selected, Some(&frame), EntryId(1))
            .unwrap();
        let before = marks.generation();
        marks.quarantine_all().unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks.revisions(), vec![None]);
        assert!(marks.has_unresolved());
        assert!(marks.generation() > before);
        marks
            .update_verified(root, root, &selected, &empty, None, EntryId(1))
            .unwrap();
        assert!(marks.is_empty());
    }

    fn view(frame: Arc<paged_live::PagedSnapshot>) -> PagedView {
        PagedView {
            frame: Some(frame),
            ..PagedView::default()
        }
    }

    fn app(snapshot: Arc<Snapshot>) -> MapApp<'static, TerminalMapSource> {
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let mut map = MapApp::shared(
            snapshot,
            Options::default(),
            TerminalMapSource::new(palette),
        );
        map.revision = Some(Revision(1));
        map
    }

    #[test]
    fn initial_preview_handoff_installs_the_committed_page_and_keeps_selection() {
        let provisional = snapshot(true);
        let committed = snapshot(true);
        let mut map = app(provisional.clone());
        map.revision = None;
        map.state.select(crate::map::TileId::Entry(EntryId(2)));
        let mut app = Some(map);
        let mut workspace = Workspace {
            initial_preview_feed: true,
            ..Workspace::default()
        };
        let mut live = LiveView {
            snapshot: Some(provisional.clone()),
            preview: Some((5, provisional)),
            ..LiveView::default()
        };
        let next = view(frame(&committed, EntryId(1), 7));
        finish_initial_preview(&mut workspace, &mut app, &mut live, &next);
        let map = app.unwrap();
        assert_eq!(map.revision, Some(Revision(7)));
        assert_eq!(
            map.state.selection(),
            Some(crate::map::TileId::Entry(EntryId(2)))
        );
        assert!(!workspace.initial_preview_feed);
        assert!(live.snapshot.is_none());
    }

    #[test]
    fn initial_preview_handoff_keeps_the_selected_nested_root() {
        let committed = snapshot(true);
        let provisional = Arc::new(committed.subtree(EntryId(2)).unwrap());
        let mut map = app(provisional.clone());
        map.revision = None;
        let mut app = Some(map);
        let mut workspace = Workspace {
            initial_preview_feed: true,
            ..Workspace::default()
        };
        let mut live = LiveView {
            snapshot: Some(provisional),
            ..LiveView::default()
        };
        let next = view(frame(&committed, EntryId(2), 7));
        finish_initial_preview(&mut workspace, &mut app, &mut live, &next);
        let map = app.unwrap();
        assert_eq!(map.state.root(), EntryId(2));
        assert_eq!(map.revision, Some(Revision(7)));
    }

    #[test]
    fn paged_preview_does_not_replace_committed_identity_or_selection() {
        let committed = snapshot(true);
        let provisional = snapshot(true);
        let page = frame(&committed, EntryId(1), 1);
        let mut map = app(committed.clone());
        map.state.select(crate::map::TileId::Entry(EntryId(2)));
        let mut app = Some(map);
        let mut workspace = Workspace {
            paged_view: view(page.clone()),
            ..Workspace::default()
        };
        let mut next = view(page);
        next.preview = Some((5, provisional));
        let mut live = LiveView::default();
        let mut dirty = false;
        assert!(
            !accept_paged_view(
                &mut workspace,
                &mut app,
                &mut live,
                next,
                "test",
                &mut dirty
            )
            .unwrap()
        );
        let map = app.unwrap();
        assert_eq!(map.revision, Some(Revision(1)));
        assert_eq!(
            map.state.selection(),
            Some(crate::map::TileId::Entry(EntryId(2)))
        );
        assert!(workspace.paged_view.preview.is_some());
        assert!(dirty);
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "worker did not finish");
            std::thread::yield_now();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn event_loop_keeps_off_page_mark_unresolved_after_move_and_recreate() {
        event_loop_mark_replacement(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_stream_replays_a_mark_changed_before_the_next_input_turn() {
        event_loop_mark_replacement(true).await;
    }

    #[test]
    fn local_indexed_view_starts_at_requested_subdirectory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("branch")).unwrap();
        fs::write(root.join("branch/file"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let branch = root.join("branch");
        let database = temp.path().join("index.sqlite");
        let writer = crate::index::Index::open(&database).unwrap();
        let update = writer
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        writer.commit_revision(&[update]).unwrap();
        let local = crate::api::LocalIndex::open(&database).unwrap();
        let initial = local.resolve_directory(&branch).unwrap();
        let browse = initial.directory.path.clone();
        let client = local.client();
        let feed = PagedFeed::start_read_only(
            client.clone(),
            DirectoryRequest {
                root: initial.source.path.clone(),
                directory: Some(initial.directory.id),
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            },
            None,
            Duration::from_millis(16),
        )
        .unwrap();
        let (events, input) = mpsc::channel();
        let (observations, output) = mpsc::channel();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                initial_local_directory: Some(initial),
                paged: Some(feed),
                observer: Some(observations),
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                None,
                Options::default(),
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            )
            .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last = None;
        loop {
            let state = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("local indexed view did not reach the requested directory: {error}; last={last:?}"));
            if state.revision == Some(Revision(1))
                && state.directory.as_ref() == Some(&browse)
                && state.browse_root.as_ref() == Some(&browse)
            {
                break;
            }
            last = Some(state);
        }
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        ui.join().unwrap();
    }

    #[test]
    fn local_indexed_startup_rejects_replaced_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("branch")).unwrap();
        fs::write(root.join("branch/old"), b"old").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let branch = root.join("branch");
        let database = temp.path().join("index.sqlite");
        let writer = crate::index::Index::open(&database).unwrap();
        let scan = |writer: &crate::index::Index| {
            let update = writer
                .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
                .unwrap();
            writer.commit_revision(&[update]).unwrap();
        };
        scan(&writer);
        let local = crate::api::LocalIndex::open(&database).unwrap();
        let initial = local.resolve_directory(&branch).unwrap();
        fs::rename(&branch, temp.path().join("old-branch")).unwrap();
        fs::create_dir(&branch).unwrap();
        fs::write(branch.join("replacement"), b"new").unwrap();
        scan(&writer);
        let client = local.client();
        let feed = PagedFeed::start_read_only(
            client.clone(),
            DirectoryRequest {
                root: initial.source.path.clone(),
                directory: Some(initial.directory.id),
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            },
            None,
            Duration::from_millis(16),
        )
        .unwrap();
        let (events, input) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                initial_local_directory: Some(initial),
                paged: Some(feed),
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let value = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                None,
                Options::default(),
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(value.map_err(|error| error.to_string()));
        });
        let observed = result.recv_timeout(Duration::from_secs(15));
        if observed.is_err() {
            let _ = events.send(key(KeyCode::Char('q'), KeyModifiers::NONE));
        }
        ui.join().unwrap();
        let error = observed.expect("startup did not finish").unwrap_err();
        assert!(error.contains("changed"), "{error}");
        assert_eq!(fs::read(branch.join("replacement")).unwrap(), b"new");
    }

    async fn event_loop_mark_replacement(pause_after_flag: bool) {
        use crate::api::{Api, ListenerConfig, Refresh, RefreshReply};
        use crate::index::Index;
        struct Fresh(PathBuf);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("branch")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let branch = root.join("branch");
        let marked = branch.join("marked");
        let moved = branch.join("moved");
        let replacement = branch.join("replacement");
        fs::write(&marked, b"old").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        db.commit(&[scan]).unwrap();
        let api = Api::new(db.clone(), Arc::new(Fresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let server =
            tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let feed = PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let (flagged, flag_seen) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::channel();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let (finished, done) = std::sync::mpsc::channel();
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                paged: Some(feed),
                observer: Some(observations),
                after_flag: pause_after_flag.then_some((flagged, released)),
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                None,
                Options::default(),
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("event loop observation");
                if predicate(&state) {
                    break;
                }
            }
        };
        wait(&|state| {
            state.revision == Some(Revision(1)) && state.directory.as_ref() == Some(&root)
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&branch));
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.directory.as_ref() == Some(&branch));
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&marked));
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        if pause_after_flag {
            flag_seen.recv_timeout(Duration::from_secs(10)).unwrap();
        } else {
            wait(&|state| state.marks == 1 && state.tracked == 1 && state.quarantined == 0);
            events
                .send(key(KeyCode::Backspace, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.directory.as_ref() == Some(&root)
                    && state.marks == 1
                    && state.tracked == 1
                    && state.history_forward
            });
        }
        fs::write(&replacement, b"new object").unwrap();
        fs::rename(&marked, &moved).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let removed = db.commit(&[scan]).unwrap().unwrap();
        api.publish(&[removed]).unwrap();
        fs::remove_file(&moved).unwrap();
        fs::rename(&replacement, &marked).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let recreated = db.commit(&[scan]).unwrap().unwrap();
        api.publish(&[recreated]).unwrap();
        if pause_after_flag {
            release.send(()).unwrap();
        }
        wait(&|state| {
            state.marks == 1
                && state.quarantined == 1
                && (pause_after_flag
                    || (state.directory.as_ref() == Some(&root)
                        && state.revision.is_some()
                        && state.history_forward))
        });
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state
                .message
                .as_deref()
                .is_some_and(|message| message.contains("unresolved history"))
                && !state.capture_open
        });
        assert!(marked.exists());
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10))
            .expect("event loop exit")
            .unwrap();
        ui.join().unwrap();
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removed_open_directory_recovers_to_verified_parent_without_input() {
        removed_open_directory(false, false, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removed_promoted_root_recovers_to_verified_parent_without_input() {
        removed_open_directory(true, false, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replaced_open_directory_recovers_to_verified_parent_without_input() {
        removed_open_directory(false, true, false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn second_revision_during_ancestor_fetch_does_not_restore_stale_state() {
        removed_open_directory(false, false, true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replaced_recovery_target_during_fetch_never_rebinds_marks() {
        removed_open_directory(false, false, true, true).await;
    }

    async fn removed_open_directory(
        promote: bool,
        replace: bool,
        second: bool,
        replace_target: bool,
    ) {
        use crate::api::{Api, ListenerConfig, Refresh, RefreshReply};
        use crate::index::Index;
        struct Fresh(PathBuf);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("branch/child")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let branch = root.join("branch");
        let child = branch.join("child");
        let marked = child.join("marked");
        fs::write(&marked, b"old").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        db.commit(&[scan]).unwrap();
        let api = Api::new(db.clone(), Arc::new(Fresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let server =
            tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let branch_id = client
            .directory(&request)
            .await
            .unwrap()
            .children
            .into_iter()
            .find(|entry| entry.entry.path == branch)
            .unwrap()
            .entry
            .id;
        let feed = PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let fetch_gate = Arc::clone(&feed.proof_gate);
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let (finished, done) = std::sync::mpsc::channel();
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                paged: Some(feed),
                observer: Some(observations),
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                None,
                Options::default(),
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut last = None;
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| {
                        panic!("event loop observation: {error}; last={last:?}")
                    });
                if predicate(&state) {
                    break;
                }
                last = Some(state);
            }
        };
        wait(&|state| {
            state.revision == Some(Revision(1)) && state.directory.as_ref() == Some(&root)
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&branch));
        events
            .send(key(
                KeyCode::Enter,
                if promote {
                    KeyModifiers::SHIFT
                } else {
                    KeyModifiers::NONE
                },
            ))
            .unwrap();
        wait(&|state| state.directory.as_ref() == Some(&branch));
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&child));
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.directory.as_ref() == Some(&child));
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&marked));
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.marks == 1 && state.tracked == 1 && state.quarantined == 0);
        let (fetch_entered, fetch_seen) = std::sync::mpsc::channel();
        let (fetch_release, fetch_released) = tokio::sync::oneshot::channel();
        if second {
            fetch_gate.pause_fetch_for_test(branch_id, fetch_entered, fetch_released);
        }
        if replace {
            // Rename first so the replacement cannot reuse the original inode.
            fs::rename(&child, branch.join("old-child")).unwrap();
            fs::create_dir(&child).unwrap();
            fs::write(&marked, b"replacement").unwrap();
        } else {
            fs::remove_dir_all(if promote { &branch } else { &child }).unwrap();
        }
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let change = db.commit(&[scan]).unwrap().unwrap();
        api.publish(&[change]).unwrap();
        let expected_scale = std::cell::Cell::new(None);
        if second {
            assert_eq!(
                fetch_seen
                    .recv_timeout(Duration::from_secs(15))
                    .expect("recovery fetch completed"),
                Revision(2)
            );
            let inputs_before = std::cell::Cell::new(0);
            wait(&|state| {
                if state.page_loading && state.quarantined == 1 {
                    inputs_before.set(state.processed_inputs);
                    true
                } else {
                    false
                }
            });
            let old_scale = std::cell::Cell::new(None);
            wait(&|state| {
                if state.page_loading {
                    old_scale.set(state.viewport_scale_bits);
                    true
                } else {
                    false
                }
            });
            events
                .send(key(KeyCode::Char('+'), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                if state.page_loading && state.viewport_scale_bits != old_scale.get() {
                    expected_scale.set(state.viewport_scale_bits);
                    true
                } else {
                    false
                }
            });
            events
                .send(key(KeyCode::Char('?'), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.processed_inputs > inputs_before.get());
            if replace_target {
                fs::rename(&branch, root.join("old-branch")).unwrap();
                fs::create_dir_all(&child).unwrap();
                fs::write(&marked, b"new target").unwrap();
            } else {
                fs::write(branch.join("second"), b"new revision").unwrap();
            }
            let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
            api.publish(&[db.commit(&[scan]).unwrap().unwrap()])
                .unwrap();
            wait(&|state| state.observed == Some(Revision(3)) && state.page_loading);
            fetch_release.send(()).unwrap();
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        }
        wait(&|state| {
            if second {
                assert_ne!(
                    state.revision,
                    Some(Revision(2)),
                    "stale recovery page installed"
                );
            }
            state.directory.as_ref()
                == Some(if promote || replace_target {
                    &root
                } else {
                    &branch
                })
                && state.revision == Some(Revision(if second { 3 } else { 2 }))
                && state.marks == 1
                && state.quarantined == 1
                && (!second || replace_target || state.viewport_scale_bits == expected_scale.get())
        });
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state
                .message
                .as_deref()
                .is_some_and(|text| text.contains("unresolved history"))
                && !state.capture_open
        });
        if !promote && !replace_target {
            events
                .send(key(KeyCode::Backspace, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.directory.as_ref() == Some(&root)
                    && state.revision == Some(Revision(if second { 3 } else { 2 }))
                    && state.marks == 1
                    && state.quarantined == 1
            });
        }
        if replace {
            assert_eq!(fs::read(&marked).unwrap(), b"replacement");
        }
        if replace_target {
            assert_eq!(fs::read(&marked).unwrap(), b"new target");
        }
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10))
            .expect("event loop exit")
            .unwrap();
        ui.join().unwrap();
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_root_stays_read_only_and_tracks_new_commits() {
        objectless_root(None, false, false, false, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_epoch_disarms_tree_focus() {
        objectless_root(Some(KeyCode::F(2)), false, false, false, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_epoch_disarms_types_focus() {
        objectless_root(Some(KeyCode::F(3)), false, false, false, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_root_replacement_cannot_restore_native_actions() {
        objectless_root(None, true, false, false, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_root_pages_without_reauthorizing_marks() {
        objectless_root(None, false, true, false, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_root_switches_sources_without_reauthorizing_marks() {
        objectless_root(None, false, false, true, 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_root_allows_removing_unresolved_type_marks() {
        objectless_root(None, false, false, false, 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_root_allows_mouse_removal_of_unresolved_type_mark() {
        objectless_root(None, false, false, false, 2).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_root_allows_unmarking_a_disappeared_path() {
        objectless_root(None, false, false, false, 3).await;
    }

    async fn objectless_root(
        prior_focus: Option<KeyCode>,
        replace_root: bool,
        paginate: bool,
        switch_source: bool,
        mark_type: u8,
    ) {
        use crate::api::{Api, ListenerConfig, Refresh, RefreshReply};
        use crate::index::{Change, Index, Update};
        use crate::scan::Observation;
        use crate::snapshot::{ByteSizes, Bytes, Coverage};
        struct Fresh(Vec<PathBuf>);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                self.0.clone()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let other = temp.path().join("other");
        if switch_source {
            fs::create_dir(&other).unwrap();
            fs::write(other.join("other-file"), b"other").unwrap();
        }
        let other = if switch_source {
            fs::canonicalize(other).unwrap()
        } else {
            other
        };
        let marked = root.join("marked");
        fs::write(&marked, b"old").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let mut scans = vec![scan];
        if switch_source {
            scans.push(db.scan(&other, |_| ControlFlow::Continue(())).unwrap());
        }
        db.commit(&scans).unwrap();
        let mut roots = vec![root.clone()];
        if switch_source {
            roots.push(other.clone());
        }
        let api = Api::new(db.clone(), Arc::new(Fresh(roots))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let (shutdown, shutdown_received) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            bound
                .serve(async {
                    let _ = shutdown_received.await;
                })
                .await
                .unwrap()
        });
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ranked_running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ui_running = Arc::clone(&running);
        let ui_ranked = Arc::clone(&ranked_running);
        let source_admission = source_proofs::ProofAdmission::default();
        let type_admission = source_proofs::ProofAdmission::default();
        let summary_source_admission = source_proofs::ProofAdmission::default();
        let summary_type_admission = source_proofs::ProofAdmission::default();
        let admissions = [
            source_admission.clone(),
            type_admission.clone(),
            summary_source_admission.clone(),
            summary_type_admission.clone(),
        ];
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let feed = PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let (finished, done) = std::sync::mpsc::channel();
        let launch_authority = crate::cleanup::NativeCleanupRoot::capture(&root).unwrap();
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                paged: Some(feed),
                observer: Some(observations),
                trusted_cleanup_roots: vec![launch_authority],
                selection_jobs_running: ui_running,
                ranked_jobs_running: ui_ranked,
                proof_admission: source_admission,
                type_proof_admission: type_admission,
                summary_source_admission,
                summary_type_admission,
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                None,
                Options::default(),
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut last = None;
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| {
                        panic!("objectless observation: {error}; last={last:?}")
                    });
                if predicate(&state) {
                    break;
                }
                last = Some(state);
            }
        };
        wait(&|state| {
            state.revision == Some(Revision(1)) && state.directory.as_ref() == Some(&root)
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&marked));
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.marks == 1 && state.tracked == 1 && state.trusted_roots_count == 1);
        if mark_type == 1 || mark_type == 2 {
            events.send(key(KeyCode::F(3), KeyModifiers::NONE)).unwrap();
            wait(&|state| state.types_ready && state.type_mark_feed_ready);
            events
                .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.type_mark_revisions == vec![Some(Revision(1))]);
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            wait(&|state| state.input_context.as_deref() == Some("Map"));
        }
        if let Some(keycode) = prior_focus {
            if keycode == KeyCode::F(2) {
                wait(&|state| state.remote_tree_ready);
            }
            events.send(key(keycode, KeyModifiers::NONE)).unwrap();
            wait(&|state| {
                state.input_context.as_deref()
                    == Some(if keycode == KeyCode::F(2) {
                        "Tree"
                    } else {
                        "Types"
                    })
            });
        }
        let observation = |path: PathBuf, kind: EntryKind, bytes: u64| Observation {
            path,
            kind,
            object: None,
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Known(bytes),
                allocated: Bytes::Known(bytes),
            },
            observed_at: std::time::SystemTime::now(),
            modified_at: None,
            created_at: None,
        };
        let commit = db
            .commit(&[Update::changes(
                root.clone(),
                Revision(1),
                vec![Change::Put {
                    observation: observation(root.clone(), EntryKind::Directory, 0),
                    coverage: Coverage::Complete,
                }],
            )])
            .unwrap()
            .unwrap();
        api.publish(&[commit]).unwrap();
        wait(&|state| {
            state.degraded
                && state.input_context.as_deref() == Some("Map")
                && state.revision == Some(Revision(2))
                && state.marks == 1
                && state.quarantined == 1
                && state.trusted_roots_count == 0
                && state.selection_apparent.as_deref() == Some("Apparent unavailable")
        });
        let inputs = std::cell::Cell::new(0);
        wait(&|state| {
            inputs.set(state.processed_inputs);
            state.degraded
        });
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        wait(&|state| {
            state.processed_inputs > inputs.get()
                && state.directory.as_ref() == Some(&root)
                && state.input_context.as_deref() == Some("Map")
                && state.marks == 1
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&marked) && state.marks == 1);
        events
            .send(key(KeyCode::Char('?'), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.help_open);
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        wait(&|state| !state.help_open && state.degraded && state.marks == 1);
        wait(&|state| {
            inputs.set(state.processed_inputs);
            state.degraded
        });
        events
            .send(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }))
            .unwrap();
        wait(&|state| {
            state.processed_inputs > inputs.get()
                && state.active.as_ref() == Some(&marked)
                && state.marks == 1
        });
        wait(&|state| {
            inputs.set(state.processed_inputs);
            state.degraded
        });
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.processed_inputs > inputs.get()
                && state.degraded
                && !state.review_open
                && !state.capture_open
                && state.quarantined == 1
        });
        let inputs_before_actions = std::cell::Cell::new(0);
        wait(&|state| {
            inputs_before_actions.set(state.processed_inputs);
            state.degraded
        });
        events
            .send(key(KeyCode::Enter, KeyModifiers::CONTROL))
            .unwrap();
        events
            .send(key(
                KeyCode::Enter,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ))
            .unwrap();
        events
            .send(key(KeyCode::Enter, KeyModifiers::SHIFT))
            .unwrap();
        wait(&|state| {
            state.processed_inputs >= inputs_before_actions.get() + 3
                && state.native_action_attempts == 0
                && !state.review_open
                && !state.capture_open
                && state.marks == 1
                && state.quarantined == 1
                && state.directory.as_ref() == Some(&root)
        });
        if mark_type == 3 {
            fs::remove_file(&marked).unwrap();
            let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
            api.publish(&[db.commit(&[scan]).unwrap().unwrap()])
                .unwrap();
            wait(&|state| {
                state.degraded
                    && state.revision == Some(Revision(3))
                    && !state.snapshot_children.contains("marked")
                    && state.quarantined == 1
            });
            events.send(key(KeyCode::F(3), KeyModifiers::NONE)).unwrap();
            wait(&|state| {
                state.unresolved_types_open
                    && state.unresolved_types_selected == Some(0)
                    && state.unresolved_types_displayed
            });
            events
                .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.unresolved_types_open && state.marks == 0 && state.quarantined == 0
            });
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            wait(&|state| !state.unresolved_types_open);
        } else if mark_type != 0 {
            wait(&|state| {
                state.degraded
                    && state.type_mark_revisions == vec![None]
                    && state
                        .selection_counts
                        .as_deref()
                        .is_some_and(|counts| counts.contains("1 file type"))
                    && state.selection_apparent.as_deref() == Some("Apparent unavailable")
            });
            events.send(key(KeyCode::F(3), KeyModifiers::NONE)).unwrap();
            wait(&|state| state.unresolved_types_open && state.unresolved_types_displayed);
            events.send(key(KeyCode::Down, KeyModifiers::NONE)).unwrap();
            wait(&|state| {
                state.unresolved_types_selected == Some(1) && state.unresolved_types_displayed
            });
            events
                .send(key(KeyCode::Char('?'), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.unresolved_types_open && state.unresolved_types_help_open);
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            wait(&|state| state.unresolved_types_open && !state.unresolved_types_help_open);
            if mark_type == 1 {
                events
                    .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
                    .unwrap();
            } else {
                events
                    .send(Event::Mouse(crossterm::event::MouseEvent {
                        kind: crossterm::event::MouseEventKind::Down(
                            crossterm::event::MouseButton::Left,
                        ),
                        column: 0,
                        row: 39,
                        modifiers: KeyModifiers::NONE,
                    }))
                    .unwrap();
            }
            wait(&|state| {
                state.unresolved_types_open
                    && state.type_mark_revisions.is_empty()
                    && state.marks == 1
            });
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            wait(&|state| {
                !state.unresolved_types_open && state.marks == 1 && state.quarantined == 1
            });
        } else if switch_source {
            wait(&|state| state.degraded && state.source_root_count == 2 && !state.page_loading);
            events
                .send(key(KeyCode::Char(']'), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.degraded
                    && state.directory.as_ref() == Some(&other)
                    && !state.page_loading
                    && state.quarantined == 1
                    && !state.retired_paged_busy
            });
            events
                .send(key(KeyCode::Char('['), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.degraded
                    && state.directory.as_ref() == Some(&root)
                    && !state.page_loading
                    && state.quarantined == 1
            });
            assert_eq!(fs::read(&marked).unwrap(), b"old");
        } else if paginate {
            let changes = (0..260)
                .map(|number| Change::Put {
                    observation: observation(
                        root.join(format!("item-{number:03}")),
                        EntryKind::File,
                        1,
                    ),
                    coverage: Coverage::Complete,
                })
                .collect();
            let commit = db
                .commit(&[Update::changes(root.clone(), Revision(2), changes)])
                .unwrap()
                .unwrap();
            api.publish(&[commit]).unwrap();
            wait(&|state| {
                state.degraded
                    && state.revision == Some(Revision(3))
                    && !state.page_loading
                    && state.snapshot_children.contains("item-000")
                    && state.quarantined == 1
            });
            events
                .send(key(KeyCode::PageDown, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.degraded
                    && state.revision == Some(Revision(3))
                    && !state.page_loading
                    && state.snapshot_children.contains("item-259")
                    && state.quarantined == 1
            });
            events.send(key(KeyCode::F(3), KeyModifiers::NONE)).unwrap();
            wait(&|state| state.unresolved_types_open && state.unresolved_types_displayed);
            events
                .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.unresolved_types_open && state.marks == 0 && state.quarantined == 0
            });
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            wait(&|state| !state.unresolved_types_open);
            events
                .send(key(KeyCode::PageUp, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.degraded
                    && state.revision == Some(Revision(3))
                    && !state.page_loading
                    && state.snapshot_children.contains("item-000")
                    && state.quarantined == 0
            });
        } else if replace_root {
            let old_root = temp.path().join("old-root");
            fs::rename(&root, &old_root).unwrap();
            fs::create_dir(&root).unwrap();
            let replacement = root.join("replacement");
            fs::write(&replacement, b"new root").unwrap();
            let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
            api.publish(&[db.commit(&[scan]).unwrap().unwrap()])
                .unwrap();
            wait(&|state| {
                state.degraded
                    && state.revision == Some(Revision(3))
                    && state.directory.as_ref() == Some(&root)
                    && state.quarantined == 1
            });
            events
                .send(key(KeyCode::Right, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.active.as_ref() == Some(&replacement));
            let before = std::cell::Cell::new(0);
            wait(&|state| {
                before.set(state.processed_inputs);
                state.degraded
            });
            events
                .send(key(KeyCode::Enter, KeyModifiers::CONTROL))
                .unwrap();
            events
                .send(key(
                    KeyCode::Enter,
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                ))
                .unwrap();
            events
                .send(key(KeyCode::Delete, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.processed_inputs >= before.get() + 3
                    && state.native_action_attempts == 0
                    && !state.review_open
                    && !state.capture_open
                    && state.quarantined == 1
            });
            assert_eq!(fs::read(&replacement).unwrap(), b"new root");
            assert_eq!(fs::read(old_root.join("marked")).unwrap(), b"old");
        } else {
            for revision in 2..4 {
                let path = root.join(format!("new-{revision}"));
                fs::write(&path, b"new").unwrap();
                let commit = db
                    .commit(&[Update::changes(
                        root.clone(),
                        Revision(revision),
                        vec![Change::Put {
                            observation: observation(path, EntryKind::File, 3),
                            coverage: Coverage::Complete,
                        }],
                    )])
                    .unwrap()
                    .unwrap();
                api.publish(&[commit]).unwrap();
                wait(&|state| {
                    state.degraded
                        && state.revision == Some(Revision(revision + 1))
                        && state.marks == 1
                        && state.quarantined == 1
                });
            }
            assert_eq!(fs::read(&marked).unwrap(), b"old");
            events
                .send(key(KeyCode::Right, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.active.as_ref() == Some(&marked));
            events
                .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.marks == 0 && state.quarantined == 0);
            let before = std::cell::Cell::new(0);
            wait(&|state| {
                before.set(state.processed_inputs);
                state.marks == 0
            });
            events
                .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.processed_inputs > before.get() && state.marks == 0);
            assert_eq!(fs::read(&marked).unwrap(), b"old");
        }
        let quit = if prior_focus == Some(KeyCode::F(2)) {
            key(KeyCode::Char('c'), KeyModifiers::CONTROL)
        } else {
            key(KeyCode::Char('q'), KeyModifiers::NONE)
        };
        events.send(quit).unwrap();
        done.recv_timeout(Duration::from_secs(10))
            .expect("event loop exit")
            .unwrap();
        ui.join().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while running.load(Ordering::Acquire) != 0
                || ranked_running.load(Ordering::Acquire) != 0
                || admissions
                    .iter()
                    .any(source_proofs::ProofAdmission::is_busy)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("objectless fixture workers did not stop");
        let _ = shutdown.send(());
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("objectless fixture server did not stop")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn root_replacement_during_held_gap_response_never_restores_authority() {
        use crate::api::{Api, ListenerConfig, Refresh, RefreshReply};
        use crate::index::{Change, Index, Update};
        use crate::scan::Observation;
        use crate::snapshot::{ByteSizes, Bytes, Coverage};
        struct Fresh(PathBuf);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let marked = root.join("marked");
        fs::write(&marked, b"old").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        db.commit(&[scan]).unwrap();
        let api = Api::new(db.clone(), Arc::new(Fresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let (shutdown, shutdown_received) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            bound
                .serve(async {
                    let _ = shutdown_received.await;
                })
                .await
                .unwrap()
        });
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ranked_running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ui_running = Arc::clone(&running);
        let ui_ranked = Arc::clone(&ranked_running);
        let source_admission = source_proofs::ProofAdmission::default();
        let type_admission = source_proofs::ProofAdmission::default();
        let summary_source_admission = source_proofs::ProofAdmission::default();
        let summary_type_admission = source_proofs::ProofAdmission::default();
        let admissions = [
            source_admission.clone(),
            type_admission.clone(),
            summary_source_admission.clone(),
            summary_type_admission.clone(),
        ];
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let feed = PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let fetch_gate = Arc::clone(&feed.proof_gate);
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let (finished, done) = std::sync::mpsc::channel();
        let launch_authority = crate::cleanup::NativeCleanupRoot::capture(&root).unwrap();
        let file_authority = root.clone();
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                paged: Some(feed),
                observer: Some(observations),
                trusted_cleanup_roots: vec![launch_authority],
                local_file_root: Some(file_authority),
                native_dry_run: true,
                selection_jobs_running: ui_running,
                ranked_jobs_running: ui_ranked,
                proof_admission: source_admission,
                type_proof_admission: type_admission,
                summary_source_admission,
                summary_type_admission,
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                None,
                Options::default(),
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut last = None;
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| {
                        panic!("objectless observation: {error}; last={last:?}")
                    });
                if predicate(&state) {
                    break;
                }
                last = Some(state);
            }
        };
        wait(&|state| {
            state.revision == Some(Revision(1))
                && state.directory.as_ref() == Some(&root)
                && state.paged_connected
                && !state.paged_refreshing
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&marked));
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.marks == 1 && state.tracked == 1 && state.trusted_roots_count == 1);
        let (entered, seen) = std::sync::mpsc::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        fetch_gate.pause_root_fetch_for_test(entered, released);
        let root_observation = Observation {
            path: root.clone(),
            kind: EntryKind::Directory,
            object: None,
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Known(0),
                allocated: Bytes::Known(0),
            },
            observed_at: std::time::SystemTime::now(),
            modified_at: None,
            created_at: None,
        };
        let commit = db
            .commit(&[Update::changes(
                root.clone(),
                Revision(1),
                vec![Change::Put {
                    observation: root_observation,
                    coverage: Coverage::Complete,
                }],
            )])
            .unwrap()
            .unwrap();
        api.publish(&[commit]).unwrap();
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(15)).unwrap(),
            Revision(2)
        );
        wait(&|state| state.page_loading && state.quarantined == 1);
        let old_root = temp.path().join("old-root");
        fs::rename(&root, &old_root).unwrap();
        fs::create_dir(&root).unwrap();
        let replacement = root.join("replacement");
        fs::write(&replacement, b"new root").unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        api.publish(&[db.commit(&[scan]).unwrap().unwrap()])
            .unwrap();
        let _ = release.send(());
        wait(&|state| {
            state.revision == Some(Revision(3))
                && state.directory.as_ref() == Some(&root)
                && state.marks == 1
                && state.quarantined == 1
                && state.trusted_roots_count == 0
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&replacement));
        let before = std::cell::Cell::new(0);
        wait(&|state| {
            before.set(state.processed_inputs);
            true
        });
        events
            .send(key(KeyCode::Enter, KeyModifiers::CONTROL))
            .unwrap();
        events
            .send(key(
                KeyCode::Enter,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ))
            .unwrap();
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.processed_inputs >= before.get() + 3
                && state.native_authorized_attempts == 0
                && !state.review_open
                && !state.capture_open
                && state.quarantined == 1
        });
        assert_eq!(fs::read(&replacement).unwrap(), b"new root");
        assert_eq!(fs::read(old_root.join("marked")).unwrap(), b"old");
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10))
            .expect("event loop exit")
            .unwrap();
        ui.join().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while running.load(Ordering::Acquire) != 0
                || ranked_running.load(Ordering::Acquire) != 0
                || admissions
                    .iter()
                    .any(source_proofs::ProofAdmission::is_busy)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("objectless fixture workers did not stop");
        let _ = shutdown.send(());
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("objectless fixture server did not stop")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn websocket_gap_revokes_previously_authorized_native_actions() {
        use crate::api::{Api, Gap, ListenerConfig, Refresh, RefreshReply, StreamEvent};
        use crate::index::Index;
        use axum::{
            Router,
            body::{Body, to_bytes},
            extract::{Request, WebSocketUpgrade, ws::Message},
            http::{Response, StatusCode},
            routing::get,
        };
        use std::{
            net::Ipv4Addr,
            sync::atomic::{AtomicUsize, Ordering},
        };
        struct Fresh(PathBuf);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let original = root.join("original");
        fs::write(&original, b"old").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        db.commit(&[scan]).unwrap();
        let api = Api::new(db.clone(), Arc::new(Fresh(root.clone()))).unwrap();
        let upstream = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let upstream_address = upstream
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let (upstream_shutdown, upstream_stopped) = tokio::sync::oneshot::channel();
        let upstream_server = tokio::spawn(async move {
            upstream
                .serve(async {
                    let _ = upstream_stopped.await;
                })
                .await
                .unwrap()
        });
        let base = format!("http://{upstream_address}");
        #[allow(deprecated, reason = "Use the same ring provider as the API client")]
        let provider = rustls::crypto::ring::default_provider();
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let proxy_client = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .build()
            .unwrap();
        let (trigger, gate) = tokio::sync::watch::channel(false);
        let streams = Arc::new(AtomicUsize::new(0));
        let gap_cutoff = Arc::new(AtomicUsize::new(0));
        let gap_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let routes = Router::new()
            .route(
                "/v1/stream",
                get({
                    let streams = Arc::clone(&streams);
                    let gap_cutoff = Arc::clone(&gap_cutoff);
                    let gap_sent = Arc::clone(&gap_sent);
                    let db = db.clone();
                    move |ws: WebSocketUpgrade| {
                        let streams = Arc::clone(&streams);
                        let gap_cutoff = Arc::clone(&gap_cutoff);
                        let gap_sent = Arc::clone(&gap_sent);
                        let db = db.clone();
                        let mut gate = gate.clone();
                        async move {
                            ws.on_upgrade(move |mut socket| async move {
                                let stream = streams.fetch_add(1, Ordering::SeqCst) + 1;
                                let watermark = db.read().unwrap().watermark();
                                let ready =
                                    serde_json::to_string(&StreamEvent::Ready { watermark })
                                        .unwrap();
                                if socket.send(Message::Text(ready.into())).await.is_err() {
                                    return;
                                }
                                if gate.wait_for(|value| *value).await.is_err() {
                                    return;
                                }
                                if stream <= gap_cutoff.load(Ordering::SeqCst) {
                                    gap_sent.store(true, Ordering::SeqCst);
                                    let watermark = db.read().unwrap().watermark();
                                    let gap = serde_json::to_string(&StreamEvent::Resnapshot {
                                        watermark,
                                        reason: Gap::ReplayLimit,
                                    })
                                    .unwrap();
                                    let _ = socket.send(Message::Text(gap.into())).await;
                                    return;
                                }
                                while socket.recv().await.is_some() {}
                            })
                        }
                    }
                }),
            )
            .fallback({
                let base = base.clone();
                let proxy_client = proxy_client.clone();
                move |request: Request| {
                    let base = base.clone();
                    let proxy_client = proxy_client.clone();
                    async move {
                        let method = request.method().clone();
                        let path = request.uri().to_string();
                        let bytes = match to_bytes(request.into_body(), 32 * 1024 * 1024).await {
                            Ok(bytes) => bytes,
                            Err(_) => {
                                return Response::builder()
                                    .status(StatusCode::BAD_REQUEST)
                                    .body(Body::empty())
                                    .unwrap();
                            }
                        };
                        #[allow(deprecated, reason = "Match the production TLS provider")]
                        let _ = rustls::crypto::ring::default_provider().install_default();
                        match proxy_client
                            .request(method, format!("{base}{path}"))
                            .header("content-type", "application/json")
                            .body(bytes)
                            .send()
                            .await
                        {
                            Ok(response) => {
                                let status = response.status();
                                let body = response.bytes().await.unwrap_or_default();
                                Response::builder()
                                    .status(status)
                                    .header("content-type", "application/json")
                                    .body(Body::from(body))
                                    .unwrap()
                            }
                            Err(_) => Response::builder()
                                .status(StatusCode::BAD_GATEWAY)
                                .body(Body::empty())
                                .unwrap(),
                        }
                    }
                }
            });
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (proxy_shutdown, proxy_stopped) = tokio::sync::oneshot::channel();
        let proxy = tokio::spawn(async move {
            axum::serve(listener, routes)
                .with_graceful_shutdown(async {
                    let _ = proxy_stopped.await;
                })
                .await
                .unwrap()
        });
        let client = Client::new(&endpoint, None, None).unwrap();
        let request = DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let feed = PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let authority = crate::cleanup::NativeCleanupRoot::capture(&root).unwrap();
        let file_root = root.clone();
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let (finished, done) = std::sync::mpsc::channel();
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ranked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ui_running = Arc::clone(&running);
        let ui_ranked = Arc::clone(&ranked);
        let source_admission = source_proofs::ProofAdmission::default();
        let type_admission = source_proofs::ProofAdmission::default();
        let summary_source_admission = source_proofs::ProofAdmission::default();
        let summary_type_admission = source_proofs::ProofAdmission::default();
        let admissions = [
            source_admission.clone(),
            type_admission.clone(),
            summary_source_admission.clone(),
            summary_type_admission.clone(),
        ];
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                paged: Some(feed),
                observer: Some(observations),
                trusted_cleanup_roots: vec![authority],
                local_file_root: Some(file_root),
                native_dry_run: true,
                selection_jobs_running: ui_running,
                ranked_jobs_running: ui_ranked,
                proof_admission: source_admission,
                type_proof_admission: type_admission,
                summary_source_admission,
                summary_type_admission,
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                None,
                Options::default(),
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut last = None;
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| {
                        panic!("generic gap observation: {error}; streams={}, gap_sent={}, last={last:?}", streams.load(Ordering::SeqCst), gap_sent.load(Ordering::SeqCst))
                    });
                if predicate(&state) {
                    break state;
                }
                last = Some(state);
            }
        };
        wait(&|state| {
            state.revision == Some(Revision(1)) && state.paged_connected && !state.paged_refreshing
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&original));
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.marks == 1);
        events
            .send(key(KeyCode::Enter, KeyModifiers::CONTROL))
            .unwrap();
        events
            .send(key(
                KeyCode::Enter,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ))
            .unwrap();
        wait(&|state| {
            state.native_action_attempts == 2
                && state.native_authorized_attempts == 2
                && state.trusted_roots_count == 1
                && state.paged_connected
                && !state.paged_refreshing
                && streams.load(Ordering::SeqCst) >= 2
        });
        let old_root = temp.path().join("old-root");
        fs::rename(&root, &old_root).unwrap();
        fs::create_dir(&root).unwrap();
        let replacement = root.join("replacement");
        fs::write(&replacement, b"new root").unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        api.publish(&[db.commit(&[scan]).unwrap().unwrap()])
            .unwrap();
        gap_cutoff.store(streams.load(Ordering::SeqCst), Ordering::SeqCst);
        trigger.send(true).unwrap();
        wait(&|state| {
            state.revision == Some(Revision(2))
                && state.directory.as_ref() == Some(&root)
                && !state.degraded
                && state.trusted_roots_count == 0
                && state.marks == 1
                && state.quarantined == 1
        });
        // The old path is absent from the replacement root. It must remain
        // possible to explicitly remove the quarantined mark without ever
        // binding it to the replacement file.
        events
            .send(key(KeyCode::F(3), KeyModifiers::CONTROL))
            .unwrap();
        wait(&|state| state.unresolved_types_open && state.unresolved_types_displayed);
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.marks == 0 && state.quarantined == 0);
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        wait(&|state| !state.unresolved_types_open);
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&replacement));
        events
            .send(key(KeyCode::Enter, KeyModifiers::CONTROL))
            .unwrap();
        events
            .send(key(
                KeyCode::Enter,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ))
            .unwrap();
        wait(&|state| state.native_action_attempts == 4 && state.native_authorized_attempts == 2);
        assert_eq!(fs::read(&replacement).unwrap(), b"new root");
        assert_eq!(fs::read(old_root.join("original")).unwrap(), b"old");
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10))
            .expect("event loop exit")
            .unwrap();
        ui.join().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while running.load(Ordering::Acquire) != 0
                || ranked.load(Ordering::Acquire) != 0
                || admissions
                    .iter()
                    .any(source_proofs::ProofAdmission::is_busy)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("generic gap workers did not stop");
        let _ = proxy_shutdown.send(());
        tokio::time::timeout(Duration::from_secs(10), proxy)
            .await
            .expect("proxy did not stop")
            .unwrap();
        let _ = upstream_shutdown.send(());
        tokio::time::timeout(Duration::from_secs(10), upstream_server)
            .await
            .expect("upstream did not stop")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_browse_uses_fresh_read_only_pages() {
        objectless_browse(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_browse_discards_replaced_child_response() {
        objectless_browse(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn objectless_cancel_and_replacement_never_rebinds() {
        objectless_browse(true, true).await;
    }

    async fn objectless_browse(replace_during_fetch: bool, cancel_first: bool) {
        use crate::api::{Api, ListenerConfig, Refresh, RefreshReply};
        use crate::index::{Change, Index, Update};
        use crate::scan::Observation;
        use crate::snapshot::{ByteSizes, Bytes, Coverage};
        struct Fresh(PathBuf);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let marked = root.join("marked");
        fs::write(&marked, b"old").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        db.commit(&[scan]).unwrap();
        let api = Api::new(db.clone(), Arc::new(Fresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let (shutdown, shutdown_received) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            bound
                .serve(async {
                    let _ = shutdown_received.await;
                })
                .await
                .unwrap()
        });
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ranked_running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ui_running = Arc::clone(&running);
        let ui_ranked = Arc::clone(&ranked_running);
        let source_admission = source_proofs::ProofAdmission::default();
        let type_admission = source_proofs::ProofAdmission::default();
        let summary_source_admission = source_proofs::ProofAdmission::default();
        let summary_type_admission = source_proofs::ProofAdmission::default();
        let admissions = [
            source_admission.clone(),
            type_admission.clone(),
            summary_source_admission.clone(),
            summary_type_admission.clone(),
        ];
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let query_client = client.clone();
        let feed = PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let fetch_gate = Arc::clone(&feed.proof_gate);
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let (finished, done) = std::sync::mpsc::channel();
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                paged: Some(feed),
                observer: Some(observations),
                selection_jobs_running: ui_running,
                ranked_jobs_running: ui_ranked,
                proof_admission: source_admission,
                type_proof_admission: type_admission,
                summary_source_admission,
                summary_type_admission,
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                None,
                Options::default(),
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut last = None;
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| {
                        panic!("objectless observation: {error}; last={last:?}")
                    });
                if predicate(&state) {
                    break state;
                }
                last = Some(state);
            }
        };
        wait(&|state| {
            state.revision == Some(Revision(1)) && state.directory.as_ref() == Some(&root)
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&marked));
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.marks == 1 && state.tracked == 1);
        let observation = |path: PathBuf, kind: EntryKind, bytes: u64| Observation {
            path,
            kind,
            object: None,
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Known(bytes),
                allocated: Bytes::Known(bytes),
            },
            observed_at: std::time::SystemTime::now(),
            modified_at: None,
            created_at: None,
        };
        let commit = db
            .commit(&[Update::changes(
                root.clone(),
                Revision(1),
                vec![Change::Put {
                    observation: observation(root.clone(), EntryKind::Directory, 0),
                    coverage: Coverage::Complete,
                }],
            )])
            .unwrap()
            .unwrap();
        api.publish(&[commit]).unwrap();
        wait(&|state| {
            state.degraded && state.revision == Some(Revision(2)) && state.quarantined == 1
        });
        let branch = root.join("branch");
        let child = branch.join("child");
        fs::create_dir(&branch).unwrap();
        fs::write(&child, vec![42u8; 128]).unwrap();
        let commit = db
            .commit(&[Update::changes(
                root.clone(),
                Revision(2),
                vec![
                    Change::Put {
                        observation: observation(branch.clone(), EntryKind::Directory, 0),
                        coverage: Coverage::Complete,
                    },
                    Change::Put {
                        observation: observation(child.clone(), EntryKind::File, 128),
                        coverage: Coverage::Complete,
                    },
                ],
            )])
            .unwrap()
            .unwrap();
        api.publish(&[commit]).unwrap();
        let page = query_client
            .directory(&DirectoryRequest {
                root: root.clone(),
                directory: None,
                after: None,
                before: None,
                limit: 256,
                watermark: Some(Revision(3)),
            })
            .await
            .unwrap();
        let branch_id = page
            .children
            .iter()
            .find(|entry| entry.entry.path == branch)
            .unwrap()
            .entry
            .id;
        let target = |state: &LoopObservation| {
            state.active.as_ref() == Some(&branch)
                || matches!(state.selected_tile_id, Some(crate::map::TileId::Group(group)) if group.anchor == branch_id)
        };
        let mut state = wait(&|state| {
            state.degraded && state.revision == Some(Revision(3)) && state.quarantined == 1
        });
        for direction in [
            KeyCode::Right,
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Up,
            KeyCode::Right,
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Up,
        ] {
            if target(&state) {
                break;
            }
            let before = state.processed_inputs;
            events.send(key(direction, KeyModifiers::NONE)).unwrap();
            state = wait(&|state| state.processed_inputs > before);
        }
        assert!(
            target(&state),
            "could not select branch or its group: {state:?}"
        );
        if matches!(state.selected_tile_id, Some(crate::map::TileId::Group(_))) {
            events
                .send(key(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.group_open);
            events
                .send(key(KeyCode::Backspace, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                !state.group_open
                    && matches!(state.selected_tile_id, Some(crate::map::TileId::Group(_)))
            });
            events
                .send(key(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.group_open);
            events
                .send(key(KeyCode::Right, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.group_open && state.active.as_ref() == Some(&branch));
        }
        let (entered, seen) = std::sync::mpsc::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        fetch_gate.pause_fetch_for_test(branch_id, entered, released);
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(15)).unwrap(),
            Revision(3)
        );
        if replace_during_fetch {
            let cancel_release = if cancel_first {
                let (entered, seen) = std::sync::mpsc::channel();
                let (release, released) = tokio::sync::oneshot::channel();
                fetch_gate.pause_root_fetch_for_test(entered, released);
                events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
                assert_eq!(
                    seen.recv_timeout(Duration::from_secs(15)).unwrap(),
                    Revision(3)
                );
                Some(release)
            } else {
                None
            };
            fs::rename(&branch, root.join("old-branch")).unwrap();
            fs::create_dir(&branch).unwrap();
            fs::write(&child, b"replacement").unwrap();
            let commit = db
                .commit(&[Update::changes(
                    root.clone(),
                    Revision(3),
                    vec![
                        Change::Remove {
                            path: branch.clone(),
                            at: std::time::SystemTime::now(),
                        },
                        Change::Put {
                            observation: observation(branch.clone(), EntryKind::Directory, 0),
                            coverage: Coverage::Complete,
                        },
                        Change::Put {
                            observation: observation(child.clone(), EntryKind::File, 11),
                            coverage: Coverage::Complete,
                        },
                    ],
                )])
                .unwrap()
                .unwrap();
            api.publish(&[commit]).unwrap();
            wait(&|state| state.observed == Some(Revision(4)) && state.page_loading);
            let _ = release.send(());
            if let Some(cancel_release) = cancel_release {
                let _ = cancel_release.send(());
            }
            wait(&|state| {
                assert_ne!(
                    state.directory.as_ref(),
                    Some(&branch),
                    "stale branch was displayed"
                );
                state.degraded
                    && state.directory.as_ref() == Some(&root)
                    && state.revision == Some(Revision(4))
                    && state.quarantined == 1
            });
            assert_eq!(fs::read(&child).unwrap(), b"replacement");
            events
                .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
                .unwrap();
            done.recv_timeout(Duration::from_secs(10))
                .expect("event loop exit")
                .unwrap();
            ui.join().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while running.load(Ordering::Acquire) != 0
                    || ranked_running.load(Ordering::Acquire) != 0
                    || admissions
                        .iter()
                        .any(source_proofs::ProofAdmission::is_busy)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("objectless fixture workers did not stop");
            let _ = shutdown.send(());
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .expect("objectless fixture server did not stop")
                .unwrap();
            return;
        }
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        wait(&|state| {
            state.degraded
                && state.directory.as_ref() == Some(&root)
                && !state.page_loading
                && state.quarantined == 1
        });
        let _ = release.send(());
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.degraded
                && state.directory.as_ref() == Some(&branch)
                && state.revision == Some(Revision(3))
                && state.quarantined == 1
        });
        events
            .send(key(KeyCode::Char('['), KeyModifiers::CONTROL))
            .unwrap();
        wait(&|state| {
            state.degraded
                && state.directory.as_ref() == Some(&root)
                && state.revision == Some(Revision(3))
                && state.quarantined == 1
        });
        assert_eq!(fs::read(&marked).unwrap(), b"old");
        assert_eq!(fs::read(&child).unwrap(), vec![42u8; 128]);
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10))
            .expect("event loop exit")
            .unwrap();
        ui.join().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while running.load(Ordering::Acquire) != 0
                || ranked_running.load(Ordering::Acquire) != 0
                || admissions
                    .iter()
                    .any(source_proofs::ProofAdmission::is_busy)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("objectless fixture workers did not stop");
        let _ = shutdown.send(());
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("objectless fixture server did not stop")
            .unwrap();
    }

    #[test]
    fn untrusted_tree_cursor_cannot_authorize_global_actions() {
        use crate::tui::{
            paged_projection::IdentityChange,
            panels::Pane,
            tree::{
                TreeAction,
                remote::{DirectoryResult, RemoteTree},
            },
        };
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let file = root.join("file.txt");
        fs::write(&file, b"unchanged").unwrap();
        let snapshot = Arc::new(
            NativeSnapshotProvider
                .scan(&root, None, |_| ControlFlow::Continue(()))
                .unwrap(),
        );
        let root_entry = snapshot.root().clone();
        let file_entry = snapshot
            .entries()
            .find(|entry| entry.path == file)
            .unwrap()
            .clone();
        let mut tree = RemoteTree::new(root_entry.clone(), Revision(1), ByteMetric::Allocated);
        let fetch = tree.pending_requests().pop().unwrap();
        tree.accept_page(
            &fetch,
            DirectoryResult {
                revision: Revision(1),
                directory: root_entry.clone(),
                previous: None,
                next: None,
                total: 1,
                children: vec![file_entry.clone()],
            },
        )
        .unwrap();
        tree.action(TreeAction::Reveal(file_entry.id), 10);
        assert!(tree.invalidate_identities(&[IdentityChange {
            id: file_entry.id,
            disappeared: false,
            replaced: false,
            moved: true,
            unresolved: false,
        }]));
        assert_ne!(
            tree.trusted_focused_entry().map(|entry| entry.id),
            Some(file_entry.id)
        );
        assert!(!tree.invalidate_identities(&[IdentityChange {
            id: EntryId(u64::MAX),
            disappeared: true,
            replaced: false,
            moved: false,
            unresolved: false
        }]));
        let mut map = app(snapshot.clone());
        map.panels.toggle(Pane::Tree);
        map.remote_tree = Some(tree);
        map.input.set_workspace_available(true, true);
        assert!(map.active_entry().is_none());
        map.panels.set_focus(Pane::Map);
        map.state.select(crate::map::TileId::Entry(file_entry.id));
        assert_eq!(
            map.active_entry().map(|entry| entry.id),
            Some(file_entry.id)
        );
        map.panels.set_focus(Pane::Tree);
        let mut preview = Terminal::new(TestBackend::new(120, 40)).unwrap();
        preview.draw(|frame| map.draw(frame, 2.0).unwrap()).unwrap();
        let (tree_row, _) = map
            .painted
            .tree_rows
            .iter()
            .find(|(_, id)| *id == file_entry.id)
            .expect("painted stale tree row");
        let tree_click = (tree_row.x, tree_row.y);
        let initial = frame(&snapshot, root_entry.id, 1);
        let mut req = request(root_entry.id);
        req.root = root.clone();
        let (feed, _, _updates) = PagedFeed::fixture(req);
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let (finished, done) = std::sync::mpsc::channel();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(Client::new("http://127.0.0.1:1/", None, None).unwrap()),
                paged: Some(feed),
                displayed_page: Some(initial.clone()),
                paged_view: view(initial),
                local: true,
                tree_rebuild_after: Some(Revision(2)),
                observer: Some(observations),
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                Some(map),
                Options::default(),
                None,
                Some((workspace, None, palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut last = None;
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| {
                        panic!("tree action observation: {error}; last {last:?}")
                    });
                if predicate(&state) {
                    break state;
                }
                last = Some(state);
            }
        };
        wait(&|state| state.active.is_none() && state.revision == Some(Revision(1)));
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        events
            .send(key(KeyCode::Enter, KeyModifiers::CONTROL))
            .unwrap();
        wait(&|state| {
            state
                .message
                .as_deref()
                .is_some_and(|message| message.contains("Choose a local regular file"))
                && state.marks == 0
        });
        events
            .send(key(
                KeyCode::Enter,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ))
            .unwrap_or_else(|error| {
                panic!(
                    "native-open input failed: {error}; loop: {:?}",
                    done.try_recv()
                )
            });
        wait(&|state| {
            state
                .message
                .as_deref()
                .is_some_and(|message| message.contains("Select a verified local file"))
                && state.marks == 0
        });
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        events
            .send(key(KeyCode::Enter, KeyModifiers::SHIFT))
            .unwrap();
        let state = wait(&|state| {
            state.processed_inputs >= 5
                && state.directory.as_ref() == Some(&root)
                && !state.capture_open
                && !state.review_open
        });
        assert_eq!(state.marks, 0);
        assert_eq!(fs::read(&file).unwrap(), b"unchanged");
        events
            .send(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: tree_click.0,
                row: tree_click.1,
                modifiers: KeyModifiers::NONE,
            }))
            .unwrap();
        events
            .send(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
                column: tree_click.0,
                row: tree_click.1,
                modifiers: KeyModifiers::NONE,
            }))
            .unwrap();
        let state = wait(&|state| state.processed_inputs >= 7);
        assert!(state.active.is_none());
        assert_eq!(state.marks, 0);
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        let state = wait(&|state| state.processed_inputs >= 9 && state.marks == 1);
        assert_eq!(state.active.as_ref(), Some(&file));
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        ui.join().unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"unchanged");
    }

    #[test]
    fn event_loop_fences_a_mark_before_installing_an_already_published_page() {
        let source = snapshot(true);
        let initial = frame(&source, EntryId(1), 1);
        let mut entries: Vec<_> = source.entries().cloned().collect();
        entries
            .iter_mut()
            .find(|entry| entry.id == EntryId(3))
            .unwrap()
            .object = Some(ObjectId {
            volume: 1,
            file: 999,
        });
        let replacement = Arc::new(
            Snapshot::new(
                EntryId(1),
                entries,
                source.times(),
                ByteAttribution::OncePerObject,
                Vec::new(),
            )
            .unwrap(),
        );
        let newer = frame(&replacement, EntryId(1), 2);
        let (feed, _, updates) = PagedFeed::fixture(request(EntryId(1)));
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let (flagged, flag_seen) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::channel();
        let mut map = app(source);
        map.input.set_workspace_available(true, true);
        map.state.select(crate::map::TileId::Entry(EntryId(3)));
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let (finished, done) = std::sync::mpsc::channel();
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(Client::new("http://127.0.0.1:1/", None, None).unwrap()),
                paged: Some(feed),
                displayed_page: Some(initial.clone()),
                paged_view: view(initial),
                observer: Some(observations),
                after_flag: Some((flagged, released)),
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                Some(map),
                Options::default(),
                None,
                Some((workspace, None, palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        flag_seen.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut pending = view(newer.clone());
        pending.observed = Some(Revision(2));
        updates.send_replace(pending.clone());
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let held = loop {
            let state = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if state.observed == Some(Revision(2)) && state.marks == 1 && state.tracked == 1 {
                break state;
            }
        };
        assert_eq!(
            held.revision,
            Some(Revision(1)),
            "new frame must wait for this mark's replay"
        );
        pending.interest_ready = held.interest;
        pending.transition_revision = Some(Revision(2));
        pending.transition_epoch = 1;
        pending
            .identity_changes
            .push(super::super::super::paged_projection::IdentityChange {
                id: EntryId(3),
                disappeared: true,
                replaced: true,
                moved: false,
                unresolved: false,
            });
        updates.send_replace(pending);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut last = None;
        loop {
            let state = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("waiting for quarantine: {error}; last {last:?}"));
            if state.quarantined == 1 {
                break;
            }
            last = Some(state);
        }
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut last = None;
        loop {
            let state = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("waiting for review block: {error}; last {last:?}"));
            if state
                .message
                .as_deref()
                .is_some_and(|message| message.contains("unresolved history"))
                && !state.capture_open
            {
                break;
            }
            last = Some(state);
        }
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        ui.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_confirmed_indexed_cleanup_refreshes_the_live_map() {
        terminal_indexed_cleanup(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_indexed_cleanup_without_local_provenance_is_denied() {
        terminal_indexed_cleanup(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_root_replaced_after_authority_capture_is_denied() {
        terminal_indexed_cleanup(true, true).await;
    }

    async fn terminal_indexed_cleanup(trusted: bool, replace_root: bool) {
        use crate::api::{Api, ListenerConfig, Refresh, RefreshReply, StreamEvent};
        use crate::daemon::{RefreshHandle, RefreshRequest, Runtime, Settings};
        use crate::index::Index;
        struct Managed(RefreshHandle);
        impl Refresh for Managed {
            fn roots(&self) -> Vec<PathBuf> {
                self.0.roots()
            }
            fn request(&self, root: &Path) -> RefreshReply {
                match self.0.request_refresh(root) {
                    RefreshRequest::Queued => RefreshReply::Queued,
                    RefreshRequest::AlreadyPending => RefreshReply::AlreadyPending,
                    RefreshRequest::Fresh => RefreshReply::Fresh,
                    RefreshRequest::UnknownRoot | RefreshRequest::Stopping => RefreshReply::Busy,
                }
            }
            fn reconcile(&self, root: &Path, completion: crate::api::ReconcileCompletion) -> bool {
                self.0.reconcile_after_mutation(root, completion)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let child_dir = root.join("items");
        fs::create_dir_all(&child_dir).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let trusted_cleanup_roots = if trusted {
            vec![crate::cleanup::NativeCleanupRoot::capture(&root).unwrap()]
        } else {
            Vec::new()
        };
        if replace_root {
            fs::rename(&root, temp.path().join("old-root")).unwrap();
            fs::create_dir_all(root.join("items")).unwrap();
        }
        let authorized = trusted && !replace_root;
        let state_dir = temp.path().join("service state");
        fs::create_dir_all(&state_dir).unwrap();
        let child_dir = root.join("items");
        let file = child_dir.join("terminal-disposable");
        fs::write(&file, b"disposable").unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap();
        let handle = RefreshHandle::new(vec![root.clone()]).unwrap();
        let api = Api::new(index.clone(), Arc::new(Managed(handle.clone()))).unwrap();
        let publish = api.clone();
        let (progress, progress_events) = std::sync::mpsc::channel();
        let _daemon = Runtime::start(
            index.clone(),
            Settings {
                roots: vec![root.clone()],
                state_directory: Some(state_dir.clone()),
                ..Settings::default()
            },
            handle,
            move |commits| publish.publish(commits).map_err(Into::into),
            move |event| {
                let _ = progress.send(event);
            },
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let status = progress_events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("initial daemon scan");
            if !status.active && status.error.is_none() && status.last_completed.is_some() {
                break;
            }
        }
        let initial_revision = index.read().unwrap().watermark();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api)
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let server =
            tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let mut stream = client.subscribe(initial_revision).await.unwrap();
        let feed = PagedFeed::start(
            client.clone(),
            DirectoryRequest {
                root: root.clone(),
                directory: None,
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            },
            Duration::from_millis(16),
        )
        .unwrap();
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let (finished, done) = std::sync::mpsc::channel();
        let observed_path = file.clone();
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                paged: Some(feed),
                trusted_cleanup_roots,
                observed_path: Some(observed_path),
                observer: Some(observations),
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                None,
                Options::default(),
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut last = None;
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| {
                        panic!("event loop observation: {error}; last {last:?}")
                    });
                if predicate(&state) {
                    break state;
                }
                last = Some(state);
            }
        };
        wait(&|state| {
            state.revision == Some(initial_revision) && state.directory.as_ref() == Some(&root)
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&child_dir));
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.directory.as_ref() == Some(&child_dir));
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&file));
        events
            .send(key(KeyCode::Delete, KeyModifiers::CONTROL))
            .unwrap();
        wait(&|state| {
            state.review_state == Some((true, CleanupMode::Permanent, !authorized, false, false))
        });
        if !authorized {
            events
                .send(key(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            wait(&|state| !state.review_open);
            events
                .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
                .unwrap();
            done.recv_timeout(Duration::from_secs(10))
                .expect("event loop exit")
                .unwrap();
            ui.join().unwrap();
            assert!(
                file.exists(),
                "unverified indexed cleanup must not remove the file"
            );
            assert!(
                index
                    .read()
                    .unwrap()
                    .by_path(&root, &file)
                    .unwrap()
                    .is_some()
            );
            server.abort();
            return;
        }
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.review_state == Some((true, CleanupMode::Permanent, false, true, false))
        });
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.review_state == Some((true, CleanupMode::Permanent, false, false, false))
        });
        assert!(file.exists(), "default No must keep the file");
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.review_state == Some((true, CleanupMode::Permanent, false, true, false))
        });
        events
            .send(key(KeyCode::Char('y'), KeyModifiers::NONE))
            .unwrap();
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.review_state == Some((true, CleanupMode::Permanent, false, false, true))
        });
        events
            .send(Event::Paste("DELETE PERMANENTLY".into()))
            .unwrap();
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.review_results_ready);
        assert!(!file.exists());
        let read = index.read().unwrap();
        assert!(read.by_path(&root, &file).unwrap().is_none());
        let target_revision = read.watermark();
        assert!(target_revision > initial_revision);
        drop(read);
        let commit = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match stream.recv().await.unwrap() {
                    StreamEvent::Commit { commit } if commit.revision >= target_revision => {
                        break commit.revision;
                    }
                    StreamEvent::Resnapshot { reason, .. } => {
                        panic!("unexpected stream gap: {reason:?}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("post-cleanup commit");
        wait(&|state| {
            state.revision.is_some_and(|revision| revision >= commit)
                && state.directory.as_ref() == Some(&child_dir)
                && state.observed_path_present == Some(false)
        });
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        let state = wait(&|state| !state.review_open || state.review_closed);
        if state.review_open {
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            wait(&|state| !state.review_open);
        }
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10))
            .expect("event loop exit")
            .unwrap();
        ui.join().unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn websocket_delete_recreate_burst_cannot_reselect_stale_tile() {
        use crate::{
            api::{Client, QueryResult, RefreshReply, StreamEvent},
            index::{Commit, EntryDelta, Index, RootDelta},
        };
        use axum::{
            Json, Router,
            extract::{Query, WebSocketUpgrade, ws::Message},
            routing::{get, post},
        };
        use std::{
            collections::BTreeMap,
            net::Ipv4Addr,
            sync::atomic::{AtomicU64, Ordering},
        };
        use tokio::{
            sync::{mpsc, watch},
            time,
        };

        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = root.join("selected");
        fs::write(&path, b"before").unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap();
        let selected = read.by_path(&root, &path).unwrap().unwrap();
        drop(read);
        let id = selected.entry.id;
        let mut recreated = selected.clone();
        recreated.entry.object.as_mut().unwrap().file += 1;
        let make_commit = |revision, entries| Commit {
            revision: Revision(revision),
            roots: vec![RootDelta {
                root: root.clone(),
                entries,
                reference_at: UNIX_EPOCH,
                completed_scan: None,
                subtree_scans: Vec::new(),
            }],
        };
        let remove = serde_json::to_string(&StreamEvent::Commit {
            commit: make_commit(2, vec![EntryDelta::Remove(id)]),
        })
        .unwrap();
        let restore = serde_json::to_string(&StreamEvent::Commit {
            commit: make_commit(3, vec![EntryDelta::Upsert(Box::new(recreated))]),
        })
        .unwrap();
        let latest = Arc::new(AtomicU64::new(1));
        let (start, gate) = watch::channel(false);
        let (page_release, page_gate) = watch::channel(false);
        let (continue_stream, mut stream_gate) = watch::channel(false);
        let (messages, mut received) = mpsc::unbounded_channel();
        let routes = Router::new()
            .route(
                "/v1/directory",
                post({
                    let latest = latest.clone();
                    let root_entry = root_entry.clone();
                    let selected = selected.clone();
                    move || {
                        let latest = latest.clone();
                        let root_entry = root_entry.clone();
                        let selected = selected.clone();
                        let mut page_gate = page_gate.clone();
                        async move {
                            let revision = latest.load(Ordering::SeqCst);
                            if revision > 1 {
                                page_gate.wait_for(|value| *value).await.unwrap();
                            }
                            Json(DirectoryPage {
                                watermark: Revision(revision),
                                reference_at: UNIX_EPOCH,
                                directory: root_entry,
                                children: vec![selected],
                                next: None,
                                previous: None,
                            })
                        }
                    }
                }),
            )
            .route(
                "/v1/query",
                post({
                    let latest = latest.clone();
                    move || {
                        let latest = latest.clone();
                        let root_entry = root_entry.clone();
                        async move {
                            Json(QueryResult {
                                watermark: Revision(latest.load(Ordering::SeqCst)),
                                entries: vec![root_entry],
                                next: None,
                            })
                        }
                    }
                }),
            )
            .route("/v1/refresh", post(|| async { Json(RefreshReply::Fresh) }))
            .route(
                "/v1/stream",
                get(
                    move |Query(_): Query<BTreeMap<String, String>>, ws: WebSocketUpgrade| async move {
                        ws.on_upgrade(move |mut socket| async move {
                            socket
                                .send(Message::Text(
                                    serde_json::to_string(&StreamEvent::Ready {
                                        watermark: Revision(1),
                                    })
                                    .unwrap()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            let mut gate = gate;
                            gate.wait_for(|value| *value).await.unwrap();
                            latest.store(3, Ordering::SeqCst);
                            socket.send(Message::Text(remove.into())).await.unwrap();
                            if let Some(Ok(Message::Text(ack))) = socket.recv().await {
                                messages.send(ack.to_string()).unwrap();
                            }
                            stream_gate.wait_for(|value| *value).await.unwrap();
                            socket.send(Message::Text(restore.into())).await.unwrap();
                            if let Some(Ok(Message::Text(ack))) = socket.recv().await {
                                messages.send(ack.to_string()).unwrap();
                            }
                            std::future::pending::<()>().await;
                        })
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let mut feed = PagedFeed::start(
            Client::new(&endpoint, None, None).unwrap(),
            DirectoryRequest {
                root,
                directory: None,
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            },
            Duration::from_millis(16),
        )
        .unwrap();
        let _feed_terminal = feed.drive_test_terminal();
        let mut feed_view = feed.view.clone();
        let initial = time::timeout(Duration::from_secs(10), async {
            loop {
                let view = feed_view.borrow_and_update().clone();
                if view
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.page.watermark == Revision(1))
                {
                    break view;
                }
                feed_view.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let mut map = app(Arc::new(initial.frame.as_ref().unwrap().snapshot.clone()));
        map.state.select(crate::map::TileId::Entry(id));
        let area = Rect::new(0, 0, 80, 24);
        map.event(key(KeyCode::Char('+'), KeyModifiers::NONE), area, 2.0)
            .unwrap();
        map.event(key(KeyCode::Char('?'), KeyModifiers::NONE), area, 2.0)
            .unwrap();
        let viewport = map.state.viewport();
        let mut workspace = Workspace {
            paged: Some(feed),
            paged_view: initial,
            ..Workspace::default()
        };
        let mut map = Some(map);
        let mut live = LiveView::default();
        let mut dirty = false;
        // Frame publication precedes installation of the terminal interest. Wait
        // for the stream's Ready event and matching interest before releasing the
        // first commit; otherwise the fixture can race the approval handshake.
        let gate = workspace.paged.as_ref().unwrap().proof_gate.clone();
        if time::timeout(Duration::from_secs(10), async {
            loop {
                let view = feed_view.borrow_and_update().clone();
                let current_token = workspace.paged.as_ref().unwrap().interest_token();
                if view.connected
                    && view.observed == Some(Revision(1))
                    && current_token.is_some()
                    && view.interest_ready == current_token
                {
                    break;
                }
                feed_view.changed().await.unwrap();
            }
        })
        .await
        .is_err()
        {
            let view = feed_view.borrow().clone();
            panic!(
                "initial interest not ready: phase={}, observed={:?}, connected={}, ready={:?}, current={:?}, problem={:?}",
                gate.test_phase(),
                view.observed,
                view.connected,
                view.interest_ready,
                workspace.paged.as_ref().unwrap().interest_token(),
                view.problem
            );
        }
        start.send(true).unwrap();
        let ack2 = time::timeout(Duration::from_secs(10), received.recv())
            .await
            .unwrap_or_else(|_| {
                let view = feed_view.borrow().clone();
                panic!("ACK 2 timed out: phase={}, observed={:?}, connected={}, ready={:?}, problem={:?}, identity_changes={:?}", gate.test_phase(), view.observed, view.connected, view.interest_ready, view.problem, view.identity_changes);
            })
            .expect("stream closed before ACK 2");
        let applied2 = feed_view.borrow().clone();
        assert_eq!(applied2.observed, Some(Revision(2)));
        assert!(
            applied2
                .identity_changes
                .iter()
                .any(|change| change.id == id && change.disappeared)
        );
        continue_stream.send(true).unwrap();
        let ack3 = time::timeout(Duration::from_secs(10), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            [ack2.as_str(), ack3.as_str()],
            ["{\"ack\":2}", "{\"ack\":3}"]
        );
        let next = time::timeout(Duration::from_secs(10), async {
            loop {
                let view = feed_view.borrow_and_update().clone();
                if view.observed == Some(Revision(3)) && !view.identity_changes.is_empty() {
                    break view;
                }
                feed_view.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(next.frame.as_ref().unwrap().page.watermark, Revision(1));
        accept_paged_view(
            &mut workspace,
            &mut map,
            &mut live,
            next.clone(),
            "map",
            &mut dirty,
        )
        .unwrap();
        let app = map.as_mut().unwrap();
        assert_ne!(app.state.selection(), Some(crate::map::TileId::Entry(id)));
        assert!(app.help.is_open());
        assert_eq!(app.state.viewport(), viewport);
        app.state.select(crate::map::TileId::Entry(id));
        accept_paged_view(&mut workspace, &mut map, &mut live, next, "map", &mut dirty).unwrap();
        assert_ne!(
            map.as_ref().unwrap().state.selection(),
            Some(crate::map::TileId::Entry(id))
        );
        page_release.send(true).unwrap();
        server.abort();
    }

    #[tokio::test]
    #[ignore = "extensive"]
    async fn semantic_replay_over_16m_is_atomic_and_keeps_modal_responsive() {
        use crate::{
            api::{
                Client, QueryResult, RefreshReply, SemanticReplayPage, SemanticReplayRequest,
                StreamEvent,
            },
            index::{EntryDelta, Index, SemanticEvent},
        };
        use axum::{
            Json, Router,
            extract::WebSocketUpgrade,
            extract::ws::Message,
            routing::{get, post},
        };
        use std::{
            net::Ipv4Addr,
            sync::atomic::{AtomicU64, Ordering},
        };
        use tokio::{
            sync::{mpsc, watch},
            time,
        };

        const ENTRY_PAGES: u64 = 48;
        const ISSUE_PAGES: u64 = 20;
        const ISSUE_CHUNK: usize = 60_000;
        const PER_PAGE: u64 = 10;
        const NAME_BYTES: usize = 20_000;
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::write(root.join("selected"), b"fixture").unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap();
        let selected = read
            .by_path(&root, &root.join("selected"))
            .unwrap()
            .unwrap();
        drop(read);
        let selected_id = selected.entry.id;
        let latest = Arc::new(AtomicU64::new(1));
        let served_bytes = Arc::new(AtomicU64::new(0));
        let (begin, gate) = watch::channel(false);
        let (release, replay_gate) = watch::channel(false);
        let (paused, mut pause_seen) = mpsc::unbounded_channel();
        let (acks, mut ack_seen) = mpsc::unbounded_channel();
        let semantic_route = {
            let root = root.clone();
            let selected = selected.clone();
            let latest = latest.clone();
            let served_bytes = served_bytes.clone();
            move |Json(request): Json<SemanticReplayRequest>| {
                let root = root.clone();
                let selected = selected.clone();
                let latest = latest.clone();
                let served_bytes = served_bytes.clone();
                let paused = paused.clone();
                let mut replay_gate = replay_gate.clone();
                async move {
                    assert_eq!(request.revision, Revision(2));
                    if request.ordinal == 1 {
                        paused.send(()).unwrap();
                        replay_gate.wait_for(|value| *value).await.unwrap();
                    }
                    let mut events = Vec::new();
                    if request.ordinal == 0 {
                        events.push(SemanticEvent::Root { path: root.clone() });
                        events.push(SemanticEvent::Entry(EntryDelta::Remove(selected_id)));
                    }
                    if request.ordinal < ENTRY_PAGES {
                        for item in 0..PER_PAGE {
                            let n = request.ordinal * PER_PAGE + item;
                            let mut entry = selected.clone();
                            entry.entry.id = EntryId(10_000 + n);
                            entry.entry.path =
                                root.join(format!("{n:04}-{}", "x".repeat(NAME_BYTES)));
                            entry.entry.object.as_mut().unwrap().file = u128::from(10_000 + n);
                            events.push(SemanticEvent::Entry(EntryDelta::Upsert(Box::new(entry))));
                        }
                    } else {
                        let chunk = request.ordinal - ENTRY_PAGES;
                        if chunk == 0 {
                            events.push(SemanticEvent::Reference { time: UNIX_EPOCH });
                            events.push(SemanticEvent::ScanBegin {
                                subtree: None,
                                times: SnapshotTimes {
                                    started_at: UNIX_EPOCH,
                                    finished_at: UNIX_EPOCH,
                                    reference_at: UNIX_EPOCH,
                                },
                            });
                            events.push(SemanticEvent::ScanIssueBegin {
                                path: root.join("broken"),
                                kind: std::io::ErrorKind::PermissionDenied,
                                message_bytes: (ISSUE_PAGES as usize * ISSUE_CHUNK) as u64,
                            });
                        }
                        events.push(SemanticEvent::ScanIssueChunk {
                            offset: chunk * ISSUE_CHUNK as u64,
                            data_hex: "61".repeat(ISSUE_CHUNK),
                        });
                    }
                    let next = if request.ordinal + 1 == ENTRY_PAGES + ISSUE_PAGES {
                        events.push(SemanticEvent::ScanIssueEnd);
                        events.push(SemanticEvent::ScanEnd);
                        events.push(SemanticEvent::RootEnd);
                        events.push(SemanticEvent::End);
                        latest.store(2, Ordering::SeqCst);
                        None
                    } else {
                        Some(format!("page-{}", request.ordinal + 1))
                    };
                    let page = SemanticReplayPage {
                        revision: Revision(2),
                        ordinal: request.ordinal,
                        events,
                        next,
                        instance: None,
                    };
                    served_bytes.fetch_add(
                        serde_json::to_vec(&page).unwrap().len() as u64,
                        Ordering::SeqCst,
                    );
                    Json(page)
                }
            }
        };
        let routes = Router::new()
            .route(
                "/v1/directory",
                post({
                    let root_entry = root_entry.clone();
                    let selected = selected.clone();
                    let latest = latest.clone();
                    move || {
                        let root_entry = root_entry.clone();
                        let selected = selected.clone();
                        let latest = latest.clone();
                        async move {
                            let revision = latest.load(Ordering::SeqCst);
                            Json(DirectoryPage {
                                watermark: Revision(revision),
                                reference_at: UNIX_EPOCH,
                                directory: root_entry,
                                children: if revision == 1 {
                                    vec![selected]
                                } else {
                                    Vec::new()
                                },
                                next: None,
                                previous: None,
                            })
                        }
                    }
                }),
            )
            .route(
                "/v1/query",
                post({
                    let root_entry = root_entry.clone();
                    let latest = latest.clone();
                    move || {
                        let root_entry = root_entry.clone();
                        let latest = latest.clone();
                        async move {
                            Json(QueryResult {
                                watermark: Revision(latest.load(Ordering::SeqCst)),
                                entries: vec![root_entry],
                                next: None,
                            })
                        }
                    }
                }),
            )
            .route("/v1/refresh", post(|| async { Json(RefreshReply::Fresh) }))
            .route("/v1/semantic-replay", post(semantic_route.clone()))
            .route("/v2/semantic-replay", post(semantic_route))
            .route(
                "/v1/stream",
                get(move |ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(move |mut socket| async move {
                        socket
                            .send(Message::Text(
                                serde_json::to_string(&StreamEvent::Ready {
                                    watermark: Revision(1),
                                })
                                .unwrap()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        let mut gate = gate;
                        gate.wait_for(|value| *value).await.unwrap();
                        socket
                            .send(Message::Text(
                                serde_json::to_string(&StreamEvent::CommitPaged {
                                    revision: Revision(2),
                                })
                                .unwrap()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        while let Some(Ok(message)) = socket.recv().await {
                            if let Message::Text(text) = message
                                && text.contains("\"ack\"")
                            {
                                acks.send(text.to_string()).unwrap();
                                break;
                            }
                        }
                        std::future::pending::<()>().await;
                    })
                }),
            );
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let mut feed = PagedFeed::start(
            Client::new(&endpoint, None, None).unwrap(),
            DirectoryRequest {
                root,
                directory: None,
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            },
            Duration::from_millis(16),
        )
        .unwrap();
        let mut updates = feed.view.clone();
        let initial = time::timeout(Duration::from_secs(20), async {
            loop {
                let view = updates.borrow_and_update().clone();
                if view
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.page.watermark == Revision(1))
                {
                    break view;
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let initial_frame = initial.frame.as_ref().unwrap();
        assert!(feed.update_interest(
            initial_frame.snapshot.root().path.clone(),
            initial_frame.page.watermark,
            initial_frame.request.clone(),
            initial_frame.snapshot.entries().cloned().collect(),
            0,
            true,
        ));
        let initial = time::timeout(Duration::from_secs(20), async {
            loop {
                feed.poll_stage();
                let view = updates.borrow_and_update().clone();
                if view.connected && !view.refreshing && feed.interest_ready(&view) {
                    break view;
                }
                tokio::select! {
                    changed = updates.changed() => { changed.unwrap(); }
                    _ = time::sleep(Duration::from_millis(10)) => {}
                }
            }
        })
        .await
        .expect("initial semantic replay interest did not become ready");
        let mut map = app(Arc::new(initial.frame.as_ref().unwrap().snapshot.clone()));
        map.state.select(crate::map::TileId::Entry(selected_id));
        let area = Rect::new(0, 0, 80, 24);
        map.event(key(KeyCode::Char('+'), KeyModifiers::NONE), area, 2.0)
            .unwrap();
        map.event(key(KeyCode::Char('?'), KeyModifiers::NONE), area, 2.0)
            .unwrap();
        let viewport = map.state.viewport();
        let mut workspace = Workspace {
            paged: Some(feed),
            paged_view: initial,
            ..Workspace::default()
        };
        let mut map = Some(map);
        let mut live = LiveView::default();
        let mut dirty = false;
        begin.send(true).unwrap();
        time::timeout(Duration::from_secs(20), pause_seen.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updates.borrow().observed, Some(Revision(1)));
        assert_eq!(
            updates.borrow().frame.as_ref().unwrap().page.watermark,
            Revision(1)
        );
        assert!(
            ack_seen.try_recv().is_err(),
            "partial replay must not be acknowledged"
        );
        let current = map.as_mut().unwrap();
        assert!(current.help.is_open());
        current
            .event(key(KeyCode::Esc, KeyModifiers::NONE), area, 2.0)
            .unwrap();
        current
            .event(key(KeyCode::Char('?'), KeyModifiers::NONE), area, 2.0)
            .unwrap();
        assert!(current.help.is_open());
        assert_eq!(
            current.state.selection(),
            Some(crate::map::TileId::Entry(selected_id))
        );
        assert_eq!(current.state.viewport(), viewport);
        release.send(true).unwrap();
        assert_eq!(
            time::timeout(Duration::from_secs(180), async {
                loop {
                    workspace.paged.as_mut().unwrap().poll_stage();
                    tokio::select! {
                        ack = ack_seen.recv() => break ack,
                        _ = time::sleep(Duration::from_millis(5)) => {}
                    }
                }
            })
            .await
            .unwrap()
            .unwrap(),
            "{\"ack\":2}"
        );
        assert!(served_bytes.load(Ordering::SeqCst) > 16 * 1024 * 1024);
        let applied = time::timeout(Duration::from_secs(20), async {
            loop {
                let view = updates.borrow_and_update().clone();
                if view.observed == Some(Revision(2))
                    && view
                        .identity_changes
                        .iter()
                        .any(|change| change.id == selected_id && change.disappeared)
                {
                    break view;
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        accept_paged_view(
            &mut workspace,
            &mut map,
            &mut live,
            applied,
            "map",
            &mut dirty,
        )
        .unwrap();
        let current = map.as_ref().unwrap();
        assert_ne!(
            current.state.selection(),
            Some(crate::map::TileId::Entry(selected_id))
        );
        assert!(current.help.is_open());
        assert_eq!(current.state.viewport(), viewport);
        server.abort();
    }

    fn draw(map: &mut MapApp<'_, TerminalMapSource>) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
        terminal
            .draw(|frame| map.draw(frame, 2.0).unwrap())
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn paged_cleanup_is_blocked_even_without_a_remote_tree() {
        let (feed, _, _) = PagedFeed::fixture(request(EntryId(1)));
        let mut workspace = Workspace {
            paged: Some(feed),
            ..Workspace::default()
        };
        let mut map = app(snapshot(true));
        assert!(map.remote_tree.is_none());
        workspace
            .open_review_inner(Some(&mut map), false, Some(CleanupMode::Trash))
            .unwrap();
        assert!(workspace.review.is_none());
        assert_eq!(
            workspace.file_message.as_deref(),
            Some("Indexed review is unavailable while loading")
        );
    }

    #[tokio::test]
    #[ignore = "extensive"]
    async fn real_live_threshold_quarantines_recreated_mark_before_paged_install() {
        use crate::{
            api::{Client, QueryResult, RefreshReply, SnapshotData, SnapshotResponse, StreamEvent},
            index::{Commit, EntryDelta, Index, MAX_SNAPSHOT_ENTRIES, RootDelta},
        };
        use axum::{
            Json, Router,
            extract::{WebSocketUpgrade, ws::Message},
            routing::{get, post},
        };
        use std::{
            net::Ipv4Addr,
            sync::atomic::{AtomicU64, Ordering},
        };
        use tokio::{sync::watch, time};

        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = root.join("selected");
        fs::write(&path, b"before").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        db.commit(&[update]).unwrap();
        let read = db.read().unwrap();
        let original = read.snapshot(&root).unwrap().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap();
        let selected = read.by_path(&root, &path).unwrap().unwrap();
        drop(read);
        let id = selected.entry.id;
        let mut replacement = selected.clone();
        replacement.entry.object.as_mut().unwrap().file += 1;
        let initial = SnapshotResponse {
            watermark: Revision(1),
            snapshot: Some(SnapshotData {
                root: original.root().id,
                entries: original.entries().cloned().collect(),
                times: original.times(),
                issues: original.issues().to_vec(),
                completed_scan: None,
                subtree_scans: Vec::new(),
            }),
            sync: None,
        };
        let (release, gate) = watch::channel(false);
        let latest = Arc::new(AtomicU64::new(1));
        let routes = Router::new()
            .route(
                "/v1/snapshot",
                post(move || {
                    let initial = initial.clone();
                    async move { Json(initial) }
                }),
            )
            .route("/v1/refresh", post(|| async { Json(RefreshReply::Fresh) }))
            .route(
                "/v1/query",
                post({
                    let latest = latest.clone();
                    let root_entry = root_entry.clone();
                    move || {
                        let latest = latest.clone();
                        let root_entry = root_entry.clone();
                        async move {
                            Json(QueryResult {
                                watermark: Revision(latest.load(Ordering::SeqCst)),
                                entries: vec![root_entry],
                                next: None,
                            })
                        }
                    }
                }),
            )
            .route(
                "/v1/directory",
                post({
                    let latest = latest.clone();
                    let root_entry = root_entry.clone();
                    let replacement = replacement.clone();
                    move || {
                        let latest = latest.clone();
                        let root_entry = root_entry.clone();
                        let replacement = replacement.clone();
                        async move {
                            Json(DirectoryPage {
                                watermark: Revision(latest.load(Ordering::SeqCst)),
                                reference_at: UNIX_EPOCH,
                                directory: root_entry,
                                children: vec![replacement],
                                next: None,
                                previous: None,
                            })
                        }
                    }
                }),
            )
            .route(
                "/v1/stream",
                get({
                    let latest = latest.clone();
                    let root = root.clone();
                    let selected = selected.clone();
                    let replacement = replacement.clone();
                    move |ws: WebSocketUpgrade| {
                        let latest = latest.clone();
                        let root = root.clone();
                        let selected = selected.clone();
                        let replacement = replacement.clone();
                        let mut gate = gate.clone();
                        async move {
                            ws.on_upgrade(move |mut socket| async move {
                                let start = latest.load(Ordering::SeqCst);
                                socket
                                    .send(Message::Text(
                                        serde_json::to_string(&StreamEvent::Ready {
                                            watermark: Revision(start),
                                        })
                                        .unwrap()
                                        .into(),
                                    ))
                                    .await
                                    .unwrap();
                                if start > 1 {
                                    std::future::pending::<()>().await;
                                    return;
                                }
                                gate.wait_for(|ready| *ready).await.unwrap();
                                let make = |revision, entries| StreamEvent::Commit {
                                    commit: Commit {
                                        revision: Revision(revision),
                                        roots: vec![RootDelta {
                                            root: root.clone(),
                                            entries,
                                            reference_at: UNIX_EPOCH,
                                            completed_scan: None,
                                            subtree_scans: Vec::new(),
                                        }],
                                    },
                                };
                                let mut revision = 2;
                                for changes in [
                                    vec![EntryDelta::Remove(id)],
                                    vec![EntryDelta::Upsert(Box::new(replacement))],
                                ] {
                                    socket
                                        .send(Message::Text(
                                            serde_json::to_string(&make(revision, changes))
                                                .unwrap()
                                                .into(),
                                        ))
                                        .await
                                        .unwrap();
                                    socket.recv().await.unwrap().unwrap();
                                    revision += 1;
                                }
                                for batch in 0..=(MAX_SNAPSHOT_ENTRIES / 500) {
                                    let entries = (0..500)
                                        .map(|item| {
                                            let number = u64::from(batch) * 500 + item;
                                            let mut value = selected.clone();
                                            value.entry.id = EntryId(100_000 + number);
                                            value.entry.path = root.join(format!("extra-{number}"));
                                            value.entry.object.as_mut().unwrap().file =
                                                u128::from(100_000 + number);
                                            EntryDelta::Upsert(Box::new(value))
                                        })
                                        .collect();
                                    socket
                                        .send(Message::Text(
                                            serde_json::to_string(&make(revision, entries))
                                                .unwrap()
                                                .into(),
                                        ))
                                        .await
                                        .unwrap();
                                    latest.store(revision, Ordering::SeqCst);
                                    if !matches!(socket.recv().await, Some(Ok(_))) {
                                        return;
                                    }
                                    revision += 1;
                                }
                                std::future::pending::<()>().await;
                            })
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = Client::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            None,
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let feed = LiveFeed::start(
            client.clone(),
            root.clone(),
            root.clone(),
            Duration::from_millis(16),
        )
        .unwrap();
        let mut updates = feed.view.clone();
        let initial = time::timeout(Duration::from_secs(30), async {
            loop {
                let view = updates.borrow_and_update().clone();
                if view.snapshot.is_some() {
                    break view;
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let old = initial.snapshot.as_ref().unwrap().clone();
        let mut map = app(old.clone());
        map.state.select(crate::map::TileId::Entry(id));
        map.event(
            key(KeyCode::Char('?'), KeyModifiers::NONE),
            Rect::new(0, 0, 80, 24),
            2.0,
        )
        .unwrap();
        let mut workspace = Workspace {
            feed: Some(feed),
            client: Some(client.clone()),
            ..Workspace::default()
        };
        toggle_path(&mut workspace.selection, &old, id, vec![]);
        assert_eq!(workspace.selection.filesystem().len(), 1);
        release.send(true).unwrap();
        let mut live = time::timeout(Duration::from_secs(240), async {
            loop {
                let view = updates.borrow_and_update().clone();
                if view.snapshot_limit {
                    break view;
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .expect("live stream did not cross the real snapshot threshold");
        let request = DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let paged =
            PagedFeed::start_with_canonical(client, request, Some(root), Duration::from_millis(16))
                .unwrap();
        let mut page_updates = paged.view.clone();
        let mut map = Some(map);
        let mut dirty = false;
        install_snapshot_limit_fallback(&mut workspace, &mut map, &mut live, paged, &mut dirty);
        assert!(workspace.gap_barrier.is_some());
        assert_eq!(workspace.selection.filesystem().len(), 1);
        assert!(map.as_ref().unwrap().help.is_open());
        let fresh = time::timeout(Duration::from_secs(30), async {
            loop {
                let view = page_updates.borrow_and_update().clone();
                if view.frame.is_some() {
                    break view;
                }
                page_updates.changed().await.unwrap();
            }
        })
        .await
        .expect("paged root did not arrive");
        accept_paged_view(
            &mut workspace,
            &mut map,
            &mut live,
            fresh,
            "map",
            &mut dirty,
        )
        .unwrap();
        let map = map.as_ref().unwrap();
        assert_ne!(map.state.selection(), Some(crate::map::TileId::Entry(id)));
        assert!(map.help.is_open());
        assert_eq!(workspace.selection.filesystem().len(), 1);
        let current = map.snapshot.entry(id).unwrap();
        assert!(
            !workspace.selection.filesystem()[0].matches_in(&map.snapshot, current),
            "old mark must not authorize the recreated object"
        );
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn global_search_enter_jumps_to_another_indexed_root() {
        use crate::{
            api::{Api, ListenerConfig, Refresh, RefreshReply},
            index::Index,
        };
        struct Fresh(Vec<PathBuf>);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                self.0.clone()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let a = fs::canonicalize(a).unwrap();
        let b = fs::canonicalize(b).unwrap();
        let target = b.join("unique-target");
        fs::write(&target, b"target").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        for root in [&a, &b] {
            let scan = db.scan(root, |_| ControlFlow::Continue(())).unwrap();
            db.commit(&[scan]).unwrap();
        }
        let api = Api::new(db.clone(), Arc::new(Fresh(vec![a.clone(), b.clone()]))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            bound
                .serve(async {
                    let _ = shutdown_rx.await;
                })
                .await
        });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: a.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let first = Arc::new(paged_live::fetch(&client, request.clone()).await.unwrap());
        let mut target_request = request.clone();
        target_request.root = b.clone();
        let target_frame = paged_live::fetch(&client, target_request).await.unwrap();
        let target_entry = target_frame
            .snapshot
            .entries()
            .find(|entry| entry.path == target)
            .unwrap()
            .clone();
        let mut selection = CleanupSelection::default();
        selection.flag_filesystem(
            FilesystemMark::from_indexed(target_frame.snapshot.root(), &target_entry, vec![])
                .unwrap(),
        );
        let mut mark_evidence = HashMap::new();
        mark_evidence.insert(target.clone(), (target_frame.page.watermark, target_entry));
        let mut map = app(Arc::new(first.snapshot.clone()));
        map.revision = Some(first.page.watermark);
        map.input.set_workspace_available(true, true);
        let feed = PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let query = Query {
            view: View::Search,
            text: "unique-target".into(),
            scope: None,
            metric: ByteMetric::Apparent,
            filters: Default::default(),
        };
        let search = SearchPane::open(
            crate::tui::managed_paged_search(client.clone()).unwrap(),
            query,
            String::new(),
            50,
            false,
            true,
        )
        .unwrap();
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let (finished, done) = std::sync::mpsc::channel();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ui_running = running.clone();
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                paged: Some(feed),
                displayed_page: Some(first.clone()),
                paged_view: view(first),
                search: Some(search),
                search_open: true,
                starts_in_search: false,
                source_roots: vec![a, b],
                source_roots_requested: true,
                selection,
                mark_evidence,
                selection_jobs_running: ui_running,
                observer: Some(observations),
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                Some(map),
                Options::default(),
                None,
                Some((workspace, None, palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(25);
            let mut last = None;
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| {
                        panic!("waiting for search event: {error}; last {last:?}")
                    });
                if predicate(&state) {
                    break;
                }
                last = Some(state);
            }
        };
        wait(&|state| state.search_ready);
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.active.as_ref() == Some(&target)
                && state.quarantined == 1
                && !state.page_loading
                && !state.search_open
        });
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state
                .message
                .as_deref()
                .is_some_and(|message| message.contains("unresolved history"))
                && !state.capture_open
                && state.review_attempts >= 1
        });
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        ui.join().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while running.load(Ordering::Acquire) != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("selection workers did not stop");
        shutdown.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("server did not stop")
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn source_discovery_retries_after_daemon_reconnects() {
        use crate::{
            api::{Api, ListenerConfig, Refresh, RefreshReply},
            index::Index,
        };
        struct Fresh(Vec<PathBuf>);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                self.0.clone()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let a = fs::canonicalize(a).unwrap();
        let b = fs::canonicalize(b).unwrap();
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        drop(socket);
        let client = Client::new(&format!("http://127.0.0.1:{port}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: a.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let feed = PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let mut workspace = Workspace {
            client: Some(client),
            paged: Some(feed),
            ..Workspace::default()
        };
        let mut app: Option<MapApp<'_, TerminalMapSource>> = None;
        let mut dirty = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while workspace.source_roots_retry_at.is_none() {
            poll_source_roots(&mut workspace, &mut app, &mut dirty).unwrap();
            assert!(Instant::now() < deadline, "offline request did not fail");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        for root in [&a, &b] {
            let scan = db.scan(root, |_| ControlFlow::Continue(())).unwrap();
            db.commit(&[scan]).unwrap();
        }
        let api = Api::new(db, Arc::new(Fresh(vec![a.clone(), b.clone()]))).unwrap();
        let bound = ListenerConfig {
            port,
            ..ListenerConfig::default()
        }
        .bind(api)
        .await
        .unwrap();
        let server =
            tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
        let deadline = Instant::now() + Duration::from_secs(15);
        while !workspace.source_roots.contains(&b) {
            poll_source_roots(&mut workspace, &mut app, &mut dirty).unwrap();
            assert!(
                Instant::now() < deadline,
                "source discovery did not recover"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(workspace.source_roots.contains(&a));
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn indexed_root_keys_restore_a_verified_marked_source() {
        indexed_root_review_case(0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn same_revision_transition_before_union_handoff_blocks_review() {
        indexed_root_review_case(1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disconnect_before_union_handoff_blocks_review() {
        indexed_root_review_case(2).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multi_root_trusted_cleanup_refreshes_both_roots() {
        indexed_root_review_case(3).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multi_root_missing_authority_blocks_cleanup() {
        indexed_root_review_case(4).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn switched_root_only_uses_its_explicit_authority() {
        indexed_root_review_case(5).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prior_type_marks_join_cross_root_review() {
        indexed_root_review_case(6).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retained_type_stream_receipt_stops_before_mutation() {
        indexed_root_review_case(7).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retained_type_stream_receipt_preserves_started_results() {
        indexed_root_review_case(8).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transport_disconnect_stops_confirmed_union_before_mutation() {
        indexed_root_review_case(9).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn committed_change_before_summary_install_cannot_display_stale_bytes() {
        indexed_root_review_case(10).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn committed_change_after_summary_install_is_cleared_before_draw() {
        indexed_root_review_case(11).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn old_summary_result_is_rejected_after_root_switch() {
        indexed_root_review_case(12).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn root_switch_cancels_summary_and_closes_open_session() {
        indexed_root_review_case(13).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn review_cancels_open_summary_then_summary_resumes() {
        indexed_root_review_case(14).await;
    }

    fn wait_summary_barrier<T>(
        receiver: &mpsc::Receiver<T>,
        observations: &std::sync::Mutex<Option<LoopObservation>>,
        label: &str,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let last = observations
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            match receiver.try_recv() {
                Ok(value) => return value,
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("{label}: channel disconnected; last {last:?}")
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            assert!(Instant::now() < deadline, "{label}: timeout; last {last:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    async fn indexed_root_review_case(injection: u8) {
        use crate::{
            api::{Api, ListenerConfig, Refresh, RefreshReply},
            index::Index,
        };
        struct Fresh {
            roots: Vec<PathBuf>,
            index: Index,
            api: std::sync::Mutex<Option<Api>>,
            refreshed: std::sync::Mutex<Vec<PathBuf>>,
        }
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                self.roots.clone()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
            fn reconcile(&self, root: &Path, completion: crate::api::ReconcileCompletion) -> bool {
                let result = (|| {
                    let scan = self
                        .index
                        .scan(root, |_| ControlFlow::Continue(()))
                        .map_err(|error| error.to_string())?;
                    if let Some(commit) = self
                        .index
                        .commit(&[scan])
                        .map_err(|error| error.to_string())?
                    {
                        self.api
                            .lock()
                            .unwrap()
                            .as_ref()
                            .unwrap()
                            .publish(&[commit])
                            .map_err(|error| error.to_string())?;
                    }
                    self.refreshed.lock().unwrap().push(root.to_path_buf());
                    Ok(())
                })();
                let _ = completion.send(result);
                true
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let a = fs::canonicalize(a).unwrap();
        let b = fs::canonicalize(b).unwrap();
        let marked = a.join("marked");
        fs::write(&marked, b"old").unwrap();
        if injection >= 6 {
            fs::write(a.join("extra.txt"), b"x").unwrap();
        }
        let marked = if injection >= 6 {
            a.join("extra.txt")
        } else {
            marked
        };
        fs::write(b.join("other"), b"other").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        for root in [&a, &b] {
            let scan = db.scan(root, |_| ControlFlow::Continue(())).unwrap();
            db.commit(&[scan]).unwrap();
        }
        let refresh = Arc::new(Fresh {
            roots: vec![a.clone(), b.clone()],
            index: db.clone(),
            api: std::sync::Mutex::new(None),
            refreshed: std::sync::Mutex::new(Vec::new()),
        });
        let api = Api::new(db.clone(), refresh.clone()).unwrap();
        *refresh.api.lock().unwrap() = Some(api.clone());
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let mut shutdown = Some(shutdown);
        let server = tokio::spawn(async move {
            bound
                .serve(async {
                    let _ = shutdown_rx.await;
                })
                .await
        });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: a.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let feed = PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let (summary_entered, summary_wait) = mpsc::sync_channel(1);
        let (summary_release, summary_continue) = mpsc::channel();
        let mut summary_hook = Some((summary_entered, summary_continue));
        let before_summary = (injection == 10).then(|| summary_hook.take().unwrap());
        let after_summary = (injection == 11).then(|| summary_hook.take().unwrap());
        let (handoff_entered, handoff_wait) = mpsc::sync_channel(1);
        let (handoff_release, release_wait) = mpsc::channel();
        let handoff = (injection == 1 || injection == 2).then_some((handoff_entered, release_wait));
        let (events, input) = std::sync::mpsc::channel();
        let (observations, output) = std::sync::mpsc::channel();
        let observer_last = Arc::new(std::sync::Mutex::new(None));
        let ui_observer_last = Arc::clone(&observer_last);
        let (finished, done) = std::sync::mpsc::channel();
        let (execution_entered, execution_wait) = std::sync::mpsc::sync_channel(1);
        let (execution_release, execution_continue) = std::sync::mpsc::sync_channel(1);
        let (execution_finished, execution_done) = std::sync::mpsc::sync_channel(1);
        let (ui_paused, ui_pause_wait) = std::sync::mpsc::sync_channel(1);
        let (ui_resume, ui_resume_wait) = std::sync::mpsc::sync_channel(1);
        let (stage_entered, stage_wait) = mpsc::sync_channel(1);
        let (stage_release, stage_continue) = mpsc::sync_channel(1);
        let stage_continue = Arc::new(std::sync::Mutex::new(stage_continue));
        let stage_used = Arc::new(AtomicBool::new(false));
        let hold_summary_start = Arc::new(AtomicBool::new(false));
        let ui_hold_summary_start = Arc::clone(&hold_summary_start);
        let (result_entered, result_wait) = mpsc::sync_channel(1);
        let (result_release, result_continue) = mpsc::sync_channel(1);
        let result_continue = Arc::new(std::sync::Mutex::new(result_continue));
        let result_probe_used = Arc::new(AtomicBool::new(false));
        let ui_pause_requested = Arc::new(AtomicBool::new(false));
        let execution_continue = Arc::new(std::sync::Mutex::new(execution_continue));
        let invalidator_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mark_blocked = Arc::new(AtomicBool::new(injection >= 6));
        let ui_mark_blocked = Arc::clone(&mark_blocked);
        let docker_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let roots = vec![a.clone(), b.clone()];
        let mut selection = CleanupSelection::default();
        if !(3..7).contains(&injection) {
            selection.flag_docker(crate::docker::DockerObject::dangling_test_image(
                "sha256:multi-root-fixture",
            ));
        }
        let mut trusted = Vec::new();
        if injection >= 3 {
            if injection != 5 {
                trusted.push(crate::cleanup::NativeCleanupRoot::capture(&a).unwrap());
            }
            if injection == 3 || injection == 5 || injection >= 6 {
                trusted.push(crate::cleanup::NativeCleanupRoot::capture(&b).unwrap());
            }
        }
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ui_running = running.clone();
        let ranked_running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ui_ranked_running = ranked_running.clone();
        let source_admission = source_proofs::ProofAdmission::default();
        let type_admission = source_proofs::ProofAdmission::default();
        let summary_source_admission = source_proofs::ProofAdmission::default();
        let summary_type_admission = source_proofs::ProofAdmission::default();
        let admissions = [
            source_admission.clone(),
            type_admission.clone(),
            summary_source_admission.clone(),
            summary_type_admission.clone(),
        ];
        let ui_invalidator = Arc::clone(&invalidator_fired);
        let ui_docker_calls = Arc::clone(&docker_calls);
        let ui_pause_for_probe = Arc::clone(&ui_pause_requested);
        let ui = std::thread::spawn(move || {
            let workspace = Workspace {
                client: Some(client),
                paged: Some(feed),
                source_roots: roots,
                source_roots_requested: true,
                selection,
                trusted_cleanup_roots: trusted,
                selection_jobs_running: ui_running,
                ranked_jobs_running: ui_ranked_running,
                proof_admission: source_admission,
                type_proof_admission: type_admission,
                summary_source_admission,
                summary_type_admission,
                summary_result_probe: (injection == 12).then(|| {
                    Arc::new(move |job_rejected: Arc<TestSummaryJob>| {
                        if result_probe_used.swap(true, Ordering::AcqRel) {
                            return;
                        }
                        result_entered.send(job_rejected).unwrap();
                        result_continue
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(15))
                            .unwrap();
                    }) as Arc<dyn Fn(Arc<TestSummaryJob>) + Send + Sync>
                }),
                summary_stage_probe: (injection == 12 || injection == 13 || injection == 14).then(
                    || {
                        Arc::new(move |open: bool, job_rejected: Arc<TestSummaryJob>| {
                            if (injection == 13 || injection == 14)
                                && open
                                && !stage_used.swap(true, Ordering::AcqRel)
                            {
                                stage_entered.send(job_rejected).unwrap();
                                stage_continue
                                    .lock()
                                    .unwrap()
                                    .recv_timeout(Duration::from_secs(15))
                                    .unwrap();
                            }
                        }) as TestHostStageProbe
                    },
                ),
                test_hold_summary_start: ui_hold_summary_start,
                multi_execution_probe: (injection >= 7).then(|| {
                    Arc::new(move |scope: Option<usize>| {
                        if scope == Some(usize::MAX) {
                            let _ = execution_finished.send(());
                            return;
                        }
                        if ((injection == 7 || injection == 9) && scope.is_none())
                            || (injection == 8 && scope == Some(1))
                        {
                            ui_pause_for_probe.store(true, Ordering::Release);
                            execution_entered.send(()).unwrap();
                            execution_continue
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(15))
                                .unwrap();
                        }
                    }) as TestExecutionProbe
                }),
                multi_docker_remove: (injection >= 7).then(|| {
                    Box::new(move |_: &crate::docker::DockerObjectRef| {
                        ui_docker_calls.fetch_add(1, Ordering::SeqCst);
                        crate::cleanup::CleanupOutcome::Removed
                    }) as TestDockerRemove
                }),
                multi_invalidator_fired: ui_invalidator,
                test_block_type_mark: ui_mark_blocked,
                multi_ui_pause: (injection >= 7).then_some(TestUiPause {
                    requested: ui_pause_requested,
                    entered: ui_paused,
                    resume: ui_resume_wait,
                }),
                before_multi_handoff: handoff,
                before_summary_install: before_summary,
                after_summary_install: after_summary,
                observer: Some(observations),
                observer_last: ui_observer_last,
                ..Workspace::default()
            };
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                None,
                Options::default(),
                None,
                Some((workspace, Some(TerminalMapSource::new(palette)), palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(25);
            let mut last = None;
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| {
                        panic!(
                            "waiting for source event: {error}; worker phase: {:?}; last {last:?}",
                            last.as_ref()
                                .and_then(|state: &LoopObservation| state.review_phase)
                        )
                    });
                if predicate(&state) {
                    break state;
                }
                last = Some(state);
            }
        };
        wait(&|state| state.directory.as_ref() == Some(&a));
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&marked));
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.marks == 1 && state.tracked == 1 && state.quarantined == 0);
        if injection >= 6 {
            events.send(key(KeyCode::F(3), KeyModifiers::NONE)).unwrap();
            wait(&|state| state.types_ready && state.type_mark_feed_ready);
            events
                .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.types_marked == 0
                    && state
                        .message
                        .as_deref()
                        .is_some_and(|message| message.contains("Index evidence is unavailable"))
            });
            mark_blocked.store(false, Ordering::Release);
            events
                .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.types_marked == 1 && state.type_mark_revisions == vec![state.revision]
            });
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            fs::write(b.join("other"), b"changed elsewhere").unwrap();
            let scan = db.scan(&b, |_| ControlFlow::Continue(())).unwrap();
            let commit = db.commit(&[scan]).unwrap().unwrap();
            let newer = commit.revision;
            api.publish(&[commit]).unwrap();
            wait(&|state| {
                state.revision == Some(newer) && state.types_ready && state.type_mark_feed_ready
            });
            // Escape keeps the pane visible; close then reopen it for focus.
            events.send(key(KeyCode::F(3), KeyModifiers::NONE)).unwrap();
            events.send(key(KeyCode::F(3), KeyModifiers::NONE)).unwrap();
            wait(&|state| {
                state.input_context.as_deref() == Some("Types")
                    && state.types_ready
                    && state.type_mark_feed_ready
            });
            events.send(key(KeyCode::Down, KeyModifiers::NONE)).unwrap();
            events
                .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state.types_marked == 2
                    && state.type_mark_revisions.len() == 2
                    && state.type_mark_revisions.contains(&Some(newer))
                    && state
                        .type_mark_revisions
                        .iter()
                        .any(|revision| *revision != Some(newer))
            });
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        }
        events
            .send(key(KeyCode::Char(']'), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.directory.as_ref() == Some(&b) && state.marks == 1 && state.quarantined == 0
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&b.join("other")));
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.marks == 2
                && state.tracked == 2
                && state.quarantined == 0
                && state
                    .selection_counts
                    .as_deref()
                    .is_some_and(|counts| counts.contains("2 files"))
        });
        if injection < 6 {
            // A completed summary keeps its proof lease alive until review
            // starts. Waiting for it to disappear races the summary starting
            // and can never finish after a successful installation.
            wait(&|state| state.summary_phase == Some("result computed"));
        }
        if injection >= 6 {
            wait(&|state| state.types_ready && state.type_mark_feed_ready);
        }
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.review_open && !state.summary_active);
        if injection >= 3 {
            wait(&|state| {
                state
                    .review_state
                    .is_some_and(|view| view.0 && view.2 == (injection == 4))
            });
        }
        if injection == 5 {
            wait(&|state| state.review_targets == Some(1));
            events
                .send(key(KeyCode::Char('p'), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state
                    .review_state
                    .is_some_and(|s| s.0 && s.1 == CleanupMode::Permanent)
            });
            events
                .send(key(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.review_state.is_some_and(|s| s.3));
            events
                .send(key(KeyCode::Char('y'), KeyModifiers::NONE))
                .unwrap();
            events
                .send(key(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.review_state.is_some_and(|s| s.4));
            events
                .send(Event::Paste("DELETE PERMANENTLY".into()))
                .unwrap();
            events
                .send(key(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.review_results_ready);
            assert!(marked.exists() && !b.join("other").exists());
            let read = db.read().unwrap();
            assert!(read.by_path(&a, &marked).unwrap().is_some());
            assert!(read.by_path(&b, &b.join("other")).unwrap().is_none());
            drop(read);
            assert!(refresh.refreshed.lock().unwrap().contains(&b));
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            let closed = wait(&|state| !state.review_open || state.review_closed);
            if closed.review_open {
                events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
                wait(&|state| !state.review_open);
            }
            events
                .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
                .unwrap();
            done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            ui.join().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while running.load(Ordering::Acquire) != 0
                    || ranked_running.load(Ordering::Acquire) != 0
                    || admissions
                        .iter()
                        .any(source_proofs::ProofAdmission::is_busy)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            refresh.api.lock().unwrap().take();
            if let Some(shutdown) = shutdown.take() {
                shutdown.send(()).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        wait(&|state| !state.review_open);
        if injection >= 6 {
            events.send(key(KeyCode::F(3), KeyModifiers::NONE)).unwrap();
        }
        events.send(key(KeyCode::F(3), KeyModifiers::NONE)).unwrap();
        wait(&|state| {
            state.types_ready
                && state.type_mark_feed_ready
                && (injection < 6 || state.input_context.as_deref() == Some("Types"))
        });
        events
            .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.types_marked == 1
                && if injection >= 6 {
                    state.type_mark_revisions.len() == 3
                        && state.type_mark_revisions.contains(&state.revision)
                } else {
                    state.type_mark_revisions == vec![state.revision]
                }
        });
        if injection == 14 {
            let job_rejected =
                wait_summary_barrier(&stage_wait, &observer_last, "summary did not open a stage");
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            events
                .send(key(KeyCode::Delete, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.review_open && !state.summary_active);
            stage_release.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            while job_rejected.closed.load(Ordering::Acquire) == 0
                || !job_rejected.rejected.load(Ordering::Acquire)
            {
                assert!(
                    Instant::now() < deadline,
                    "review did not cancel and close the summary stage"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            wait(&|state| {
                !state.review_open
                    && state.summary_active
                    && state.selection_apparent.as_deref() == Some("Apparent 21 B")
            });
            events
                .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
                .unwrap();
            done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            ui.join().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while running.load(Ordering::Acquire) != 0
                    || ranked_running.load(Ordering::Acquire) != 0
                    || admissions
                        .iter()
                        .any(source_proofs::ProofAdmission::is_busy)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            refresh.api.lock().unwrap().take();
            if let Some(shutdown) = shutdown.take() {
                shutdown.send(()).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if injection == 13 {
            let job_rejected =
                wait_summary_barrier(&stage_wait, &observer_last, "summary did not open a stage");
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            events
                .send(key(KeyCode::Char('['), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.directory.as_ref() == Some(&a));
            stage_release.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            while job_rejected.closed.load(Ordering::Acquire) == 0 {
                assert!(
                    Instant::now() < deadline,
                    "cancelled summary did not close its own stage"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            while !job_rejected.rejected.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "cancelled summary did not reject its result"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            events
                .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
                .unwrap();
            done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            ui.join().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while running.load(Ordering::Acquire) != 0
                    || ranked_running.load(Ordering::Acquire) != 0
                    || admissions
                        .iter()
                        .any(source_proofs::ProofAdmission::is_busy)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            refresh.api.lock().unwrap().take();
            if let Some(shutdown) = shutdown.take() {
                shutdown.send(()).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if injection == 12 {
            let job_rejected = wait_summary_barrier(
                &result_wait,
                &observer_last,
                "summary worker did not reach result barrier",
            );
            assert!(
                job_rejected.closed.load(Ordering::Acquire) > 0,
                "successful summary must close a known session"
            );
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            events
                .send(key(KeyCode::Char('['), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.directory.as_ref() == Some(&a));
            hold_summary_start.store(true, Ordering::Release);
            result_release.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            while !job_rejected.rejected.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "old summary did not observe cancellation"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let observed = wait(&|state| {
                state.directory.as_ref() == Some(&a)
                    && state.selection_apparent.as_deref() == Some("Apparent unavailable")
            });
            assert_eq!(observed.directory.as_ref(), Some(&a));
            events
                .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
                .unwrap();
            done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            ui.join().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while running.load(Ordering::Acquire) != 0
                    || ranked_running.load(Ordering::Acquire) != 0
                    || admissions
                        .iter()
                        .any(source_proofs::ProofAdmission::is_busy)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            refresh.api.lock().unwrap().take();
            if let Some(shutdown) = shutdown.take() {
                shutdown.send(()).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if injection == 10 || injection == 11 {
            let (updates, active_gate) = wait_summary_barrier(
                &summary_wait,
                &observer_last,
                "summary did not reach install barrier",
            );
            fs::write(b.join("external-change.tmp"), b"outside").unwrap();
            let scan = db.scan(&b, |_| ControlFlow::Continue(())).unwrap();
            let commit = db.commit(&[scan]).unwrap().unwrap();
            let newer = commit.revision;
            api.publish(&[commit]).unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let in_flight = !active_gate.display_guard().is_quiescent();
                let advanced = updates
                    .borrow()
                    .observed
                    .is_some_and(|revision| revision >= newer);
                if in_flight || advanced {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "real stream did not reach active feed"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            summary_release.send(()).unwrap();
            let state = wait(&|state| {
                if injection == 10 {
                    state.summary_install_blocked
                } else {
                    state.summary_draw_cleared
                }
            });
            assert_ne!(state.selection_apparent.as_deref(), Some("Apparent 21 B"));
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            events
                .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
                .unwrap();
            done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            ui.join().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while running.load(Ordering::Acquire) != 0
                    || ranked_running.load(Ordering::Acquire) != 0
                    || admissions
                        .iter()
                        .any(source_proofs::ProofAdmission::is_busy)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            refresh.api.lock().unwrap().take();
            if let Some(shutdown) = shutdown.take() {
                shutdown.send(()).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if injection >= 6 {
            wait(&|state| {
                state.selection_apparent.as_deref() == Some("Apparent 21 B")
                    && state.selection_counts.as_deref() == Some("3 files | 0 directories")
            });
        }
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        events
            .send(key(KeyCode::Char('/'), KeyModifiers::NONE))
            .unwrap();
        for character in "other".chars() {
            events
                .send(key(KeyCode::Char(character), KeyModifiers::NONE))
                .unwrap();
        }
        events
            .send(key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.search_ready
                && !state.flags_changed
                && !state.interest_blocked
                && !state.quarantine_all
                && !state.source_jump_pending
                && !state.page_loading
        });
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        if injection == 1 || injection == 2 {
            let (updates, publication_gate) = handoff_wait
                .recv_timeout(Duration::from_secs(25))
                .expect("multi-source handoff was not reached");
            let paused = publication_gate.pause_publications();
            updates.send_modify(|view| {
                if injection == 2 {
                    view.connected = false;
                    view.problem = Some("fixture disconnect".into());
                } else {
                    view.transition_revision = view.observed;
                    view.identity_changes
                        .push(crate::tui::paged_projection::IdentityChange {
                            id: EntryId(1),
                            disappeared: false,
                            replaced: false,
                            moved: false,
                            unresolved: true,
                        });
                }
            });
            handoff_release.send(()).unwrap();
            wait(&|state| {
                state.multi_handoff_blocked
                    && state.multi_union_starts == 0
                    && !state.capture_open
                    && !state.review_open
            });
            drop(paused);
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            events
                .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
                .unwrap();
            done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            ui.join().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while running.load(Ordering::Acquire) != 0
                    || ranked_running.load(Ordering::Acquire) != 0
                    || admissions
                        .iter()
                        .any(source_proofs::ProofAdmission::is_busy)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            refresh.api.lock().unwrap().take();
            if let Some(shutdown) = shutdown.take() {
                shutdown.send(()).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if injection == 3 || injection == 4 {
            wait(&|state| {
                state.review_targets == Some(2)
                    && state.review_docker == Some(0)
                    && state
                        .review_state
                        .is_some_and(|state| state.0 && state.2 == (injection == 4))
            });
            if injection == 3 {
                events
                    .send(key(KeyCode::Char('p'), KeyModifiers::NONE))
                    .unwrap();
                wait(&|state| {
                    state
                        .review_state
                        .is_some_and(|s| s.0 && s.1 == CleanupMode::Permanent)
                });
                events
                    .send(key(KeyCode::Enter, KeyModifiers::NONE))
                    .unwrap();
                wait(&|state| state.review_state.is_some_and(|s| s.3));
                events
                    .send(key(KeyCode::Enter, KeyModifiers::NONE))
                    .unwrap();
                wait(&|state| state.review_state.is_some_and(|s| !s.3));
                assert!(marked.exists() && b.join("other").exists());
                events
                    .send(key(KeyCode::Enter, KeyModifiers::NONE))
                    .unwrap();
                wait(&|state| state.review_state.is_some_and(|s| s.3));
                events
                    .send(key(KeyCode::Char('y'), KeyModifiers::NONE))
                    .unwrap();
                events
                    .send(key(KeyCode::Enter, KeyModifiers::NONE))
                    .unwrap();
                wait(&|state| state.review_state.is_some_and(|s| s.4));
                events
                    .send(Event::Paste("DELETE PERMANENTLY".into()))
                    .unwrap();
                events
                    .send(key(KeyCode::Enter, KeyModifiers::NONE))
                    .unwrap();
                wait(&|state| state.review_results_ready);
                assert!(!marked.exists() && !b.join("other").exists());
                let read = db.read().unwrap();
                assert!(read.by_path(&a, &marked).unwrap().is_none());
                assert!(read.by_path(&b, &b.join("other")).unwrap().is_none());
                drop(read);
                let refreshed = refresh.refreshed.lock().unwrap();
                assert!(refreshed.contains(&a) && refreshed.contains(&b));
            } else {
                events
                    .send(key(KeyCode::Enter, KeyModifiers::NONE))
                    .unwrap();
                assert!(marked.exists() && b.join("other").exists());
            }
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            let closed = wait(&|state| !state.review_open || state.review_closed);
            if closed.review_open {
                events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
                wait(&|state| !state.review_open);
            }
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            wait(&|state| !state.search_open);
            events
                .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
                .unwrap();
            done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            ui.join().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while running.load(Ordering::Acquire) != 0
                    || ranked_running.load(Ordering::Acquire) != 0
                    || admissions
                        .iter()
                        .any(source_proofs::ProofAdmission::is_busy)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            refresh.api.lock().unwrap().take();
            if let Some(shutdown) = shutdown.take() {
                shutdown.send(()).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        if injection >= 6 {
            wait(&|state| {
                state.review_targets == Some(3)
                    && state.review_docker == Some(if injection >= 7 { 1 } else { 0 })
                    && state.review_state.is_some_and(|view| view.0 && !view.2)
                    && state.review_reasons.iter().any(|reason| {
                        reason.contains("Marked file type") && reason.contains("Selected path")
                    })
            });
            events
                .send(key(KeyCode::Char('p'), KeyModifiers::NONE))
                .unwrap();
            wait(&|state| {
                state
                    .review_state
                    .is_some_and(|view| view.0 && view.1 == CleanupMode::Permanent && !view.2)
            });
            events
                .send(key(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.review_state.is_some_and(|view| view.3));
            events
                .send(key(KeyCode::Char('y'), KeyModifiers::NONE))
                .unwrap();
            events
                .send(key(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            wait(&|state| state.review_state.is_some_and(|view| view.4));
            events
                .send(Event::Paste("DELETE PERMANENTLY".into()))
                .unwrap();
            events
                .send(key(KeyCode::Enter, KeyModifiers::NONE))
                .unwrap();
            if injection >= 7 {
                execution_wait
                    .recv_timeout(Duration::from_secs(15))
                    .expect("cleanup mutation barrier");
                ui_pause_wait
                    .recv_timeout(Duration::from_secs(15))
                    .expect("UI must pause before stream invalidation");
                assert!(!invalidator_fired.load(Ordering::Acquire));
                if injection == 9 {
                    // Stop the real listener; the API closes its WebSocket streams.
                    shutdown.take().unwrap().send(()).unwrap();
                } else {
                    fs::write(b.join("external-change.tmp"), b"outside").unwrap();
                    let scan = db.scan(&b, |_| ControlFlow::Continue(())).unwrap();
                    let commit = db.commit(&[scan]).unwrap().unwrap();
                    api.publish(&[commit]).unwrap();
                }
                let deadline = Instant::now() + Duration::from_secs(15);
                while !invalidator_fired.load(Ordering::Acquire) {
                    assert!(
                        Instant::now() < deadline,
                        "type proof must invalidate on websocket receipt"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                execution_release.send(()).unwrap();
                execution_done
                    .recv_timeout(Duration::from_secs(15))
                    .expect("cleanup worker must finish before UI resumes");
                if injection == 7 || injection == 9 {
                    assert!(
                        marked.exists() && a.join("marked").exists() && b.join("other").exists()
                    );
                    assert!(refresh.refreshed.lock().unwrap().is_empty());
                } else {
                    assert!(!marked.exists() && !a.join("marked").exists());
                    assert!(b.join("other").exists());
                    assert_eq!(*refresh.refreshed.lock().unwrap(), vec![a.clone()]);
                }
                assert_eq!(docker_calls.load(Ordering::SeqCst), 0);
                ui_resume.send(()).unwrap();
                if injection == 7 || injection == 9 {
                    wait(&|state| state.review_closed);
                } else {
                    wait(&|state| state.review_results_ready);
                }
            } else {
                wait(&|state| state.review_results_ready);
                assert!(
                    !marked.exists() && !a.join("marked").exists() && !b.join("other").exists()
                );
                let read = db.read().unwrap();
                assert!(read.by_path(&a, &marked).unwrap().is_none());
                assert!(read.by_path(&a, &a.join("marked")).unwrap().is_none());
                assert!(read.by_path(&b, &b.join("other")).unwrap().is_none());
                drop(read);
                assert!(refresh.refreshed.lock().unwrap().contains(&a));
                assert!(refresh.refreshed.lock().unwrap().contains(&b));
            }
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            let closed = wait(&|state| !state.review_open || state.review_closed);
            if closed.review_open {
                events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
                wait(&|state| !state.review_open);
            }
            events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
            wait(&|state| !state.search_open);
            events
                .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
                .unwrap();
            done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            ui.join().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while running.load(Ordering::Acquire) != 0
                    || ranked_running.load(Ordering::Acquire) != 0
                    || admissions
                        .iter()
                        .any(source_proofs::ProofAdmission::is_busy)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            refresh.api.lock().unwrap().take();
            if let Some(shutdown) = shutdown.take() {
                shutdown.send(()).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            return;
        }
        wait(&|state| {
            state.review_targets == Some(2)
                && state.multi_union_starts == 1
                && state.review_docker == Some(1)
                && state.review_state.is_some_and(|state| state.0)
                && state.review_reasons.iter().any(|reason| {
                    reason.contains("Marked file type") && reason.contains("Selected path")
                })
        });
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        wait(&|state| !state.review_open);
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        events.send(key(KeyCode::F(3), KeyModifiers::NONE)).unwrap();
        events
            .send(key(KeyCode::Char('['), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.directory.as_ref() == Some(&a)
                && state.active.as_ref() == Some(&marked)
                && state.marks == 2
                && state.tracked == 2
                && state.quarantined == 0
        });
        // Move the same object away and back across two committed revisions.
        // Its matching current metadata must not repair the old mark.
        let moved = temp.path().join("temporarily-moved");
        fs::rename(&marked, &moved).unwrap();
        let scan = db.scan(&a, |_| ControlFlow::Continue(())).unwrap();
        api.publish(&[db.commit(&[scan]).unwrap().unwrap()])
            .unwrap();
        wait(&|state| state.quarantined == 1);
        fs::rename(&moved, &marked).unwrap();
        let scan = db.scan(&a, |_| ControlFlow::Continue(())).unwrap();
        let restored = db.commit(&[scan]).unwrap().unwrap();
        let restored_revision = restored.revision;
        api.publish(&[restored]).unwrap();
        wait(&|state| {
            state.directory.as_ref() == Some(&a)
                && state.revision == Some(restored_revision)
                && state.quarantined == 1
        });
        events
            .send(key(KeyCode::Right, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.active.as_ref() == Some(&marked));
        events
            .send(key(KeyCode::Char(']'), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.directory.as_ref() == Some(&b));
        events
            .send(key(KeyCode::Char('['), KeyModifiers::NONE))
            .unwrap();
        wait(&|state| state.directory.as_ref() == Some(&a) && state.quarantined == 1);
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.review_attempts >= 2
                && !state.capture_open
                && state
                    .message
                    .as_deref()
                    .is_some_and(|message| message.contains("unresolved history"))
        });
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        ui.join().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while running.load(Ordering::Acquire) != 0
                || ranked_running.load(Ordering::Acquire) != 0
                || admissions
                    .iter()
                    .any(source_proofs::ProofAdmission::is_busy)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("selection workers did not stop");
        refresh.api.lock().unwrap().take();
        if let Some(shutdown) = shutdown.take() {
            shutdown.send(()).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("server did not stop")
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_root_search_handoff_keeps_old_frame_until_verified() {
        use crate::{
            api::{Api, ListenerConfig, Refresh, RefreshReply},
            index::Index,
        };
        struct Fresh(Vec<PathBuf>);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                self.0.clone()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let a = fs::canonicalize(a).unwrap();
        let b = fs::canonicalize(b).unwrap();
        let old_path = a.join("old");
        let target_path = b.join("target");
        fs::write(&old_path, b"old").unwrap();
        fs::write(&target_path, b"target").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        for root in [&a, &b] {
            let scan = db.scan(root, |_| ControlFlow::Continue(())).unwrap();
            db.commit(&[scan]).unwrap();
        }
        let read = db.read().unwrap();
        let target_source = read.by_path(&b, &b).unwrap().unwrap().entry;
        let target = read.by_path(&b, &target_path).unwrap().unwrap().entry;
        drop(read);
        let api = Api::new(db.clone(), Arc::new(Fresh(vec![a.clone(), b.clone()]))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let server =
            tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: a.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let old = Arc::new(paged_live::fetch(&client, request.clone()).await.unwrap());
        let revision = old.page.watermark;
        let old_entry = old
            .snapshot
            .entries()
            .find(|entry| entry.path == old_path)
            .unwrap()
            .clone();
        let mut map = app(Arc::new(old.snapshot.clone()));
        map.revision = Some(revision);
        map.state.select(crate::map::TileId::Entry(old_entry.id));
        let (old_feed, _, _) = PagedFeed::fixture(request);
        let mut workspace = Workspace {
            client: Some(client.clone()),
            paged: Some(old_feed),
            displayed_page: Some(old.clone()),
            paged_view: view(old.clone()),
            ..Workspace::default()
        };
        toggle_path(
            &mut workspace.selection,
            &old.snapshot,
            old_entry.id,
            vec![],
        );
        workspace
            .mark_evidence
            .insert(old_path.clone(), (revision, old_entry));
        let expected = target.clone();
        let job = Job::start(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
                .and_then(|runtime| {
                    runtime
                        .block_on(paged_live::prepare_source_jump(
                            &client,
                            &target_source,
                            &expected,
                            revision,
                        ))
                        .map_err(|error| error.to_string())
                })
        })
        .unwrap();
        workspace.source_jump = Some(SourceJump::Preparing {
            entry: Some(target),
            warning: None,
            job,
        });
        workspace.page_loading = true;
        workspace.tree_rebuild_after = Some(Revision(revision.0 + 1));
        let mut map = Some(map);
        let mut live = LiveView::default();
        let mut dirty = false;
        assert_eq!(map.as_ref().unwrap().snapshot.root().path, a);
        tokio::time::timeout(Duration::from_secs(30), async {
            while workspace.source_jump.is_some() {
                poll_source_jump(
                    &mut workspace,
                    &mut map,
                    &mut live,
                    Duration::from_millis(16),
                    &mut dirty,
                )
                .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cross-root jump did not complete");
        let current = map.as_ref().unwrap();
        assert_eq!(
            workspace.tree_rebuild_after, None,
            "old source tree barrier must not delay destination"
        );
        assert_eq!(current.revision, Some(revision));
        assert_eq!(current.snapshot.root().path, b);
        assert_eq!(
            current.active_entry().map(|entry| &entry.path),
            Some(&target_path)
        );
        assert_eq!(workspace.selection.filesystem().len(), 1);
        assert_eq!(workspace.selection.filesystem()[0].path(), old_path);
        assert!(!workspace.quarantined_marks.contains(&old_path));
        assert!(workspace.saved_sources.get_mut(&a).is_ok());
        start_saved_source(&mut workspace, a.clone(), Duration::from_millis(16)).unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while workspace.source_jump.is_some() {
                poll_source_jump(
                    &mut workspace,
                    &mut map,
                    &mut live,
                    Duration::from_millis(16),
                    &mut dirty,
                )
                .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("saved source return did not complete");
        assert_eq!(map.as_ref().unwrap().snapshot.root().path, a);
        assert_eq!(
            map.as_ref()
                .unwrap()
                .active_entry()
                .map(|entry| &entry.path),
            Some(&old_path)
        );
        assert!(!workspace.quarantined_marks.contains(&old_path));
        start_saved_source(&mut workspace, b.clone(), Duration::from_millis(16)).unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while workspace.source_jump.is_some() {
                poll_source_jump(
                    &mut workspace,
                    &mut map,
                    &mut live,
                    Duration::from_millis(16),
                    &mut dirty,
                )
                .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("second source switch did not complete");
        assert_eq!(map.as_ref().unwrap().snapshot.root().path, b);
        // A latest snapshot with the exact same object is not continuity proof.
        // Fresh-root and global-search jumps share this preparation path.
        start_fresh_source(
            &mut workspace,
            a.clone(),
            Some("history unavailable".into()),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while workspace.source_jump.is_some() {
                poll_source_jump(
                    &mut workspace,
                    &mut map,
                    &mut live,
                    Duration::from_millis(16),
                    &mut dirty,
                )
                .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fresh source fallback did not complete");
        assert_eq!(map.as_ref().unwrap().snapshot.root().path, a);
        assert!(workspace.quarantined_marks.contains(&old_path));
        workspace
            .open_review_inner(map.as_mut(), false, Some(CleanupMode::Permanent))
            .unwrap();
        assert!(workspace.indexed_capture.is_none());
        assert!(
            workspace
                .file_message
                .as_deref()
                .unwrap()
                .contains("unresolved history")
        );
        let selected = map
            .as_ref()
            .unwrap()
            .snapshot
            .entries()
            .find(|entry| entry.path == old_path)
            .unwrap()
            .id;
        map.as_mut()
            .unwrap()
            .state
            .select(crate::map::TileId::Entry(selected));
        start_saved_source(&mut workspace, b.clone(), Duration::from_millis(16)).unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while workspace.source_jump.is_some() {
                poll_source_jump(
                    &mut workspace,
                    &mut map,
                    &mut live,
                    Duration::from_millis(16),
                    &mut dirty,
                )
                .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("return to second source did not complete");
        start_saved_source(&mut workspace, a.clone(), Duration::from_millis(16)).unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while workspace.source_jump.is_some() {
                poll_source_jump(
                    &mut workspace,
                    &mut map,
                    &mut live,
                    Duration::from_millis(16),
                    &mut dirty,
                )
                .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("quarantined source return did not complete");
        assert_eq!(
            map.as_ref()
                .unwrap()
                .active_entry()
                .map(|entry| &entry.path),
            Some(&old_path)
        );
        assert!(workspace.quarantined_marks.contains(&old_path));
        workspace
            .open_review_inner(map.as_mut(), false, Some(CleanupMode::Permanent))
            .unwrap();
        assert!(workspace.indexed_capture.is_none());
        assert!(
            workspace
                .file_message
                .as_deref()
                .unwrap()
                .contains("unresolved history")
        );
        start_saved_source(&mut workspace, b.clone(), Duration::from_millis(16)).unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while workspace.source_jump.is_some() {
                poll_source_jump(
                    &mut workspace,
                    &mut map,
                    &mut live,
                    Duration::from_millis(16),
                    &mut dirty,
                )
                .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("second return to second source did not complete");
        let replacement = temp.path().join("replacement");
        fs::write(&replacement, b"new object").unwrap();
        fs::rename(&old_path, a.join("moved")).unwrap();
        let scan = db.scan(&a, |_| ControlFlow::Continue(())).unwrap();
        api.publish(&[db.commit(&[scan]).unwrap().unwrap()])
            .unwrap();
        fs::rename(&replacement, &old_path).unwrap();
        let scan = db.scan(&a, |_| ControlFlow::Continue(())).unwrap();
        api.publish(&[db.commit(&[scan]).unwrap().unwrap()])
            .unwrap();
        start_saved_source(&mut workspace, a.clone(), Duration::from_millis(16)).unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while workspace.source_jump.is_some() {
                poll_source_jump(
                    &mut workspace,
                    &mut map,
                    &mut live,
                    Duration::from_millis(16),
                    &mut dirty,
                )
                .unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("changed source fallback did not complete");
        assert_eq!(map.as_ref().unwrap().snapshot.root().path, a);
        assert!(workspace.quarantined_marks.contains(&old_path));
        assert_eq!(workspace.selection.filesystem().len(), 1);
        assert!(
            workspace
                .file_message
                .as_deref()
                .is_some_and(|message| message.contains("fresh view"))
        );
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_group_member_removal_refreshes_without_input() {
        use crate::{
            api::{Api, ListenerConfig, Refresh, RefreshReply},
            index::Index,
        };
        struct Fresh(PathBuf);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let a = root.join("a");
        let b = root.join("b");
        let c = root.join("c");
        let d = root.join("d");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"b").unwrap();
        fs::write(&c, b"c").unwrap();
        fs::write(&d, b"d").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        db.commit(&[scan]).unwrap();
        let api = Api::new(db.clone(), Arc::new(Fresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|a| a.is_ipv4())
            .unwrap();
        let server =
            tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let mut feed = PagedFeed::start(
            client,
            DirectoryRequest {
                root: root.clone(),
                directory: None,
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            },
            Duration::from_millis(16),
        )
        .unwrap();
        let _driver = feed.drive_test_terminal();
        let mut receiver = feed.view.clone();
        let initial = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let view = receiver.borrow_and_update().clone();
                if view.frame.is_some() {
                    break view;
                }
                receiver.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let first = initial.frame.as_ref().unwrap();
        let a_id = first
            .snapshot
            .entries()
            .find(|entry| entry.path == a)
            .unwrap()
            .id;
        let b_id = first
            .snapshot
            .entries()
            .find(|entry| entry.path == b)
            .unwrap()
            .id;
        let c_id = first
            .snapshot
            .entries()
            .find(|entry| entry.path == c)
            .unwrap()
            .id;
        let d_id = first
            .snapshot
            .entries()
            .find(|entry| entry.path == d)
            .unwrap()
            .id;
        let mut map = app(Arc::new(first.snapshot.clone()));
        map.revision = Some(first.page.watermark);
        map.state.open_group(
            crate::map::TileId::Group(crate::map::GroupId {
                parent: first.snapshot.root().id,
                anchor: a_id,
            }),
            vec![a_id, b_id, c_id, d_id],
        );
        map.state.select(crate::map::TileId::Entry(c_id));
        map.state.viewport_mut().zoom(true, (0.5, 0.5));
        let viewport = map.state.viewport();
        assert!(feed.update_interest(
            root.clone(),
            first.page.watermark,
            first.request.clone(),
            first.snapshot.entries().cloned().collect(),
            0,
            true
        ));
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let view = receiver.borrow_and_update().clone();
                if feed.interest_ready(&view) {
                    break;
                }
                receiver.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let mut workspace = Workspace {
            displayed_page: Some(first.clone()),
            paged: Some(feed),
            paged_view: initial,
            ..Workspace::default()
        };
        let mut map = Some(map);
        let mut live = LiveView::default();
        let mut dirty = false;
        fs::remove_file(&c).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let commit = db.commit(&[scan]).unwrap().unwrap();
        let revision = commit.revision;
        api.publish(&[commit]).unwrap();
        let mut saw_invalidation = false;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let next = receiver.borrow_and_update().clone();
                saw_invalidation |= next
                    .identity_changes
                    .iter()
                    .any(|change| change.id == c_id && change.disappeared);
                accept_paged_view(&mut workspace, &mut map, &mut live, next, "map", &mut dirty)
                    .unwrap();
                if workspace
                    .displayed_page
                    .as_ref()
                    .is_some_and(|page| page.page.watermark == revision)
                {
                    break;
                }
                receiver.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let map = map.as_ref().unwrap();
        assert!(map.state.group().is_none());
        assert!(saw_invalidation);
        assert_eq!(map.state.selection(), Some(crate::map::TileId::Entry(b_id)));
        assert_eq!(map.state.viewport(), viewport);
        assert!(map.snapshot.entry(c_id).is_none());
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quarantined_fresh_root_restarts_feed_waiting_for_interests() {
        use crate::{
            api::{Api, ListenerConfig, Refresh, RefreshReply},
            index::Index,
        };
        struct Fresh(PathBuf);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        db.commit(&[scan]).unwrap();
        let child_id = db
            .read()
            .unwrap()
            .by_path(&root, &child)
            .unwrap()
            .unwrap()
            .entry
            .id;
        let api = Api::new(db, Arc::new(Fresh(root.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api)
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let server =
            tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let feed = PagedFeed::start(
            client,
            DirectoryRequest {
                root,
                directory: Some(child_id),
                after: None,
                before: None,
                limit: 256,
                watermark: None,
            },
            Duration::from_millis(16),
        )
        .unwrap();
        let mut views = feed.view.clone();
        let first = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let view = views.borrow_and_update().clone();
                if let Some(frame) = view.frame {
                    break frame;
                }
                views.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let (entered, arrived) = std::sync::mpsc::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        feed.proof_gate.pause_root_fetch_for_test(entered, released);
        let (incremented, increment_seen) = std::sync::mpsc::channel();
        let (continue_reset, reset_gate) = std::sync::mpsc::channel();
        let reset = std::thread::spawn(move || {
            let result = feed.fresh_root_with_test_hook(|| {
                feed.refresh();
                incremented.send(()).unwrap();
                reset_gate.recv().unwrap();
            });
            (feed, result)
        });
        increment_seen
            .recv_timeout(Duration::from_secs(15))
            .unwrap();
        continue_reset.send(()).unwrap();
        let (feed, first_result) = reset.join().unwrap();
        let (_, first_generation) = first_result.unwrap();
        assert_eq!(
            arrived.recv_timeout(Duration::from_secs(15)).unwrap(),
            first.page.watermark
        );
        let (_, second_generation) = feed.fresh_root_after_quarantine().unwrap();
        let _ = release.send(());
        assert!(second_generation > first_generation);
        let next = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let view = views.borrow_and_update().clone();
                if view.fresh_root_generation == Some(second_generation) {
                    break view;
                }
                views.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let fresh = next.frame.unwrap();
        assert!(!Arc::ptr_eq(&first, &fresh));
        assert_eq!(fresh.request.directory, None);
        assert_eq!(next.observed, Some(fresh.page.watermark));
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saved_source_replays_real_stream_before_return() {
        source_replay_case(false).await;
        source_replay_case(true).await;
    }

    async fn source_replay_case(replace: bool) {
        use super::saved_sources::SavedSource;
        use crate::{
            api::{Api, ListenerConfig, Refresh, RefreshReply},
            index::Index,
            tui::{MapState, PagedHistory},
        };
        struct Fresh(PathBuf, PathBuf);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone(), self.1.clone()]
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let other_root = temp.path().join("other-root");
        fs::create_dir(&other_root).unwrap();
        let other_root = fs::canonicalize(other_root).unwrap();
        let other_marked = other_root.join("marked");
        fs::write(&other_marked, b"other").unwrap();
        let selected = root.join("selected");
        fs::write(&selected, b"old").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scans: Vec<_> = [&root, &other_root]
            .into_iter()
            .map(|root| db.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        db.commit(&scans).unwrap();
        let api = Api::new(
            db.clone(),
            Arc::new(Fresh(root.clone(), other_root.clone())),
        )
        .unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = bound
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let server =
            tokio::spawn(async move { bound.serve(std::future::pending()).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let feed =
            PagedFeed::start(client.clone(), request.clone(), Duration::from_millis(16)).unwrap();
        let mut views = feed.view.clone();
        let first = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let v = views.borrow_and_update().clone();
                if let Some(frame) = v.frame {
                    break frame;
                }
                views.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let id = first
            .snapshot
            .entries()
            .find(|entry| entry.path == selected)
            .unwrap()
            .id;
        let expected = first.snapshot.entry(id).unwrap().clone();
        let second_request = DirectoryRequest {
            root: other_root.clone(),
            watermark: Some(first.page.watermark),
            ..request.clone()
        };
        let second = Arc::new(paged_live::fetch(&client, second_request).await.unwrap());
        let second_entry = second
            .snapshot
            .entries()
            .find(|entry| entry.path == other_marked)
            .unwrap()
            .clone();
        let second_mark = FilesystemMark::from_indexed(
            second.snapshot.root(),
            &second_entry,
            vec!["second root".into()],
        )
        .unwrap();
        let mut second_state = MapState::new(&second.snapshot);
        second_state.select(crate::map::TileId::Entry(second_entry.id));
        let second_saved = SavedSource::capture(
            second.clone(),
            second_state,
            PagedHistory::default(),
            second.page.watermark,
            vec![second_entry.clone()],
            0,
            false,
        );
        let mark = FilesystemMark::from_indexed(
            first.snapshot.root(),
            &expected,
            vec!["fixture reason".into()],
        )
        .unwrap();
        let evidence =
            HashMap::from([(selected.clone(), (first.page.watermark, expected.clone()))]);
        let prepared = paged_live::prepare_source_jump(
            &client,
            first.snapshot.root(),
            &expected,
            first.page.watermark,
        )
        .await
        .unwrap();
        assert_eq!(prepared.page.watermark, first.page.watermark);
        assert_eq!(prepared.snapshot.entry(id), Some(&expected));
        let mut state = MapState::new(&first.snapshot);
        state.select(crate::map::TileId::Entry(id));
        let mut saved = SavedSource::capture(
            first.clone(),
            state,
            PagedHistory::default(),
            first.page.watermark,
            Vec::new(),
            0,
            false,
        );
        drop(feed);
        if replace {
            let replacement = temp.path().join("replacement");
            fs::write(&replacement, b"new object").unwrap();
            fs::rename(&selected, root.join("moved")).unwrap();
            let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
            let commit = db.commit(&[scan]).unwrap().unwrap();
            api.publish(&[commit]).unwrap();
            fs::rename(&replacement, &selected).unwrap();
        } else {
            fs::write(root.join("other"), b"new").unwrap();
        }
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let commit = db.commit(&[scan]).unwrap().unwrap();
        let target = commit.revision;
        api.publish(&[commit]).unwrap();
        assert!(
            paged_live::prepare_source_jump(
                &client,
                first.snapshot.root(),
                &expected,
                first.page.watermark
            )
            .await
            .is_err()
        );
        let mut feed =
            PagedFeed::start(client.clone(), request, Duration::from_millis(16)).unwrap();
        let token = saved.offer(&feed).unwrap();
        let mut views = feed.view.clone();
        let mut saw_change = false;
        let ready = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                feed.poll_stage();
                let view = views.borrow_and_update().clone();
                if view.identity_changes.iter().any(|change| {
                    change.id == id
                        && (change.disappeared
                            || change.replaced
                            || change.moved
                            || change.unresolved)
                }) {
                    saw_change = true;
                }
                let allowed = saved.observe(&feed, &view);
                if let Some(revision) = view.transition_revision {
                    feed.acknowledge_identities(revision, view.transition_epoch);
                }
                if view.interest_ready == Some(token)
                    && view.observed.is_some_and(|revision| revision >= target)
                {
                    break allowed;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("saved source replay did not catch up");
        if replace {
            assert!(saw_change);
            assert!(!ready);
        } else {
            assert!(!saw_change);
            assert!(ready);
        }
        let view = views.borrow().clone();
        let empty = HashSet::new();
        let result = saved.verify_marks_at(
            &feed,
            &view,
            target,
            std::slice::from_ref(&mark),
            &evidence,
            &empty,
        );
        if replace {
            assert!(result.is_err());
        } else {
            let verified = result.unwrap();
            assert_eq!(verified.root.path, root);
            assert_eq!(verified.revision, target);
            assert_eq!(verified.marks.len(), 1);
            assert_eq!(verified.marks[0].mark.path, selected);
            assert_eq!(verified.marks[0].reasons, ["fixture reason"]);
            assert!(
                saved
                    .verify_marks_at(
                        &feed,
                        &view,
                        Revision(target.0 + 1),
                        std::slice::from_ref(&mark),
                        &evidence,
                        &empty
                    )
                    .is_err()
            );
            assert!(
                saved
                    .verify_marks_at(
                        &feed,
                        &view,
                        target,
                        std::slice::from_ref(&mark),
                        &HashMap::new(),
                        &empty
                    )
                    .is_err()
            );
            assert!(
                saved
                    .verify_marks_at(
                        &feed,
                        &view,
                        target,
                        std::slice::from_ref(&mark),
                        &evidence,
                        &HashSet::from([selected.clone()])
                    )
                    .is_err()
            );
        }
        drop(feed);
        if !replace {
            let make_inputs = || {
                let mut inputs = super::source_proofs::ProofInputs::default();
                inputs
                    .add(
                        &saved,
                        std::slice::from_ref(&mark),
                        &evidence,
                        &HashSet::new(),
                    )
                    .unwrap();
                inputs
            };
            let mut inputs = make_inputs();
            inputs
                .add(
                    &second_saved,
                    std::slice::from_ref(&second_mark),
                    &HashMap::from([(other_marked.clone(), (second.page.watermark, second_entry))]),
                    &HashSet::new(),
                )
                .unwrap();
            let fence = super::source_proofs::ProofFence {
                generation: 1,
                types_generation: None,
                revision: target,
                source: root.clone(),
                source_object: first.snapshot.root().object,
                browse: first.snapshot.root().id,
                browse_object: first.snapshot.root().object,
            };
            let admission = super::source_proofs::ProofAdmission::default();
            let coordinator = super::source_proofs::ProofWorker::start(
                client.clone(),
                inputs,
                fence.clone(),
                &admission,
                temp.path().to_path_buf(),
                Duration::from_millis(16),
                Duration::from_secs(20),
            )
            .unwrap();
            let scopes = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if let Some(scopes) = coordinator.poll(&fence, target, target).unwrap() {
                        break scopes.unwrap();
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("mark proof did not finish");
            assert_eq!(scopes.len(), 2);
            assert_eq!(scopes[0].marks.watermark(), target);
            assert_eq!(scopes[0].marks.page(0, 128).unwrap()[0].path, selected);
            assert_eq!(scopes[1].marks.watermark(), target);
            assert_eq!(scopes[1].marks.page(0, 128).unwrap()[0].path, other_marked);
            drop(coordinator);

            // Hold a real provider connection open: rejecting a changed fence
            // and dropping the host handle must not wait for the provider.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let (accepted, accept_rx) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let provider = std::thread::spawn(move || {
                let (_stream, _) = listener.accept().unwrap();
                accepted.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
            });
            let delayed_client = Client::new(&format!("http://{address}"), None, None).unwrap();
            let (delayed_admission, worker_started, teardown_entered, teardown_release) =
                super::source_proofs::ProofAdmission::with_teardown_gate();
            let delayed = super::source_proofs::ProofWorker::start(
                delayed_client.clone(),
                make_inputs(),
                fence.clone(),
                &delayed_admission,
                temp.path().to_path_buf(),
                Duration::from_millis(16),
                Duration::from_secs(10),
            )
            .unwrap();
            accept_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("delayed provider was not contacted");
            worker_started
                .recv_timeout(Duration::from_secs(5))
                .expect("proof worker did not start");
            assert!(
                super::source_proofs::ProofWorker::start(
                    delayed_client.clone(),
                    make_inputs(),
                    fence.clone(),
                    &delayed_admission,
                    temp.path().to_path_buf(),
                    Duration::from_millis(16),
                    Duration::from_secs(10)
                )
                .is_err()
            );
            let mut changed = fence.clone();
            changed.generation += 1;
            let started = Instant::now();
            assert!(delayed.poll(&changed, target, target).is_err());
            drop(delayed);
            assert!(started.elapsed() < Duration::from_secs(1));
            teardown_entered
                .recv_timeout(Duration::from_secs(5))
                .expect("child teardown did not start");
            for _ in 0..20 {
                assert!(
                    super::source_proofs::ProofWorker::start(
                        delayed_client.clone(),
                        make_inputs(),
                        fence.clone(),
                        &delayed_admission,
                        temp.path().to_path_buf(),
                        Duration::from_millis(16),
                        Duration::from_secs(10)
                    )
                    .is_err()
                );
            }
            teardown_release.send(()).unwrap();
            release.send(()).unwrap();
            provider.join().unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while delayed_admission.is_busy() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("cancelled proof worker did not exit");
            let retry = super::source_proofs::ProofWorker::start(
                client,
                make_inputs(),
                fence,
                &delayed_admission.without_teardown_gate(),
                temp.path().to_path_buf(),
                Duration::from_millis(16),
                Duration::from_secs(10),
            )
            .unwrap();
            drop(retry);
        }
        server.abort();
    }

    #[test]
    fn saved_source_waits_for_matching_replay_and_eviction_is_unresolved() {
        use super::saved_sources::{ReturnError, SavedSource, SavedSources};
        use crate::tui::{HistoryError, MapState, PagedHistory, paged_projection::IdentityChange};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let make = |root: PathBuf, revision| {
            let snapshot = Arc::new(
                Snapshot::new(
                    EntryId(1),
                    [entry(1, None, root.to_str().unwrap(), EntryKind::Directory)],
                    SnapshotTimes {
                        started_at: UNIX_EPOCH,
                        finished_at: UNIX_EPOCH,
                        reference_at: UNIX_EPOCH,
                    },
                    ByteAttribution::OncePerObject,
                    Vec::new(),
                )
                .unwrap(),
            );
            let mut page = Arc::try_unwrap(frame(&snapshot, EntryId(1), revision))
                .ok()
                .unwrap();
            page.request.root = root;
            page.effective_request = page.request.clone();
            let state = MapState::new(&snapshot);
            (Arc::new(page), state)
        };
        let (page, state) = make(root.clone(), 7);
        let (feed, _, _) = PagedFeed::fixture(page.request.clone());
        let mut saved = SavedSource::capture(
            page.clone(),
            state,
            PagedHistory::default(),
            Revision(7),
            Vec::new(),
            0,
            false,
        );
        let token = saved.offer(&feed).unwrap();
        let mut pending = view(page.clone());
        pending.observed = Some(Revision(7));
        pending.connected = true;
        assert!(!saved.observe(&feed, &pending));
        pending.interest_ready = Some(token);
        assert!(saved.observe(&feed, &pending));
        assert!(multi_feed_ready(&feed, &pending, Revision(7), &page));
        let (other_page, _) = make(root.clone(), 7);
        let mut other_page = Arc::try_unwrap(other_page).ok().unwrap();
        other_page.request.after = Some(EntryId(99));
        let mut wrong_page = pending.clone();
        wrong_page.frame = Some(Arc::new(other_page));
        assert!(!multi_feed_ready(&feed, &wrong_page, Revision(7), &page));
        let mut transition = pending.clone();
        transition.transition_revision = Some(Revision(7));
        assert!(
            !multi_feed_ready(&feed, &transition, Revision(7), &page),
            "same-revision pending transitions must block multi-source handoff"
        );
        pending.identity_changes.push(IdentityChange {
            id: EntryId(1),
            disappeared: true,
            replaced: false,
            moved: false,
            unresolved: false,
        });
        assert!(
            !multi_feed_ready(&feed, &pending, Revision(7), &page),
            "unresolved identity evidence must block multi-source handoff"
        );
        assert!(!saved.observe(&feed, &pending));
        pending.identity_changes.clear();
        assert!(
            !saved.observe(&feed, &pending),
            "invalidation must remain sticky"
        );
        assert!(matches!(saved.offer(&feed), Err(ReturnError::Missing)));
        let mut sources = SavedSources::default();
        for n in 0..17 {
            let (page, state) = make(root.join(n.to_string()), 7);
            let saved = SavedSource::capture(
                page,
                state,
                PagedHistory::default(),
                Revision(7),
                Vec::new(),
                0,
                false,
            );
            let evicted = sources.save(saved);
            if n == 16 {
                assert_eq!(evicted, Some(root.join("0")));
            } else {
                assert!(evicted.is_none());
            }
        }
        assert!(matches!(
            sources.get_mut(&root.join("0")),
            Err(ReturnError::Missing)
        ));
        assert!(sources.get_mut(&root.join("16")).is_ok());
        let (page, state) = make(root, 8);
        let mut stale = SavedSource::capture(
            page,
            state,
            PagedHistory::default(),
            Revision(7),
            Vec::new(),
            0,
            false,
        );
        assert!(matches!(
            stale.offer(&feed),
            Err(ReturnError::Evidence(HistoryError::StaleRevision))
        ));
    }

    #[test]
    fn offered_source_baseline_requires_exact_source_page_and_watermark() {
        use crate::tui::paged_interest::{InterestFence, InterestSnapshot};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let source = Arc::new(
            Snapshot::new(
                EntryId(1),
                [entry(1, None, root.to_str().unwrap(), EntryKind::Directory)],
                SnapshotTimes {
                    started_at: UNIX_EPOCH,
                    finished_at: UNIX_EPOCH,
                    reference_at: UNIX_EPOCH,
                },
                ByteAttribution::OncePerObject,
                Vec::new(),
            )
            .unwrap(),
        );
        let mut frame = Arc::try_unwrap(frame(&source, EntryId(1), 7)).ok().unwrap();
        frame.request.root = root;
        frame.effective_request = frame.request.clone();
        let retained = Arc::new(frame);
        let mut interest = InterestSnapshot {
            source: source.root().path.clone(),
            displayed: Revision(7),
            page: retained.request.clone(),
            token: InterestFence::default().token(),
            entries: Vec::new(),
            unresolved_marks: 0,
            unresolved_quarantined: false,
        };
        let mut baselines = VecDeque::new();
        assert!(paged_live::retain_offered_baseline(
            &mut baselines,
            Some(retained.clone()),
            &interest
        ));
        assert_eq!(baselines.len(), 1);
        interest.displayed = Revision(8);
        assert!(!paged_live::retain_offered_baseline(
            &mut baselines,
            Some(retained.clone()),
            &interest
        ));
        interest.displayed = Revision(7);
        interest.page.after = Some(EntryId(99));
        assert!(!paged_live::retain_offered_baseline(
            &mut baselines,
            Some(retained.clone()),
            &interest
        ));
        interest.page = retained.request.clone();
        interest.source = "another-root".into();
        assert!(!paged_live::retain_offered_baseline(
            &mut baselines,
            Some(retained),
            &interest
        ));
        assert_eq!(baselines.len(), 1);
    }

    #[test]
    fn snapshot_limit_fallback_quarantines_old_identity_before_page_arrives() {
        let old = snapshot(true);
        let initial = frame(&old, EntryId(1), 1);
        let (feed, requests, _) = PagedFeed::fixture(request(EntryId(2)));
        let mut workspace = Workspace {
            paged_view: view(initial.clone()),
            displayed_page: Some(initial),
            ..Workspace::default()
        };
        let mut prior = app(old.clone());
        prior.state.select(crate::map::TileId::Entry(EntryId(3)));
        workspace
            .page_history
            .record(&prior.state, &old, Revision(1))
            .unwrap();
        prior
            .event(
                key(KeyCode::Char('?'), KeyModifiers::NONE),
                Rect::new(0, 0, 80, 24),
                2.0,
            )
            .unwrap();
        let mut map = Some(prior);
        let mut live = LiveView {
            snapshot: Some(old),
            revision: Some(Revision(1)),
            snapshot_limit: true,
            ..LiveView::default()
        };
        let mut dirty = false;
        install_snapshot_limit_fallback(&mut workspace, &mut map, &mut live, feed, &mut dirty);
        assert!(dirty);
        assert!(workspace.gap_barrier.is_some());
        assert!(workspace.displayed_page.is_none());
        assert!(workspace.page_loading);
        assert!(live.snapshot.is_none());
        assert!(!live.snapshot_limit);
        assert!(map.as_ref().unwrap().help.is_open());
        assert_eq!(
            workspace
                .page_history
                .target(HistoryDirection::Back, Revision(1)),
            Err(crate::tui::HistoryError::Empty)
        );
        assert_eq!(requests.borrow().directory, None);
        assert_eq!(
            workspace.paged.as_ref().unwrap().acknowledged_identities(),
            None
        );
        let mut recreated = entry(3, Some(1), "root/file", EntryKind::File);
        recreated.object = Some(ObjectId {
            volume: 1,
            file: 999,
        });
        let replacement = Arc::new(
            Snapshot::new(
                EntryId(1),
                [entry(1, None, "root", EntryKind::Directory), recreated],
                SnapshotTimes {
                    started_at: UNIX_EPOCH,
                    finished_at: UNIX_EPOCH,
                    reference_at: UNIX_EPOCH,
                },
                ByteAttribution::OncePerObject,
                Vec::new(),
            )
            .unwrap(),
        );
        let mut fresh = Arc::try_unwrap(frame(&replacement, EntryId(1), 3))
            .ok()
            .unwrap();
        fresh.request = requests.borrow().clone();
        fresh.effective_request = fresh.request.clone();
        assert!(
            !accept_paged_view(
                &mut workspace,
                &mut map,
                &mut live,
                view(Arc::new(fresh)),
                "map",
                &mut dirty
            )
            .unwrap()
        );
        assert_eq!(live.revision, Some(Revision(3)));
        assert_ne!(
            map.as_ref().unwrap().state.selection(),
            Some(crate::map::TileId::Entry(EntryId(3)))
        );
        assert!(map.as_ref().unwrap().help.is_open());
    }

    #[test]
    fn event_loop_clears_recovered_types_but_keeps_unrelated_mark() {
        use crate::tui::paged_projection::IdentityChange;
        use crate::tui::panels::Pane;
        let old = snapshot(true);
        let initial = frame(&old, EntryId(1), 1);
        let (feed, _, updates) = PagedFeed::fixture(request(EntryId(1)));
        let (events, input) = mpsc::channel();
        let (observations, output) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let ui_initial = initial.clone();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let ui = std::thread::spawn(move || {
            let mut map = app(old.clone());
            let index = crate::file_type::FileTypeIndex::from_snapshot(
                &old,
                EntryId(1),
                Some(Revision(1)),
                crate::file_type::SuffixRules,
            )
            .unwrap();
            let mut panel = crate::tui::types::TypePanel::new(index, ByteMetric::Apparent);
            panel.action(Action::ToggleMark, false, Rect::new(0, 0, 40, 15));
            let marked = panel.marked_keys().cloned().collect();
            map.remote_types = true;
            map.remote_types_ready = true;
            map.types = Some(panel);
            map.panels.toggle(Pane::Types);
            map.panels.set_focus(Pane::Types);
            let mut workspace = Workspace {
                paged: Some(feed),
                paged_view: view(ui_initial.clone()),
                ..Workspace::default()
            };
            workspace
                .type_marks
                .update(
                    &old.root().path,
                    &old.root().path,
                    &Default::default(),
                    &marked,
                    Some(&ui_initial),
                    EntryId(1),
                )
                .unwrap();
            toggle_path(&mut workspace.selection, &old, EntryId(3), vec![]);
            workspace.observer = Some(observations);
            let mut terminal = Terminal::new(IoTestBackend(TestBackend::new(120, 40))).unwrap();
            let mut session = Session::default();
            let mut reader = Some(MapInput::from_test(input));
            let result = event_loop_inner(
                &mut terminal,
                &mut session,
                &mut reader,
                Some(map),
                Options::default(),
                None,
                Some((workspace, None, palette)),
                false,
                NonZeroU16::new(60).unwrap(),
            );
            let _ = finished.send(result.map_err(|error| error.to_string()));
        });
        let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(45);
            let mut last = None;
            loop {
                let state = output
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| panic!("event loop: {error}; last {last:?}"));
                if predicate(&state) {
                    break;
                }
                last = Some(state);
            }
        };
        wait(&|state| state.types_marked == 1 && state.marks == 1);
        updates.send_replace(PagedView {
            frame: Some(initial),
            observed: Some(Revision(1)),
            transition_revision: Some(Revision(1)),
            transition_epoch: 7,
            identity_changes: vec![IdentityChange {
                id: EntryId(1),
                disappeared: false,
                replaced: false,
                moved: false,
                unresolved: true,
            }],
            ..PagedView::default()
        });
        wait(&|state| state.unresolved_types == 1 && state.quarantined == 1);
        events
            .send(key(KeyCode::Char('U'), KeyModifiers::SHIFT))
            .unwrap();
        wait(&|state| {
            state.unresolved_types == 0
                && state.retained_types == 0
                && state.marks == 1
                && state.quarantined == 1
                && state
                    .message
                    .as_deref()
                    .is_some_and(|message| message.contains("Cleared 1"))
        });
        events
            .send(key(KeyCode::Delete, KeyModifiers::NONE))
            .unwrap();
        wait(&|state| {
            state.processed_inputs >= 2
                && state.marks == 1
                && state.quarantined == 1
                && !state.capture_open
        });
        events
            .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        done.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        ui.join().unwrap();
    }

    #[test]
    fn history_gap_discards_saved_pages_before_ack_with_or_without_map() {
        use crate::tui::paged_projection::IdentityChange;
        for has_map in [false, true] {
            let local_root = tempfile::tempdir().unwrap();
            let old = snapshot(true);
            let initial = frame(&old, EntryId(1), 1);
            let (feed, requests, _) = PagedFeed::fixture(request(EntryId(2)));
            let mut workspace = Workspace {
                paged: Some(feed),
                paged_view: view(initial.clone()),
                displayed_page: Some(initial.clone()),
                local: true,
                local_file_root: Some(local_root.path().to_path_buf()),
                trusted_cleanup_roots: vec![
                    crate::cleanup::NativeCleanupRoot::capture(local_root.path()).unwrap(),
                ],
                ..Workspace::default()
            };
            let mut prior = app(old.clone());
            prior.state.select(crate::map::TileId::Entry(EntryId(3)));
            let index = crate::file_type::FileTypeIndex::from_snapshot(
                &old,
                old.root().id,
                Some(Revision(1)),
                crate::file_type::SuffixRules,
            )
            .unwrap();
            let mut types = crate::tui::types::TypePanel::new(index, ByteMetric::Apparent);
            types.action(Action::ToggleMark, false, Rect::new(0, 0, 40, 15));
            assert_eq!(types.marked_keys().count(), 1);
            prior.types = Some(types);
            prior.tree.editor = Some(crate::tui::input::LineEditor::new("draft".into(), false));
            prior.tree.review = Some(crate::tui::cleanup_review::CleanupReview::new(
                CleanupSelection::default().plan(None, CleanupMode::Trash),
            ));
            prior
                .event(
                    key(KeyCode::Char('?'), KeyModifiers::NONE),
                    Rect::new(0, 0, 80, 24),
                    2.0,
                )
                .unwrap();
            assert!(prior.help.is_open());
            workspace
                .page_history
                .record(&prior.state, &old, Revision(1))
                .unwrap();
            assert!(
                workspace
                    .page_history
                    .target(HistoryDirection::Back, Revision(1))
                    .is_ok()
            );
            let mut map = has_map.then_some(prior);
            let mut live = LiveView {
                snapshot: Some(old.clone()),
                revision: Some(Revision(1)),
                ..LiveView::default()
            };
            let mut dirty = false;
            let gap = PagedView {
                frame: Some(initial),
                observed: Some(Revision(1)),
                transition_revision: Some(Revision(1)),
                transition_epoch: 7,
                identity_changes: vec![
                    IdentityChange {
                        id: EntryId(1),
                        disappeared: false,
                        replaced: false,
                        moved: false,
                        unresolved: true,
                    },
                    IdentityChange {
                        id: EntryId(3),
                        disappeared: false,
                        replaced: false,
                        moved: false,
                        unresolved: true,
                    },
                ],
                ..PagedView::default()
            };
            assert!(
                accept_paged_view(&mut workspace, &mut map, &mut live, gap, "map", &mut dirty)
                    .unwrap()
            );
            assert_eq!(
                workspace.paged.as_ref().unwrap().acknowledged_identities(),
                Some((Revision(1), 7))
            );
            assert_eq!(
                workspace
                    .page_history
                    .target(HistoryDirection::Back, Revision(1)),
                Err(crate::tui::HistoryError::Empty)
            );
            assert!(workspace.displayed_page.is_none());
            assert!(!workspace.local);
            assert!(workspace.local_file_root.is_none());
            assert!(workspace.trusted_cleanup_roots.is_empty());
            assert!(workspace.page_loading);
            assert!(live.snapshot.is_none());
            assert!(live.revision.is_none());
            let root_request = requests.borrow().clone();
            assert_eq!(root_request.directory, None);
            assert_eq!(root_request.after, None);
            assert_eq!(root_request.before, None);
            if let Some(map) = &mut map {
                assert_eq!(map.state.root(), old.root().id);
                assert_eq!(map.state.selection(), None);
                assert_eq!(map.revision, None);
                assert!(map.types.is_none());
                assert!(!map.remote_types_ready);
                assert_eq!(map.type_recovery.unresolved_count(), 1);
                assert!(map.help.is_open());
                assert_eq!(map.tree.editor.as_ref().unwrap().text(), "draft");
                assert!(
                    map.tree
                        .review
                        .as_ref()
                        .unwrap()
                        .plan()
                        .unwrap()
                        .is_read_only()
                );
                map.event(
                    key(KeyCode::Esc, KeyModifiers::NONE),
                    Rect::new(0, 0, 80, 24),
                    2.0,
                )
                .unwrap();
                assert!(!map.help.is_open());
                let enter = key(KeyCode::Enter, KeyModifiers::NONE);
                assert!(page_input_blocked(Some(&workspace), Some(map), &enter));
                let edit = key(KeyCode::Char('x'), KeyModifiers::NONE);
                assert!(!page_input_blocked(Some(&workspace), Some(map), &edit));
                map.event(edit, Rect::new(0, 0, 80, 24), 2.0).unwrap();
                assert_eq!(map.tree.editor.as_ref().unwrap().text(), "draftx");
                map.tree.editor = None;
                assert!(page_input_blocked(
                    Some(&workspace),
                    Some(map),
                    &key(KeyCode::F(3), KeyModifiers::NONE)
                ));
                map.tree.review = None;
                assert!(!page_input_blocked(
                    Some(&workspace),
                    Some(map),
                    &key(KeyCode::F(3), KeyModifiers::NONE)
                ));
                assert!(!page_input_blocked(
                    Some(&workspace),
                    Some(map),
                    &key(KeyCode::Tab, KeyModifiers::NONE)
                ));
                assert!(page_input_blocked(
                    Some(&workspace),
                    Some(map),
                    &key(KeyCode::Char(' '), KeyModifiers::NONE)
                ));
                assert!(!page_input_blocked(
                    Some(&workspace),
                    Some(map),
                    &key(KeyCode::BackTab, KeyModifiers::SHIFT)
                ));
                map.panels.toggle(crate::tui::panels::Pane::Types);
                map.panels.set_focus(crate::tui::panels::Pane::Types);
                for code in ['U', 'u'] {
                    assert!(!page_input_blocked(
                        Some(&workspace),
                        Some(map),
                        &key(KeyCode::Char(code), KeyModifiers::SHIFT)
                    ));
                }
                map.panels.set_focus(crate::tui::panels::Pane::Map);
                workspace.page_loading = false; // The gap itself must gate actions.
                for event in [
                    key(KeyCode::Delete, KeyModifiers::NONE),
                    key(KeyCode::Enter, KeyModifiers::NONE),
                    key(KeyCode::F(2), KeyModifiers::NONE),
                    Event::Mouse(crossterm::event::MouseEvent {
                        kind: crossterm::event::MouseEventKind::Down(
                            crossterm::event::MouseButton::Left,
                        ),
                        column: 1,
                        row: 1,
                        modifiers: KeyModifiers::NONE,
                    }),
                ] {
                    assert!(page_input_blocked(Some(&workspace), Some(map), &event));
                }
                assert!(!page_input_blocked(
                    Some(&workspace),
                    Some(map),
                    &key(KeyCode::Char('?'), KeyModifiers::NONE)
                ));
            }
            let replacement = Arc::new(
                Snapshot::new(
                    EntryId(9),
                    [entry(9, None, "root", EntryKind::Directory)],
                    SnapshotTimes {
                        started_at: UNIX_EPOCH,
                        finished_at: UNIX_EPOCH,
                        reference_at: UNIX_EPOCH,
                    },
                    ByteAttribution::OncePerObject,
                    Vec::new(),
                )
                .unwrap(),
            );
            let mut fresh = Arc::try_unwrap(frame(&replacement, EntryId(9), 3))
                .ok()
                .unwrap();
            fresh.request = root_request.clone();
            fresh.effective_request = root_request;
            let fresh = Arc::new(fresh);
            assert!(
                !accept_paged_view(
                    &mut workspace,
                    &mut map,
                    &mut live,
                    view(fresh),
                    "map",
                    &mut dirty
                )
                .unwrap()
            );
            assert_eq!(live.revision, Some(Revision(3)));
            assert_eq!(
                workspace
                    .page_history
                    .target(HistoryDirection::Back, Revision(3)),
                Err(crate::tui::HistoryError::Empty)
            );
            if let Some(map) = &mut map {
                assert_eq!(map.state.root(), EntryId(9));
                assert_ne!(
                    map.state.selection(),
                    Some(crate::map::TileId::Entry(EntryId(3)))
                );
                assert!(map.types.is_none());
                assert_eq!(map.type_recovery.unresolved_count(), 1);
                if let Some(mark) = FilesystemMark::from_snapshot(&old, EntryId(3), vec![]) {
                    workspace.selection.flag_filesystem(mark);
                }
                workspace.flags_changed = false;
                workspace.gap_barrier = None;
                workspace.page_loading = false;
                workspace.interest_blocked = false;
                workspace.quarantine_all_marks = false;
                workspace.quarantined_marks.clear();
                workspace.start_multi_capture(map, false).unwrap();
                assert!(workspace.multi_capture.is_none());
                assert!(workspace.file_message.as_deref().is_some_and(|message| {
                    message.contains("File-type marks have unresolved history")
                }));
            }
        }
    }

    #[test]
    fn types_history_gap_keeps_marks_with_missing_source_or_browse_identity() {
        for missing in [EntryId(1), EntryId(2)] {
            let mut entries = [
                entry(1, None, "root", EntryKind::Directory),
                entry(2, Some(1), "root/dir", EntryKind::Directory),
                entry(3, Some(2), "root/dir/file.txt", EntryKind::File),
            ];
            entries
                .iter_mut()
                .find(|entry| entry.id == missing)
                .unwrap()
                .object = None;
            let snapshot = Arc::new(
                Snapshot::new(
                    EntryId(1),
                    entries,
                    SnapshotTimes {
                        started_at: UNIX_EPOCH,
                        finished_at: UNIX_EPOCH,
                        reference_at: UNIX_EPOCH,
                    },
                    ByteAttribution::OncePerObject,
                    Vec::new(),
                )
                .unwrap(),
            );
            let index = |revision| {
                crate::file_type::FileTypeIndex::from_snapshot(
                    &snapshot,
                    EntryId(2),
                    Some(Revision(revision)),
                    crate::file_type::SuffixRules,
                )
                .unwrap()
            };
            let mut map = app(Arc::clone(&snapshot));
            let mut panel = crate::tui::types::TypePanel::new(index(1), ByteMetric::Apparent);
            panel.action(Action::ToggleMark, false, Rect::new(0, 0, 50, 20));
            assert_eq!(panel.marked_keys().count(), 1);
            map.types = Some(panel);

            map.invalidate_types_history();
            assert!(map.types.is_none());
            assert_eq!(map.type_recovery.unresolved_count(), 1);

            map.panels.toggle(crate::tui::panels::Pane::Types);
            map.panels.set_focus(crate::tui::panels::Pane::Types);
            for remote in [false, true] {
                map.remote_types = remote;
                map.remote_types_ready = false;
                assert!(matches!(
                    map.event(
                        key(KeyCode::Char('U'), KeyModifiers::SHIFT),
                        Rect::new(0, 0, 80, 24),
                        2.0,
                    )
                    .unwrap(),
                    Outcome::ClearUnresolvedTypeMarks
                ));
            }

            let mut fresh = crate::tui::types::TypePanel::new(index(2), ByteMetric::Apparent);
            map.type_recovery.restore_draft(&mut fresh);
            assert_eq!(map.type_recovery.unresolved_count(), 1);
            assert_eq!(fresh.marked_keys().count(), 0);
            assert!(fresh.review_selection([]).is_none());
            assert_eq!(
                fresh.action(
                    Action::ClearUnresolvedTypeMarks,
                    false,
                    Rect::new(0, 0, 50, 20)
                ),
                crate::tui::types::TypeIntent::ClearUnresolvedTypeMarks
            );
            map.type_recovery.clear_unresolved(Some(&mut fresh));
            assert_eq!(map.type_recovery.unresolved_count(), 0);
            assert_eq!(fresh.marked_keys().count(), 0);
        }
    }

    #[test]
    fn gap_keeps_details_and_entry_list_closable_without_stale_activation() {
        use crate::tui::widgets::{EntryList, Overlay};
        let mut map = app(snapshot(true));
        let workspace = Workspace {
            gap_barrier: Some((Revision(1), 7)),
            ..Workspace::default()
        };
        let area = Rect::new(0, 0, 80, 24);
        map.overlay = Some(Overlay::Details {
            scroll: 1,
            limit: 3,
        });
        let down = key(KeyCode::Down, KeyModifiers::NONE);
        assert!(!page_input_blocked(Some(&workspace), Some(&map), &down));
        map.event(down, area, 2.0).unwrap();
        assert!(matches!(
            map.overlay,
            Some(Overlay::Details { scroll: 2, .. })
        ));
        assert!(page_input_blocked(
            Some(&workspace),
            Some(&map),
            &key(KeyCode::Delete, KeyModifiers::NONE)
        ));
        let escape = key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(!page_input_blocked(Some(&workspace), Some(&map), &escape));
        map.event(escape, area, 2.0).unwrap();
        assert!(map.overlay.is_none());
        map.list = Some(EntryList {
            title: "fixture",
            entries: Vec::new(),
            focus: 0,
            sort: crate::tui::tree::TreeSort::Size,
        });
        assert!(page_input_blocked(
            Some(&workspace),
            Some(&map),
            &key(KeyCode::Enter, KeyModifiers::NONE)
        ));
        let escape = key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(!page_input_blocked(Some(&workspace), Some(&map), &escape));
        map.event(escape, area, 2.0).unwrap();
        assert!(map.list.is_none());
        map.tree.review = Some(crate::tui::cleanup_review::CleanupReview::new(
            CleanupSelection::default()
                .plan(None, CleanupMode::Trash)
                .into_read_only_preview(),
        ));
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(page_input_blocked(Some(&workspace), Some(&map), &enter));
        let escape = key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(!page_input_blocked(Some(&workspace), Some(&map), &escape));
        map.event(escape, area, 2.0).unwrap();
        assert!(map.tree.review.is_none());
    }

    #[test]
    fn indexed_capture_rejects_stale_generation_revision_and_scope() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::create_dir(root.join("child")).unwrap();
        let snapshot = NativeSnapshotProvider
            .scan(&root, None, |_| ControlFlow::Continue(()))
            .unwrap();
        let source = snapshot.root();
        let browse = snapshot
            .entries()
            .find(|entry| entry.path == root.join("child"))
            .unwrap();
        let revision = Revision(7);
        let scope = crate::file_type::IndexedCaptureScope::new(source, browse, revision).unwrap();
        let mut capture = IndexedCapture {
            generation: 3,
            scope: scope.clone(),
            docker: Vec::new(),
            mode: None,
            input: Input::new(false),
            help: ShortcutHelp::default(),
        };
        assert!(capture.accepts(3, &scope, source, browse, revision));
        assert!(!capture.accepts(4, &scope, source, browse, revision));
        assert!(!capture.accepts(3, &scope, source, browse, Revision(8)));
        assert!(!capture.accepts(3, &scope, source, source, revision));
        let mut replacement = browse.clone();
        replacement.object = source.object;
        assert!(!capture.accepts(3, &scope, source, &replacement, revision));
        assert_eq!(capture.event(&Event::Resize(30, 10)), CaptureEvent::Redraw);
        assert_eq!(
            capture.event(&key(KeyCode::Char('?'), KeyModifiers::NONE)),
            CaptureEvent::Redraw
        );
        assert!(capture.help.is_open());
        assert_eq!(
            capture.event(&key(KeyCode::Esc, KeyModifiers::NONE)),
            CaptureEvent::Redraw
        );
        assert!(!capture.help.is_open());
        assert_eq!(
            capture.event(&key(KeyCode::Esc, KeyModifiers::NONE)),
            CaptureEvent::Cancel
        );
    }

    #[test]
    fn capture_start_and_cancel_preserve_explicit_selection() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let file = root.join("marked");
        fs::write(&file, b"fixture").unwrap();
        let source = Arc::new(
            NativeSnapshotProvider
                .scan(&root, None, |_| ControlFlow::Continue(()))
                .unwrap(),
        );
        let id = source
            .entries()
            .find(|entry| entry.path == file)
            .unwrap()
            .id;
        let mut map = app(source.clone());
        let (feed, _, _) = PagedFeed::fixture(request(source.root().id));
        let mut workspace = Workspace {
            paged: Some(feed),
            client: Some(crate::api::Client::new("http://127.0.0.1:1/", None, None).unwrap()),
            ..Workspace::default()
        };
        toggle_path(&mut workspace.selection, &source, id, vec![]);
        let before = workspace.selection.filesystem()[0].path().to_path_buf();
        workspace
            .open_review_inner(Some(&mut map), false, Some(CleanupMode::Permanent))
            .unwrap();
        let capture = workspace.indexed_capture.as_mut().expect("capture starts");
        assert_eq!(capture.mode, Some(CleanupMode::Permanent));
        assert_eq!(
            capture.event(&key(KeyCode::Esc, KeyModifiers::NONE)),
            CaptureEvent::Cancel
        );
        let generation = capture.generation;
        workspace
            .type_worker
            .as_mut()
            .unwrap()
            .cancel_indexed_capture(generation);
        workspace.indexed_capture = None;
        assert_eq!(workspace.selection.filesystem().len(), 1);
        assert_eq!(workspace.selection.filesystem()[0].path(), before);
        assert!(file.exists());
    }

    #[test]
    fn quarantined_mark_stays_visible_and_blocks_indexed_review() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = root.join("marked");
        fs::write(&path, b"fixture").unwrap();
        let other = root.join("other");
        fs::write(&other, b"other fixture").unwrap();
        let source = Arc::new(
            NativeSnapshotProvider
                .scan(&root, None, |_| ControlFlow::Continue(()))
                .unwrap(),
        );
        let entry = source.entries().find(|entry| entry.path == path).unwrap();
        let mark = FilesystemMark::from_snapshot(&source, entry.id, vec!["original reason".into()])
            .unwrap();
        let mut map = app(source.clone());
        let (feed, _, _) = PagedFeed::fixture(request(source.root().id));
        let mut workspace = Workspace {
            paged: Some(feed),
            ..Workspace::default()
        };
        workspace.selection.flag_filesystem(mark);
        let other_entry = source.entries().find(|entry| entry.path == other).unwrap();
        workspace.selection.flag_filesystem(
            FilesystemMark::from_snapshot(&source, other_entry.id, vec![]).unwrap(),
        );
        workspace.quarantined_marks.insert(path.clone());
        let unresolved = unresolved_selection_count(&workspace, &map);
        assert_eq!(unresolved, 1);
        map.untrusted_selection(
            &workspace.selection,
            0,
            unresolved,
            &workspace.quarantined_marks,
            false,
        );
        assert!(!map.flags.contains(&entry.id));
        assert!(map.flags.contains(&other_entry.id));
        assert_eq!(
            map.selection_test_apparent().as_deref(),
            Some("Apparent unavailable")
        );
        workspace
            .open_review_inner(Some(&mut map), false, Some(CleanupMode::Permanent))
            .unwrap();
        assert!(workspace.indexed_capture.is_none());
        assert!(workspace.review.is_none());
        assert_eq!(workspace.selection.filesystem()[0].path(), path);
        assert_eq!(
            workspace.selection.filesystem()[0].reasons(),
            &["original reason"]
        );
        assert!(
            workspace
                .file_message
                .as_deref()
                .unwrap()
                .contains("unresolved history")
        );
        assert!(path.exists());
    }

    #[test]
    fn moved_mark_is_quarantined_by_the_host_and_not_reactivated() {
        let source = snapshot(true);
        let displayed = frame(&source, EntryId(1), 1);
        let (feed, _, _) = PagedFeed::fixture(request(EntryId(1)));
        let mut workspace = Workspace {
            paged: Some(feed),
            displayed_page: Some(displayed.clone()),
            paged_view: view(displayed),
            flags_changed: true,
            ..Workspace::default()
        };
        let mut map = app(source.clone());
        map.state.select(crate::map::TileId::Entry(EntryId(3)));
        toggle_path(
            &mut workspace.selection,
            &source,
            EntryId(3),
            vec!["pinned reason".into()],
        );
        sync_paged_interests(&mut workspace, &map);
        assert_eq!(workspace.mark_evidence.len(), 1);
        assert!(workspace.quarantined_marks.is_empty());
        workspace.flags_changed = false;
        workspace.paged_view.identity_changes.push(
            super::super::super::paged_projection::IdentityChange {
                id: EntryId(3),
                disappeared: false,
                replaced: false,
                moved: true,
                unresolved: false,
            },
        );
        sync_paged_interests(&mut workspace, &map);
        assert_eq!(workspace.quarantined_marks.len(), 1);
        workspace.paged_view.identity_changes.clear();
        sync_paged_interests(&mut workspace, &map);
        assert!(workspace.mark_evidence.is_empty());
        assert_eq!(
            workspace.selection.filesystem()[0].reasons(),
            &["pinned reason"]
        );
        workspace
            .open_review_inner(Some(&mut map), false, Some(CleanupMode::Permanent))
            .unwrap();
        assert!(workspace.indexed_capture.is_none());
        assert!(
            workspace
                .file_message
                .as_deref()
                .unwrap()
                .contains("unresolved history")
        );
    }

    #[test]
    fn indexed_tree_waits_for_remote_adapter_after_source_switch() {
        use crate::tui::panels::Pane;
        let source = snapshot(true);
        let mut map = app(source);
        map.panels.toggle(Pane::Tree);
        map.prepare_tree(10);
        map.mark_indexed_page();
        assert!(map.remote_tree.is_none());
        assert!(map.active_entry().is_none());
        assert_eq!(map.tree_cursor(), None);
        let area = Rect::new(0, 0, 100, 32);
        for event in [
            key(KeyCode::Down, KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
            key(KeyCode::Char(' '), KeyModifiers::NONE),
        ] {
            let _ = map.event(event, area, 2.0).unwrap();
            assert!(map.active_entry().is_none());
        }
        map.tree.states.clear();
        draw(&mut map);
        assert!(map.painted.tree_rows.is_empty());
        assert!(map.tree.states.is_empty());
        assert_eq!(map.tree_cursor(), None);
    }

    #[test]
    fn moved_tree_target_is_invalidated_before_a_replacement_page_arrives() {
        use crate::tui::tree::{
            TreeAction,
            remote::{DirectoryResult, RemoteTree},
        };
        let source = snapshot(true);
        let initial = frame(&source, EntryId(1), 1);
        let root = source.entry(EntryId(1)).unwrap().clone();
        let file = source.entry(EntryId(3)).unwrap().clone();
        let mut tree = RemoteTree::new(root.clone(), Revision(1), ByteMetric::Allocated);
        let request = tree.pending_requests().pop().unwrap();
        tree.accept_page(
            &request,
            DirectoryResult {
                revision: Revision(1),
                directory: root,
                previous: None,
                next: None,
                total: 1,
                children: vec![file],
            },
        )
        .unwrap();
        tree.action(TreeAction::Reveal(EntryId(3)), 10);
        let mut map = Some(app(source.clone()));
        map.as_mut()
            .unwrap()
            .panels
            .toggle(crate::tui::panels::Pane::Tree);
        map.as_mut().unwrap().remote_tree = Some(tree);
        assert_eq!(
            map.as_ref().unwrap().active_entry().map(|entry| entry.id),
            Some(EntryId(3))
        );
        let mut workspace = Workspace {
            displayed_page: Some(initial.clone()),
            paged_view: view(initial.clone()),
            ..Workspace::default()
        };
        let mut next = view(initial);
        next.transition_revision = Some(Revision(2));
        next.transition_epoch = 1;
        next.identity_changes
            .push(super::super::super::paged_projection::IdentityChange {
                id: EntryId(3),
                disappeared: false,
                replaced: false,
                moved: true,
                unresolved: false,
            });
        let mut live = LiveView::default();
        let mut dirty = false;
        accept_paged_view(&mut workspace, &mut map, &mut live, next, "map", &mut dirty).unwrap();
        assert_ne!(
            map.as_ref().unwrap().active_entry().map(|entry| entry.id),
            Some(EntryId(3))
        );
        assert!(workspace.invalidated_page_ids.contains(&EntryId(3)));
        assert_eq!(map.as_ref().unwrap().revision, Some(Revision(1)));
    }

    #[test]
    fn indexed_review_shortcuts_keep_docker_out_and_general_review_keeps_both() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let marked_path = root.join("marked");
        let focused_path = root.join("focused");
        fs::write(&marked_path, b"marked").unwrap();
        fs::write(&focused_path, b"focused").unwrap();
        let snapshot = NativeSnapshotProvider
            .scan(&root, None, |_| ControlFlow::Continue(()))
            .unwrap();
        let marked = snapshot
            .entries()
            .find(|entry| entry.path == marked_path)
            .unwrap();
        let focused = snapshot
            .entries()
            .find(|entry| entry.path == focused_path)
            .unwrap();
        let mut selection = CleanupSelection::default();
        selection.flag_docker(crate::docker::DockerObject::dangling_test_image(
            "sha256:test",
        ));
        for mode in [CleanupMode::Trash, CleanupMode::Permanent] {
            let (files, docker) = indexed_capture_targets(
                &selection,
                Some(mode),
                false,
                snapshot.root(),
                Some(focused),
            );
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].path(), focused_path);
            assert!(docker.is_empty());
        }
        selection.flag_filesystem(
            FilesystemMark::from_indexed(snapshot.root(), marked, vec!["Marked".into()]).unwrap(),
        );
        for mode in [CleanupMode::Trash, CleanupMode::Permanent] {
            let (files, docker) = indexed_capture_targets(
                &selection,
                Some(mode),
                false,
                snapshot.root(),
                Some(focused),
            );
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].path(), marked_path);
            assert!(docker.is_empty());
        }
        let (files, docker) =
            indexed_capture_targets(&selection, None, false, snapshot.root(), Some(focused));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path(), marked_path);
        assert_eq!(docker.len(), 1);
        assert_eq!(selection.filesystem().len(), 1);
        assert_eq!(selection.docker().len(), 1);

        // A separately indexed nested root must not be mistaken for its parent.
        let nested = root.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("file"), b"nested").unwrap();
        let nested_snapshot = NativeSnapshotProvider
            .scan(&nested, None, |_| ControlFlow::Continue(()))
            .unwrap();
        let nested_entry = nested_snapshot
            .entries()
            .find(|entry| entry.path == nested.join("file"))
            .unwrap();
        selection.flag_filesystem(
            FilesystemMark::from_indexed(nested_snapshot.root(), nested_entry, vec![]).unwrap(),
        );
        let (files, _) = indexed_capture_targets(
            &selection,
            Some(CleanupMode::Trash),
            false,
            snapshot.root(),
            Some(focused),
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path(), marked_path);
        let (files, _) = indexed_capture_targets(
            &selection,
            Some(CleanupMode::Trash),
            false,
            nested_snapshot.root(),
            Some(nested_entry),
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path(), nested_entry.path);
    }

    #[test]
    fn terminal_checks_scope_before_accepting_delayed_review_ready() {
        use std::sync::atomic::Ordering;
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let source = Arc::new(
            NativeSnapshotProvider
                .scan(&root, None, |_| ControlFlow::Continue(()))
                .unwrap(),
        );
        for changed in [false, true] {
            let mut map = app(source.clone());
            let scope = crate::file_type::IndexedCaptureScope::new(
                source.root(),
                source.root(),
                Revision(1),
            )
            .unwrap();
            let (host, replies, requests, cancelled) =
                super::super::super::cleanup_review::IndexedReviewHost::terminal_fixture();
            let mut modal = IndexedModal {
                host,
                scope,
                multi_fence: None,
                type_proof: None,
                input: Input::new(false),
                help: ShortcutHelp::default(),
            };
            replies
                .send(
                    super::super::super::cleanup_review::IndexedReviewHost::terminal_fixture_ready(
                    ),
                )
                .unwrap();
            if changed {
                map.revision = Some(Revision(2));
            }
            let (dirty, closed) = poll_indexed_modal(&mut modal, Some(&map));
            assert!(dirty);
            assert!(!closed);
            assert_eq!(cancelled.load(Ordering::SeqCst), changed);
            if changed {
                assert!(
                    requests.try_recv().is_err(),
                    "stale Ready must not request a page"
                );
                assert!(modal.host.error().unwrap().contains("Index changed"));
            } else {
                assert!(matches!(
                    requests.try_recv().unwrap(),
                    super::super::super::cleanup_review::IndexedReviewEvent::Page { .. }
                ));
            }
        }
    }

    #[test]
    fn multi_review_rechecks_latest_stream_before_accepting_ready() {
        multi_review_stream_invalidation(false);
    }

    #[test]
    fn disconnect_while_multi_review_open_invalidates_worker() {
        multi_review_stream_invalidation(true);
    }

    fn multi_review_stream_invalidation(disconnect: bool) {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let source = Arc::new(
            NativeSnapshotProvider
                .scan(&root, None, |_| ControlFlow::Continue(()))
                .unwrap(),
        );
        let mut page = Arc::try_unwrap(frame(&source, source.root().id, 1))
            .ok()
            .unwrap();
        page.request.root = root.clone();
        page.effective_request = page.request.clone();
        let page = Arc::new(page);
        let (feed, _, updates) = PagedFeed::fixture(page.request.clone());
        let mut saved = saved_sources::SavedSource::capture(
            page.clone(),
            crate::tui::MapState::new(&source),
            crate::tui::PagedHistory::default(),
            Revision(1),
            Vec::new(),
            0,
            false,
        );
        let token = saved.offer(&feed).unwrap();
        let mut current = view(page.clone());
        current.observed = Some(Revision(1));
        current.interest_ready = Some(token);
        current.connected = true;
        updates.send_replace(current.clone());
        let map = app(source.clone());
        let scope =
            crate::file_type::IndexedCaptureScope::new(source.root(), source.root(), Revision(1))
                .unwrap();
        let fence = source_proofs::ProofFence {
            generation: 0,
            types_generation: None,
            revision: Revision(1),
            source: root,
            source_object: source.root().object,
            browse: source.root().id,
            browse_object: source.root().object,
        };
        let (host, replies, requests, cancelled) =
            super::super::super::cleanup_review::IndexedReviewHost::terminal_fixture();
        let mut workspace = Workspace {
            paged: Some(feed),
            displayed_page: Some(page),
            indexed_review: Some(IndexedModal {
                host,
                scope,
                type_proof: None,
                multi_fence: Some(fence),
                input: Input::new(false),
                help: ShortcutHelp::default(),
            }),
            ..Workspace::default()
        };
        assert!(!invalidate_unready_multi_modal(&mut workspace, Some(&map)));
        replies
            .send(super::super::super::cleanup_review::IndexedReviewHost::terminal_fixture_ready())
            .unwrap();
        if disconnect {
            let modal = workspace.indexed_review.as_mut().unwrap();
            poll_indexed_modal(modal, Some(&map));
            assert!(requests.try_recv().is_ok());
        }
        // A same-watermark transition arrives after the previous host check,
        // before the worker's Ready reply is accepted.
        if disconnect {
            current.connected = false;
            current.problem = Some("fixture disconnect".into());
        } else {
            current.transition_revision = Some(Revision(1));
        }
        updates.send_replace(current);
        assert!(invalidate_unready_multi_modal(&mut workspace, Some(&map)));
        assert!(cancelled.load(Ordering::Acquire));
        let modal = workspace.indexed_review.as_mut().unwrap();
        poll_indexed_modal(modal, Some(&map));
        assert!(
            requests.try_recv().is_err(),
            "unverified union must not request a review page"
        );
        assert!(modal.host.error().is_some());
    }

    #[test]
    fn explicit_navigation_refetches_a_frame_received_during_refresh_probe() {
        let old = snapshot(true);
        let next = snapshot(false);
        let original = frame(&old, EntryId(1), 1);
        let displaced = frame(&next, EntryId(1), 2);
        let destination = frame(&next, EntryId(2), 1);
        let (feed, mut requests, _updates) = PagedFeed::fixture(request(EntryId(1)));
        let mut map = Some(app(Arc::clone(&old)));
        map.as_mut()
            .unwrap()
            .state
            .select(crate::map::TileId::Entry(EntryId(3)));
        let plan = PagedRefresh::capture(&map.as_ref().unwrap().state, &old, Revision(2)).unwrap();
        let (release, held) = mpsc::channel::<()>();
        let job = Job::start(move || {
            held.recv().unwrap();
            Ok(paged_live::RefreshProbe {
                entry: None,
                request: None,
            })
        })
        .unwrap();
        let mut workspace = Workspace {
            paged: Some(feed),
            displayed_page: Some(Arc::clone(&original)),
            paged_view: view(original),
            refresh_probe: Some(RefreshProbeJob {
                plan,
                candidate: displaced,
                job,
            }),
            ..Workspace::default()
        };
        let target = request(EntryId(2));
        workspace.paged.as_ref().unwrap().navigate(target.clone());
        requests.borrow_and_update();
        workspace.pending_page = Some(target);
        workspace.page_transition = Some(PageTransition::Install {
            directory: EntryId(2),
            revision: Revision(1),
            promote: false,
        });
        workspace.page_loading = true;
        let mut live = LiveView {
            snapshot: Some(Arc::clone(&old)),
            revision: Some(Revision(1)),
            ..LiveView::default()
        };
        let mut dirty = false;
        assert!(
            !accept_paged_view(
                &mut workspace,
                &mut map,
                &mut live,
                view(destination),
                "map",
                &mut dirty
            )
            .unwrap()
        );
        assert_eq!(map.as_ref().unwrap().state.root(), EntryId(1));
        release.send(()).unwrap();
        wait_until(|| {
            poll_refresh_probe(&mut workspace, &mut map, &mut live, &mut dirty).unwrap();
            workspace.refresh_probe.is_none()
        });
        assert!(
            requests.has_changed().unwrap(),
            "navigation must be refetched"
        );
        requests.borrow_and_update();
        assert!(
            !accept_paged_view(
                &mut workspace,
                &mut map,
                &mut live,
                view(frame(&next, EntryId(2), 1)),
                "map",
                &mut dirty
            )
            .unwrap()
        );
        assert_eq!(map.as_ref().unwrap().state.root(), EntryId(2));
        assert!(draw(map.as_mut().unwrap()).contains("dir"));
        assert!(!workspace.page_loading);
        assert!(workspace.pending_page.is_none());
    }

    #[test]
    fn newer_frame_is_refetched_after_history_seek_restores_deleted_selection() {
        let old = snapshot(true);
        let missing = snapshot(false);
        let initial = frame(&missing, EntryId(2), 1);
        let candidate = frame(&missing, EntryId(1), 1);
        let newer = frame(&missing, EntryId(1), 2);
        let (feed, mut requests, _updates) = PagedFeed::fixture(request(EntryId(1)));
        let mut map = Some(app(Arc::clone(&old)));
        let mut history = super::super::super::PagedHistory::default();
        {
            let state = &mut map.as_mut().unwrap().state;
            state.select(crate::map::TileId::Entry(EntryId(3)));
            state.viewport_mut().zoom(true, (0.5, 0.5));
            history
                .install(state, &old, &missing, EntryId(2), Revision(1), Revision(1))
                .unwrap();
        }
        map.as_mut()
            .unwrap()
            .replace_paged_snapshot(Arc::clone(&missing));
        let expected_viewport = {
            let target = history.target(HistoryDirection::Back, Revision(1)).unwrap();
            assert_eq!(target.selection, Some(EntryId(3)));
            target
        };
        let event = key(KeyCode::Char('?'), KeyModifiers::NONE);
        let map_ref = map.as_mut().unwrap();
        map_ref.help.event(&mut map_ref.input, &event, Context::Map);
        assert!(map_ref.help.is_open());
        let (release, held) = mpsc::channel::<()>();
        let job = Job::start(move || {
            held.recv().unwrap();
            Ok(paged_live::SeekResult::Missing)
        })
        .unwrap();
        let mut workspace = Workspace {
            paged: Some(feed),
            displayed_page: Some(Arc::clone(&initial)),
            paged_view: view(initial),
            page_history: history,
            page_transition: Some(PageTransition::Restore {
                direction: HistoryDirection::Back,
                target: expected_viewport,
            }),
            page_seek: Some(PageSeek { candidate, job }),
            page_loading: true,
            ..Workspace::default()
        };
        requests.borrow_and_update();
        let mut live = LiveView {
            snapshot: Some(Arc::clone(&missing)),
            revision: Some(Revision(1)),
            ..LiveView::default()
        };
        let mut dirty = false;
        assert!(
            !accept_paged_view(
                &mut workspace,
                &mut map,
                &mut live,
                view(newer),
                "map",
                &mut dirty
            )
            .unwrap()
        );
        release.send(()).unwrap();
        wait_until(|| {
            poll_page_seek(&mut workspace, &mut map, &mut live, &mut dirty).unwrap();
            workspace.page_seek.is_none()
        });
        assert!(
            requests.has_changed().unwrap(),
            "newer revision must be refetched"
        );
        assert_eq!(map.as_ref().unwrap().state.root(), EntryId(1));
        assert_eq!(map.as_ref().unwrap().state.selection(), None);
        assert_eq!(map.as_ref().unwrap().state.viewport().scale(), 1.5);
        assert!(map.as_ref().unwrap().help.is_open());
        assert!(
            workspace
                .page_history
                .target(HistoryDirection::Forward, Revision(1))
                .is_ok()
        );
        requests.borrow_and_update();
        assert!(
            !accept_paged_view(
                &mut workspace,
                &mut map,
                &mut live,
                view(frame(&missing, EntryId(1), 2)),
                "map",
                &mut dirty
            )
            .unwrap()
        );
        assert_eq!(live.revision, Some(Revision(2)));
        assert_eq!(map.as_ref().unwrap().state.viewport().scale(), 1.5);
        assert!(map.as_ref().unwrap().help.is_open());
        assert!(draw(map.as_mut().unwrap()).contains("Help"));
    }

    #[test]
    fn changed_group_installs_latest_revision_without_another_index_change() {
        let old = snapshot(true);
        let missing = snapshot(false);
        let original = frame(&old, EntryId(1), 1);
        let (feed, mut requests, _updates) = PagedFeed::fixture(request(EntryId(1)));
        let mut map = Some(app(Arc::clone(&old)));
        let group = crate::map::GroupId {
            parent: EntryId(1),
            anchor: EntryId(2),
        };
        map.as_mut().unwrap().state.open_group(
            crate::map::TileId::Group(group),
            vec![EntryId(2), EntryId(3)],
        );
        let mut workspace = Workspace {
            paged: Some(feed),
            displayed_page: Some(Arc::clone(&original)),
            paged_view: view(original),
            ..Workspace::default()
        };
        requests.borrow_and_update();
        let mut live = LiveView {
            snapshot: Some(Arc::clone(&old)),
            revision: Some(Revision(1)),
            ..LiveView::default()
        };
        let mut dirty = false;
        assert!(
            !accept_paged_view(
                &mut workspace,
                &mut map,
                &mut live,
                view(frame(&missing, EntryId(1), 2)),
                "map",
                &mut dirty
            )
            .unwrap()
        );
        assert!(workspace.refresh_blocked.is_none());
        assert!(map.as_ref().unwrap().state.group().is_none());
        assert_eq!(
            map.as_ref().unwrap().state.selection(),
            Some(crate::map::TileId::Entry(EntryId(2)))
        );
        assert_eq!(live.revision, Some(Revision(2)));
        assert!(!requests.has_changed().unwrap());
        assert!(draw(map.as_mut().unwrap()).contains("root"));
    }

    #[test]
    fn changed_view_retries_a_blocked_root_without_another_index_change() {
        let old = snapshot(true);
        let mut replacement_root = entry(1, None, "root", EntryKind::Directory);
        replacement_root.object.as_mut().unwrap().file = 999;
        let replacement = Arc::new(
            Snapshot::new(
                EntryId(1),
                vec![
                    replacement_root,
                    entry(2, Some(1), "root/dir", EntryKind::Directory),
                ],
                SnapshotTimes {
                    started_at: UNIX_EPOCH,
                    finished_at: UNIX_EPOCH,
                    reference_at: UNIX_EPOCH,
                },
                ByteAttribution::OncePerObject,
                Vec::new(),
            )
            .unwrap(),
        );
        let original = frame(&old, EntryId(1), 1);
        let (feed, mut requests, _updates) = PagedFeed::fixture(request(EntryId(1)));
        let mut map = Some(app(Arc::clone(&old)));
        let mut workspace = Workspace {
            paged: Some(feed),
            displayed_page: Some(Arc::clone(&original)),
            paged_view: view(original),
            ..Workspace::default()
        };
        requests.borrow_and_update();
        let mut live = LiveView {
            snapshot: Some(Arc::clone(&old)),
            revision: Some(Revision(1)),
            ..LiveView::default()
        };
        let mut dirty = false;
        assert!(
            accept_paged_view(
                &mut workspace,
                &mut map,
                &mut live,
                view(frame(&replacement, EntryId(1), 2)),
                "map",
                &mut dirty
            )
            .unwrap()
        );
        assert!(workspace.refresh_blocked.is_some());
        assert_eq!(live.revision, Some(Revision(1)));
        retry_blocked_refresh(&mut workspace, map.as_ref().unwrap());
        assert!(!requests.has_changed().unwrap());
        map.as_mut()
            .unwrap()
            .state
            .select(crate::map::TileId::Entry(EntryId(2)));
        retry_blocked_refresh(&mut workspace, map.as_ref().unwrap());
        assert!(workspace.refresh_blocked.is_none());
        assert!(requests.has_changed().unwrap());
        requests.borrow_and_update();
        retry_blocked_refresh(&mut workspace, map.as_ref().unwrap());
        assert!(!requests.has_changed().unwrap());
    }

    #[test]
    fn idle_quarantine_redraw_does_not_rebuild_selection() {
        let snapshot = snapshot(true);
        let mut map = app(snapshot.clone());
        let mut workspace = Workspace::default();
        for id in [EntryId(2), EntryId(3)] {
            workspace
                .selection
                .flag_filesystem(FilesystemMark::from_snapshot(&snapshot, id, vec![]).unwrap());
        }
        let first = workspace.selection.filesystem()[0].path().to_path_buf();
        let second = workspace.selection.filesystem()[1].path().to_path_buf();
        workspace.quarantined_marks.insert(first.clone());
        assert!(refresh_selection_display(&mut workspace, &mut map));
        for _ in 0..100 {
            assert!(!refresh_selection_display(&mut workspace, &mut map));
        }
        assert!(!workspace.quarantined_marks.insert(first.clone()));
        assert!(!workspace.quarantined_marks.remove(&second));
        assert!(!refresh_selection_display(&mut workspace, &mut map));
        // The count is unchanged, but a different path lost its proof.
        workspace.quarantined_marks.remove(&first);
        workspace.quarantined_marks.insert(second);
        assert!(refresh_selection_display(&mut workspace, &mut map));
        assert!(!refresh_selection_display(&mut workspace, &mut map));
        workspace.quarantined_marks.retain(|_| false);
        assert!(refresh_selection_display(&mut workspace, &mut map));
        assert!(!refresh_selection_display(&mut workspace, &mut map));
        map.replace_snapshot(Arc::new((*snapshot).clone()));
        assert!(refresh_selection_display(&mut workspace, &mut map));
        workspace.quarantine_all_marks = true;
        assert!(refresh_selection_display(&mut workspace, &mut map));
        assert!(map.flags.is_empty());
        assert!(!refresh_selection_display(&mut workspace, &mut map));
    }

    #[test]
    fn unavailable_mark_view_never_removes_a_shifted_row() {
        let snapshot = snapshot(true);
        let mut map = app(snapshot.clone());
        let mut workspace = Workspace::default();
        for id in [EntryId(2), EntryId(3)] {
            workspace
                .selection
                .flag_filesystem(FilesystemMark::from_snapshot(&snapshot, id, vec![]).unwrap());
        }
        let first = workspace.selection.filesystem()[0].path().to_path_buf();
        let second = workspace.selection.filesystem()[1].path().to_path_buf();
        let mut view = UnresolvedTypes {
            rows: vec![],
            selected: 0,
            horizontal: 0,
            message: None,
            input: Input::new(false),
            help: ShortcutHelp::default(),
            displayed: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 5)).unwrap();
        terminal
            .draw(|frame| {
                draw_unresolved_types(
                    frame,
                    frame.area(),
                    &mut view,
                    &workspace.selection,
                    Glyphs::Ascii,
                )
            })
            .unwrap();
        workspace
            .selection
            .unflag(&crate::cleanup::CleanupTarget::Filesystem(first));
        unmark_unresolved(&mut workspace, &mut map, &mut view);
        assert_eq!(workspace.selection.filesystem().len(), 1);
        assert_eq!(workspace.selection.filesystem()[0].path(), second);
    }

    #[test]
    fn unresolved_type_view_keeps_selection_visible_when_narrow_and_scrolled() {
        let mut recovery = crate::tui::types::TypeRecovery::default();
        recovery.insert_unresolved_for_test(
            "source".into(),
            "long-directory-tail".into(),
            crate::file_type::TypeKey::Extension("txt".into()),
        );
        let mut view = UnresolvedTypes {
            rows: recovery.unresolved_rows(),
            selected: 0,
            horizontal: 0,
            message: None,
            input: Input::new(false),
            help: ShortcutHelp::default(),
            displayed: None,
        };
        for width in [16, 80] {
            let mut terminal = Terminal::new(TestBackend::new(width, 5)).unwrap();
            terminal
                .draw(|frame| {
                    draw_unresolved_types(
                        frame,
                        frame.area(),
                        &mut view,
                        &CleanupSelection::default(),
                        Glyphs::Ascii,
                    )
                })
                .unwrap();
            assert_eq!(terminal.backend().buffer()[(0, 1)].symbol(), ">");
            view.horizontal = 18;
            terminal
                .draw(|frame| {
                    draw_unresolved_types(
                        frame,
                        frame.area(),
                        &mut view,
                        &CleanupSelection::default(),
                        Glyphs::Ascii,
                    )
                })
                .unwrap();
            assert_eq!(terminal.backend().buffer()[(0, 1)].symbol(), ">");
            let text: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(text.contains("tail"));
            view.horizontal = 0;
        }
    }

    #[test]
    fn untrusted_pointer_selects_tiles_but_does_not_open_controls() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut map = app(snapshot(true));
        let _ = draw(&mut map);
        let area = Rect::new(0, 0, 100, 32);
        let pane = map.painted.pane;
        let cells = map.painted.cells.as_ref().unwrap();
        let (x, y) = (pane.y..pane.bottom())
            .flat_map(|y| (pane.x..pane.right()).map(move |x| (x, y)))
            .find(|&(x, y)| cells.hit_test(x, y) == Some(crate::map::TileId::Entry(EntryId(2))))
            .expect("directory tile must be visible");
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        map.read_only_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y), area);
        map.read_only_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x, y), area);
        assert_eq!(
            map.state.selection(),
            Some(crate::map::TileId::Entry(EntryId(2)))
        );
        let root = map.state.root();
        if let Some((button, _)) = map.painted.open {
            map.read_only_mouse(
                mouse(MouseEventKind::Down(MouseButton::Left), button.x, button.y),
                area,
            );
            map.read_only_mouse(
                mouse(MouseEventKind::Up(MouseButton::Left), button.x, button.y),
                area,
            );
            assert_eq!(map.state.root(), root);
        }
    }

    #[test]
    fn page_loading_blocks_map_pointer_but_keeps_help_and_exit_available() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let old = snapshot(true);
        let mut map = app(old);
        let _ = draw(&mut map);
        let workspace = Workspace {
            page_loading: true,
            ..Workspace::default()
        };
        let pointer = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        let initial = map.state.viewport();
        for event in [&pointer, &click] {
            if !page_input_blocked(Some(&workspace), Some(&map), event) {
                map.event(event.clone(), Rect::new(0, 0, 100, 32), 2.0)
                    .unwrap();
            }
            assert_eq!(map.state.viewport(), initial);
            assert!(page_input_blocked(Some(&workspace), Some(&map), event));
        }
        assert!(!page_input_blocked(
            Some(&workspace),
            Some(&map),
            &key(KeyCode::Char('?'), KeyModifiers::NONE)
        ));
        assert!(!page_input_blocked(
            Some(&workspace),
            Some(&map),
            &key(KeyCode::Char('q'), KeyModifiers::NONE)
        ));
        assert!(!page_input_blocked(
            Some(&workspace),
            Some(&map),
            &key(KeyCode::Char('c'), KeyModifiers::CONTROL)
        ));
        assert!(page_input_blocked(
            Some(&workspace),
            Some(&map),
            &key(KeyCode::Down, KeyModifiers::NONE)
        ));
        let mut help_event = key(KeyCode::Char('?'), KeyModifiers::NONE);
        map.help.event(&mut map.input, &help_event, Context::Map);
        assert!(map.help.is_open());
        assert!(!page_input_blocked(Some(&workspace), Some(&map), &pointer));
        help_event = key(KeyCode::Esc, KeyModifiers::NONE);
        map.help.event(&mut map.input, &help_event, Context::Map);
        assert!(!map.help.is_open());
        let idle = Workspace::default();
        assert!(!page_input_blocked(Some(&idle), Some(&map), &pointer));
        map.event(pointer, Rect::new(0, 0, 100, 32), 2.0).unwrap();
        assert!(map.state.viewport().scale() > initial.scale());
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

#[test]
fn tree_worker_distinguishes_changed_watermark_from_other_failures() {
    let changed: FrameError = crate::api::Error::Response {
        status: 409,
        code: "watermark_changed".into(),
        message: "changed".into(),
    }
    .into();
    assert!(matches!(tree_work_error(changed), TreeWorkError::Changed));
    let unavailable: FrameError = crate::api::Error::Timeout.into();
    assert!(matches!(
        tree_work_error(unavailable),
        TreeWorkError::Other(_)
    ));
}

#[test]
fn candidate_review_status_is_visible_without_covering_help() {
    let mut terminal = Terminal::new(TestBackend::new(70, 6)).unwrap();
    let message = "Indexed review requires complete selection evidence";
    terminal
        .draw(|frame| {
            let area = frame.area();
            draw_candidate_message(frame, area, Glyphs::Ascii, Some(message), false);
        })
        .unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(text.contains(message));
    terminal.clear().unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            frame.render_widget(
                Paragraph::new("Help remains visible"),
                Rect::new(0, 5, 70, 1),
            );
            draw_candidate_message(frame, area, Glyphs::Ascii, Some(message), true);
        })
        .unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(text.contains("Help remains visible"));
    assert!(!text.contains(message));
}

#[test]
fn ranked_session_recovery_retries_once_per_scope_and_revision() {
    use crate::file_type::RemoteTypeError;

    let mut workspace = Workspace::default();
    let mut key = TypeLoadKey {
        source: PathBuf::from("root"),
        source_object: None,
        browse: crate::snapshot::EntryId(1),
        browse_object: None,
        revision: Revision(7),
    };
    assert!(workspace.retry_rank_failure(&key, &RemoteTypeError::SessionUnavailable));
    assert!(!workspace.retry_rank_failure(&key, &RemoteTypeError::RankUnavailable));
    key.revision = Revision(8);
    assert!(!workspace.retry_rank_failure(&key, &RemoteTypeError::Changed));
    assert!(workspace.retry_rank_failure(&key, &RemoteTypeError::RankUnavailable));
    assert!(!workspace.retry_rank_failure(&key, &RemoteTypeError::SessionUnavailable));
}

#[test]
fn selection_results_do_not_cross_sources_at_the_same_revision() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let first = NativeSnapshotProvider
        .scan(&first, None, |_| ControlFlow::Continue(()))
        .unwrap();
    let second = NativeSnapshotProvider
        .scan(&second, None, |_| ControlFlow::Continue(()))
        .unwrap();
    let key = SelectionKey {
        generation: 4,
        revision: Revision(7),
        root: first.root().path.clone(),
        root_object: first.root().object,
    };
    assert!(key.matches(4, Some(Revision(7)), first.root()));
    assert!(!key.matches(4, Some(Revision(7)), second.root()));
    assert!(!key.matches(5, Some(Revision(7)), first.root()));
    assert!(!key.matches(4, Some(Revision(8)), first.root()));
}

async fn wait(workspace: &mut Workspace) -> Option<Arc<Snapshot>> {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let (changed, refreshed) = workspace
                .review
                .as_mut()
                .unwrap()
                .poll(&mut workspace.selection)
                .unwrap();
            if changed {
                return refreshed;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

fn review_text(
    review: &mut Review,
    terminal: &mut Terminal<TestBackend>,
    palette: TerminalPalette,
) -> String {
    terminal
        .draw(|frame| review.draw(frame, frame.area(), palette, Glyphs::Ascii))
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[tokio::test]
async fn focused_tree_cleanup_defaults_no_and_applies_only_the_marked_targets() {
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let area = Rect::new(0, 0, 120, 40);
    let plain = KeyModifiers::NONE;
    for vim in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let focused = root.join("focused");
        let marked = root.join("marked");
        fs::write(&focused, b"focus").unwrap();
        fs::write(&marked, b"mark").unwrap();
        let source = Arc::new(
            NativeSnapshotProvider
                .scan(&root, None, |_| ControlFlow::Continue(()))
                .unwrap(),
        );
        let id = |path| {
            source
                .entries()
                .find(|entry| &entry.path == path)
                .unwrap()
                .id
        };
        let mut app = MapApp::shared(
            source.clone(),
            Options::default(),
            TerminalMapSource::new(palette),
        );
        app.input.set_workspace_available(true, false);
        app.set_vim(vim);
        app.event(key(KeyCode::F(2), plain), area, 2.0).unwrap();
        app.prepare_tree(12)
            .reveal_entries(&source, [id(&focused)], 12);
        let mut workspace = Workspace {
            local: true,
            ..Workspace::default()
        };
        assert_eq!(
            app.event(key(KeyCode::Delete, plain), area, 2.0).unwrap(),
            Outcome::Review
        );
        workspace
            .open_review_inner(Some(&mut app), vim, Some(CleanupMode::Trash))
            .unwrap();
        wait(&mut workspace).await;
        let mut backend = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let review = workspace.review.as_mut().unwrap();
        let preview = review_text(review, &mut backend, palette);
        assert!(
            preview.contains("[No]") && preview.contains("focused") && !preview.contains("marked")
        );
        assert_eq!(
            review.event(&key(KeyCode::Enter, plain)).unwrap(),
            Outcome::Quit
        );
        assert!(focused.exists() && marked.exists());
        assert!(workspace.selection.filesystem().is_empty());

        toggle_path(&mut workspace.selection, &source, id(&marked), vec![]);
        assert_eq!(
            app.event(key(KeyCode::Delete, KeyModifiers::CONTROL), area, 2.0)
                .unwrap(),
            Outcome::ReviewPermanent
        );
        workspace
            .open_review_inner(Some(&mut app), vim, Some(CleanupMode::Permanent))
            .unwrap();
        wait(&mut workspace).await;
        let review = workspace.review.as_mut().unwrap();
        let preview = review_text(review, &mut backend, palette);
        assert!(
            preview.contains("Permanent deletion")
                && preview.contains("[No]")
                && preview.contains("marked")
                && !preview.contains("focused")
        );
        review.event(&key(KeyCode::Char('y'), plain)).unwrap();
        assert!(marked.exists());
        review.event(&key(KeyCode::Enter, plain)).unwrap();
        let refreshed = wait(&mut workspace).await.unwrap();
        assert!(focused.exists() && !marked.exists());
        assert!(workspace.selection.filesystem().is_empty());
        assert!(refreshed.entries().any(|entry| entry.path == focused));
        assert!(!refreshed.entries().any(|entry| entry.path == marked));
        app.replace_snapshot(refreshed);
        assert_eq!(app.tree_cursor(), Some(id(&focused)));
    }
}

#[tokio::test]
async fn indexed_review_keeps_the_displayed_revision_when_the_map_advances() {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    let path = root.join("reviewed");
    fs::write(&path, b"before").unwrap();
    let scan = |previous| {
        Arc::new(
            NativeSnapshotProvider
                .scan(&root, previous, |_| ControlFlow::Continue(()))
                .unwrap(),
        )
    };
    let initial = scan(None);
    let id = initial
        .entries()
        .find(|entry| entry.path == path)
        .unwrap()
        .id;
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut app = MapApp::shared(
        initial.clone(),
        Options::default(),
        TerminalMapSource::new(palette),
    );
    app.jump(id);
    app.revision = Some(Revision(21));
    let pending = LiveView {
        snapshot: Some(initial.clone()),
        revision: app.revision,
        catching_up: true,
        ..LiveView::default()
    };
    assert_eq!(pending.status(app.revision), "Refreshing · revision 21");
    let mut workspace = Workspace::default();
    workspace
        .open_review_inner(Some(&mut app), false, Some(CleanupMode::Permanent))
        .unwrap();
    wait(&mut workspace).await;
    fs::write(&path, b"next revision").unwrap();
    app.replace_snapshot(scan(Some(&initial)));
    app.revision = Some(Revision(22));

    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let review = workspace.review.as_mut().unwrap();
    let preview = review_text(review, &mut terminal, palette);
    assert!(preview.contains("Reviewed index revision 21"));
    assert!(!preview.contains("Reviewed index revision 22"));
    assert!(preview.contains("filesystem execution requires a local scan"));
    review
        .event(&key(KeyCode::Char('y'), KeyModifiers::NONE))
        .unwrap();
    assert_eq!(
        review
            .event(&key(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap(),
        Outcome::Wait
    );
    assert!(!review.executing());
    assert_eq!(fs::read(&path).unwrap(), b"next revision");
}

#[tokio::test]
async fn file_shortcuts_keep_docker_marks_in_the_combined_review() {
    use crate::cleanup::CleanupTarget;

    let fixture = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(fixture.path()).unwrap();
    let focused = root.join("focused-file-fixture.txt");
    let marked = root.join("marked-file-fixture.txt");
    for path in [&focused, &marked] {
        fs::write(path, b"x").unwrap();
    }
    let snapshot = Arc::new(
        NativeSnapshotProvider
            .scan(&root, None, |_| ControlFlow::Continue(()))
            .unwrap(),
    );
    let id = |path: &Path| {
        snapshot
            .entries()
            .find(|entry| entry.path == path)
            .unwrap()
            .id
    };
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut app = MapApp::shared(
        snapshot.clone(),
        Options::default(),
        TerminalMapSource::new(palette),
    );
    app.input.set_workspace_available(true, false);
    app.jump(id(&focused));
    assert_eq!(app.active_entry().unwrap().id, id(&focused));
    let area = Rect::new(0, 0, 120, 40);
    let mut backend = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
    let mut workspace = Workspace {
        local: true,
        ..Workspace::default()
    };
    let image = "disposable-docker-fixture";
    workspace
        .selection
        .flag_docker(crate::docker::DockerObject::dangling_test_image(image));

    for mark_file in [false, true] {
        if mark_file {
            toggle_path(&mut workspace.selection, &snapshot, id(&marked), vec![]);
        }
        for (modifier, action, mode) in [
            (KeyModifiers::NONE, Outcome::Review, CleanupMode::Trash),
            (
                KeyModifiers::CONTROL,
                Outcome::ReviewPermanent,
                CleanupMode::Permanent,
            ),
        ] {
            assert_eq!(
                app.event(key(KeyCode::Delete, modifier), area, 2.0)
                    .unwrap(),
                action
            );
            workspace
                .open_review_inner(Some(&mut app), false, Some(mode))
                .unwrap();
            wait(&mut workspace).await;
            let review = workspace.review.as_mut().unwrap();
            let preview = review_text(review, &mut backend, palette);
            assert!(preview.contains("[No]"));
            let plan = review.plan();
            assert_eq!(plan.mode(), mode);
            let [row] = plan.rows() else {
                panic!("expected one filesystem target");
            };
            let expected = if mark_file { &marked } else { &focused };
            assert_eq!(row.target, CleanupTarget::Filesystem(expected.clone()));
            assert_eq!(
                review
                    .event(&key(KeyCode::Enter, KeyModifiers::NONE))
                    .unwrap(),
                Outcome::Quit,
            );
        }
    }

    workspace
        .open_review_inner(Some(&mut app), false, None)
        .unwrap();
    wait(&mut workspace).await;
    let review = workspace.review.as_mut().unwrap();
    let [file_row, docker_row] = review.plan().rows() else {
        panic!("expected both provider targets");
    };
    assert_eq!(file_row.target, CleanupTarget::Filesystem(marked.clone()));
    assert!(matches!(&docker_row.target, CleanupTarget::Docker(object) if object.id() == image));
    assert_eq!(workspace.selection.docker().len(), 1);
    assert!(focused.exists() && marked.exists());
}

#[tokio::test]
async fn indexed_docker_only_review_keeps_provider_marks_read_only() {
    use crate::cleanup::CleanupTarget;
    use crate::docker::DockerObject;

    let fixture = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(fixture.path()).unwrap();
    let snapshot = Arc::new(
        NativeSnapshotProvider
            .scan(&root, None, |_| ControlFlow::Continue(()))
            .unwrap(),
    );
    let palette = TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::Monochrome,
    };
    let mut map = MapApp::shared(
        snapshot.clone(),
        Options::default(),
        TerminalMapSource::new(palette),
    );
    map.revision = Some(Revision(1));
    let request = crate::api::DirectoryRequest {
        root,
        directory: Some(snapshot.root().id),
        after: None,
        before: None,
        limit: 256,
        watermark: None,
    };
    let (feed, _, _) = PagedFeed::fixture(request);
    let mut workspace = Workspace {
        paged: Some(feed),
        client: Some(crate::api::Client::new("http://127.0.0.1:1/", None, None).unwrap()),
        ..Workspace::default()
    };
    // These are the same marks produced by the Docker candidates and volumes views.
    for id in ["f5-docker-fixture", "f6-docker-fixture"] {
        workspace
            .selection
            .flag_docker(DockerObject::dangling_test_image(id));
    }
    workspace
        .open_review_inner(Some(&mut map), false, None)
        .unwrap();
    assert!(workspace.indexed_capture.is_none());
    assert!(workspace.indexed_review.is_none());
    wait(&mut workspace).await;
    let mut terminal = Terminal::new(TestBackend::new(160, 28)).unwrap();
    let review = workspace.review.as_mut().unwrap();
    let preview = review_text(review, &mut terminal, palette);
    assert!(preview.contains("f5-docker-fixture"));
    assert!(preview.contains("f6-docker-fixture"));
    assert!(preview.contains("Read-only preview"));
    assert_eq!(review.plan().rows().len(), 2);
    assert!(
        review
            .plan()
            .rows()
            .iter()
            .all(|row| matches!(row.target, CleanupTarget::Docker(_)) && row.blocked.is_some())
    );
    review
        .event(&key(KeyCode::Char('p'), KeyModifiers::NONE))
        .unwrap();
    assert_eq!(review.plan().mode(), CleanupMode::Permanent);
    assert!(review.plan().rows().iter().all(|row| row.blocked.is_some()));
    review
        .event(&key(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    review
        .event(&key(KeyCode::Char('y'), KeyModifiers::NONE))
        .unwrap();
    review
        .event(&key(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    assert!(!review.executing());
    assert_eq!(workspace.selection.docker().len(), 2);
}

#[test]
fn read_only_intercepts_all_review_entry_points() {
    let mut workspace = Workspace::default();
    for mode in [None, Some(CleanupMode::Trash), Some(CleanupMode::Permanent)] {
        workspace
            .open_review::<TerminalMapSource>(None, false, mode, true)
            .unwrap();
        let popup = workspace.popup.take().expect("read-only popup");
        assert!(!popup.warning);
        assert!(popup.message.contains("--read-only"));
        assert!(workspace.review.is_none());
        assert!(workspace.indexed_review.is_none());
    }
}

#[test]
fn provisional_index_never_authorizes_native_actions_or_cleanup() {
    use crate::snapshot::LocalSnapshotProvider;
    let temp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(temp.path()).unwrap();
    let snapshot = NativeSnapshotProvider.open(&root).unwrap();
    let preview = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
    let mut workspace = Workspace {
        local: true,
        local_file_root: Some(root),
        local_preview: Some(preview.owner()),
        ..Workspace::default()
    };
    assert!(!workspace.verified_native_root(&snapshot));
    workspace
        .open_review::<TerminalMapSource>(None, false, None, false)
        .unwrap();
    assert!(
        workspace
            .file_message
            .as_deref()
            .unwrap()
            .contains("unfinished scan")
    );
    assert!(workspace.review.is_none() && workspace.indexed_review.is_none());
    workspace
        .open_review_inner::<TerminalMapSource>(None, false, None)
        .unwrap();
    assert!(workspace.review.is_none() && workspace.indexed_review.is_none());
}

#[test]
fn existing_local_index_paged_handoff_reaches_terminal_without_rescan() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("indexed"), b"old").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let database = temp.path().join("index.sqlite");
    let index = crate::index::Index::open(&database).unwrap();
    let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    let revision = index.commit_revision(&[scan]).unwrap().unwrap();
    fs::write(root.join("not-indexed"), b"new").unwrap();
    let feed = LocalScanFeed::start_index_with_limit(root.clone(), database, 1).unwrap();
    let (events, input) = std::sync::mpsc::channel();
    let (observations, output) = std::sync::mpsc::channel();
    let (finished, result) = std::sync::mpsc::channel();
    let ui = std::thread::spawn(move || {
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let options = Options::default();
        let app = MapApp::shared(
            LocalScanFeed::placeholder(&root).unwrap(),
            options,
            TerminalMapSource::new(palette),
        );
        let workspace = Workspace {
            local_scan: Some(feed),
            observer: Some(observations),
            ..Workspace::default()
        };
        let mut terminal =
            Terminal::new(paged_host_races::IoTestBackend(TestBackend::new(80, 24))).unwrap();
        let mut session = Session::default();
        let mut reader = Some(MapInput::from_test(input));
        let outcome = event_loop_inner(
            &mut terminal,
            &mut session,
            &mut reader,
            Some(app),
            options,
            None,
            Some((workspace, None, palette)),
            false,
            NonZeroU16::new(20).unwrap(),
        );
        let _ = finished.send(outcome.map_err(|error| error.to_string()));
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let state = output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("local paged index did not reach terminal");
        if !state.page_loading
            && state.paged_connected
            && state.snapshot_children.contains("indexed")
        {
            assert!(!state.snapshot_children.contains("not-indexed"));
            break;
        }
    }
    events
        .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
        .unwrap();
    result
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    ui.join().unwrap();
    assert_eq!(index.read().unwrap().watermark(), revision);
}

#[test]
fn fresh_local_scan_reaches_indexed_terminal_with_cleanup_authority() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("fresh"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let feed = LocalScanFeed::start_ephemeral(root.clone(), false).unwrap();
    let (events, input) = std::sync::mpsc::channel();
    let (observations, output) = std::sync::mpsc::channel();
    let (finished, result) = std::sync::mpsc::channel();
    let ui = std::thread::spawn(move || {
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let options = Options::default();
        let app = MapApp::shared(
            LocalScanFeed::placeholder(&root).unwrap(),
            options,
            TerminalMapSource::new(palette),
        );
        let workspace = Workspace {
            local_scan: Some(feed),
            local_after_scan: true,
            observer: Some(observations),
            ..Workspace::default()
        };
        let mut terminal =
            Terminal::new(paged_host_races::IoTestBackend(TestBackend::new(80, 24))).unwrap();
        let mut session = Session::default();
        let mut reader = Some(MapInput::from_test(input));
        let outcome = event_loop_inner(
            &mut terminal,
            &mut session,
            &mut reader,
            Some(app),
            options,
            None,
            Some((workspace, None, palette)),
            false,
            NonZeroU16::new(20).unwrap(),
        );
        let _ = finished.send(outcome.map_err(|error| error.to_string()));
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let state = output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("fresh scan did not reach terminal");
        if !state.local_preview
            && !state.page_loading
            && state.trusted_roots_count == 1
            && state.snapshot_children.contains("fresh")
            && state.paged_connected
        {
            break;
        }
    }
    events
        .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
        .unwrap();
    result
        .recv_timeout(Duration::from_secs(15))
        .unwrap()
        .unwrap();
    ui.join().unwrap();
}

#[test]
fn oversized_walk_handoff_reaches_terminal_and_follows_updates() {
    use crate::api::{Api, Client, Refresh, RefreshReply};
    use crate::loading::{LoadingKind, LoadingProgress};
    use crate::tui::local_scan::RemoteFollow;

    struct Fresh(PathBuf);
    impl Refresh for Fresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.0.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join("nested/first"), b"first").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let scope = root.join("nested");
    let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
    let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    index.commit(&[update]).unwrap();
    let api = Api::new(index.clone(), Arc::new(Fresh(root.clone()))).unwrap();
    let client = Client::in_process(api.clone());
    let initial = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(client.existing_index_directory(&scope, &scope, true, true))
        .unwrap()
        .unwrap();
    let placeholder = LocalScanFeed::placeholder(&scope).unwrap();
    let state = LocalScanView {
        snapshot: Some(placeholder.clone()),
        paged_ready: None,
        remote_revision: None,
        remote_follow: None,
        authority: None,
        progress: LoadingProgress {
            kind: LoadingKind::RemoteIndex,
            completed: 0,
            total: None,
        },
        active: true,
        following: true,
        problem: None,
        fallback_reason: None,
        provider: None,
    };
    let (feed, updates) = LocalScanFeed::fixture(state.clone());
    let (events, input) = std::sync::mpsc::channel();
    let (observations, output) = std::sync::mpsc::channel();
    let (finished, result) = std::sync::mpsc::channel();
    let ui = std::thread::spawn(move || {
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let options = Options::default();
        let app = MapApp::shared(placeholder, options, TerminalMapSource::new(palette));
        let workspace = Workspace {
            local_scan: Some(feed),
            observer: Some(observations),
            ..Workspace::default()
        };
        let mut terminal =
            Terminal::new(paged_host_races::IoTestBackend(TestBackend::new(100, 30))).unwrap();
        let mut session = Session::default();
        let mut reader = Some(MapInput::from_test(input));
        let outcome = event_loop_inner(
            &mut terminal,
            &mut session,
            &mut reader,
            Some(app),
            options,
            None,
            Some((workspace, None, palette)),
            false,
            NonZeroU16::new(20).unwrap(),
        );
        let _ = finished.send(outcome.map_err(|error| error.to_string()));
    });
    let mut handoff = state;
    handoff.active = false;
    handoff.remote_follow = Some(RemoteFollow {
        client: Some(client),
        root: root.clone(),
        directory: Some(initial.directory.id),
        live_canonical: None,
        direct: None,
        refresh_probe: None,
        revision: None,
        initial: Some(initial),
    });
    updates.send_replace(handoff);
    let wait_for = |revision, needle: &str| {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut last = None;
        loop {
            let state = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| {
                    panic!("paged walk handoff did not reach the terminal: {error}; last={last:?}")
                });
            if state.revision == Some(revision)
                && state.browse_root.as_ref() == Some(&scope)
                && state.snapshot_children.contains(needle)
                && state.paged_connected
            {
                break;
            }
            last = Some(state);
        }
    };
    wait_for(Revision(1), "first");
    fs::write(scope.join("second"), b"second").unwrap();
    let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    let commit = index.commit(&[update]).unwrap().unwrap();
    let revision = commit.revision;
    api.publish(&[commit]).unwrap();
    wait_for(revision, "second");
    events
        .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
        .unwrap();
    result
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    ui.join().unwrap();
}

#[test]
fn direct_partial_snapshot_and_loading_progress_reach_terminal() {
    use crate::loading::{LoadingKind, LoadingProgress};
    use crate::snapshot::{ByteSizes, Bytes, Coverage, EntryId, EntryKind, Snapshot};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let placeholder = LocalScanFeed::placeholder(&root).unwrap();
    let mut parent = placeholder.root().clone();
    parent.coverage = Coverage::Partial;
    parent.subtree_bytes = ByteSizes {
        apparent: Bytes::Partial(3),
        allocated: Bytes::Partial(4),
    };
    parent.descendants.files = 1;
    let child = crate::api::direct::mft::ObservedLink {
        id: 2,
        parent_id: 1,
        link: crate::api::direct::mft::LinkIdentity {
            parent: 1,
            reference: 2,
            name: "leaf".into(),
        },
        observation: crate::scan::Observation {
            path: root.join("leaf"),
            kind: EntryKind::File,
            object: None,
            links: Some(1),
            bytes: ByteSizes {
                apparent: Bytes::Known(3),
                allocated: Bytes::Known(4),
            },
            observed_at: std::time::SystemTime::UNIX_EPOCH,
            modified_at: None,
            created_at: None,
        },
    }
    .into_provisional_indexed()
    .entry;
    let snapshot = Arc::new(
        Snapshot::new(
            EntryId(1),
            [parent, child],
            placeholder.times(),
            placeholder.attribution(),
            Vec::new(),
        )
        .unwrap(),
    );
    let initial = LocalScanView {
        snapshot: Some(placeholder.clone()),
        paged_ready: None,
        remote_revision: None,
        remote_follow: None,
        authority: None,
        progress: LoadingProgress {
            kind: LoadingKind::RemoteMftDirectory,
            completed: 0,
            total: None,
        },
        active: true,
        following: true,
        problem: None,
        fallback_reason: None,
        provider: None,
    };
    let (feed, updates) = LocalScanFeed::fixture(initial.clone());
    let (events, input) = std::sync::mpsc::channel();
    let (observations, output) = std::sync::mpsc::channel();
    let (finished, result) = std::sync::mpsc::channel();
    let ui = std::thread::spawn(move || {
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let options = Options::default();
        let app = MapApp::shared(placeholder, options, TerminalMapSource::new(palette));
        let workspace = Workspace {
            local_scan: Some(feed),
            observer: Some(observations),
            ..Workspace::default()
        };
        let mut terminal =
            Terminal::new(paged_host_races::IoTestBackend(TestBackend::new(100, 30))).unwrap();
        let mut session = Session::default();
        let mut reader = Some(MapInput::from_test(input));
        let outcome = event_loop_inner(
            &mut terminal,
            &mut session,
            &mut reader,
            Some(app),
            options,
            None,
            Some((workspace, None, palette)),
            false,
            NonZeroU16::new(20).unwrap(),
        );
        let rendered: String = terminal
            .backend()
            .0
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        let _ = finished.send((outcome.map_err(|error| error.to_string()), rendered));
    });
    let mut loaded = initial;
    loaded.snapshot = Some(snapshot);
    loaded.progress.completed = 1;
    updates.send_replace(loaded);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let state = output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("direct snapshot did not render");
        if state.snapshot_children.contains("leaf") {
            break;
        }
    }
    events
        .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
        .unwrap();
    let (outcome, rendered) = result.recv_timeout(Duration::from_secs(5)).unwrap();
    outcome.unwrap();
    assert!(rendered.contains("Loading server MFT directory entries 1/?"));
    ui.join().unwrap();
}

#[test]
fn invalidated_paged_preview_is_cleared_before_replacement_renders() {
    use crate::loading::{LoadingKind, LoadingProgress};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("old-generation"), b"old").unwrap();
    fs::write(root.join("new-generation"), b"new").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let create_preview = |name: &str| {
        let mut preview = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        for path in [root.clone(), root.join(name)] {
            let observation = crate::scan::observe_file(&path).unwrap().0;
            preview.accept_provisional(&observation).unwrap();
        }
        preview.flush().unwrap();
        preview
    };
    let old = create_preview("old-generation");
    let new = create_preview("new-generation");
    let placeholder = LocalScanFeed::placeholder(&root).unwrap();
    let initial = LocalScanView {
        snapshot: Some(placeholder.clone()),
        paged_ready: None,
        remote_revision: None,
        remote_follow: None,
        authority: None,
        progress: LoadingProgress {
            kind: LoadingKind::Files,
            completed: 0,
            total: None,
        },
        active: true,
        following: false,
        problem: None,
        fallback_reason: None,
        provider: None,
    };
    let (feed, updates) = LocalScanFeed::fixture(initial.clone());
    let (events, input) = std::sync::mpsc::channel();
    let (observations, output) = std::sync::mpsc::channel();
    let (finished, result) = std::sync::mpsc::channel();
    let ui_root = root.clone();
    let ui = std::thread::spawn(move || {
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let options = Options::default();
        let app = MapApp::shared(
            LocalScanFeed::placeholder(&ui_root).unwrap(),
            options,
            TerminalMapSource::new(palette),
        );
        let workspace = Workspace {
            local_scan: Some(feed),
            observer: Some(observations),
            ..Workspace::default()
        };
        let mut terminal =
            Terminal::new(paged_host_races::IoTestBackend(TestBackend::new(80, 24))).unwrap();
        let mut session = Session::default();
        let mut reader = Some(MapInput::from_test(input));
        let outcome = event_loop_inner(
            &mut terminal,
            &mut session,
            &mut reader,
            Some(app),
            options,
            None,
            Some((workspace, None, palette)),
            false,
            NonZeroU16::new(20).unwrap(),
        );
        let _ = finished.send(outcome.map_err(|error| error.to_string()));
    });
    let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let state = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("TUI observation timed out");
            if predicate(&state) {
                return state;
            }
        }
    };
    let ready =
        |preview: &crate::index::preview::PreviewIndex| crate::tui::local_scan::PagedLocalReady {
            database: preview.database(),
            root: root.clone(),
            revision: preview.revision(),
            preview: Some(preview.owner()),
            database_owner: None,
            opened: None,
        };
    let mut state = initial;
    state.snapshot = None;
    state.paged_ready = Some(ready(&old));
    updates.send_replace(state.clone());
    wait(&|view| view.local_preview && view.snapshot_children.contains("old-generation"));
    state.snapshot = Some(placeholder);
    state.paged_ready = None;
    state.problem = Some("Reconnecting".into());
    updates.send_replace(state.clone());
    wait(&|view| {
        !view.local_preview
            && !view.snapshot_children.contains("old-generation")
            && view.local_scan_problem.is_some()
    });
    state.snapshot = None;
    state.paged_ready = Some(ready(&new));
    state.problem = None;
    updates.send_replace(state);
    let view =
        wait(&|view| view.local_preview && view.snapshot_children.contains("new-generation"));
    assert!(!view.snapshot_children.contains("old-generation"));
    events
        .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
        .unwrap();
    assert!(
        result
            .recv_timeout(Duration::from_secs(15))
            .unwrap()
            .is_ok()
    );
    ui.join().unwrap();
}

#[test]
fn large_local_refresh_handoff_quarantines_preview_marks() {
    use crate::loading::{LoadingKind, LoadingProgress};
    use crate::snapshot::LocalSnapshotProvider;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("fresh"), b"data").unwrap();
    let root = dunce::canonicalize(root).unwrap();
    let database = temp.path().join("index.sqlite");
    let index = crate::index::Index::open(&database).unwrap();
    let update = index
        .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
        .unwrap();
    let revision = index.commit_revision(&[update]).unwrap().unwrap();
    let authority = crate::cleanup::NativeCleanupRoot::capture(&root).unwrap();
    let snapshot = Arc::new(NativeSnapshotProvider.open(&root).unwrap());
    let initial = LocalScanView {
        snapshot: None,
        paged_ready: None,
        remote_revision: None,
        remote_follow: None,
        authority: None,
        progress: LoadingProgress {
            kind: LoadingKind::Files,
            completed: 0,
            total: None,
        },
        active: true,
        following: false,
        problem: None,
        fallback_reason: None,
        provider: None,
    };
    let (feed, updates) = LocalScanFeed::fixture(initial.clone());
    let (events, input) = std::sync::mpsc::channel();
    let (observations, output) = std::sync::mpsc::channel();
    let (finished, result) = std::sync::mpsc::channel();
    let ui_root = root.clone();
    let ui = std::thread::spawn(move || {
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let options = Options::default();
        let app = MapApp::shared(
            LocalScanFeed::placeholder(&ui_root).unwrap(),
            options,
            TerminalMapSource::new(palette),
        );
        let workspace = Workspace {
            local_scan: Some(feed),
            local_after_scan: true,
            local_scan_authority: Some(LocalScanAuthority {
                root: authority,
                ntfs_mft: false,
            }),
            observer: Some(observations),
            ..Workspace::default()
        };
        let mut terminal =
            Terminal::new(paged_host_races::IoTestBackend(TestBackend::new(80, 24))).unwrap();
        let mut session = Session::default();
        let mut reader = Some(MapInput::from_test(input));
        let value = event_loop_inner(
            &mut terminal,
            &mut session,
            &mut reader,
            Some(app),
            options,
            None,
            Some((workspace, None, palette)),
            false,
            NonZeroU16::new(20).unwrap(),
        );
        let _ = finished.send(value.map_err(|error| error.to_string()));
    });
    let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last = None;
        loop {
            let state = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| {
                    panic!("TUI observation timed out: {error}; last={last:?}")
                });
            if predicate(&state) {
                return state;
            }
            last = Some(state);
        }
    };
    let mut preview = initial;
    preview.snapshot = Some(snapshot);
    updates.send_replace(preview.clone());
    wait(&|state| state.snapshot_children.contains("fresh"));
    events
        .send(key(KeyCode::Right, KeyModifiers::NONE))
        .unwrap();
    wait(&|state| state.active.as_ref() == Some(&root.join("fresh")));
    events
        .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
        .unwrap();
    wait(&|state| state.preview_tree_marks == 1);
    let mut disk_preview = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
    let root_observation = crate::scan::observe_file(&root).unwrap().0;
    let fresh_observation = crate::scan::observe_file(&root.join("fresh")).unwrap().0;
    disk_preview
        .accept(crate::scan::ScanEvent::Observed(&root_observation))
        .unwrap();
    disk_preview
        .accept(crate::scan::ScanEvent::Observed(&fresh_observation))
        .unwrap();
    disk_preview.flush().unwrap();
    preview.snapshot = None;
    preview.paged_ready = Some(crate::tui::local_scan::PagedLocalReady {
        database: disk_preview.database(),
        root: root.clone(),
        revision: disk_preview.revision(),
        preview: Some(disk_preview.owner()),
        database_owner: None,
        opened: None,
    });
    updates.send_replace(preview.clone());
    let state = wait(&|state| {
        state.local_preview
            && !state.page_loading
            && state.revision == Some(disk_preview.revision())
            && state.snapshot_children.contains("fresh")
    });
    assert_eq!(state.marks, 1);
    assert_eq!(state.quarantined, 1);
    assert!(disk_preview.owner().installed());
    fs::write(root.join("later"), b"new").unwrap();
    let later_observation = crate::scan::observe_file(&root.join("later")).unwrap().0;
    disk_preview
        .accept(crate::scan::ScanEvent::Observed(&later_observation))
        .unwrap();
    disk_preview.flush().unwrap();
    wait(&|state| state.local_preview && state.snapshot_children.contains("later"));
    preview.active = false;
    preview.problem = Some("Refresh is incomplete; showing only newly observed entries".into());
    updates.send_replace(preview.clone());
    let state = wait(&|state| state.local_preview && state.local_scan_problem.is_some());
    assert!(state.snapshot_children.contains("later"));
    events
        .send(key(KeyCode::Delete, KeyModifiers::NONE))
        .unwrap();
    let state = wait(&|state| state.processed_inputs >= 3);
    assert!(!state.review_open);
    assert_eq!(fs::read(root.join("fresh")).unwrap(), b"data");
    preview.active = false;
    preview.problem = None;
    preview.paged_ready = Some(crate::tui::local_scan::PagedLocalReady {
        database,
        root: root.clone(),
        revision,
        preview: None,
        database_owner: None,
        opened: None,
    });
    updates.send_replace(preview);
    let state = wait(&|state| {
        !state.local_preview && state.revision == Some(revision) && !state.page_loading
    });
    assert_eq!(state.marks, 1);
    assert_eq!(state.quarantined, 1);
    assert_eq!(state.preview_tree_marks, 0);
    assert_eq!(state.trusted_roots_count, 1);
    events
        .send(key(KeyCode::Delete, KeyModifiers::NONE))
        .unwrap();
    let state = wait(&|state| state.processed_inputs >= 4);
    assert!(!state.review_open);
    assert_eq!(fs::read(root.join("fresh")).unwrap(), b"data");
    events
        .send(key(KeyCode::Right, KeyModifiers::NONE))
        .unwrap();
    wait(&|state| state.active.as_ref() == Some(&root.join("fresh")));
    events
        .send(key(KeyCode::Char(' '), KeyModifiers::NONE))
        .unwrap();
    wait(&|state| state.marks == 0);
    events
        .send(key(KeyCode::Delete, KeyModifiers::CONTROL))
        .unwrap();
    wait(&|state| state.review_state == Some((true, CleanupMode::Permanent, false, false, false)));
    events
        .send(key(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    wait(&|state| state.review_state == Some((true, CleanupMode::Permanent, false, true, false)));
    events
        .send(key(KeyCode::Char('y'), KeyModifiers::NONE))
        .unwrap();
    events
        .send(key(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    wait(&|state| state.review_state == Some((true, CleanupMode::Permanent, false, false, true)));
    events
        .send(Event::Paste("DELETE PERMANENTLY".into()))
        .unwrap();
    events
        .send(key(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    wait(&|state| state.review_results_ready);
    assert!(!root.join("fresh").exists());
    assert!(
        index
            .read()
            .unwrap()
            .by_path(&root, &root.join("fresh"))
            .unwrap()
            .is_none()
    );
    events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
    let state = wait(&|state| !state.review_open || state.review_closed);
    if state.review_open {
        events.send(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap();
        wait(&|state| !state.review_open);
    }
    events
        .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
        .unwrap();
    result
        .recv_timeout(Duration::from_secs(15))
        .unwrap()
        .unwrap();
    ui.join().unwrap();
}

#[test]
fn local_preview_renders_before_actions_are_enabled() {
    use crate::{
        loading::{LoadingKind, LoadingProgress},
        snapshot::LocalSnapshotProvider,
    };
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("fresh-file"), b"fresh").unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let snapshot = Arc::new(crate::scan::NativeSnapshotProvider.open(&root).unwrap());
    let initial = LocalScanView {
        snapshot: None,
        paged_ready: None,
        remote_revision: None,
        remote_follow: None,
        authority: None,
        progress: LoadingProgress {
            kind: LoadingKind::Files,
            completed: 0,
            total: Some(0),
        },
        active: true,
        following: false,
        problem: None,
        fallback_reason: None,
        provider: None,
    };
    let (feed, updates) = LocalScanFeed::fixture(initial.clone());
    let (events, input) = std::sync::mpsc::channel();
    let (observations, output) = std::sync::mpsc::channel();
    let (finished, result) = std::sync::mpsc::channel();
    let ui = std::thread::spawn(move || {
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let options = Options::default();
        let app = MapApp::shared(
            LocalScanFeed::placeholder(&root).unwrap(),
            options,
            TerminalMapSource::new(palette),
        );
        let workspace = Workspace {
            local: false,
            local_after_scan: true,
            local_scan: Some(feed),
            observer: Some(observations),
            ..Workspace::default()
        };
        let mut terminal =
            Terminal::new(paged_host_races::IoTestBackend(TestBackend::new(80, 24))).unwrap();
        let mut session = Session::default();
        let mut reader = Some(MapInput::from_test(input));
        let outcome = event_loop_inner(
            &mut terminal,
            &mut session,
            &mut reader,
            Some(app),
            options,
            None,
            Some((workspace, None, palette)),
            false,
            NonZeroU16::new(20).unwrap(),
        );
        let _ = finished.send(outcome.map_err(|error| error.to_string()));
    });
    let wait = |predicate: &dyn Fn(&LoopObservation) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let state = output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("TUI observation timed out");
            if predicate(&state) {
                return state;
            }
        }
    };
    assert!(!wait(&|_| true).local_enabled);
    let mut preview = initial;
    preview.snapshot = Some(snapshot);
    updates.send_replace(preview.clone());
    let rendered = wait(&|state| state.snapshot_children.contains("fresh-file"));
    assert!(!rendered.local_enabled);
    preview.active = false;
    updates.send_replace(preview);
    assert!(wait(&|state| state.local_enabled).local_enabled);
    events
        .send(key(KeyCode::Char('q'), KeyModifiers::NONE))
        .unwrap();
    assert!(
        result
            .recv_timeout(Duration::from_secs(15))
            .unwrap()
            .is_ok()
    );
    ui.join().unwrap();
}

#[test]
fn fallback_status_survives_handoff_without_hiding_action_messages() {
    use ratatui::widgets::Paragraph;
    let mut terminal = Terminal::new(TestBackend::new(100, 2)).unwrap();
    let reason = "Windows MFT scan consistency is unverified";
    let render = |terminal: &mut Terminal<TestBackend>, message: Option<&str>| {
        let text = local_status_line(
            None,
            Some("walk"),
            Some(reason),
            message,
            0,
            crate::map::Glyphs::Ascii,
        )
        .unwrap();
        terminal
            .draw(|frame| frame.render_widget(Paragraph::new(text), frame.area()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    };
    let status = render(&mut terminal, None);
    assert!(
        status.contains("Scanner: walk; MFT fallback: Windows MFT scan consistency is unverified")
    );
    let message = render(&mut terminal, Some("Action completed"));
    assert!(message.contains("Action completed"));
    assert!(!message.contains("MFT fallback"));
    let active = LocalScanView {
        snapshot: None,
        paged_ready: None,
        remote_revision: None,
        remote_follow: None,
        authority: None,
        progress: crate::loading::LoadingProgress {
            kind: crate::loading::LoadingKind::Files,
            completed: 3,
            total: None,
        },
        active: true,
        following: false,
        problem: None,
        fallback_reason: Some(reason),
        provider: Some("walk"),
    };
    let line = local_status_line(
        Some(&active),
        Some("walk"),
        Some(reason),
        None,
        0,
        crate::map::Glyphs::Ascii,
    )
    .unwrap();
    assert!(line.contains("Scanning files") && line.contains("walk") && line.contains(reason));
}

#[test]
fn failed_local_generation_closes_an_installed_preview() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("fresh"), b"data").unwrap();
    let database = temp.path().join("index.db");
    let index = crate::index::Index::open(&database).unwrap();
    let before = index.read().unwrap().watermark();
    let mut preview = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
    let root_observation = crate::scan::observe_file(&root).unwrap().0;
    let file_observation = crate::scan::observe_file(&root.join("fresh")).unwrap().0;
    preview
        .accept(crate::scan::ScanEvent::Observed(&root_observation))
        .unwrap();
    preview
        .accept(crate::scan::ScanEvent::Observed(&file_observation))
        .unwrap();
    preview.flush().unwrap();
    let initial = LocalScanView {
        snapshot: None,
        paged_ready: Some(crate::tui::local_scan::PagedLocalReady {
            database: preview.database(),
            root: root.clone(),
            revision: preview.revision(),
            preview: Some(preview.owner()),
            database_owner: None,
            opened: None,
        }),
        remote_revision: None,
        remote_follow: None,
        authority: None,
        progress: crate::loading::LoadingProgress {
            kind: crate::loading::LoadingKind::Files,
            completed: 1,
            total: None,
        },
        active: true,
        following: false,
        problem: None,
        fallback_reason: None,
        provider: None,
    };
    let (feed, updates) = LocalScanFeed::fixture(initial.clone());
    let (_events, input) = std::sync::mpsc::channel();
    let (observations, output) = std::sync::mpsc::channel();
    let (finished, result) = std::sync::mpsc::channel();
    let ui_root = root.clone();
    let ui = std::thread::spawn(move || {
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let options = Options::default();
        let app = MapApp::shared(
            LocalScanFeed::placeholder(&ui_root).unwrap(),
            options,
            TerminalMapSource::new(palette),
        );
        let workspace = Workspace {
            local_scan: Some(feed),
            local_after_scan: true,
            observer: Some(observations),
            ..Workspace::default()
        };
        let mut terminal =
            Terminal::new(paged_host_races::IoTestBackend(TestBackend::new(80, 24))).unwrap();
        let mut session = Session::default();
        let mut reader = Some(MapInput::from_test(input));
        let value = event_loop_inner(
            &mut terminal,
            &mut session,
            &mut reader,
            Some(app),
            options,
            None,
            Some((workspace, None, palette)),
            false,
            NonZeroU16::new(20).unwrap(),
        );
        let _ = finished.send(value.map_err(|error| error.to_string()));
    });
    updates.send_replace(initial.clone());
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let state = output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if state.local_preview && preview.owner().installed() {
            break;
        }
    }
    assert!(preview.owner().installed());
    let mut failed = initial;
    failed.active = false;
    failed.paged_ready = None;
    failed.problem = Some("root identity changed".into());
    updates.send_replace(failed);
    let outcome = result.recv_timeout(Duration::from_secs(15)).unwrap();
    assert!(outcome.unwrap_err().contains("root identity changed"));
    ui.join().unwrap();
    assert_eq!(index.read().unwrap().watermark(), before);
}

#[test]
fn local_scan_failure_exits_the_tui_with_an_error() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("missing");
    let (events, input) = std::sync::mpsc::channel();
    let (finished, result) = std::sync::mpsc::channel();
    let ui = std::thread::spawn(move || {
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let options = Options::default();
        let placeholder = LocalScanFeed::placeholder(&root).unwrap();
        let feed = LocalScanFeed::start(root, false).unwrap();
        let app = MapApp::shared(placeholder, options, TerminalMapSource::new(palette));
        let workspace = Workspace {
            local: true,
            local_scan: Some(feed),
            ..Workspace::default()
        };
        let mut terminal =
            Terminal::new(paged_host_races::IoTestBackend(TestBackend::new(80, 24))).unwrap();
        let mut session = Session::default();
        let mut reader = Some(MapInput::from_test(input));
        let outcome = event_loop_inner(
            &mut terminal,
            &mut session,
            &mut reader,
            Some(app),
            options,
            None,
            Some((workspace, None, palette)),
            false,
            NonZeroU16::new(20).unwrap(),
        );
        let _ = finished.send(outcome.map_err(|error| error.to_string()));
    });
    let outcome = result.recv_timeout(Duration::from_secs(15));
    if outcome.is_err() {
        let _ = events.send(key(KeyCode::Char('q'), KeyModifiers::NONE));
    }
    ui.join().unwrap();
    assert!(outcome.expect("scan failure did not stop the TUI").is_err());
}
