use std::{ops::ControlFlow, path::Path, sync::Mutex};
use zdirstat::{
    index::{Index, source::LocalIndexSource},
    loading::{LoadingReporter, SnapshotSource},
};

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Total(u64),
    Advanced(u64),
    Finished,
}

#[derive(Default)]
struct Recorder(Mutex<Vec<Event>>);

impl LoadingReporter for Recorder {
    fn set_total(&self, total: u64) {
        self.0.lock().unwrap().push(Event::Total(total));
    }

    fn advance(&self, count: u64) {
        self.0.lock().unwrap().push(Event::Advanced(count));
    }

    fn finish(&self) {
        self.0.lock().unwrap().push(Event::Finished);
    }
}

fn load(database: &Path, root: &Path) -> Vec<Event> {
    let reporter = Recorder::default();
    let mut source = LocalIndexSource {
        database: database.to_owned(),
        requested: root.to_owned(),
    };
    source
        .load(&reporter, &mut |_| ControlFlow::Continue(()))
        .unwrap();
    reporter.0.into_inner().unwrap()
}

#[test]
fn direct_index_reports_scoped_file_totals_including_hard_link_paths() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let nested = root.join("nested");
    let empty = root.join("empty");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir(&empty).unwrap();
    std::fs::write(root.join("one"), b"one").unwrap();
    std::fs::hard_link(root.join("one"), nested.join("alias")).unwrap();
    std::fs::write(nested.join("two"), b"two").unwrap();
    let root = root.canonicalize().unwrap();
    let nested = root.join("nested");
    let empty = root.join("empty");
    let database = temp.path().join("index.sqlite3");
    let index = Index::open(&database).unwrap();
    let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    index.commit_revision(&[update]).unwrap();
    assert_eq!(
        load(&database, &root),
        vec![
            Event::Total(3),
            Event::Advanced(1),
            Event::Advanced(1),
            Event::Advanced(1),
            Event::Finished
        ]
    );
    assert_eq!(
        load(&database, &nested),
        vec![
            Event::Total(2),
            Event::Advanced(1),
            Event::Advanced(1),
            Event::Finished
        ]
    );
    assert_eq!(
        load(&database, &empty),
        vec![Event::Total(0), Event::Finished]
    );
}

#[test]
fn direct_index_total_and_entries_share_the_same_read_revision() {
    struct ChangingReporter {
        index: Index,
        root: std::path::PathBuf,
        events: Mutex<Vec<Event>>,
    }

    impl LoadingReporter for ChangingReporter {
        fn set_total(&self, total: u64) {
            self.events.lock().unwrap().push(Event::Total(total));
            std::fs::write(self.root.join("later"), b"later").unwrap();
            let update = self
                .index
                .scan(&self.root, |_| ControlFlow::Continue(()))
                .unwrap();
            self.index.commit_revision(&[update]).unwrap();
        }
        fn advance(&self, count: u64) {
            self.events.lock().unwrap().push(Event::Advanced(count));
        }
        fn finish(&self) {
            self.events.lock().unwrap().push(Event::Finished);
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("first"), b"first").unwrap();
    let root = root.canonicalize().unwrap();
    let database = temp.path().join("index.sqlite3");
    let index = Index::open(&database).unwrap();
    let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
    index.commit_revision(&[update]).unwrap();
    let reporter = ChangingReporter {
        index: index.clone(),
        root: root.clone(),
        events: Mutex::new(Vec::new()),
    };
    let mut source = LocalIndexSource {
        database,
        requested: root.clone(),
    };
    let snapshot = source
        .load(&reporter, &mut |_| ControlFlow::Continue(()))
        .unwrap();
    assert_eq!(
        reporter.events.into_inner().unwrap(),
        vec![Event::Total(1), Event::Advanced(1), Event::Finished]
    );
    assert_eq!(snapshot.root().descendants.files, 1);
    assert_eq!(
        index
            .read()
            .unwrap()
            .by_path(&root, &root)
            .unwrap()
            .unwrap()
            .entry
            .descendants
            .files,
        2
    );
}
