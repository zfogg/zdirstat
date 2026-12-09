use std::path::PathBuf;
use zdirstat::{
    index::Revision,
    tui::paged_epoch::{EpochError, PagedEpoch},
};

#[test]
fn reconnect_navigation_and_ack_failure_keep_applied_and_sticky_state() {
    let root = PathBuf::from("source");
    let mut state = PagedEpoch::new(root.clone(), Revision(4));
    state.applied(Revision(5), true).unwrap();
    // Transport ACK failed: no local state is discarded on reconnect.
    assert_eq!(state.replay_from(), Revision(5));
    assert!(!state.may_publish(&root, Revision(5)));
    state.applied(Revision(6), false).unwrap();
    assert!(!state.acknowledge_transitions(Revision(5)));
    assert!(!state.may_publish(&root, Revision(7)));
    assert!(state.acknowledge_transitions(Revision(6)));
    assert!(state.may_publish(&root, Revision(6)));
    assert!(!state.may_publish(&root, Revision(5)));
    assert_eq!(state.applied(Revision(8), false), Err(EpochError::Gap));
    assert_eq!(state.replay_from(), Revision(6));
}

#[test]
fn replay_gap_and_source_switch_require_exact_invalidation_ack() {
    let old = PathBuf::from("old");
    let new = PathBuf::from("new");
    let mut state = PagedEpoch::new(old.clone(), Revision(2));
    state.applied(Revision(3), true).unwrap();
    let stale = state.require_resnapshot(old.clone()).unwrap();
    let current = state.require_resnapshot(new.clone()).unwrap();
    assert!(!state.acknowledge_invalidation(stale));
    assert!(!state.acknowledge_transitions(Revision(3)));
    assert!(!state.may_publish(&old, Revision(3)));
    assert_eq!(
        state.install_resnapshot(current, new.clone(), Revision(20)),
        Err(EpochError::StaleBarrier)
    );
    assert!(state.acknowledge_invalidation(current));
    assert_eq!(
        state.install_resnapshot(current, old, Revision(20)),
        Err(EpochError::StaleBarrier)
    );
    state
        .install_resnapshot(current, new.clone(), Revision(20))
        .unwrap();
    assert!(state.may_publish(&new, Revision(20)));
    assert_eq!(state.transitions(), None);
}
