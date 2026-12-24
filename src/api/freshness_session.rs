//! Bounded freshness verification over one pinned index revision.
//!
//! Sessions bound the number and lifetime of pinned reads.

use std::{
    collections::HashMap,
    io,
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    index::{Read, Revision},
    snapshot::{EntryId, EntryKind},
};

const BATCH: u32 = 4096;
const MAX_SESSIONS: usize = 4;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

enum VerifyError {
    Index(crate::index::Error),
    Stale,
    Invalid,
    Overflow,
    Cancelled,
}

impl From<crate::index::Error> for VerifyError {
    fn from(error: crate::index::Error) -> Self {
        Self::Index(error)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Start {
    #[serde(with = "super::codec::path")]
    pub root: PathBuf,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::codec::optional_path"
    )]
    pub scope: Option<PathBuf>,
    pub watermark: Revision,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Started {
    pub session: String,
    pub watermark: Revision,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::codec::optional_path"
    )]
    pub scope: Option<PathBuf>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Step {
    pub session: String,
    pub ordinal: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Close {
    pub session: String,
}

struct ManagedSession {
    verifier: FreshnessSession,
    touched: Instant,
    next_ordinal: u64,
    last: Option<FreshnessProgress>,
}

struct SessionEntry {
    cancelled: AtomicBool,
    state: Mutex<ManagedSession>,
}

type SessionMap = Mutex<HashMap<String, Arc<SessionEntry>>>;

/// Holds a bounded number of short-lived pinned reads. Each session has a
/// reaper so an abandoned client cannot retain a read transaction forever.
#[derive(Clone, Default)]
pub(super) struct FreshnessSessions(Arc<SessionMap>);

impl FreshnessSessions {
    pub fn insert(&self, verifier: FreshnessSession) -> io::Result<String> {
        let mut sessions = self
            .0
            .lock()
            .map_err(|_| io::Error::other("freshness session registry unavailable"))?;
        if sessions.len() >= MAX_SESSIONS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "too many freshness sessions",
            ));
        }
        let id = loop {
            let mut bytes = [0u8; 16];
            super::listener::tls_provider()
                .secure_random
                .fill(&mut bytes)
                .map_err(|_| io::Error::other("cannot generate freshness session token"))?;
            let id = hex::encode(bytes);
            if !sessions.contains_key(&id) {
                break id;
            }
        };
        sessions.insert(
            id.clone(),
            Arc::new(SessionEntry {
                cancelled: AtomicBool::new(false),
                state: Mutex::new(ManagedSession {
                    verifier,
                    touched: Instant::now(),
                    next_ordinal: 0,
                    last: None,
                }),
            }),
        );
        drop(sessions);
        let registry = Arc::downgrade(&self.0);
        let token = id.clone();
        tokio::spawn(async move { reap(registry, token).await });
        Ok(id)
    }

    pub fn step(&self, id: &str, ordinal: u64) -> io::Result<FreshnessProgress> {
        let session = self
            .0
            .lock()
            .map_err(|_| io::Error::other("freshness session registry unavailable"))?
            .get(id)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "freshness session expired"))?;
        let mut state = session
            .state
            .lock()
            .map_err(|_| io::Error::other("freshness session unavailable"))?;
        if session.cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "freshness session closed",
            ));
        }
        if state.touched.elapsed() >= IDLE_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "freshness session expired",
            ));
        }
        state.touched = Instant::now();
        if ordinal.checked_add(1) == Some(state.next_ordinal) {
            return state
                .last
                .clone()
                .ok_or_else(|| io::Error::other("freshness session has no prior result"));
        }
        if ordinal != state.next_ordinal {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unexpected freshness step",
            ));
        }
        let next = ordinal
            .checked_add(1)
            .ok_or_else(|| io::Error::other("freshness step overflow"))?;
        let progress = state.verifier.step(&session.cancelled)?;
        // A slow but active batch is not idle; start the next idle window
        // when its result is ready rather than when the disk read began.
        state.touched = Instant::now();
        state.next_ordinal = next;
        state.last = Some(progress.clone());
        Ok(progress)
    }

    pub fn remove(&self, id: &str) -> io::Result<()> {
        let removed = self
            .0
            .lock()
            .map_err(|_| io::Error::other("freshness session registry unavailable"))?
            .remove(id);
        if let Some(session) = removed {
            session.cancelled.store(true, Ordering::Release);
        }
        Ok(())
    }
}

async fn reap(registry: Weak<SessionMap>, token: String) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let Some(registry) = registry.upgrade() else {
            break;
        };
        let Ok(mut sessions) = registry.lock() else {
            break;
        };
        let Some(session) = sessions.get(&token).cloned() else {
            break;
        };
        let expired = session
            .state
            .try_lock()
            .is_ok_and(|state| state.touched.elapsed() >= IDLE_TIMEOUT);
        if expired {
            session.cancelled.store(true, Ordering::Release);
            sessions.remove(&token);
            break;
        }
    }
}

pub(super) struct FreshnessSession {
    read: Option<Read>,
    watermark: Revision,
    root: PathBuf,
    scope: Option<PathBuf>,
    after: Option<EntryId>,
    after_path: Option<Vec<u8>>,
    checked: u64,
    saw_root: bool,
    finished: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct FreshnessProgress {
    pub watermark: Revision,
    pub checked: u64,
    pub finished: bool,
}

impl FreshnessSession {
    pub fn new(
        read: Read,
        root: PathBuf,
        expected: Revision,
        scope: Option<PathBuf>,
    ) -> io::Result<Self> {
        if read.watermark() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "index revision changed",
            ));
        }
        let entry = read
            .by_path(&root, &root)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "indexed root is missing"))?;
        if entry.entry.parent.is_some()
            || entry.entry.kind != EntryKind::Directory
            || entry.entry.path != root
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid indexed root",
            ));
        }
        let scope = scope
            .map(|scope| {
                crate::query::scope_in_root(&scope, &root).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "freshness scope is outside the indexed root",
                    )
                })
            })
            .transpose()?;
        if let Some(scope) = &scope {
            let entry = read
                .by_path(&root, scope)
                .map_err(io::Error::other)?
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "freshness scope is missing")
                })?;
            if entry.entry.kind != EntryKind::Directory || entry.entry.path != *scope {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "freshness scope is not a directory",
                ));
            }
            let ancestry = read
                .ancestry(&root, entry.entry.id)
                .map_err(io::Error::other)?;
            if ancestry
                .first()
                .is_none_or(|item| item.entry.id != entry.entry.id)
                || ancestry
                    .last()
                    .is_none_or(|item| item.entry.path != root || item.entry.parent.is_some())
                || ancestry.windows(2).any(|pair| {
                    pair[0].entry.parent != Some(pair[1].entry.id)
                        || pair[0].entry.path.parent() != Some(pair[1].entry.path.as_path())
                })
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid freshness scope ancestry",
                ));
            }
            if ancestry.iter().any(|item| item.entry.stale) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "refresh retained stale entries",
                ));
            }
        }
        Ok(Self {
            read: Some(read),
            watermark: expected,
            root,
            scope,
            after: None,
            after_path: None,
            checked: 0,
            saw_root: false,
            finished: false,
        })
    }

    pub fn scope(&self) -> Option<&std::path::Path> {
        self.scope.as_deref()
    }

    pub fn step(&mut self, cancelled: &AtomicBool) -> io::Result<FreshnessProgress> {
        self.step_with_limit(cancelled, BATCH)
    }

    fn step_with_limit(
        &mut self,
        cancelled: &AtomicBool,
        limit: u32,
    ) -> io::Result<FreshnessProgress> {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "freshness session closed",
            ));
        }
        if self.finished {
            return Ok(self.progress());
        }
        let mut after = self.after;
        let mut after_path = self.after_path.clone();
        let mut checked = self.checked;
        let mut saw_root = self.saw_root || self.scope.is_some();
        let mut visited = 0u32;
        let read = self
            .read
            .as_ref()
            .expect("unfinished verification has a pinned read");
        let mut visit = |indexed: crate::index::IndexedEntry| {
            if cancelled.load(Ordering::Acquire) {
                return Err(VerifyError::Cancelled);
            }
            let entry = &indexed.entry;
            if entry.stale {
                return Err(VerifyError::Stale);
            }
            if !entry
                .path
                .starts_with(self.scope.as_ref().unwrap_or(&self.root))
            {
                return Err(VerifyError::Invalid);
            }
            if self.scope.is_some() {
                let key = crate::index::NativePath::new(&entry.path).0;
                if after_path
                    .as_ref()
                    .is_some_and(|previous| key.as_slice() < previous.as_slice())
                {
                    return Err(VerifyError::Invalid);
                }
                let mut next = key;
                next.push(0);
                after_path = Some(next);
            } else {
                if after.is_some_and(|id| entry.id <= id) {
                    return Err(VerifyError::Invalid);
                }
                after = Some(entry.id);
            }
            checked = checked.checked_add(1).ok_or(VerifyError::Overflow)?;
            visited += 1;
            if entry.parent.is_none() && entry.path == self.root {
                saw_root = true;
            }
            Ok(if visited >= limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        };
        let result = if let Some(scope) = &self.scope {
            read.visit_query_entries(
                &self.root,
                Some(scope),
                self.after_path.as_deref(),
                &mut visit,
            )
            .and_then(|found| {
                if found {
                    Ok(())
                } else {
                    Err(VerifyError::Invalid)
                }
            })
        } else {
            read.visit_entries_after(&self.root, self.after, limit, &mut visit)
        };
        result.map_err(|error| match error {
            VerifyError::Index(error) => io::Error::other(error),
            VerifyError::Stale => {
                io::Error::new(io::ErrorKind::InvalidData, "refresh retained stale entries")
            }
            VerifyError::Invalid => {
                io::Error::new(io::ErrorKind::InvalidData, "invalid refreshed index entry")
            }
            VerifyError::Overflow => io::Error::other("too many index entries"),
            VerifyError::Cancelled => {
                io::Error::new(io::ErrorKind::Interrupted, "freshness session closed")
            }
        })?;
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "freshness session closed",
            ));
        }
        if visited < limit {
            if !saw_root {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "refreshed index has no root",
                ));
            }
            self.finished = true;
            self.read = None;
        }
        self.after = after;
        self.after_path = after_path;
        self.checked = checked;
        self.saw_root = saw_root;
        Ok(self.progress())
    }

    fn progress(&self) -> FreshnessProgress {
        FreshnessProgress {
            watermark: self.watermark,
            checked: self.checked,
            finished: self.finished,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::ControlFlow;

    #[tokio::test]
    async fn pinned_session_retries_last_step_and_releases_on_close() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"test").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let revision = index.commit_revision(&[scan]).unwrap().unwrap();
        let mut verifier =
            FreshnessSession::new(index.read().unwrap(), root.clone(), revision, None).unwrap();
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            verifier.step(&cancelled).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        let sessions = FreshnessSessions::default();
        let id = sessions.insert(verifier).unwrap();
        // A later commit cannot change the session's pinned observation.
        let root_revision = index.read().unwrap().root_revision(&root).unwrap();
        let update = crate::index::Update::changes(
            root.clone(),
            root_revision,
            vec![crate::index::Change::MarkStale {
                path: root.join("file"),
                at: std::time::SystemTime::now(),
            }],
        );
        assert!(index.commit_revision(&[update]).unwrap().unwrap() > revision);
        let first = sessions.step(&id, 0).unwrap();
        assert!(first.finished);
        assert_eq!(first.watermark, revision);
        assert_eq!(first.checked, 2);
        let retry = sessions.step(&id, 0).unwrap();
        assert_eq!(retry.checked, first.checked);
        assert!(sessions.step(&id, 2).is_err());
        sessions.remove(&id).unwrap();
        assert_eq!(
            sessions.step(&id, 1).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn rejected_stale_batch_does_not_advance_the_verifier() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"test").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap().unwrap();
        let root_revision = index.read().unwrap().root_revision(&root).unwrap();
        let update = crate::index::Update::changes(
            root.clone(),
            root_revision,
            vec![crate::index::Change::MarkStale {
                path: root.join("file"),
                at: std::time::SystemTime::now(),
            }],
        );
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        let mut verifier =
            FreshnessSession::new(index.read().unwrap(), root, revision, None).unwrap();
        let cancelled = AtomicBool::new(false);
        for _ in 0..2 {
            assert_eq!(
                verifier.step(&cancelled).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(verifier.checked, 0);
            assert!(verifier.after.is_none());
        }
    }

    #[test]
    fn scoped_verification_pages_only_the_selected_subtree() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let selected = root.join("selected");
        std::fs::create_dir_all(&selected).unwrap();
        for name in ["a", "b", "c", "d"] {
            std::fs::write(selected.join(name), b"test").unwrap();
        }
        std::fs::write(root.join("sibling"), b"test").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let selected = root.join("selected");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap().unwrap();
        let update = crate::index::Update::changes(
            root.clone(),
            index.read().unwrap().root_revision(&root).unwrap(),
            vec![crate::index::Change::MarkStale {
                path: root.join("sibling"),
                at: std::time::SystemTime::now(),
            }],
        );
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        let mut verifier = FreshnessSession::new(
            index.read().unwrap(),
            root.clone(),
            revision,
            Some(selected.clone()),
        )
        .unwrap();
        let cancelled = AtomicBool::new(false);
        assert_eq!(verifier.step_with_limit(&cancelled, 2).unwrap().checked, 2);
        assert_eq!(verifier.step_with_limit(&cancelled, 2).unwrap().checked, 4);
        let last = verifier.step_with_limit(&cancelled, 2).unwrap();
        assert_eq!(last.checked, 5);
        assert!(last.finished);

        let update = crate::index::Update::changes(
            root.clone(),
            index.read().unwrap().root_revision(&root).unwrap(),
            vec![crate::index::Change::MarkStale {
                path: selected.join("c"),
                at: std::time::SystemTime::now(),
            }],
        );
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        let mut verifier = FreshnessSession::new(
            index.read().unwrap(),
            root.clone(),
            revision,
            Some(selected.clone()),
        )
        .unwrap();
        assert_eq!(verifier.step_with_limit(&cancelled, 2).unwrap().checked, 2);
        let cursor = verifier.after_path.clone();
        for _ in 0..2 {
            assert_eq!(
                verifier.step_with_limit(&cancelled, 2).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(verifier.checked, 2);
            assert_eq!(verifier.after_path, cursor);
        }

        let update = crate::index::Update::changes(
            root.clone(),
            index.read().unwrap().root_revision(&root).unwrap(),
            vec![crate::index::Change::MarkStale {
                path: selected.clone(),
                at: std::time::SystemTime::now(),
            }],
        );
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        assert!(
            FreshnessSession::new(index.read().unwrap(), root, revision, Some(selected)).is_err()
        );
    }
}
