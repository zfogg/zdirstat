use super::server::Failure;
use crate::{
    candidates::Rules,
    index::{
        Revision,
        candidate_stage::{
            CandidateLookupRow, CandidateRankSpec, CandidateSearchSpec, CandidateStage,
        },
    },
    snapshot::EntryId,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
const TTL: Duration = Duration::from_secs(1800);
const MAX_SESSIONS: usize = 64;
struct Session {
    watermark: Revision,
    touched: Instant,
    stage: Arc<Mutex<CandidateStage>>,
    _active: crate::operation_metrics::Active<'static>,
}
#[derive(Default)]
pub(super) struct Sessions(Mutex<HashMap<String, Session>>);
impl Sessions {
    pub fn insert(&self, stage: CandidateStage, watermark: Revision) -> Result<String, Failure> {
        let mut sessions = self.0.lock().map_err(|_| Failure::Internal)?;
        let before = sessions.len();
        sessions.retain(|_, s| s.touched.elapsed() < TTL || Arc::strong_count(&s.stage) > 1);
        let expired = before - sessions.len();
        if expired > 0 {
            crate::candidates::metrics::session_event("expired", expired as u64);
        }
        if sessions.len() >= MAX_SESSIONS {
            crate::candidates::metrics::session_event("capacity", 1);
            return Err(Failure::CandidateSessionLimit);
        }
        let id = loop {
            let mut bytes = [0u8; 16];
            super::listener::tls_provider()
                .secure_random
                .fill(&mut bytes)
                .map_err(|_| Failure::Internal)?;
            let id = hex::encode(bytes);
            if !sessions.contains_key(&id) {
                break id;
            }
        };
        sessions.insert(
            id.clone(),
            Session {
                watermark,
                touched: Instant::now(),
                stage: Arc::new(Mutex::new(stage)),
                _active: crate::candidates::metrics::session(),
            },
        );
        crate::candidates::metrics::session_event("opened", 1);
        Ok(id)
    }
    pub fn get(&self, id: &str) -> Result<Arc<Mutex<CandidateStage>>, Failure> {
        let mut sessions = self.0.lock().map_err(|_| Failure::Internal)?;
        let Some(session) = sessions.get_mut(id) else {
            crate::candidates::metrics::session_event("missing", 1);
            return Err(Failure::MissingCandidateSession);
        };
        if session.touched.elapsed() >= TTL && Arc::strong_count(&session.stage) == 1 {
            sessions.remove(id);
            crate::candidates::metrics::session_event("expired", 1);
            return Err(Failure::MissingCandidateSession);
        }
        session.touched = Instant::now();
        Ok(Arc::clone(&session.stage))
    }
    pub fn remove(&self, id: &str) -> Result<Revision, Failure> {
        let Some(session) = self.0.lock().map_err(|_| Failure::Internal)?.remove(id) else {
            crate::candidates::metrics::session_event("missing", 1);
            return Err(Failure::MissingCandidateSession);
        };
        crate::candidates::metrics::session_event("closed", 1);
        Ok(session.watermark)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidatePath {
    #[serde(with = "super::codec::path")]
    pub path: PathBuf,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateRules {
    pub large_bytes: u64,
    pub temporary_age_secs: u64,
    pub exclusions: Vec<CandidatePath>,
}
impl Default for CandidateRules {
    fn default() -> Self {
        let rules = Rules::default();
        Self {
            large_bytes: rules.large_bytes,
            temporary_age_secs: rules.temporary_age.as_secs(),
            exclusions: Vec::new(),
        }
    }
}
impl From<CandidateRules> for Rules {
    fn from(value: CandidateRules) -> Self {
        Self {
            large_bytes: value.large_bytes,
            temporary_age: Duration::from_secs(value.temporary_age_secs),
            exclusions: value.exclusions.into_iter().map(|path| path.path).collect(),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSessionStart {
    #[serde(with = "super::codec::path")]
    pub root: PathBuf,
    pub watermark: Revision,
    #[serde(default)]
    pub rules: CandidateRules,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSession {
    pub session: String,
    pub watermark: Revision,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSessionRef {
    pub session: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateBuildRequest {
    pub session: String,
    pub step: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateRankStart {
    pub session: String,
    pub spec: CandidateRankSpec,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateRankToken {
    pub watermark: Revision,
    pub token: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateRankRequest {
    pub session: String,
    pub token: u64,
    pub offset: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateLookupRequest {
    pub session: String,
    #[serde(default, with = "super::codec::optional_path")]
    pub scope: Option<PathBuf>,
    pub entries: Vec<EntryId>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateLookup {
    pub watermark: Revision,
    pub rows: Vec<CandidateLookupRow>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateClosed {
    pub watermark: Revision,
    pub closed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSearchStart {
    pub session: String,
    pub spec: CandidateSearchSpec,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSearchToken {
    pub watermark: Revision,
    pub token: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSearchRequest {
    pub session: String,
    pub token: u64,
    pub offset: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateEstimateStart {
    pub session: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateEstimateToken {
    pub watermark: Revision,
    pub token: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateEstimateAppend {
    pub session: String,
    pub token: u64,
    pub offset: u64,
    pub entries: Vec<EntryId>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateEstimateOffset {
    pub watermark: Revision,
    pub next: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateEstimateRequest {
    pub session: String,
    pub token: u64,
    pub step: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{candidates::Rules, index::Index};
    use std::{fs, ops::ControlFlow};

    #[test]
    fn inactive_candidate_sessions_expire_and_delete_their_stage() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let stage = CandidateStage::new(temp.path(), &read, root, Rules::default(), &|| false)
            .unwrap()
            .unwrap();
        let sessions = Sessions::default();
        let id = sessions.insert(stage, read.watermark()).unwrap();
        sessions.0.lock().unwrap().get_mut(&id).unwrap().touched =
            Instant::now() - TTL - Duration::from_secs(1);
        assert!(matches!(
            sessions.get(&id),
            Err(Failure::MissingCandidateSession)
        ));
        assert!(!sessions.0.lock().unwrap().contains_key(&id));
        assert!(!fs::read_dir(temp.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("zdirstat-candidate")
        }));
    }
}
