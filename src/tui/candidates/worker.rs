use std::{
    future::Future,
    io,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};

use tokio::sync::watch;

use super::{
    session::{PendingSession, Session},
    *,
};
use crate::api::Client;

pub struct CandidateEvent {
    pub generation: u64,
    pub scope: Option<CandidateScope>,
    pub outcome: CandidateOutcome,
}

pub enum CandidateOutcome {
    Window(Result<Box<CandidateWindow>, CandidateError>),
    Search(Result<CandidateSearchWindow, CandidateError>),
    Review(Result<CandidateReviewEvidence, CandidateError>),
    Closed(Result<(), CandidateError>),
}

impl CandidateOutcome {
    fn error(&self) -> Option<&CandidateError> {
        match self {
            Self::Window(value) => value.as_ref().err(),
            Self::Search(value) => value.as_ref().err(),
            Self::Review(value) => value.as_ref().err(),
            Self::Closed(value) => value.as_ref().err(),
        }
    }
}

enum Work {
    Window(CandidateWindowRequest, Option<Box<CandidateFocus>>),
    Search(CandidateSearchRequest),
    Review(CandidateReviewRequest),
}

impl Work {
    fn inputs(&self) -> (&CandidateScope, &CandidateRules) {
        match self {
            Self::Window(request, _) => (&request.scope, &request.rules),
            Self::Search(request) => (&request.scope, &request.rules),
            Self::Review(request) => (&request.scope, &request.rules),
        }
    }

    fn failed(&self, error: CandidateError) -> CandidateOutcome {
        match self {
            Self::Window(..) => CandidateOutcome::Window(Err(error)),
            Self::Search(_) => CandidateOutcome::Search(Err(error)),
            Self::Review(_) => CandidateOutcome::Review(Err(error)),
        }
    }
}

#[derive(Clone)]
enum Command {
    Idle,
    Work(u64, Arc<Work>),
    Close(u64),
    Stop,
}

type Output = Arc<Mutex<Option<CandidateEvent>>>;

/// One staged report per worker. A new request supersedes in-flight work.
/// The host still validates a result's generation and currently displayed scope.
pub struct CandidateWorker {
    commands: watch::Sender<Command>,
    output: Output,
    generation: u64,
    thread: Option<JoinHandle<()>>,
}

impl CandidateWorker {
    pub fn start(client: Client) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (commands, updates) = watch::channel(Command::Idle);
        let output = Output::default();
        let target = output.clone();
        let thread = thread::Builder::new()
            .name("zdirstat-candidates".into())
            .spawn(move || runtime.block_on(run(client, updates, target)))?;
        Ok(Self {
            commands,
            output,
            generation: 0,
            thread: Some(thread),
        })
    }

    pub fn request_window(&mut self, request: CandidateWindowRequest) -> u64 {
        self.submit(Work::Window(request, None))
    }

    pub fn request_refresh(&mut self, request: CandidateRefreshRequest) -> u64 {
        self.submit(Work::Window(request.window, Some(Box::new(request.focus))))
    }

    pub fn request_search(&mut self, request: CandidateSearchRequest) -> u64 {
        self.submit(Work::Search(request))
    }

    pub fn request_review(&mut self, request: CandidateReviewRequest) -> u64 {
        self.submit(Work::Review(request))
    }

    pub fn close(&mut self) -> u64 {
        let generation = self.advance();
        self.commands.send_replace(Command::Close(generation));
        generation
    }

    /// Delivers only the most recently submitted command's complete result.
    pub fn try_result(&self) -> Option<CandidateEvent> {
        self.output
            .try_lock()
            .ok()?
            .take()
            .filter(|event| event.generation == self.generation)
    }

    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// The caller can join from teardown outside the terminal event loop.
    pub fn shutdown(mut self) -> JoinHandle<()> {
        self.thread.take().expect("live candidate worker")
    }

    fn submit(&mut self, work: Work) -> u64 {
        let generation = self.advance();
        self.commands
            .send_replace(Command::Work(generation, Arc::new(work)));
        generation
    }

    fn advance(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }
}

impl Drop for CandidateWorker {
    fn drop(&mut self) {
        self.commands.send_replace(Command::Stop);
    }
}

async fn run(client: Client, mut updates: watch::Receiver<Command>, output: Output) {
    let mut session = None;
    loop {
        let command = updates.borrow_and_update().clone();
        let event = match command {
            Command::Stop => break,
            Command::Idle => None,
            Command::Work(generation, work) => {
                let scope = work.inputs().0.clone();
                match execute(&client, &mut updates, &mut session, &work).await {
                    Some(outcome) => Some(CandidateEvent {
                        generation,
                        scope: Some(scope),
                        outcome,
                    }),
                    None => continue,
                }
            }
            Command::Close(generation) => Some(CandidateEvent {
                generation,
                scope: None,
                outcome: CandidateOutcome::Closed(close_session(&client, &mut session).await),
            }),
        };
        if let Some(event) = event
            && !updates.has_changed().unwrap_or(true)
        {
            *output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(event);
        }
        if updates.changed().await.is_err() {
            break;
        }
    }
    let _ = close_session(&client, &mut session).await;
}

async fn execute(
    client: &Client,
    updates: &mut watch::Receiver<Command>,
    session: &mut Option<Session>,
    work: &Work,
) -> Option<CandidateOutcome> {
    let (scope, rules) = work.inputs();
    if !session
        .as_ref()
        .is_some_and(|current| current.matches(scope, rules))
    {
        let _ = close_session(client, session).await;
        if updates.has_changed().unwrap_or(true) {
            return None;
        }
        // Retain a successful start response even if work is superseded so
        // the server lease can be explicitly closed.
        let pending = match PendingSession::start(client, scope, rules.clone()).await {
            Ok(pending) => pending,
            Err(error) => return Some(work.failed(error)),
        };
        match until_superseded(updates, pending.build(client, scope)).await {
            Some(Ok(summary)) => *session = Some(Session::new(pending, summary, rules.clone())),
            Some(Err(error)) => {
                let _ = pending.close(client).await;
                return Some(work.failed(error));
            }
            None => {
                let _ = pending.close(client).await;
                return None;
            }
        }
    }
    let ready = session.as_ref().expect("complete candidate report");
    let result = until_superseded(updates, async {
        match work {
            Work::Window(request, focus) => CandidateOutcome::Window(
                ready
                    .window(client, scope, request.rank.clone(), focus.as_deref())
                    .await
                    .map(Box::new),
            ),
            Work::Search(request) => {
                CandidateOutcome::Search(ready.search(client, scope, request.search.clone()).await)
            }
            Work::Review(request) => {
                CandidateOutcome::Review(ready.review(client, scope, &request.marks).await)
            }
        }
    })
    .await?;
    if matches!(
        result.error(),
        Some(CandidateError::Changed | CandidateError::SessionUnavailable)
    ) {
        let _ = close_session(client, session).await;
    }
    Some(result)
}

async fn until_superseded<T>(
    updates: &mut watch::Receiver<Command>,
    operation: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = updates.changed() => None,
        result = operation => Some(result),
    }
}

async fn close_session(
    client: &Client,
    session: &mut Option<Session>,
) -> Result<(), CandidateError> {
    if let Some(session) = session.take() {
        session.close(client).await?;
    }
    Ok(())
}
