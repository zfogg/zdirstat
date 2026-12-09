use super::{TypeKey, server::Failure};
use crate::{
    index::{
        Revision,
        type_stage::{TypeLookupRow, TypeRankSpec, TypeStage},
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
    stage: Arc<Mutex<TypeStage>>,
}
#[derive(Default)]
pub(super) struct Sessions(Mutex<HashMap<String, Session>>);
impl Sessions {
    pub fn insert(&self, stage: TypeStage, watermark: Revision) -> Result<String, Failure> {
        let mut sessions = self.0.lock().map_err(|_| Failure::Internal)?;
        sessions.retain(|_, s| s.touched.elapsed() < TTL || Arc::strong_count(&s.stage) > 1);
        if sessions.len() >= MAX_SESSIONS {
            return Err(Failure::TypeSessionLimit);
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
            },
        );
        Ok(id)
    }
    pub fn get(&self, id: &str) -> Result<Arc<Mutex<TypeStage>>, Failure> {
        let mut sessions = self.0.lock().map_err(|_| Failure::Internal)?;
        let session = sessions.get_mut(id).ok_or(Failure::MissingTypeSession)?;
        if session.touched.elapsed() >= TTL && Arc::strong_count(&session.stage) == 1 {
            sessions.remove(id);
            return Err(Failure::MissingTypeSession);
        }
        session.touched = Instant::now();
        Ok(Arc::clone(&session.stage))
    }
    pub fn remove(&self, id: &str) -> Result<Revision, Failure> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Failure::Internal)?
            .remove(id)
            .ok_or(Failure::MissingTypeSession)?
            .watermark)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeSessionStart {
    #[serde(with = "super::codec::path")]
    pub root: PathBuf,
    pub browse_id: EntryId,
    pub watermark: Revision,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeSession {
    pub session: String,
    pub watermark: Revision,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeSessionRef {
    pub session: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeBuildRequest {
    pub session: String,
    pub after: Option<EntryId>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeRankStart {
    pub session: String,
    pub spec: TypeRankSpec,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeRankToken {
    pub watermark: Revision,
    pub token: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeRankRequest {
    pub session: String,
    pub token: u64,
    pub offset: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeLookupRequest {
    pub session: String,
    pub keys: Vec<TypeKey>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeLookup {
    pub watermark: Revision,
    pub rows: Vec<TypeLookupRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeClosed {
    pub watermark: Revision,
    pub closed: bool,
}
