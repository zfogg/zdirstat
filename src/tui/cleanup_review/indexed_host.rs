//! Nonblocking adapter between the terminal and the indexed review worker.
use std::io;

use crossterm::event::{Event, KeyCode, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    widgets::{Clear, Paragraph, Widget},
};

use super::super::input::{Context, Input};
use super::{IndexedCleanupReview, IndexedReviewEvent, MixedReviewWorker, MixedWorkerReply};
use crate::{cleanup::CleanupMode, index::Revision, map::Glyphs};

trait Worker {
    fn submit(&self, event: IndexedReviewEvent) -> io::Result<()>;
    fn try_reply(&self) -> io::Result<Option<MixedWorkerReply>>;
    fn cancel(&self);
    fn invalidate(&self);
    #[cfg(test)]
    fn test_phase(&self) -> &'static str {
        "test fixture"
    }
}

impl Worker for MixedReviewWorker {
    fn submit(&self, event: IndexedReviewEvent) -> io::Result<()> {
        self.submit(event)
    }
    fn try_reply(&self) -> io::Result<Option<MixedWorkerReply>> {
        self.try_reply()
    }
    fn cancel(&self) {
        self.cancel();
    }
    fn invalidate(&self) {
        self.invalidate();
    }
    #[cfg(test)]
    fn test_phase(&self) -> &'static str {
        self.test_phase()
    }
}

#[cfg(test)]
struct TerminalTestWorker {
    requests: std::sync::mpsc::Sender<IndexedReviewEvent>,
    replies: std::sync::mpsc::Receiver<MixedWorkerReply>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(test)]
impl Worker for TerminalTestWorker {
    fn submit(&self, event: IndexedReviewEvent) -> io::Result<()> {
        self.requests.send(event).map_err(io::Error::other)
    }
    fn try_reply(&self) -> io::Result<Option<MixedWorkerReply>> {
        match self.replies.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(error) => Err(io::Error::other(error)),
        }
    }
    fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn invalidate(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Signals for the outer terminal loop. Help remains owned by that loop so its
/// existing modal can retain focus and restore it after dismissal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedReviewHostEvent {
    Wait,
    Redraw,
    Help,
    Closed,
}

/// Owns a worker until it reports closure, including any close failure.
pub struct IndexedReviewHost {
    worker: Box<dyn Worker>,
    review: Option<IndexedCleanupReview>,
    error: Option<String>,
    closing: bool,
    closed: bool,
    scope_invalid: bool,
    initial_mode: Option<CleanupMode>,
    scanning: bool,
}

impl IndexedReviewHost {
    #[cfg(test)]
    pub(crate) fn terminal_test_phase(&self) -> &'static str {
        self.worker.test_phase()
    }
    #[cfg(test)]
    pub(crate) fn terminal_fixture() -> (
        Self,
        std::sync::mpsc::Sender<MixedWorkerReply>,
        std::sync::mpsc::Receiver<IndexedReviewEvent>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        let (send_reply, replies) = std::sync::mpsc::channel();
        let (requests, receive_request) = std::sync::mpsc::channel();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = TerminalTestWorker {
            requests,
            replies,
            cancelled: cancelled.clone(),
        };
        (
            Self::with_worker(Box::new(worker)),
            send_reply,
            receive_request,
            cancelled,
        )
    }

    #[cfg(test)]
    pub(crate) fn terminal_fixture_ready() -> MixedWorkerReply {
        MixedWorkerReply::Ready(Box::new(IndexedCleanupReview::host_fixture()))
    }
    pub fn new(worker: MixedReviewWorker) -> Self {
        Self::with_worker(Box::new(worker))
    }

    pub fn with_initial_mode(worker: MixedReviewWorker, mode: Option<CleanupMode>) -> Self {
        let mut host = Self::new(worker);
        host.initial_mode = mode;
        host
    }

    fn with_worker(worker: Box<dyn Worker>) -> Self {
        Self {
            worker,
            review: None,
            error: None,
            closing: false,
            closed: false,
            scope_invalid: false,
            initial_mode: None,
            scanning: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_state(&self) -> Option<(bool, CleanupMode, bool, bool, bool)> {
        self.review
            .as_ref()
            .map(IndexedCleanupReview::terminal_test_state)
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_target_count(&self) -> Option<u64> {
        self.review
            .as_ref()
            .map(IndexedCleanupReview::terminal_test_target_count)
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_reasons(&self) -> Vec<String> {
        self.review
            .as_ref()
            .map_or_else(Vec::new, IndexedCleanupReview::terminal_test_reasons)
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_docker_marks(&self) -> Option<u64> {
        self.review
            .as_ref()
            .map(IndexedCleanupReview::terminal_test_docker_marks)
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_results_ready(&self) -> bool {
        self.review.as_ref().is_some_and(|review| {
            review.context() == Context::IndexedCleanupResults
                && review.terminal_test_state().0
                && review.terminal_test_has_removed_result()
        })
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_closed(&self) -> bool {
        self.closed
    }

    pub fn context(&self) -> Context {
        self.review
            .as_ref()
            .map_or(Context::IndexedCleanupReview, IndexedCleanupReview::context)
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Stop a pending or displayed review whose captured scope is no longer current.
    pub fn invalidate_scope(&mut self, input: &mut Input) -> bool {
        if self.scope_invalid {
            return false;
        }
        self.scope_invalid = true;
        if self.review.is_some() {
            self.worker.invalidate();
            self.fail("Index changed; this review remains frozen".into());
            input.clear();
        } else if !self.closing && !self.closed {
            self.closing = true;
            self.worker.cancel();
            self.fail("Index changed before review; reopen it".into());
            input.clear();
        }
        true
    }

    /// Called on every committed revision, even while help is visible.
    pub fn invalidate_revision(&mut self, revision: Revision, input: &mut Input) -> bool {
        let changed = self
            .review
            .as_mut()
            .is_some_and(|review| review.invalidate_revision(revision));
        if changed {
            self.worker.invalidate();
            input.clear();
        }
        changed
    }

    fn submit(&mut self, event: IndexedReviewEvent) {
        if let Err(error) = self.worker.submit(event) {
            self.fail(format!("Review worker unavailable: {error}"));
        }
    }

    fn fail(&mut self, error: String) {
        if let Some(review) = &mut self.review {
            review.block(error.clone());
        }
        self.error = Some(error);
    }

    /// Drain a bounded number of replies without waiting on the worker.
    pub fn poll(&mut self) -> IndexedReviewHostEvent {
        let mut changed = false;
        for _ in 0..32 {
            let reply = match self.worker.try_reply() {
                Ok(Some(reply)) => reply,
                Ok(None) => break,
                Err(error) => {
                    if !self.closed && self.error.is_none() {
                        self.fail(format!("Review worker stopped: {error}"));
                    }
                    self.closed = true;
                    break;
                }
            };
            changed = true;
            if self.closing
                && !matches!(
                    reply,
                    MixedWorkerReply::Closed { .. }
                        | MixedWorkerReply::Failed { request: None, .. }
                )
            {
                continue;
            }
            match reply {
                MixedWorkerReply::Scanning => {
                    self.scanning = true;
                }
                MixedWorkerReply::Ready(review) if self.review.is_none() && !self.closing => {
                    let request = review.initial_request();
                    self.scanning = false;
                    self.review = Some(*review);
                    self.submit(request);
                }
                MixedWorkerReply::Ready(_) if self.closing => {}
                MixedWorkerReply::Ready(_) => self.fail("Unexpected review worker response".into()),
                MixedWorkerReply::Page(page) => {
                    let result = self
                        .review
                        .as_mut()
                        .ok_or_else(|| io::Error::other("review is not ready"))
                        .and_then(|review| review.set_page(page));
                    match result {
                        Ok(()) => {
                            if let Some(mode) = self.initial_mode.take()
                                && let Some(request) = self
                                    .review
                                    .as_mut()
                                    .and_then(|review| review.request_mode(mode))
                            {
                                self.submit(request);
                            }
                        }
                        Err(error) => self.fail(error.to_string()),
                    }
                }
                MixedWorkerReply::Mode {
                    review_id,
                    request_id,
                    mode,
                    estimate,
                } => {
                    let result = self
                        .review
                        .as_mut()
                        .ok_or_else(|| io::Error::other("review is not ready"))
                        .and_then(|review| review.set_mode(review_id, request_id, mode, estimate));
                    if let Err(error) = result {
                        self.fail(error.to_string());
                    }
                }
                MixedWorkerReply::Results {
                    review_id,
                    request_id,
                    execution_error,
                    refresh_error,
                    docker_error,
                    close_error,
                } => {
                    let mut errors = Vec::new();
                    if let Some(error) = execution_error {
                        errors.push(error);
                    }
                    if let Some(error) = docker_error {
                        errors.push(format!("Docker: {error}"));
                    }
                    if let Some(error) = close_error {
                        errors.push(format!("Session close: {error}"));
                    }
                    let execution_error = (!errors.is_empty()).then(|| errors.join("; "));
                    let result = self
                        .review
                        .as_mut()
                        .ok_or_else(|| io::Error::other("review is not ready"))
                        .and_then(|review| {
                            review.show_results(
                                review_id,
                                request_id,
                                execution_error,
                                refresh_error,
                            )
                        });
                    match result {
                        Ok(request) => self.submit(request),
                        Err(error) => self.fail(error.to_string()),
                    }
                }
                MixedWorkerReply::Failed { request, error } => {
                    let result = match (self.review.as_mut(), request) {
                        (
                            Some(review),
                            Some(IndexedReviewEvent::Page {
                                review_id,
                                request_id,
                                ..
                            }),
                        ) => review.fail_page(review_id, request_id, error.clone()),
                        (
                            Some(review),
                            Some(IndexedReviewEvent::Mode {
                                review_id,
                                request_id,
                                mode,
                            }),
                        ) => review.fail_mode(review_id, request_id, mode, error.clone()),
                        (
                            Some(review),
                            Some(IndexedReviewEvent::Confirm {
                                review_id,
                                request_id,
                                mode,
                            }),
                        ) => review.fail_confirmation(review_id, request_id, mode, error.clone()),
                        _ => Err(io::Error::other(error.clone())),
                    };
                    if result.is_err() {
                        self.fail(error);
                    }
                }
                MixedWorkerReply::Closed { error } => {
                    self.closed = true;
                    if let Some(error) = error {
                        self.fail(format!("Session close failed: {error}"));
                    } else if self.closing && self.error.is_none() {
                        return IndexedReviewHostEvent::Closed;
                    } else if !self.closing && self.error.is_none() {
                        self.fail("Review worker closed unexpectedly".into());
                    }
                }
            }
        }
        if changed {
            IndexedReviewHostEvent::Redraw
        } else {
            IndexedReviewHostEvent::Wait
        }
    }

    pub fn event(&mut self, input: &mut Input, event: &Event) -> IndexedReviewHostEvent {
        if matches!(event, Event::Resize(..)) {
            return IndexedReviewHostEvent::Redraw;
        }
        if let Event::Key(key) = event
            && key.code == KeyCode::Char('?')
            && key.modifiers == KeyModifiers::NONE
            && !matches!(self.context(), Context::Editor(_))
        {
            input.clear();
            return IndexedReviewHostEvent::Help;
        }
        if self.closing || self.closed {
            if self.closed && matches!(event, Event::Key(key) if key.code == KeyCode::Esc) {
                return IndexedReviewHostEvent::Closed;
            }
            return IndexedReviewHostEvent::Wait;
        }
        let Some(review) = &mut self.review else {
            if matches!(event, Event::Key(key) if key.code == KeyCode::Esc) {
                self.closing = true;
                self.worker.cancel();
                return IndexedReviewHostEvent::Redraw;
            }
            return IndexedReviewHostEvent::Wait;
        };
        match review.event(input, event) {
            IndexedReviewEvent::Wait => IndexedReviewHostEvent::Wait,
            IndexedReviewEvent::Redraw => IndexedReviewHostEvent::Redraw,
            IndexedReviewEvent::Close => {
                self.closing = true;
                self.worker.cancel();
                IndexedReviewHostEvent::Redraw
            }
            request => {
                self.submit(request);
                IndexedReviewHostEvent::Redraw
            }
        }
    }

    pub fn draw(&self, area: Rect, buf: &mut Buffer, style: Style, glyphs: Glyphs) {
        if let Some(review) = &self.review {
            review.draw(area, buf, style, glyphs);
        } else {
            Clear.render(area, buf);
            let text = if let Some(error) = &self.error {
                error.clone()
            } else if self.closing {
                format!("Closing review{}", crate::util::format::ellipsis(glyphs))
            } else if self.scanning {
                format!("Scanning{}", crate::util::format::ellipsis(glyphs))
            } else {
                format!(
                    "Preparing cleanup review{}",
                    crate::util::format::ellipsis(glyphs)
                )
            };
            buf.set_style(area, style);
            let accent = super::review_accent(style);
            let inner = super::review_frame(area, buf, style, accent, "Cleanup review", glyphs);
            Paragraph::new(text).style(style).render(inner, buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent};
    use ratatui::{Terminal, backend::TestBackend};
    use std::{cell::RefCell, collections::VecDeque, rc::Rc};

    #[derive(Default)]
    struct State {
        replies: VecDeque<MixedWorkerReply>,
        requests: Vec<IndexedReviewEvent>,
        cancelled: bool,
        invalidated: bool,
    }
    struct Fake(Rc<RefCell<State>>);
    impl Worker for Fake {
        fn submit(&self, event: IndexedReviewEvent) -> io::Result<()> {
            self.0.borrow_mut().requests.push(event);
            Ok(())
        }
        fn try_reply(&self) -> io::Result<Option<MixedWorkerReply>> {
            Ok(self.0.borrow_mut().replies.pop_front())
        }
        fn cancel(&self) {
            self.0.borrow_mut().cancelled = true;
        }
        fn invalidate(&self) {
            self.0.borrow_mut().invalidated = true;
        }
    }
    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    fn setup() -> (IndexedReviewHost, Rc<RefCell<State>>) {
        let state = Rc::new(RefCell::new(State::default()));
        (
            IndexedReviewHost::with_worker(Box::new(Fake(state.clone()))),
            state,
        )
    }

    #[test]
    fn missing_allocation_scan_is_visible_while_worker_runs() {
        let (mut host, state) = setup();
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Scanning);
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        for glyphs in [Glyphs::Utf8, Glyphs::Ascii] {
            let mut terminal = Terminal::new(TestBackend::new(60, 4)).unwrap();
            terminal
                .draw(|frame| host.draw(frame.area(), frame.buffer_mut(), Style::default(), glyphs))
                .unwrap();
            let text = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            let expected = format!("Scanning{}", crate::util::format::ellipsis(glyphs));
            assert!(text.contains(&expected), "{text}");
        }
    }

    #[test]
    fn ready_requests_first_page_and_keeps_unverified_execution_blocked() {
        let (mut host, state) = setup();
        let mut review = IndexedCleanupReview::host_fixture();
        review.block("Local cleanup provenance is unavailable".into());
        let id = review.review_id();
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Ready(Box::new(review)));
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        assert!(
            matches!(state.borrow().requests.as_slice(), [IndexedReviewEvent::Page { review_id, request_id: 0, .. }] if *review_id == id)
        );
        let mut terminal = Terminal::new(TestBackend::new(60, 18)).unwrap();
        terminal
            .draw(|frame| {
                host.draw(
                    frame.area(),
                    frame.buffer_mut(),
                    Style::default(),
                    Glyphs::Utf8,
                )
            })
            .unwrap();
        let text = format!("{:?}", terminal.backend().buffer());
        assert!(text.contains("Local cleanup provenance"));
        let mut input = Input::new(false);
        assert_eq!(
            host.event(&mut input, &key(KeyCode::Char('?'))),
            IndexedReviewHostEvent::Help
        );
        assert_eq!(
            host.event(&mut input, &Event::Resize(40, 10)),
            IndexedReviewHostEvent::Redraw
        );
    }

    #[test]
    fn loading_cancel_waits_for_close_and_displays_close_failure() {
        let (mut host, state) = setup();
        let mut input = Input::new(false);
        assert_eq!(
            host.event(&mut input, &key(KeyCode::Esc)),
            IndexedReviewHostEvent::Redraw
        );
        assert!(state.borrow().cancelled);
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Closed {
                error: Some("unknown session".into()),
            });
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        assert!(host.error().unwrap().contains("unknown session"));
        assert_eq!(
            host.event(&mut input, &key(KeyCode::Esc)),
            IndexedReviewHostEvent::Closed
        );
    }

    #[test]
    fn staging_error_is_visible_and_not_mistaken_for_successful_close() {
        let (mut host, state) = setup();
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Failed {
                request: None,
                error: "session start timed out; session ID unknown".into(),
            });
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Closed { error: None });
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        assert!(host.error().unwrap().contains("session ID unknown"));
        let mut terminal = Terminal::new(TestBackend::new(80, 5)).unwrap();
        terminal
            .draw(|frame| {
                host.draw(
                    frame.area(),
                    frame.buffer_mut(),
                    Style::default(),
                    Glyphs::Ascii,
                )
            })
            .unwrap();
        assert!(format!("{:?}", terminal.backend().buffer()).contains("session start timed out"));
    }

    #[test]
    fn scope_change_discards_a_delayed_ready_reply() {
        let (mut host, state) = setup();
        let mut input = Input::new(false);
        host.invalidate_scope(&mut input);
        assert!(state.borrow().cancelled);
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Ready(Box::new(
                IndexedCleanupReview::host_fixture(),
            )));
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Closed { error: None });
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        assert!(state.borrow().requests.is_empty());
        assert!(host.error().unwrap().contains("Index changed"));
    }

    #[test]
    fn scope_change_keeps_an_open_review_frozen() {
        let (mut host, state) = setup();
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Ready(Box::new(
                IndexedCleanupReview::host_fixture(),
            )));
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        let mut input = Input::new(false);
        assert!(host.invalidate_scope(&mut input));
        assert!(!host.invalidate_scope(&mut input));
        assert!(host.review.is_some());
        assert!(!state.borrow().cancelled);
        assert!(host.error().unwrap().contains("remains frozen"));
    }

    #[test]
    fn cancelled_scope_still_reports_unknown_session_ownership() {
        let (mut host, state) = setup();
        let mut input = Input::new(false);
        host.invalidate_scope(&mut input);
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Failed {
                request: None,
                error: "selection start timed out; remote stage ownership is unknown".into(),
            });
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Closed { error: None });
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        assert!(host.error().unwrap().contains("ownership is unknown"));
    }

    #[test]
    fn page_and_mode_replies_are_routed_and_revision_changes_block_review() {
        use crate::{cleanup::CleanupMode, snapshot::Bytes};
        let (mut host, state) = setup();
        let review = IndexedCleanupReview::host_fixture();
        let id = review.review_id();
        let page = review.host_fixture_page();
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Ready(Box::new(review)));
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Page(page));
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        assert!(host.error().is_none());
        let mut input = Input::new(false);
        assert_eq!(
            host.event(&mut input, &key(KeyCode::Char('p'))),
            IndexedReviewHostEvent::Redraw
        );
        let request_id = match state.borrow().requests.last().unwrap() {
            IndexedReviewEvent::Mode {
                request_id,
                mode: CleanupMode::Permanent,
                ..
            } => *request_id,
            other => panic!("unexpected request: {other:?}"),
        };
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Mode {
                review_id: id,
                request_id,
                mode: CleanupMode::Permanent,
                estimate: Bytes::Known(10),
            });
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        assert!(host.error().is_none());
        assert!(host.invalidate_revision(Revision(8), &mut input));
        assert_eq!(
            host.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewHostEvent::Redraw
        );
        assert!(
            !state
                .borrow()
                .requests
                .iter()
                .any(|event| matches!(event, IndexedReviewEvent::Confirm { .. }))
        );
    }

    #[test]
    fn initial_permanent_mode_waits_for_worker_acknowledgement() {
        use crate::snapshot::Bytes;
        let (mut host, state) = setup();
        host.initial_mode = Some(CleanupMode::Permanent);
        let review = IndexedCleanupReview::host_fixture();
        let id = review.review_id();
        let page = review.host_fixture_page();
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Ready(Box::new(review)));
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Page(page));
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        let request_id = match state.borrow().requests.last().unwrap() {
            IndexedReviewEvent::Mode {
                request_id,
                mode: CleanupMode::Permanent,
                ..
            } => *request_id,
            other => panic!("unexpected request: {other:?}"),
        };
        let mut input = Input::new(false);
        assert_eq!(
            host.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewHostEvent::Wait
        );
        state
            .borrow_mut()
            .replies
            .push_back(MixedWorkerReply::Mode {
                review_id: id,
                request_id,
                mode: CleanupMode::Permanent,
                estimate: Bytes::Unknown,
            });
        assert_eq!(host.poll(), IndexedReviewHostEvent::Redraw);
        assert_eq!(
            host.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewHostEvent::Redraw
        );
        assert!(
            !state
                .borrow()
                .requests
                .iter()
                .any(|event| matches!(event, IndexedReviewEvent::Confirm { .. }))
        );
    }
}
