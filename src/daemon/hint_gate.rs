//! Bounded initial-scan hint selection, independent of the runtime and index.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Instant,
};

pub(crate) fn ready(
    path: &Path,
    now: Instant,
    gate: Option<Instant>,
    backoff: &BTreeMap<PathBuf, Instant>,
) -> bool {
    gate.is_none_or(|gate| gate <= now)
        && !backoff
            .iter()
            .any(|(failed, until)| path.starts_with(failed) && *until > now)
}

pub(crate) fn ready_paths(
    hints: &BTreeMap<PathBuf, u64>,
    now: Instant,
    gate: Option<Instant>,
    backoff: &BTreeMap<PathBuf, Instant>,
) -> Vec<PathBuf> {
    hints
        .keys()
        .filter(|path| ready(path, now, gate, backoff))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn failing_branch_does_not_block_an_unrelated_hint() {
        let now = Instant::now();
        let failed = PathBuf::from("root/failed");
        let failed_child = failed.join("file");
        let healthy = PathBuf::from("root/healthy/file");
        let hints = BTreeMap::from([(failed_child.clone(), 1), (healthy.clone(), 2)]);
        let backoff = BTreeMap::from([(failed, now + Duration::from_secs(30))]);
        assert_eq!(ready_paths(&hints, now, None, &backoff), vec![healthy]);
        assert_eq!(
            ready_paths(&hints, now + Duration::from_secs(30), None, &backoff).len(),
            2
        );
        assert!(hints.contains_key(&failed_child));
    }

    #[test]
    fn input_gate_delays_all_hints_until_its_deadline() {
        let now = Instant::now();
        let path = PathBuf::from("root/file");
        let hints = BTreeMap::from([(path.clone(), 1)]);
        let deadline = now + Duration::from_millis(500);
        let gate = Some(deadline);
        assert!(ready_paths(&hints, now, gate, &BTreeMap::new()).is_empty());
        assert_eq!(
            ready_paths(&hints, deadline, gate, &BTreeMap::new()),
            vec![path]
        );
    }

    #[test]
    fn backoff_uses_path_components_not_string_prefixes() {
        let now = Instant::now();
        let backoff = BTreeMap::from([(PathBuf::from("root/a"), now + Duration::from_secs(1))]);
        assert!(!ready(Path::new("root/a/file"), now, None, &backoff));
        assert!(ready(Path::new("root/another/file"), now, None, &backoff));
    }
}
