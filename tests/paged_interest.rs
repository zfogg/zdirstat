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
