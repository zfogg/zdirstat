use std::path::Path;

use zdirstat::{
    index::Revision,
    snapshot::{ByteMetric, Entry},
    tui::{
        panels::{MarkTarget, PaneIntent},
        tree::{
            TreeAction, TreeSort,
            remote::{DirectoryFetch, DirectoryResult, FetchError, RemoteRow, RemoteTree},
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
            children: entries,
            next,
        },
    )
    .unwrap();
}

#[test]
fn incomplete_siblings_are_labeled_until_every_page_is_validated() {
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let children: Vec<_> = snapshot
        .entries()
        .filter(|entry| entry.parent == Some(root.id))
        .cloned()
        .collect();
    assert!(children.len() >= 2);
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let request = tree.pending_requests().pop().unwrap();
    assert!(matches!(tree.visible()[1], RemoteRow::Loading { .. }));
    page(
        &mut tree,
        &request,
        &root,
        vec![children[0].clone()],
        Some(children[0].id),
    );
    assert!(matches!(tree.visible()[1], RemoteRow::Loading { .. }));
    let request = tree.pending_requests().pop().unwrap();
    assert_eq!(request.after, Some(children[0].id));
    page(&mut tree, &request, &root, children[1..].to_vec(), None);
    assert!(
        tree.visible()
            .iter()
            .all(|row| matches!(row, RemoteRow::Entry { .. }))
    );
    tree.action(TreeAction::SetSort(TreeSort::Name), 4);
    let paths: Vec<_> = tree
        .visible()
        .into_iter()
        .skip(1)
        .map(|row| match row {
            RemoteRow::Entry { entry, .. } => entry.path.clone(),
            RemoteRow::Loading { .. } => unreachable!(),
        })
        .collect();
    assert!(paths.windows(2).all(|pair| pair[0] < pair[1]));
    tree.action(TreeAction::Reveal(children[0].id), 4);
    assert_eq!(
        tree.action(TreeAction::ToggleMark, 4),
        Some(PaneIntent::ToggleMark(MarkTarget::Entry(children[0].id)))
    );
}

#[test]
fn stale_and_invalid_pages_cannot_contaminate_a_new_revision() {
    let snapshot = fixture::snapshot(Path::new("root"));
    let root = snapshot.root().clone();
    let mut tree = RemoteTree::new(root.clone(), Revision(7), ByteMetric::Allocated);
    let old = tree.pending_requests().pop().unwrap();
    tree.reset_revision(root.clone(), Revision(8)).unwrap();
    assert_eq!(
        tree.accept_page(
            &old,
            DirectoryResult {
                revision: Revision(7),
                directory: root.clone(),
                children: vec![],
                next: None
            }
        ),
        Err(FetchError::Stale)
    );
    let request = tree.pending_requests().pop().unwrap();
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
                next: None
            }
        ),
        Err(FetchError::InvalidPage)
    );
    assert!(matches!(tree.visible()[1], RemoteRow::Loading { .. }));
    tree.fail_request(&request);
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
        tree.accept_search(&search, vec![vec![root.clone(), leaf.clone()]]),
        Err(FetchError::InvalidPage)
    );
    tree.accept_search(
        &search,
        vec![vec![root.clone(), directory.clone(), leaf.clone()]],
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
    assert_eq!(tree.accept_search(&search, vec![]), Err(FetchError::Stale));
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
