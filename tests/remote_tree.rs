use std::path::Path;

use zdirstat::{
    index::Revision,
    snapshot::{ByteMetric, Entry},
    tui::{
        panels::{MarkTarget, PaneIntent},
        tree::{
            TreeAction, TreeSort,
            remote::{
                DirectoryFetch, DirectoryResult, FetchError, RemoteRow, RemoteTree, SearchResult,
            },
        },
    },
};

#[path = "support/snapshot.rs"]
mod fixture;

fn page(
    tree: &mut RemoteTree,
    request: &DirectoryFetch,
    parent: &Entry,
    entries: Vec<Entry>,
    next: Option<zdirstat::snapshot::EntryId>,
) {
    tree.accept_page(
        request,
        DirectoryResult {
            revision: request.revision,
            directory: parent.clone(),
            previous: request
                .after
                .and_then(|_| entries.first().map(|entry| entry.id)),
            total: if request.after.is_none() && next.is_none() {
                entries.len() as u64
            } else {
                300
            },
            children: entries,
            next,
        },
    )
    .unwrap();
}

#[test]
fn loaded_window_exposes_an_explicit_gap() {
    use zdirstat::tui::tree::TreeMotion;
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let children: Vec<_> = snapshot
        .entries()
        .filter(|entry| entry.parent == Some(root.id))
        .cloned()
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    page(
        &mut tree,
        &request,
        &root,
        vec![children[0].clone()],
        Some(children[0].id),
    );
    assert!(
        tree.visible()
            .iter()
            .any(|row| matches!(row, RemoteRow::Gap { before: false, .. }))
    );
    tree.action(TreeAction::Reveal(children[0].id), 4);
    tree.action(TreeAction::Move(TreeMotion::Down), 4);
    let request = tree.pending_requests().pop().unwrap();
    assert_eq!(request.after, Some(children[0].id));
    page(&mut tree, &request, &root, children[1..].to_vec(), None);
    assert!(
        tree.visible()
            .iter()
            .any(|row| matches!(row, RemoteRow::Gap { before: true, .. }))
    );
    assert_eq!(tree.cursor(), children[1].id);
    assert_eq!(
        tree.action(TreeAction::ToggleMark, 4),
        Some(PaneIntent::ToggleMark(MarkTarget::Entry(children[1].id)))
    );
}

#[test]
fn recursive_expansion_fetches_visible_windows_and_evicts_offscreen_pages() {
    use zdirstat::snapshot::EntryId;
    use zdirstat::tui::tree::{Expansion, remote::MAX_CACHED_ENTRIES};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let directory_template = snapshot.entry(fixture::DOCS).unwrap();
    let file_template = snapshot.entry(fixture::RECENT).unwrap();
    let directories: Vec<_> = (0..40)
        .map(|i| {
            let mut entry = directory_template.clone();
            entry.id = EntryId(10_000 + i);
            entry.parent = Some(root.id);
            entry.path = root.path.join(format!("dir-{i:02}"));
            entry
        })
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let initial = tree.pending_requests().pop().unwrap();
    page(&mut tree, &initial, &root, directories.clone(), None);
    tree.action(TreeAction::SetExpanded(Expansion::ExpandRecursively), 4);
    for directory in &directories {
        tree.action(TreeAction::Reveal(directory.id), 4);
        let requests = tree.pending_requests();
        assert!(requests.len() <= 5, "offscreen directories were scheduled");
        for request in requests {
            let parent = tree.entry(request.directory).unwrap().clone();
            let index = parent.id.0 - 10_000;
            let entries: Vec<_> = (0..256)
                .map(|number| {
                    let mut entry = file_template.clone();
                    entry.id = EntryId(100_000 + index * 256 + number);
                    entry.parent = Some(parent.id);
                    entry.path = parent.path.join(format!("file-{number:03}"));
                    entry
                })
                .collect();
            page(&mut tree, &request, &parent, entries, None);
        }
        let cached = (0..40)
            .flat_map(|index| (0..256).map(move |number| EntryId(100_000 + index * 256 + number)))
            .filter(|id| tree.entry(*id).is_some())
            .count();
        assert!(cached + directories.len() < MAX_CACHED_ENTRIES);
        assert!(tree.visible().len() <= MAX_CACHED_ENTRIES + directories.len() + 1);
    }
    assert!(
        tree.entry(EntryId(100_000)).is_none(),
        "old offscreen page should be evicted"
    );
    tree.action(TreeAction::Reveal(directories[0].id), 4);
    assert!(tree.visible().iter().any(
        |row| matches!(row, RemoteRow::Loading { parent, .. } if *parent == directories[0].id)
    ));
    assert!(
        tree.pending_requests()
            .iter()
            .any(|request| request.directory == directories[0].id)
    );
    let original = EntryId(100_000 + 39 * 256);
    tree.action(TreeAction::Reveal(original), 4);
    assert_eq!(tree.cursor(), original);
    tree.action(
        TreeAction::SetQuery(zdirstat::tui::tree::TreeQuery {
            text: "match".into(),
            pattern: false,
        }),
        4,
    );
    let search = tree.pending_search().unwrap().clone();
    let chains: Vec<_> = (0..256)
        .map(|index| {
            let mut entry = file_template.clone();
            entry.id = EntryId(900_000 + index);
            entry.parent = Some(root.id);
            entry.path = root.path.join(format!("match-{index:03}"));
            vec![root.clone(), entry]
        })
        .collect();
    tree.accept_search(
        &search,
        SearchResult {
            revision: Revision(7),
            start_cursor: None,
            next: Some("next".into()),
            chains,
        },
    )
    .unwrap();
    assert!((900_000..900_256).contains(&tree.cursor().0));
    tree.action(TreeAction::Reveal(EntryId(900_255)), 4);
    tree.action(
        TreeAction::Move(zdirstat::tui::tree::TreeMotion::NextMatch),
        4,
    );
    let next = tree.pending_search().unwrap().clone();
    let mut hit = file_template.clone();
    hit.id = EntryId(999_999);
    hit.parent = Some(root.id);
    hit.path = root.path.join("last-match");
    tree.accept_search(
        &next,
        SearchResult {
            revision: Revision(7),
            start_cursor: Some("next".into()),
            next: None,
            chains: vec![vec![root.clone(), hit]],
        },
    )
    .unwrap();
    tree.action(TreeAction::SetQuery(Default::default()), 4);
    assert!(tree.entry(tree.cursor()).is_some());
    tree.action(TreeAction::SetExpanded(Expansion::CollapseRecursively), 4);
    assert!(tree.entry(tree.cursor()).is_some());
}

#[test]
fn same_revision_sort_restores_entries_without_object_ids() {
    use zdirstat::tui::tree::Expansion;
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let directory = snapshot.entry(fixture::DOCS).unwrap().clone();
    assert!(root.object.is_none() && directory.object.is_none());
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    tree.action(TreeAction::Reveal(directory.id), 4);
    tree.action(TreeAction::SetExpanded(Expansion::Expand), 4);
    tree.action(TreeAction::SetSort(TreeSort::Name), 4);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    assert_eq!(tree.cursor(), directory.id);
    assert!(
        tree.pending_requests()
            .iter()
            .any(|request| request.directory == directory.id)
    );
    tree.action(TreeAction::SetSort(TreeSort::Size), 4);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    assert_eq!(tree.cursor(), directory.id);
    tree.set_metric(ByteMetric::Apparent);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    assert_eq!(tree.cursor(), directory.id);
    assert!(
        tree.pending_requests()
            .iter()
            .any(|request| request.directory == directory.id)
    );
    tree.reset_revision(root.clone(), Revision(8)).unwrap();
    let request = tree.pending_requests().pop().unwrap();
    tree.accept_page(
        &request,
        DirectoryResult {
            revision: Revision(8),
            directory: root.clone(),
            children: vec![directory.clone()],
            total: 1,
            next: None,
            previous: None,
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), root.id);
    assert!(
        !tree
            .pending_requests()
            .iter()
            .any(|request| request.directory == directory.id)
    );
}

#[test]
fn revision_does_not_restore_objectless_child_under_stable_root() {
    use zdirstat::snapshot::ObjectId;
    let snapshot = fixture::snapshot(Path::new("root"));
    let mut root = snapshot.root().clone();
    root.object = Some(ObjectId { volume: 1, file: 1 });
    let child = snapshot.entry(fixture::DOCS).unwrap().clone();
    assert!(child.object.is_none());
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![child.clone()], None);
    tree.action(TreeAction::Reveal(child.id), 4);
    tree.reset_revision(root.clone(), Revision(8)).unwrap();
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![child], None);
    assert_eq!(tree.cursor(), root.id);
}

#[test]
fn oversized_search_ancestry_is_rejected_without_replacing_the_view() {
    use zdirstat::snapshot::EntryId;
    use zdirstat::tui::tree::TreeQuery;
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let template = snapshot.entry(fixture::DOCS).unwrap();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, Vec::new(), None);
    tree.action(
        TreeAction::SetQuery(TreeQuery {
            text: "x".into(),
            pattern: false,
        }),
        4,
    );
    let search = tree.pending_search().unwrap().clone();
    let chains = (0..256)
        .map(|branch| {
            let mut chain = vec![root.clone()];
            let mut parent = root.clone();
            for level in 0..33 {
                let mut entry = template.clone();
                entry.id = EntryId(100_000 + branch * 33 + level);
                entry.parent = Some(parent.id);
                entry.path = parent.path.join(format!("b{branch}-l{level}"));
                parent = entry.clone();
                chain.push(entry);
            }
            chain
        })
        .collect();
    assert_eq!(
        tree.accept_search(
            &search,
            SearchResult {
                revision: Revision(7),
                start_cursor: None,
                next: None,
                chains
            }
        ),
        Err(FetchError::Capacity)
    );
    assert_eq!(tree.cursor(), root.id);
    assert!(tree.pending_search().is_none());
    tree.retry_search();
    assert!(tree.pending_search().is_some());
}

#[test]
fn deep_crowded_ancestry_compacts_without_losing_the_cursor() {
    use zdirstat::snapshot::{EntryId, ObjectId};
    use zdirstat::tui::tree::{Expansion, TreeMotion};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let template = snapshot.entry(fixture::DOCS).unwrap();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let root_id = root.id;
    let root_entry = root.clone();
    let mut parent = root;
    let mut first_window = Vec::new();
    for depth in 0..40 {
        let request = tree
            .pending_requests()
            .into_iter()
            .find(|request| request.directory == parent.id)
            .unwrap();
        let children: Vec<_> = (0..256)
            .map(|index| {
                let mut entry = template.clone();
                entry.id = EntryId(200_000 + depth * 256 + index);
                entry.object = Some(ObjectId {
                    volume: 1,
                    file: u128::from(entry.id.0),
                });
                entry.parent = Some(parent.id);
                entry.path = parent.path.join(format!("d{depth:02}-{index:03}"));
                entry
            })
            .collect();
        if depth == 0 {
            first_window = children.clone();
        }
        tree.accept_page(
            &request,
            DirectoryResult {
                revision: Revision(7),
                directory: parent.clone(),
                total: 256,
                children: children.clone(),
                next: None,
                previous: None,
            },
        )
        .unwrap();
        parent = children[128].clone();
        tree.action(TreeAction::Reveal(parent.id), 4);
        tree.action(TreeAction::SetExpanded(Expansion::Expand), 4);
    }
    assert_eq!(tree.cursor(), parent.id);
    assert!(
        tree.visible()
            .iter()
            .any(|row| matches!(row, RemoteRow::Gap { parent, .. } if *parent == root_id))
    );
    let cached = (0..40)
        .flat_map(|depth| (0..256).map(move |index| EntryId(200_000 + depth * 256 + index)))
        .filter(|id| tree.entry(*id).is_some())
        .count();
    assert!(cached < zdirstat::tui::tree::remote::MAX_CACHED_ENTRIES);
    let retained = first_window[128].id;
    let marks = std::collections::BTreeSet::from([retained]);
    tree.action(TreeAction::Reveal(retained), 4);
    tree.action(TreeAction::Move(TreeMotion::Up), 4);
    let before = tree
        .pending_requests()
        .into_iter()
        .find(|request| request.directory == root_id && request.before == Some(retained))
        .unwrap();
    tree.accept_page(
        &before,
        DirectoryResult {
            revision: Revision(7),
            directory: root_entry.clone(),
            children: first_window[..128].to_vec(),
            previous: None,
            next: Some(first_window[127].id),
            total: 256,
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), first_window[127].id);
    tree.action(TreeAction::Move(TreeMotion::Down), 4);
    let after = tree
        .pending_requests()
        .into_iter()
        .find(|request| request.directory == root_id && request.after == Some(first_window[127].id))
        .unwrap();
    tree.accept_page(
        &after,
        DirectoryResult {
            revision: Revision(7),
            directory: root_entry,
            children: first_window[128..].to_vec(),
            previous: Some(retained),
            next: None,
            total: 256,
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), retained);
    assert!(marks.contains(&retained));
    assert!(tree.visible().iter().any(
        |row| matches!(row, RemoteRow::Entry { entry, expanded: true, .. } if entry.id == retained)
    ));
}

#[test]
fn stale_and_invalid_pages_cannot_contaminate_a_new_revision() {
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let old = tree.pending_requests().pop().unwrap();
    assert!(tree.request_is_current(&old));
    tree.reset_revision(root.clone(), Revision(8)).unwrap();
    assert!(!tree.request_is_current(&old));
    assert_eq!(
        tree.accept_page(
            &old,
            DirectoryResult {
                revision: Revision(7),
                directory: root.clone(),
                children: vec![],
                next: None,
                previous: None,
                total: 0,
            }
        ),
        Err(FetchError::Stale)
    );
    let request = tree.pending_requests().pop().unwrap();
    assert!(tree.request_is_current(&request));
    let child = snapshot
        .entries()
        .find(|entry| entry.parent == Some(root.id))
        .unwrap()
        .clone();
    assert_eq!(
        tree.accept_page(
            &request,
            DirectoryResult {
                revision: Revision(8),
                directory: root.clone(),
                children: vec![child.clone(), child],
                next: None,
                previous: None,
                total: 0,
            }
        ),
        Err(FetchError::InvalidPage)
    );
    assert!(matches!(tree.visible()[1], RemoteRow::Loading { .. }));
    tree.fail_request(&request);
    assert!(!tree.request_is_current(&request));
    assert!(tree.directory_failed(request.directory));
    assert!(tree.pending_requests().is_empty());
    tree.retry_directory(request.directory);
    assert_eq!(tree.pending_requests(), vec![request]);
}

#[test]
fn search_waits_for_revision_pinned_ancestry_and_restores_context() {
    use zdirstat::tui::tree::{TreeMotion, TreeQuery};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let directory = snapshot.entry(fixture::DOCS).unwrap().clone();
    let leaf = snapshot.entry(fixture::RECENT).unwrap().clone();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    let children: Vec<_> = snapshot
        .entries()
        .filter(|entry| entry.parent == Some(root.id))
        .cloned()
        .collect();
    page(&mut tree, &request, &root, children, None);
    tree.action(TreeAction::Reveal(directory.id), 4);
    tree.action(
        TreeAction::SetQuery(TreeQuery {
            text: "recent".into(),
            pattern: false,
        }),
        4,
    );
    assert!(matches!(tree.visible()[1], RemoteRow::Loading { .. }));
    let search = tree.pending_search().unwrap().clone();
    assert_eq!(
        tree.accept_search(
            &search,
            SearchResult {
                revision: Revision(7),
                start_cursor: None,
                next: None,
                chains: vec![vec![root.clone(), leaf.clone()]]
            }
        ),
        Err(FetchError::InvalidPage)
    );
    tree.accept_search(
        &search,
        SearchResult {
            revision: Revision(7),
            start_cursor: None,
            next: None,
            chains: vec![vec![root.clone(), directory.clone(), leaf.clone()]],
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), leaf.id);
    assert!(
        tree.visible()
            .iter()
            .any(|row| matches!(row, RemoteRow::Entry { entry, .. } if entry.id == leaf.id))
    );
    tree.action(TreeAction::Move(TreeMotion::NextMatch), 4);
    assert_eq!(tree.cursor(), leaf.id);
    tree.action(TreeAction::SetQuery(TreeQuery::default()), 4);
    assert_eq!(tree.cursor(), directory.id);
    assert_eq!(
        tree.accept_search(
            &search,
            SearchResult {
                revision: Revision(7),
                start_cursor: None,
                next: None,
                chains: vec![]
            }
        ),
        Err(FetchError::Stale)
    );
}

#[test]
fn revision_reopens_verified_paths_and_falls_back_from_replaced_objects() {
    use zdirstat::snapshot::ObjectId;
    use zdirstat::tui::tree::Expansion;
    let snapshot = fixture::snapshot(Path::new("root"));
    let mut root = snapshot.root().clone();
    root.object = Some(ObjectId { volume: 1, file: 1 });
    let mut directory = snapshot.entry(fixture::DOCS).unwrap().clone();
    directory.object = Some(ObjectId { volume: 1, file: 2 });
    let mut leaf = snapshot.entry(fixture::RECENT).unwrap().clone();
    leaf.object = Some(ObjectId { volume: 1, file: 3 });
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    tree.action(TreeAction::Reveal(directory.id), 3);
    tree.action(TreeAction::SetExpanded(Expansion::Expand), 3);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &directory, vec![leaf.clone()], None);
    tree.action(TreeAction::Reveal(leaf.id), 3);

    tree.reset_revision(root.clone(), Revision(8)).unwrap();
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    assert_eq!(tree.cursor(), directory.id);
    let request = tree.pending_requests().pop().unwrap();
    leaf.object = Some(ObjectId {
        volume: 1,
        file: 99,
    });
    page(&mut tree, &request, &directory, vec![leaf], None);
    assert_eq!(tree.cursor(), directory.id);
}

#[test]
fn remote_widget_shows_loading_and_applies_mark_style_in_ascii() {
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Modifier, Style},
    };
    use zdirstat::{map::Glyphs, tui::tree::remote::RemoteTreeWidget};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let tree = RemoteTree::new(root, Revision(7), ByteMetric::Allocated);
    let widget = RemoteTreeWidget {
        state: &tree,
        glyphs: Glyphs::Ascii,
        focused: true,
        base: Style::default(),
        focus: Style::default(),
        marked: &|_| true,
        highlighted: &|_| false,
    };
    let area = Rect::new(0, 0, 40, 6);
    let mut buffer = Buffer::empty(area);
    widget.render_at(area, &mut buffer, fixture::reference_time());
    let lines: Vec<String> = (0..area.height)
        .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect();
    assert!(lines[2].contains("[D]"));
    assert!(lines[3].contains("Loading"));
    assert!(buffer[(0, 2)].modifier.contains(Modifier::REVERSED));
    assert!(buffer.content().iter().all(|cell| cell.symbol().is_ascii()));
}

#[test]
fn last_and_previous_use_bounded_windows() {
    use zdirstat::snapshot::EntryId;
    use zdirstat::tui::tree::TreeMotion;
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let template = snapshot.entry(fixture::RECENT).unwrap();
    let children: Vec<_> = (0..300)
        .map(|i| {
            let mut entry = template.clone();
            entry.id = EntryId(1000 + i);
            entry.parent = Some(root.id);
            entry.path = root.path.join(format!("child-{i:03}"));
            entry
        })
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(10), ByteMetric::Allocated);
    let first = tree.pending_requests().pop().unwrap();
    page(
        &mut tree,
        &first,
        &root,
        children[..256].to_vec(),
        Some(children[255].id),
    );
    tree.action(TreeAction::Move(TreeMotion::Last), 8);
    let last = tree.pending_requests().pop().unwrap();
    assert!(last.last);
    tree.accept_page(
        &last,
        DirectoryResult {
            revision: Revision(10),
            directory: root.clone(),
            children: children[44..].to_vec(),
            previous: Some(children[44].id),
            next: None,
            total: 300,
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), children[299].id);
    assert!(tree.entry(children[0].id).is_none());
    tree.action(TreeAction::Reveal(children[44].id), 8);
    tree.action(TreeAction::Move(TreeMotion::Up), 8);
    let previous = tree.pending_requests().pop().unwrap();
    assert_eq!(previous.before, Some(children[44].id));
    tree.accept_page(
        &previous,
        DirectoryResult {
            revision: Revision(10),
            directory: root,
            children: children[..44].to_vec(),
            previous: None,
            next: Some(children[43].id),
            total: 300,
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), children[43].id);
    assert!(tree.entry(children[299].id).is_none());
}

#[test]
fn changing_sort_invalidates_an_in_flight_sorted_page() {
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let old = tree.pending_requests().pop().unwrap();
    tree.action(TreeAction::SetSort(TreeSort::Name), 5);
    let current = tree.pending_requests().pop().unwrap();
    assert_eq!(current.sort, TreeSort::Name);
    assert_eq!(current.limit, 256);
    assert_ne!(old.generation, current.generation);
    assert_eq!(
        tree.accept_page(
            &old,
            DirectoryResult {
                revision: Revision(7),
                directory: root.clone(),
                children: vec![],
                next: None,
                previous: None,
                total: 0,
            }
        ),
        Err(FetchError::Stale)
    );
    assert_eq!(tree.cursor(), root.id);
}

#[test]
fn nested_browse_root_keeps_the_indexed_source_scope() {
    use zdirstat::tui::tree::{TreeMotion, TreeQuery};
    let snapshot = fixture::snapshot(Path::new("root"));
    let directory = snapshot.entry(fixture::DOCS).unwrap().clone();
    let mut tree = RemoteTree::new_in_root(
        snapshot.root().path.clone(),
        directory.clone(),
        Revision(7),
        ByteMetric::Allocated,
    )
    .unwrap();
    let request = tree.pending_requests().pop().unwrap();
    assert_eq!(request.root, snapshot.root().path);
    assert_eq!(request.directory, directory.id);
    tree.action(TreeAction::Move(TreeMotion::Parent), 4);
    assert_eq!(tree.cursor(), directory.id);
    tree.action(
        TreeAction::SetQuery(TreeQuery {
            text: "current".into(),
            pattern: false,
        }),
        4,
    );
    let search = tree.pending_search().unwrap();
    assert_eq!(search.root, snapshot.root().path);
    assert_eq!(search.browse, directory.id);
}

#[test]
fn clearing_search_after_revision_restores_verified_pre_search_cursor() {
    use zdirstat::snapshot::ObjectId;
    use zdirstat::tui::tree::{Expansion, TreeQuery};
    let snapshot = fixture::snapshot(Path::new("root"));
    let mut root = snapshot.root().clone();
    root.object = Some(ObjectId { volume: 1, file: 1 });
    let mut directory = snapshot.entry(fixture::DOCS).unwrap().clone();
    directory.object = Some(ObjectId { volume: 1, file: 2 });
    let mut leaf = snapshot.entry(fixture::RECENT).unwrap().clone();
    leaf.object = Some(ObjectId { volume: 1, file: 3 });
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    tree.action(TreeAction::Reveal(directory.id), 5);
    tree.action(TreeAction::SetExpanded(Expansion::Expand), 5);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &directory, vec![leaf.clone()], None);
    tree.action(TreeAction::Reveal(leaf.id), 5);
    tree.action(
        TreeAction::SetQuery(TreeQuery {
            text: "current".into(),
            pattern: false,
        }),
        5,
    );
    tree.reset_revision(root.clone(), Revision(8)).unwrap();
    let search = tree.pending_search().unwrap().clone();
    tree.accept_search(
        &search,
        SearchResult {
            revision: Revision(8),
            start_cursor: None,
            next: None,
            chains: vec![vec![root.clone(), directory.clone(), leaf.clone()]],
        },
    )
    .unwrap();
    tree.action(TreeAction::SetQuery(TreeQuery::default()), 5);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &directory, vec![leaf.clone()], None);
    assert_eq!(tree.cursor(), leaf.id);
}

#[test]
fn a_late_navigation_page_does_not_override_a_new_cursor() {
    use zdirstat::tui::tree::TreeMotion;
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let children: Vec<_> = snapshot
        .entries()
        .filter(|entry| entry.parent == Some(root.id))
        .cloned()
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let initial = tree.pending_requests().pop().unwrap();
    page(
        &mut tree,
        &initial,
        &root,
        children[..2].to_vec(),
        Some(children[1].id),
    );
    tree.action(TreeAction::Reveal(children[1].id), 5);
    tree.action(TreeAction::Move(TreeMotion::Down), 5);
    let pending = tree.pending_requests().pop().unwrap();
    tree.action(TreeAction::Reveal(children[0].id), 5);
    let response = DirectoryResult {
        revision: Revision(7),
        directory: root,
        children: children[2..].to_vec(),
        next: None,
        previous: Some(children[2].id),
        total: 300,
    };
    assert_eq!(tree.accept_page(&pending, response), Err(FetchError::Stale));
    assert_eq!(tree.cursor(), children[0].id);
    assert!(tree.entry(children[0].id).is_some());
}

#[test]
fn page_down_continues_across_a_remote_window_boundary() {
    use zdirstat::snapshot::EntryId;
    use zdirstat::tui::tree::TreeMotion;
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let template = snapshot.entry(fixture::RECENT).unwrap();
    let children: Vec<_> = (0..300)
        .map(|i| {
            let mut entry = template.clone();
            entry.id = EntryId(2000 + i);
            entry.parent = Some(root.id);
            entry.path = root.path.join(format!("child-{i:03}"));
            entry
        })
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(10), ByteMetric::Allocated);
    let first = tree.pending_requests().pop().unwrap();
    page(
        &mut tree,
        &first,
        &root,
        children[..256].to_vec(),
        Some(children[255].id),
    );
    tree.action(TreeAction::Reveal(children[254].id), 4);
    tree.action(TreeAction::Move(TreeMotion::PageDown), 4);
    assert_eq!(tree.cursor(), children[255].id);
    let next = tree.pending_requests().pop().unwrap();
    assert_eq!(next.after, Some(children[255].id));
    tree.accept_page(
        &next,
        DirectoryResult {
            revision: Revision(10),
            directory: root,
            children: children[256..].to_vec(),
            previous: Some(children[256].id),
            next: None,
            total: 300,
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), children[258].id);
}

#[test]
fn revision_restores_a_cursor_outside_the_first_sorted_window() {
    use zdirstat::snapshot::{EntryId, ObjectId};
    use zdirstat::tui::tree::TreeMotion;
    let snapshot = fixture::snapshot(Path::new("root"));
    let mut root = snapshot.root().clone();
    root.object = Some(ObjectId { volume: 1, file: 1 });
    let template = snapshot.entry(fixture::RECENT).unwrap();
    let children: Vec<_> = (0..300)
        .map(|i| {
            let mut entry = template.clone();
            entry.id = EntryId(3000 + i);
            entry.object = Some(ObjectId {
                volume: 1,
                file: (3000 + i).into(),
            });
            entry.parent = Some(root.id);
            entry.path = root.path.join(format!("child-{i:03}"));
            entry
        })
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(10), ByteMetric::Allocated);
    let first = tree.pending_requests().pop().unwrap();
    page(
        &mut tree,
        &first,
        &root,
        children[..256].to_vec(),
        Some(children[255].id),
    );
    tree.action(TreeAction::Move(TreeMotion::Last), 8);
    let last = tree.pending_requests().pop().unwrap();
    tree.accept_page(
        &last,
        DirectoryResult {
            revision: Revision(10),
            directory: root.clone(),
            children: children[44..].to_vec(),
            previous: Some(children[44].id),
            next: None,
            total: 300,
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), children[299].id);
    tree.reset_revision(root.clone(), Revision(11)).unwrap();
    let first = tree.pending_requests().pop().unwrap();
    page(
        &mut tree,
        &first,
        &root,
        children[..256].to_vec(),
        Some(children[255].id),
    );
    assert_eq!(tree.cursor(), root.id);
    let next = tree.pending_requests().pop().unwrap();
    assert_eq!(next.after, Some(children[255].id));
    tree.accept_page(
        &next,
        DirectoryResult {
            revision: Revision(11),
            directory: root,
            children: children[256..].to_vec(),
            previous: Some(children[256].id),
            next: None,
            total: 300,
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), children[299].id);
}

#[test]
fn end_waits_for_the_last_expanded_directory() {
    use zdirstat::tui::tree::{Expansion, TreeMotion};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let directory = snapshot.entry(fixture::DOCS).unwrap().clone();
    let children: Vec<_> = snapshot
        .entries()
        .filter(|entry| entry.parent == Some(directory.id))
        .cloned()
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let first = tree.pending_requests().pop().unwrap();
    page(&mut tree, &first, &root, vec![directory.clone()], None);
    tree.action(TreeAction::Reveal(directory.id), 4);
    tree.action(TreeAction::SetExpanded(Expansion::Expand), 4);
    tree.action(TreeAction::Move(TreeMotion::Last), 4);
    assert_eq!(tree.cursor(), directory.id);
    let nested = tree.pending_requests().pop().unwrap();
    page(&mut tree, &nested, &directory, children, None);
    assert_ne!(tree.cursor(), directory.id);
}

#[test]
fn page_down_waits_for_an_expanded_unloaded_directory() {
    use zdirstat::tui::tree::{Expansion, TreeMotion};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let directory = snapshot.entry(fixture::DOCS).unwrap().clone();
    let children: Vec<_> = snapshot
        .entries()
        .filter(|entry| entry.parent == Some(directory.id))
        .cloned()
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let first = tree.pending_requests().pop().unwrap();
    page(&mut tree, &first, &root, vec![directory.clone()], None);
    tree.action(TreeAction::Reveal(directory.id), 4);
    tree.action(TreeAction::SetExpanded(Expansion::Expand), 4);
    tree.action(TreeAction::Move(TreeMotion::PageDown), 1);
    assert_eq!(tree.cursor(), directory.id);
    let nested = tree.pending_requests().pop().unwrap();
    page(&mut tree, &nested, &directory, children.clone(), None);
    assert!(children.iter().any(|entry| entry.id == tree.cursor()));
}

#[test]
fn metric_switch_invalidates_a_size_sorted_request() {
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let mut tree = RemoteTree::new(root, Revision(7), ByteMetric::Allocated);
    let old = tree.pending_requests().pop().unwrap();
    tree.set_metric(ByteMetric::Apparent);
    let next = tree.pending_requests().pop().unwrap();
    assert_eq!(next.metric, ByteMetric::Apparent);
    assert_ne!(old.generation, next.generation);
}

#[test]
fn scoped_search_moves_between_bounded_windows_and_discards_old_hits() {
    use zdirstat::snapshot::EntryId;
    use zdirstat::tui::tree::{TreeMotion, TreeQuery, remote::SearchPosition};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let template = snapshot.entry(fixture::RECENT).unwrap();
    let children: Vec<_> = (0..300)
        .map(|i| {
            let mut entry = template.clone();
            entry.id = EntryId(4000 + i);
            entry.parent = Some(root.id);
            entry.path = root.path.join(format!("child-{i:03}"));
            entry
        })
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    tree.action(TreeAction::SetSort(TreeSort::Name), 5);
    tree.action(
        TreeAction::SetQuery(TreeQuery {
            text: "child".into(),
            pattern: false,
        }),
        5,
    );
    let first = tree.pending_search().unwrap().clone();
    tree.accept_search(
        &first,
        SearchResult {
            revision: Revision(7),
            start_cursor: None,
            next: Some("page-two".into()),
            chains: children[..256]
                .iter()
                .map(|child| vec![root.clone(), child.clone()])
                .collect(),
        },
    )
    .unwrap();
    assert!(
        tree.visible()
            .iter()
            .any(|row| matches!(row, RemoteRow::SearchGap { before: false }))
    );
    tree.action(TreeAction::Reveal(children[255].id), 5);
    tree.action(TreeAction::Move(TreeMotion::NextMatch), 5);
    let next = tree.pending_search().unwrap().clone();
    assert_eq!(next.position, SearchPosition::After("page-two".into()));
    tree.accept_search(
        &next,
        SearchResult {
            revision: Revision(7),
            start_cursor: Some("page-two".into()),
            next: None,
            chains: children[256..]
                .iter()
                .map(|child| vec![root.clone(), child.clone()])
                .collect(),
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), children[256].id);
    assert!(tree.entry(children[0].id).is_none());
    tree.action(TreeAction::Move(TreeMotion::PreviousMatch), 5);
    let previous = tree.pending_search().unwrap().clone();
    assert_eq!(previous.position, SearchPosition::Before("page-two".into()));
    tree.accept_search(
        &previous,
        SearchResult {
            revision: Revision(7),
            start_cursor: None,
            next: Some("page-two".into()),
            chains: children[..256]
                .iter()
                .map(|child| vec![root.clone(), child.clone()])
                .collect(),
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), children[255].id);
    assert!(tree.entry(children[299].id).is_none());
    tree.action(TreeAction::SetQuery(Default::default()), 5);
    assert!(tree.entry(tree.cursor()).is_some());
    tree.action(
        TreeAction::SetExpanded(zdirstat::tui::tree::Expansion::CollapseRecursively),
        5,
    );
    assert!(tree.entry(tree.cursor()).is_some());
}

#[test]
fn search_page_failure_keeps_rows_and_retries_the_same_generation() {
    use zdirstat::tui::tree::{TreeMotion, TreeQuery, remote::SearchPosition};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let mut leaf = snapshot.entry(fixture::RECENT).unwrap().clone();
    leaf.parent = Some(root.id);
    leaf.path = root.path.join("one");
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    tree.action(
        TreeAction::SetQuery(TreeQuery {
            text: "one".into(),
            pattern: false,
        }),
        5,
    );
    let first = tree.pending_search().unwrap().clone();
    tree.accept_search(
        &first,
        SearchResult {
            revision: Revision(7),
            start_cursor: None,
            next: Some("cursor".into()),
            chains: vec![vec![root, leaf.clone()]],
        },
    )
    .unwrap();
    tree.action(TreeAction::Move(TreeMotion::NextMatch), 5);
    let next = tree.pending_search().unwrap().clone();
    assert_eq!(next.position, SearchPosition::After("cursor".into()));
    tree.fail_search(&next);
    assert!(tree.search_failed());
    assert_eq!(tree.cursor(), leaf.id);
    assert!(
        tree.visible()
            .iter()
            .any(|row| matches!(row, RemoteRow::Entry { entry, .. } if entry.id == leaf.id))
    );
    tree.retry_search();
    assert_eq!(tree.pending_search(), Some(&next));
}

#[test]
fn page_up_continues_across_a_previous_window_boundary() {
    use zdirstat::snapshot::EntryId;
    use zdirstat::tui::tree::TreeMotion;
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let template = snapshot.entry(fixture::RECENT).unwrap();
    let children: Vec<_> = (0..300)
        .map(|i| {
            let mut entry = template.clone();
            entry.id = EntryId(5000 + i);
            entry.parent = Some(root.id);
            entry.path = root.path.join(format!("child-{i:03}"));
            entry
        })
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(10), ByteMetric::Allocated);
    let first = tree.pending_requests().pop().unwrap();
    page(
        &mut tree,
        &first,
        &root,
        children[..256].to_vec(),
        Some(children[255].id),
    );
    tree.action(TreeAction::Move(TreeMotion::Last), 4);
    let last = tree.pending_requests().pop().unwrap();
    tree.accept_page(
        &last,
        DirectoryResult {
            revision: Revision(10),
            directory: root.clone(),
            children: children[44..].to_vec(),
            previous: Some(children[44].id),
            next: None,
            total: 300,
        },
    )
    .unwrap();
    tree.action(TreeAction::Reveal(children[45].id), 4);
    tree.action(TreeAction::Move(TreeMotion::PageUp), 4);
    assert_eq!(tree.cursor(), children[44].id);
    let previous = tree.pending_requests().pop().unwrap();
    assert_eq!(previous.before, Some(children[44].id));
    tree.accept_page(
        &previous,
        DirectoryResult {
            revision: Revision(10),
            directory: root,
            children: children[..44].to_vec(),
            previous: None,
            next: Some(children[43].id),
            total: 300,
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), children[41].id);
}

#[test]
fn search_page_down_continues_after_loading_the_next_result_window() {
    use zdirstat::snapshot::EntryId;
    use zdirstat::tui::tree::{TreeMotion, TreeQuery, remote::SearchPosition};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let template = snapshot.entry(fixture::RECENT).unwrap();
    let children: Vec<_> = (0..260)
        .map(|i| {
            let mut entry = template.clone();
            entry.id = EntryId(6000 + i);
            entry.parent = Some(root.id);
            entry.path = root.path.join(format!("child-{i:03}"));
            entry
        })
        .collect();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    tree.action(TreeAction::SetSort(TreeSort::Name), 3);
    tree.action(
        TreeAction::SetQuery(TreeQuery {
            text: "child".into(),
            pattern: false,
        }),
        3,
    );
    let first = tree.pending_search().unwrap().clone();
    tree.accept_search(
        &first,
        SearchResult {
            revision: Revision(7),
            start_cursor: None,
            next: Some("cursor".into()),
            chains: children[..256]
                .iter()
                .map(|child| vec![root.clone(), child.clone()])
                .collect(),
        },
    )
    .unwrap();
    tree.action(TreeAction::Reveal(children[254].id), 3);
    tree.action(TreeAction::Move(TreeMotion::PageDown), 3);
    let next = tree.pending_search().unwrap().clone();
    assert_eq!(next.position, SearchPosition::After("cursor".into()));
    tree.accept_search(
        &next,
        SearchResult {
            revision: Revision(7),
            start_cursor: Some("cursor".into()),
            next: None,
            chains: children[256..]
                .iter()
                .map(|child| vec![root.clone(), child.clone()])
                .collect(),
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), children[257].id);
}

#[test]
fn invalidated_tree_cursor_cannot_be_reselected_until_new_revision() {
    use zdirstat::tui::{paged_projection::IdentityChange, tree::TreeMotion};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let children: Vec<_> = snapshot
        .entries()
        .filter(|entry| entry.parent == Some(root.id))
        .cloned()
        .collect();
    let target = children[0].id;
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, children.clone(), None);
    tree.action(TreeAction::Reveal(target), 10);
    assert_eq!(tree.cursor(), target);
    let interests = tree.cursor_interests().unwrap();
    assert_eq!(interests.first().unwrap().id, target);
    assert_eq!(interests.last().unwrap().id, root.id);
    assert!(tree.invalidate_identities(&[IdentityChange {
        id: target,
        disappeared: false,
        replaced: false,
        moved: false,
        unresolved: true,
    }]));
    assert_eq!(tree.cursor(), root.id);
    assert!(
        tree.visible()
            .iter()
            .any(|row| matches!(row, RemoteRow::Entry { entry, .. } if entry.id == target))
    );
    assert_eq!(tree.action(TreeAction::Reveal(target), 10), None);
    assert_ne!(tree.cursor(), target);
    tree.action(TreeAction::Move(TreeMotion::Down), 10);
    assert_ne!(tree.cursor(), target);
    tree.reset_revision(root.clone(), Revision(8)).unwrap();
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, children, None);
    tree.action(TreeAction::Reveal(target), 10);
    assert_eq!(tree.cursor(), target);
}

#[test]
fn invalidated_expansion_is_not_restored_after_search_or_revision() {
    use zdirstat::{
        snapshot::{EntryId, ObjectId},
        tui::{
            paged_projection::IdentityChange,
            tree::{Expansion, TreeQuery},
        },
    };
    let snapshot = fixture::snapshot(Path::new("root"));
    let mut root = snapshot.root().clone();
    root.object = Some(ObjectId { volume: 1, file: 1 });
    let mut directory = snapshot.entry(fixture::DOCS).unwrap().clone();
    directory.object = Some(ObjectId { volume: 1, file: 2 });
    let mut descendant = directory.clone();
    descendant.id = EntryId(900_001);
    descendant.parent = Some(directory.id);
    descendant.path = directory.path.join("nested");
    descendant.object = Some(ObjectId { volume: 1, file: 3 });
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    tree.action(TreeAction::Reveal(directory.id), 10);
    tree.action(TreeAction::SetExpanded(Expansion::Expand), 10);
    let request = tree
        .pending_requests()
        .into_iter()
        .find(|r| r.directory == directory.id)
        .unwrap();
    page(
        &mut tree,
        &request,
        &directory,
        vec![descendant.clone()],
        None,
    );
    tree.action(TreeAction::Reveal(descendant.id), 10);
    tree.action(TreeAction::SetExpanded(Expansion::Expand), 10);
    tree.action(
        TreeAction::SetQuery(TreeQuery {
            text: "file".into(),
            pattern: false,
        }),
        10,
    );
    assert!(tree.invalidate_identities(&[IdentityChange {
        id: directory.id,
        disappeared: false,
        replaced: true,
        moved: false,
        unresolved: false,
    }]));
    tree.action(TreeAction::SetQuery(Default::default()), 10);
    assert_eq!(tree.cursor(), root.id);
    tree.reset_revision(root.clone(), Revision(8)).unwrap();
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    assert_eq!(tree.cursor(), root.id);
    assert!(
        !tree
            .pending_requests()
            .iter()
            .any(|request| request.directory == directory.id || request.directory == descendant.id)
    );
}

#[test]
fn unknown_invalidated_path_requires_a_tree_rebuild() {
    use zdirstat::snapshot::EntryId;
    use zdirstat::tui::paged_projection::IdentityChange;
    let snapshot = fixture::snapshot(Path::new("root"));
    let mut tree = RemoteTree::new(snapshot.root().clone(), Revision(7), ByteMetric::Allocated);
    assert!(!tree.invalidate_identities(&[IdentityChange {
        id: EntryId(900_002),
        disappeared: true,
        replaced: false,
        moved: false,
        unresolved: false,
    }]));
    assert!(tree.action(TreeAction::ToggleMark, 10).is_none());
    assert!(tree.pending_requests().is_empty());
    assert!(tree.pending_search().is_none());
}

#[test]
fn invalidated_directory_rejects_pending_recursive_page() {
    use zdirstat::tui::{paged_projection::IdentityChange, tree::Expansion};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let directory = snapshot.entry(fixture::DOCS).unwrap().clone();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    page(&mut tree, &request, &root, vec![directory.clone()], None);
    tree.action(TreeAction::Reveal(directory.id), 10);
    tree.action(TreeAction::SetExpanded(Expansion::ExpandRecursively), 10);
    let pending = tree
        .pending_requests()
        .into_iter()
        .find(|r| r.directory == directory.id)
        .unwrap();
    assert!(tree.invalidate_identities(&[IdentityChange {
        id: directory.id,
        disappeared: false,
        replaced: true,
        moved: false,
        unresolved: false,
    }]));
    assert_eq!(
        tree.accept_page(
            &pending,
            DirectoryResult {
                revision: Revision(7),
                directory,
                previous: None,
                next: None,
                total: 0,
                children: Vec::new(),
            }
        ),
        Err(FetchError::Stale)
    );
}

#[test]
fn clearing_search_after_unrelated_invalidation_keeps_a_valid_cursor() {
    use zdirstat::snapshot::EntryId;
    use zdirstat::tui::{paged_projection::IdentityChange, tree::TreeQuery};
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let directory = snapshot.entry(fixture::DOCS).unwrap().clone();
    let leaf = snapshot.entry(fixture::RECENT).unwrap().clone();
    let mut other = directory.clone();
    other.id = EntryId(900_003);
    other.path = root.path.join("other");
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    page(
        &mut tree,
        &request,
        &root,
        vec![directory.clone(), other.clone()],
        None,
    );
    tree.action(
        TreeAction::SetQuery(TreeQuery {
            text: "current".into(),
            pattern: false,
        }),
        10,
    );
    let search = tree.pending_search().unwrap().clone();
    tree.accept_search(
        &search,
        SearchResult {
            revision: Revision(7),
            start_cursor: None,
            next: None,
            chains: vec![vec![root.clone(), directory.clone(), leaf.clone()]],
        },
    )
    .unwrap();
    assert_eq!(tree.cursor(), leaf.id);
    assert!(tree.invalidate_identities(&[IdentityChange {
        id: other.id,
        disappeared: true,
        replaced: false,
        moved: false,
        unresolved: false,
    }]));
    tree.action(TreeAction::SetQuery(Default::default()), 10);
    assert_eq!(tree.cursor(), directory.id);
    assert_eq!(tree.focused_entry().id, directory.id);
}

#[test]
fn invalidated_browse_root_remains_blocked_until_explicit_rebuild() {
    use zdirstat::tui::paged_projection::IdentityChange;
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    assert!(!tree.invalidate_identities(&[IdentityChange {
        id: root.id,
        disappeared: true,
        replaced: false,
        moved: false,
        unresolved: false,
    }]));
    assert!(tree.action(TreeAction::ToggleMark, 10).is_none());
    assert_eq!(
        tree.reset_revision(root, Revision(8)),
        Err(FetchError::InvalidPage)
    );
}

mod extensive {
    use super::*;

    #[test]
    #[ignore = "extensive"]
    fn evicted_objectless_cursor_is_restored_after_large_search() {
        use zdirstat::snapshot::EntryId;
        use zdirstat::tui::tree::{Expansion, remote::MAX_CACHED_ENTRIES};
        let snapshot = fixture::snapshot(Path::new("root"));
        let root = snapshot.root().clone();
        let directory_template = snapshot.entry(fixture::DOCS).unwrap();
        let file_template = snapshot.entry(fixture::RECENT).unwrap();
        let directories: Vec<_> = (0..40)
            .map(|i| {
                let mut entry = directory_template.clone();
                entry.id = EntryId(10_000 + i);
                entry.parent = Some(root.id);
                entry.path = root.path.join(format!("dir-{i:02}"));
                entry
            })
            .collect();
        let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
        let initial = tree.pending_requests().pop().unwrap();
        page(&mut tree, &initial, &root, directories.clone(), None);
        tree.action(TreeAction::SetExpanded(Expansion::ExpandRecursively), 4);
        for directory in &directories {
            tree.action(TreeAction::Reveal(directory.id), 4);
            let requests = tree.pending_requests();
            assert!(requests.len() <= 5, "offscreen directories were scheduled");
            for request in requests {
                let parent = tree.entry(request.directory).unwrap().clone();
                let index = parent.id.0 - 10_000;
                let entries: Vec<_> = (0..256)
                    .map(|number| {
                        let mut entry = file_template.clone();
                        entry.id = EntryId(100_000 + index * 256 + number);
                        entry.parent = Some(parent.id);
                        entry.path = parent.path.join(format!("file-{number:03}"));
                        entry
                    })
                    .collect();
                page(&mut tree, &request, &parent, entries, None);
            }
            let cached = (0..40)
                .flat_map(|index| {
                    (0..256).map(move |number| EntryId(100_000 + index * 256 + number))
                })
                .filter(|id| tree.entry(*id).is_some())
                .count();
            assert!(cached + directories.len() < MAX_CACHED_ENTRIES);
            assert!(tree.visible().len() <= MAX_CACHED_ENTRIES + directories.len() + 1);
        }
        assert!(
            tree.entry(EntryId(100_000)).is_none(),
            "old offscreen page should be evicted"
        );
        tree.action(TreeAction::Reveal(directories[0].id), 4);
        assert!(tree.visible().iter().any(
            |row| matches!(row, RemoteRow::Loading { parent, .. } if *parent == directories[0].id)
        ));
        assert!(
            tree.pending_requests()
                .iter()
                .any(|request| request.directory == directories[0].id)
        );
        let original_index = (0..40)
            .find(|index| tree.entry(EntryId(100_000 + index * 256)).is_some())
            .unwrap();
        let original = EntryId(100_000 + original_index * 256);
        assert!(tree.entry(original).unwrap().object.is_none());
        tree.action(TreeAction::Reveal(original), 4);
        assert_eq!(tree.cursor(), original);
        assert!(
            tree.visible()
                .iter()
                .any(|row| matches!(row, RemoteRow::Entry { entry, .. } if entry.id == original))
        );
        tree.action(
            TreeAction::SetQuery(zdirstat::tui::tree::TreeQuery {
                text: "match".into(),
                pattern: false,
            }),
            4,
        );
        let search = tree.pending_search().unwrap().clone();
        let chains: Vec<_> = (0..256)
            .map(|index| {
                let mut entry = file_template.clone();
                entry.id = EntryId(900_000 + index);
                entry.parent = Some(root.id);
                entry.path = root.path.join(format!("match-{index:03}"));
                vec![root.clone(), entry]
            })
            .collect();
        tree.accept_search(
            &search,
            SearchResult {
                revision: Revision(7),
                start_cursor: None,
                next: Some("next".into()),
                chains,
            },
        )
        .unwrap();
        assert!((900_000..900_256).contains(&tree.cursor().0));
        tree.action(TreeAction::Reveal(EntryId(900_255)), 4);
        tree.action(
            TreeAction::Move(zdirstat::tui::tree::TreeMotion::NextMatch),
            4,
        );
        let next = tree.pending_search().unwrap().clone();
        let chains = (0..256)
            .map(|branch| {
                let mut chain = vec![root.clone()];
                let mut parent = root.clone();
                for level in 0..31 {
                    let mut entry = directory_template.clone();
                    entry.id = EntryId(1_000_000 + branch * 31 + level);
                    entry.parent = Some(parent.id);
                    entry.path = parent.path.join(format!("search-{branch}-{level}"));
                    parent = entry.clone();
                    chain.push(entry);
                }
                chain
            })
            .collect();
        tree.accept_search(
            &next,
            SearchResult {
                revision: Revision(7),
                start_cursor: Some("next".into()),
                next: None,
                chains,
            },
        )
        .unwrap();
        assert!(
            tree.entry(original).is_none(),
            "search must evict the old cursor"
        );
        tree.action(TreeAction::SetQuery(Default::default()), 4);
        assert!(tree.entry(tree.cursor()).is_some());
        let request = tree
            .pending_requests()
            .into_iter()
            .find(|request| request.directory == directories[original_index as usize].id)
            .expect("expanded parent must reload");
        let entries = (0..256)
            .map(|number| {
                let mut entry = file_template.clone();
                entry.id = EntryId(100_000 + original_index * 256 + number);
                entry.parent = Some(directories[original_index as usize].id);
                entry.path = directories[original_index as usize]
                    .path
                    .join(format!("file-{number:03}"));
                entry
            })
            .collect();
        page(
            &mut tree,
            &request,
            &directories[original_index as usize],
            entries,
            None,
        );
        assert_eq!(tree.cursor(), original);
        assert!(
            tree.visible()
                .iter()
                .any(|row| matches!(row, RemoteRow::Entry { entry, .. } if entry.id == original))
        );
        tree.action(TreeAction::SetExpanded(Expansion::CollapseRecursively), 4);
        assert!(tree.entry(tree.cursor()).is_some());
    }
}
