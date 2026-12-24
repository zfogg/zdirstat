use std::{cell::Cell, future::Future, time::Duration};

use tokio::runtime::{Builder, Runtime};

use super::{Backend, Error, Hit, Page, Query, cancelled, measured_page, query_outcome};
use crate::{
    api::{self, Client, SearchRequest},
    index::Revision,
    operation_metrics::measured_as,
    snapshot::Snapshot,
};

// Match the first-snapshot inactivity allowance: a demand scan can spend
// several seconds in an individual filesystem operation before it reports
// another progress update, especially on a loaded or remote volume.
const FIRST_SCAN_IDLE: Duration = Duration::from_secs(60);

struct FirstScanWait {
    deadline: tokio::time::Instant,
    previous: Option<Vec<api::Progress>>,
}

impl FirstScanWait {
    fn new(now: tokio::time::Instant) -> Self {
        Self {
            deadline: now + FIRST_SCAN_IDLE,
            previous: None,
        }
    }

    fn observe(
        &mut self,
        now: tokio::time::Instant,
        scope: Option<&std::path::Path>,
        progress: Vec<api::Progress>,
    ) {
        let progress = progress
            .into_iter()
            .filter(|progress| {
                scope.is_none_or(|scope| {
                    dunce::simplified(scope).starts_with(dunce::simplified(&progress.root))
                        || dunce::simplified(&progress.root).starts_with(dunce::simplified(scope))
                }) && matches!(
                    progress.phase,
                    api::RefreshPhase::Scanning | api::RefreshPhase::Committing
                )
            })
            .collect::<Vec<_>>();
        if !progress.is_empty() && self.previous.as_ref() != Some(&progress) {
            self.deadline = now + FIRST_SCAN_IDLE;
            self.previous = Some(progress);
        }
    }

    fn expired(&self, now: tokio::time::Instant) -> bool {
        now >= self.deadline
    }
}

/// A dedicated runtime belongs to the foreground CLI or the TUI query worker.
pub struct Managed {
    client: Client,
    runtime: Runtime,
    needs_refresh: Cell<bool>,
}

impl Managed {
    pub fn new(client: Client) -> Result<Self, Error> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| Error::Source(Box::new(error)))?;
        Ok(Self {
            client,
            runtime,
            needs_refresh: Cell::new(true),
        })
    }

    /// Open a managed query without requesting catch-up refreshes.
    pub fn existing(client: Client) -> Result<Self, Error> {
        let backend = Self::new(client)?;
        backend.needs_refresh.set(false);
        Ok(backend)
    }

    fn run<T>(
        &self,
        cancel: &dyn Fn() -> bool,
        request: impl Future<Output = Result<T, api::Error>>,
    ) -> Result<T, Error> {
        cancelled(cancel)?;
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = wait_for_cancel(cancel) => Err(Error::Cancelled),
                result = request => result.map_err(|error| self.map_error(error)),
            }
        })
    }

    fn map_error(&self, error: api::Error) -> Error {
        if error.watermark_changed() {
            return Error::Restart;
        }
        let endpoint = self.client.endpoint();
        let message = match error {
            api::Error::Transport(_) | api::Error::Timeout | api::Error::Protocol(_) => {
                format!(
                    "indexed API {endpoint}: {error}. Start zdirstat server or your installed zdirstat daemon and check the endpoint and TLS settings"
                )
            }
            _ => format!("indexed API {endpoint}: {error}"),
        };
        Error::Source(message.into())
    }
}

impl Backend for Managed {
    fn page(
        &self,
        query: &Query,
        limit: u32,
        cursor: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Page, Error> {
        measured_page("managed", cursor, || {
            let request = SearchRequest {
                query: query.clone(),
                limit,
                cursor: cursor.map(str::to_owned),
                catch_up: cursor.is_none() && self.needs_refresh.get(),
            };
            let result = self.run(cancel, async {
                let mut polling = request.clone();
                let mut waiting = FirstScanWait::new(tokio::time::Instant::now());
                loop {
                    match self.client.search(&polling).await {
                        Err(error @ api::Error::Response { .. })
                            if matches!(&error, api::Error::Response { code, .. } if code == "first_scan") && request.catch_up => {
                            polling.catch_up = false;
                            if let Ok(status) = self.client.status().await {
                                waiting.observe(tokio::time::Instant::now(), query.scope.as_deref(), status.progress);
                            }
                            if waiting.expired(tokio::time::Instant::now()) { break Err(error); }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        result => break result,
                    }
                }
            });
            if result.is_ok() && request.catch_up {
                self.needs_refresh.set(false);
            }
            result
        })
    }

    fn jump(
        &self,
        hit: &Hit,
        revision: Revision,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Snapshot, Error> {
        measured_as(
            "search.jump",
            || {
                let response = self.run(cancel, self.client.snapshot(&hit.root))?;
                if response.watermark != revision {
                    return Err(Error::Changed {
                        expected: revision,
                        actual: response.watermark,
                    });
                }
                let snapshot = response
                    .snapshot
                    .map(api::SnapshotData::into_snapshot)
                    .transpose()
                    .map_err(|error| Error::Source(Box::new(error)))?;
                cancelled(cancel)?;
                hit.check_snapshot(snapshot)
            },
            query_outcome,
        )
    }
}

async fn wait_for_cancel(cancel: &dyn Fn() -> bool) {
    while !cancel() {
        tokio::time::sleep(Duration::from_millis(12)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_initial_scope_waits_for_progress_but_times_out_when_idle() {
        let start = tokio::time::Instant::now();
        let root = std::env::temp_dir().join("zdirstat-query-test");
        let scope = root.join("wanted");
        let progress = api::Progress {
            root: root.clone(),
            phase: api::RefreshPhase::Scanning,
            observed: 1,
            issues: 0,
            message: None,
            loading: None,
        };
        let mut wait = FirstScanWait::new(start);
        assert!(!wait.expired(start + Duration::from_secs(6)));
        wait.observe(
            start + Duration::from_secs(50),
            Some(&scope),
            vec![progress.clone()],
        );
        assert!(!wait.expired(start + Duration::from_secs(61)));
        // Repeated identical progress must not keep a stuck scan alive.
        wait.observe(
            start + Duration::from_secs(100),
            Some(&scope),
            vec![progress],
        );
        assert!(wait.expired(start + Duration::from_secs(110)));
    }
}
