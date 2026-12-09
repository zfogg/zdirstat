use std::sync::{Arc, Barrier};
use zdirstat::tui::paged_interest::InterestFence;

#[test]
fn changing_interest_while_worker_stages_invalidates_its_result() {
    let fence = InterestFence::default();
    let gate = Arc::new(Barrier::new(2));
    let worker_fence = fence.clone();
    let worker_gate = Arc::clone(&gate);
    let worker = std::thread::spawn(move || {
        let token = worker_fence.token();
        worker_gate.wait();
        worker_gate.wait();
        (token, worker_fence.current(token))
    });
    gate.wait();
    let next = fence.advance().unwrap();
    gate.wait();
    let (old, valid) = worker.join().unwrap();
    assert!(!valid);
    assert!(!fence.current(old));
    assert!(fence.current(next));
}

#[test]
fn terminal_approval_rejects_stale_interest_and_unresolved_marks() {
    use std::path::PathBuf;
    use zdirstat::{
        index::Revision,
        tui::paged_interest::{InterestSnapshot, StagedRevision},
    };
    let fence = InterestFence::default();
    let mut visible = InterestSnapshot {
        source: PathBuf::from("root-a"),
        displayed: Revision(4),
        token: fence.token(),
        entries: vec![],
        unresolved_marks: 0,
    };
    let staged = StagedRevision {
        source: visible.source.clone(),
        displayed: visible.displayed,
        revision: Revision(5),
        token: visible.token,
    };
    assert!(staged.matches(&visible, &fence));
    visible.unresolved_marks = 1;
    assert!(!staged.matches(&visible, &fence));
    visible.unresolved_marks = 0;
    visible.token = fence.advance().unwrap();
    assert!(!staged.matches(&visible, &fence));
    let updated = StagedRevision {
        token: visible.token,
        ..staged
    };
    assert!(updated.matches(&visible, &fence));
    visible.source = PathBuf::from("root-b");
    assert!(!updated.matches(&visible, &fence));
    visible.source = PathBuf::from("root-a");
    visible.displayed = Revision(5);
    assert!(!updated.matches(&visible, &fence));
}
