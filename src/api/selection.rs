use super::server::Failure;
use crate::{
    index::{
        Revision,
        selection::{SelectionMark, SelectionStage},
    },
    snapshot::{EntryId, ObjectId},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SESSION_TTL: Duration = Duration::from_secs(1800);
const MAX_SESSIONS: usize = 64;
struct Session {
    touched: Instant,
    stage: Arc<Mutex<SelectionStage>>,
}
#[derive(Default)]
pub(super) struct Sessions(Mutex<HashMap<String, Session>>);
impl Sessions {
    pub fn insert(&self, stage: SelectionStage) -> Result<String, Failure> {
        let mut sessions = self.0.lock().map_err(|_| Failure::Internal)?;
        sessions.retain(|_, session| {
            session.touched.elapsed() < SESSION_TTL || Arc::strong_count(&session.stage) > 1
        });
        if sessions.len() >= MAX_SESSIONS {
            return Err(Failure::SessionLimit);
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
                touched: Instant::now(),
                stage: Arc::new(Mutex::new(stage)),
            },
        );
        Ok(id)
    }
    pub fn get(&self, id: &str) -> Result<Arc<Mutex<SelectionStage>>, Failure> {
        let mut sessions = self.0.lock().map_err(|_| Failure::Internal)?;
        let session = sessions.get_mut(id).ok_or(Failure::MissingSession)?;
        if session.touched.elapsed() >= SESSION_TTL && Arc::strong_count(&session.stage) == 1 {
            sessions.remove(id);
            return Err(Failure::MissingSession);
        }
        session.touched = Instant::now();
        Ok(Arc::clone(&session.stage))
    }
    pub fn remove(&self, id: &str) -> Result<(), Failure> {
        self.0
            .lock()
            .map_err(|_| Failure::Internal)?
            .remove(id)
            .ok_or(Failure::MissingSession)?;
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionStart {
    #[serde(with = "super::codec::path")]
    pub root: PathBuf,
    pub root_identity: Option<ObjectId>,
    pub watermark: Revision,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionSession {
    pub session: String,
    /// Service instance that owns this session, when supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionAppend {
    pub session: String,
    pub offset: u64,
    pub marks: Vec<SelectionMark>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionOffset {
    pub next: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionPageRequest {
    pub session: String,
    pub offset: u64,
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionInventoryRequest {
    pub session: String,
    pub after: Option<EntryId>,
    pub limit: u32,
}

/// Supplemental measurements; the accompanying inventory remains frozen.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionMeasurement {
    pub id: EntryId,
    pub allocated: crate::snapshot::Bytes,
    pub links: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionMeasuredInventory {
    pub page: crate::index::selection::InventoryPage,
    pub measurements: Vec<SelectionMeasurement>,
}
