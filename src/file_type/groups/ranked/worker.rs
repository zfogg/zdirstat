use std::{
    future::Future,
    io,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};

use tokio::sync::watch;

use crate::cleanup::IndexedMarks;

use super::{
    CapturedIndexedMarks, Client, Entry, IndexedCaptureRequest, RankedTypeMarks, RankedTypeSession,
    RankedTypeWindow, RemoteTypeError, Revision, TypeKey, TypeRankSpec, TypeScope,
    TypeSessionLease, api::TypeMember, build, capture::capture,
};

/// The complete identity and query for one ranked window.
pub struct RankedTypeRequest {
    pub source: Entry,
    pub browse: Entry,
    pub watermark: Revision,
    pub spec: TypeRankSpec,
}

pub struct ResolvedRankedReview {
    pub scope: TypeScope,
    pub members: Vec<TypeMember>,
}

pub struct ResolvedIndexedRankedReview {
    pub scope: TypeScope,
    pub marks: IndexedMarks,
}

pub struct RankedTypeEvent {
    pub generation: u64,
    pub outcome: RankedTypeOutcome,
}

pub enum RankedTypeOutcome {
    Window(Result<RankedTypeWindow, RemoteTypeError>),
    Review(Result<ResolvedRankedReview, RemoteTypeError>),
    IndexedReview(Result<ResolvedIndexedRankedReview, RemoteTypeError>),
    IndexedCapture(Result<Box<CapturedIndexedMarks>, RemoteTypeError>),
    Closed(Result<(), RemoteTypeError>),
}

#[derive(Clone)]
enum Work {
    Window(Arc<RankedTypeRequest>, Option<TypeKey>),
    Review(Arc<RankedTypeMarks>),
    IndexedReview(Arc<IndexedReviewRequest>),
    IndexedCapture(Arc<Mutex<Option<IndexedCaptureRequest>>>),
    Close,
}

struct IndexedReviewRequest {
    marks: RankedTypeMarks,
    // The watch channel can clone the command, but only the worker can
    // take the private union. The resolve future owns it after that point.
    union: Mutex<Option<IndexedMarks>>,
}

#[derive(Clone)]
enum Command {
    Idle,
    Job(u64, Work),
    Stop,
}

type ResultSlot = Arc<Mutex<Option<RankedTypeEvent>>>;

/// One runtime and server stage for the host's ranked Types pane. A new
/// request replaces pending work. The host still validates scope on install.
pub struct RankedTypeWorker {
    commands: watch::Sender<Command>,
    result: ResultSlot,
    generation: u64,
    join: Option<JoinHandle<()>>,
}

#[cfg(test)]
struct TestWorkerCount(Arc<std::sync::atomic::AtomicUsize>);
#[cfg(test)]
impl Drop for TestWorkerCount {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl RankedTypeWorker {
    pub fn start(client: Client) -> io::Result<Self> {
        Self::start_inner(
            client,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub fn start_tracked(
        client: Client,
        running: Arc<std::sync::atomic::AtomicUsize>,
    ) -> io::Result<Self> {
        running.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self::start_inner(client, Some(TestWorkerCount(running)))
    }

    fn start_inner(
        client: Client,
        #[cfg(test)] running: Option<TestWorkerCount>,
    ) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (commands, updates) = watch::channel(Command::Idle);
        let result = ResultSlot::default();
        let output = result.clone();
        let join = thread::Builder::new()
            .name("zdirstat-ranked-types".into())
            .spawn(move || {
                #[cfg(test)]
                let _running = running;
                runtime.block_on(run(client, updates, output))
            })?;
        Ok(Self {
            commands,
            result,
            generation: 0,
            join: Some(join),
        })
    }

    pub fn request_window(&mut self, request: RankedTypeRequest) -> u64 {
        self.submit(Work::Window(Arc::new(request), None))
    }

    /// Refresh a first-page query around the previous selection, or fall
    /// back to the first window when the selection is no longer eligible.
    pub fn request_window_preserving_focus(
        &mut self,
        request: RankedTypeRequest,
        preferred: TypeKey,
    ) -> u64 {
        self.submit(Work::Window(Arc::new(request), Some(preferred)))
    }

    /// Resolve the frozen marks through exact lookup and all member pages.
    pub fn request_review(&mut self, marks: RankedTypeMarks) -> u64 {
        self.submit(Work::Review(Arc::new(marks)))
    }

    /// Stage exact type members into an existing private union, which may
    /// already hold pinned path marks. Superseding the request drops the union.
    pub fn request_indexed_review(&mut self, marks: RankedTypeMarks, union: IndexedMarks) -> u64 {
        self.submit(Work::IndexedReview(Arc::new(IndexedReviewRequest {
            marks,
            union: Mutex::new(Some(union)),
        })))
    }

    pub fn request_indexed_capture(&mut self, request: IndexedCaptureRequest) -> u64 {
        self.submit(Work::IndexedCapture(Arc::new(Mutex::new(Some(request)))))
    }

    /// Cancel only this capture, leaving the current Types session available.
    pub fn cancel_indexed_capture(&mut self, generation: u64) -> bool {
        let command = self.commands.borrow();
        let current = matches!(&*command, Command::Job(active, Work::IndexedCapture(_)) if *active == generation);
        drop(command);
        if current {
            self.generation = self.generation.wrapping_add(1);
            self.commands.send_replace(Command::Idle);
        }
        current
    }

    pub fn close(&mut self) -> u64 {
        self.submit(Work::Close)
    }

    /// Stop the worker and transfer the join handle to teardown code. Join
    /// outside the terminal loop if the caller needs to wait for cleanup.
    pub fn shutdown(mut self) -> JoinHandle<()> {
        self.join.take().expect("live ranked Types worker")
    }

    /// Poll one complete result for the most recent request without blocking.
    pub fn try_result(&self) -> Option<RankedTypeEvent> {
        let mut result = self.result.try_lock().ok()?;
        if result.as_ref()?.generation != self.generation {
            return None;
        }
        result.take()
    }

    fn submit(&mut self, work: Work) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.commands
            .send_replace(Command::Job(self.generation, work));
        self.generation
    }
}

impl Drop for RankedTypeWorker {
    fn drop(&mut self) {
        self.commands.send_replace(Command::Stop);
        // Dropping the join handle detaches the worker. Its runtime keeps
        // running until the stage close attempt has completed.
    }
}

async fn run(client: Client, mut updates: watch::Receiver<Command>, result: ResultSlot) {
    let mut session = None;
    loop {
        let command = updates.borrow_and_update().clone();
        let retired = result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(retired);
        let (generation, work) = match command {
            Command::Stop => break,
            Command::Idle => {
                if updates.changed().await.is_err() {
                    break;
                }
                continue;
            }
            Command::Job(generation, work) => (generation, work),
        };
        let outcome = match &work {
            Work::Window(request, preferred) => window(
                &client,
                &mut session,
                &mut updates,
                request,
                preferred.as_ref(),
            )
            .await
            .map(RankedTypeOutcome::Window),
            Work::Review(marks) => {
                current_only(&mut updates, review(&client, session.as_ref(), marks))
                    .await
                    .map(RankedTypeOutcome::Review)
            }
            Work::IndexedReview(request) => current_only(
                &mut updates,
                indexed_review(&client, session.as_ref(), request),
            )
            .await
            .map(RankedTypeOutcome::IndexedReview),
            Work::IndexedCapture(request) => current_only(&mut updates, async {
                let request = request
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                    .ok_or(RemoteTypeError::Inconsistent)?;
                capture(&client, session.as_ref(), request)
                    .await
                    .map(Box::new)
            })
            .await
            .map(RankedTypeOutcome::IndexedCapture),
            Work::Close => Some(RankedTypeOutcome::Closed(
                close(&client, &mut session).await,
            )),
        };
        if let Some(outcome) = outcome {
            if !updates.has_changed().unwrap_or(true) {
                *result
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RankedTypeEvent {
                    generation,
                    outcome,
                });
            }
            if updates.changed().await.is_err() {
                break;
            }
        }
    }
    // The server close completes while the runtime is still running.
    let _ = close(&client, &mut session).await;
}

async fn window(
    client: &Client,
    session: &mut Option<RankedTypeSession>,
    updates: &mut watch::Receiver<Command>,
    request: &RankedTypeRequest,
    preferred: Option<&TypeKey>,
) -> Option<Result<RankedTypeWindow, RemoteTypeError>> {
    if !session
        .as_ref()
        .is_some_and(|session| matches_scope(session.scope(), request))
    {
        let _ = close(client, session).await;
        if updates.has_changed().unwrap_or(true) {
            return None;
        }
        // Starting a stage has a side effect. Keep the response/token even
        // when a newer command arrives, so we can close a superseded stage.
        let mut lease = match TypeSessionLease::start(
            client,
            &request.source,
            &request.browse,
            request.watermark,
        )
        .await
        {
            Ok(lease) => lease,
            Err(error) => return Some(Err(error)),
        };
        let summary = current_only(
            updates,
            build(client, lease.request(), &request.browse, request.watermark),
        )
        .await;
        match summary {
            Some(Ok(summary)) => {
                *session = Some(RankedTypeSession::from_ready(
                    lease,
                    &request.source,
                    &request.browse,
                    request.watermark,
                    summary,
                ));
            }
            Some(Err(error)) => {
                let _ = lease.close(client, request.watermark).await;
                return Some(Err(error));
            }
            None => {
                let _ = lease.close(client, request.watermark).await;
                return None;
            }
        }
    }
    let ranked = session.as_mut().expect("scope has a completed session");
    let result = current_only(updates, async {
        let spec = request.spec.clone();
        match preferred {
            Some(key) => ranked.rank_preserving_focus(client, spec, key).await,
            None => ranked.rank(client, spec).await,
        }
    })
    .await;
    if matches!(
        &result,
        Some(Err(
            RemoteTypeError::Changed | RemoteTypeError::SessionUnavailable
        ))
    ) {
        let _ = close(client, session).await;
    }
    result
}

async fn review(
    client: &Client,
    session: Option<&RankedTypeSession>,
    marks: &RankedTypeMarks,
) -> Result<ResolvedRankedReview, RemoteTypeError> {
    let session = session.ok_or(RemoteTypeError::IncompleteScope)?;
    let frozen = session.freeze_review(client, marks).await?;
    let members = frozen.resolve(client).await?;
    Ok(ResolvedRankedReview {
        scope: frozen.scope().clone(),
        members,
    })
}

async fn indexed_review(
    client: &Client,
    session: Option<&RankedTypeSession>,
    request: &IndexedReviewRequest,
) -> Result<ResolvedIndexedRankedReview, RemoteTypeError> {
    let union = request
        .union
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .ok_or(RemoteTypeError::Inconsistent)?;
    let session = session.ok_or(RemoteTypeError::IncompleteScope)?;
    let frozen = session.freeze_review(client, &request.marks).await?;
    let marks = frozen.resolve_into_indexed_marks(client, union).await?;
    Ok(ResolvedIndexedRankedReview {
        scope: frozen.scope().clone(),
        marks,
    })
}

fn matches_scope(scope: &TypeScope, request: &RankedTypeRequest) -> bool {
    scope.revision == Some(request.watermark)
        && scope.source == request.source.path
        && scope.source_object == request.source.object
        && scope.root == request.browse.id
        && scope.browse_path == request.browse.path
        && scope.browse_object == request.browse.object
}

async fn current_only<T>(
    updates: &mut watch::Receiver<Command>,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = updates.changed() => None,
        result = work => Some(result),
    }
}

async fn close(
    client: &Client,
    session: &mut Option<RankedTypeSession>,
) -> Result<(), RemoteTypeError> {
    if let Some(session) = session.take() {
        match session.close(client).await {
            Err(RemoteTypeError::SessionUnavailable) => Ok(()),
            result => result,
        }
    } else {
        Ok(())
    }
}
