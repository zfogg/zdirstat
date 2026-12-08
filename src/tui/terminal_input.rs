//! Sole input reader for Unix sessions that enable OSC appearance queries.

use std::{
    collections::VecDeque,
    io::{self, Read},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use termina::event as vt;
use terminal_colorsaurus::Color;

const ESC: u8 = 0x1b;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const KEY_WAIT: Duration = Duration::from_millis(25);
const OSC_WAIT: Duration = Duration::from_millis(120);
const OSC_LIMIT: usize = 64;

pub(super) enum Input {
    User(Event),
    Background(Color),
}

pub(super) struct Reader {
    parser: Router,
    resize: UnixStream,
    signal: signal_hook::SigId,
}

impl Reader {
    pub(super) fn new() -> io::Result<Self> {
        let (resize, notify) = UnixStream::pair()?;
        resize.set_nonblocking(true)?;
        let signal = signal_hook::low_level::pipe::register(signal_hook::consts::SIGWINCH, notify)?;
        Ok(Self {
            parser: Router::default(),
            resize,
            signal,
        })
    }

    pub(super) fn read(&mut self, deadline: Option<Instant>) -> io::Result<Option<Input>> {
        let stdin = io::stdin();
        loop {
            let now = Instant::now();
            self.parser.expire(now);
            if let Some(event) = self.parser.events.pop_front() {
                return Ok(Some(event));
            }
            let next = [deadline, self.parser.deadline].into_iter().flatten().min();
            let timeout = next.map(|next| {
                let wait = next.saturating_duration_since(now);
                Timespec {
                    tv_sec: wait.as_secs().try_into().unwrap_or(i64::MAX),
                    tv_nsec: wait.subsec_nanos().into(),
                }
            });
            let mut fds = [
                PollFd::new(&stdin, PollFlags::IN),
                PollFd::new(&self.resize, PollFlags::IN),
            ];
            match poll(&mut fds, timeout.as_ref()) {
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
            if fds[1].revents().contains(PollFlags::IN) {
                let _ = (&self.resize).read(&mut [0; 64]);
                let (width, height) = crossterm::terminal::size()?;
                self.parser
                    .events
                    .push_back(Input::User(Event::Resize(width, height)));
            }
            if fds[0].revents().contains(PollFlags::IN) {
                let mut bytes = [0; 1024];
                let count = match rustix::io::read(&stdin, &mut bytes) {
                    Ok(count) => count,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(error) => return Err(error.into()),
                };
                if count > 0 {
                    self.parser.feed(Instant::now(), &bytes[..count]);
                    continue;
                }
            }
            if fds[0]
                .revents()
                .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL)
            {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "terminal input closed",
                ));
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline)
                && self.parser.events.is_empty()
            {
                return Ok(None);
            }
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        signal_hook::low_level::unregister(self.signal);
    }
}

// Termina decodes keys, mouse and bracketed paste. Frame OSC separately so a
// truncated string cannot indefinitely capture subsequent keys in its parser.
#[derive(Default)]
struct Router {
    keys: termina::Parser,
    events: VecDeque<Input>,
    candidate: Vec<u8>,
    in_paste: bool,
    osc_overflow: bool,
    osc_escape: bool,
    deadline: Option<Instant>,
}

impl Router {
    fn feed(&mut self, now: Instant, bytes: &[u8]) {
        self.expire(now);
        for &byte in bytes {
            self.byte(now, byte);
        }
    }

    fn byte(&mut self, now: Instant, byte: u8) {
        if self.candidate.starts_with(b"\x1b]") {
            if byte == 7 || (byte == b'\\' && self.osc_escape) {
                if !self.osc_overflow
                    && let Some(rgb) = self.candidate.strip_prefix(b"\x1b]11;")
                    && let Ok(color) = xterm_color::Color::parse(rgb)
                {
                    self.events.push_back(Input::Background(Color::rgb(
                        color.red,
                        color.green,
                        color.blue,
                    )));
                }
                self.clear();
                return;
            }
            // An ESC followed by anything but ST starts a new input sequence.
            if self.osc_escape {
                self.clear();
                self.candidate.push(ESC);
            } else if byte == ESC {
                self.osc_escape = true;
                return;
            } else if byte >= 0x20 {
                if self.candidate.len() < OSC_LIMIT {
                    self.candidate.push(byte);
                } else {
                    self.osc_overflow = true;
                }
                return;
            } else {
                // Unlike OSC payload text, an unrelated control key is unambiguous.
                self.clear();
            }
        }

        if self.candidate.is_empty() && byte != ESC {
            self.keys.parse(&[byte], true);
            self.collect_keys();
            return;
        }
        if self.candidate.as_slice() == [ESC] && byte == ESC {
            self.clear();
            self.keys.parse(&[ESC], false);
            self.collect_keys();
        }
        self.candidate.push(byte);
        if !self.in_paste && self.candidate == b"\x1b]" {
            self.deadline = Some(now + OSC_WAIT);
            return;
        }
        let paste_marker = if self.in_paste {
            PASTE_END
        } else {
            PASTE_START
        };
        if self.candidate == paste_marker {
            self.in_paste = !self.in_paste;
        } else if paste_marker.starts_with(&self.candidate) {
            self.deadline = (!self.in_paste).then_some(now + KEY_WAIT);
            return;
        }
        self.forward(true);
    }

    fn expire(&mut self, now: Instant) {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            if self.candidate.starts_with(b"\x1b]") {
                self.clear();
            } else {
                self.forward(false);
            }
        }
    }

    fn clear(&mut self) {
        self.candidate.clear();
        self.osc_overflow = false;
        self.osc_escape = false;
        self.deadline = None;
    }

    fn forward(&mut self, more: bool) {
        self.keys.parse(&self.candidate, more);
        self.clear();
        self.collect_keys();
    }

    fn collect_keys(&mut self) {
        while let Some(event) = self.keys.pop() {
            if let Some(event) = map_event(event) {
                self.events.push_back(Input::User(event));
            }
        }
    }
}

fn map_event(event: termina::Event) -> Option<Event> {
    let modifiers = |mods: vt::Modifiers| {
        let mut mapped = KeyModifiers::empty();
        for (from, to) in [
            (vt::Modifiers::SHIFT, KeyModifiers::SHIFT),
            (vt::Modifiers::ALT, KeyModifiers::ALT),
            (vt::Modifiers::CONTROL, KeyModifiers::CONTROL),
            (vt::Modifiers::SUPER, KeyModifiers::SUPER),
        ] {
            mapped.set(to, mods.contains(from));
        }
        mapped
    };
    let button = |button| match button {
        vt::MouseButton::Left => MouseButton::Left,
        vt::MouseButton::Right => MouseButton::Right,
        vt::MouseButton::Middle => MouseButton::Middle,
    };
    Some(match event {
        termina::Event::Key(key) => {
            let code = match key.code {
                vt::KeyCode::Char(ch) => KeyCode::Char(ch),
                vt::KeyCode::Up => KeyCode::Up,
                vt::KeyCode::Down => KeyCode::Down,
                vt::KeyCode::Left => KeyCode::Left,
                vt::KeyCode::Right => KeyCode::Right,
                vt::KeyCode::Home => KeyCode::Home,
                vt::KeyCode::End => KeyCode::End,
                vt::KeyCode::Enter => KeyCode::Enter,
                vt::KeyCode::Backspace => KeyCode::Backspace,
                vt::KeyCode::Tab => KeyCode::Tab,
                vt::KeyCode::Escape => KeyCode::Esc,
                _ => return None,
            };
            let kind = match key.kind {
                vt::KeyEventKind::Press => KeyEventKind::Press,
                vt::KeyEventKind::Repeat => KeyEventKind::Repeat,
                vt::KeyEventKind::Release => KeyEventKind::Release,
            };
            Event::Key(KeyEvent::new_with_kind(
                code,
                modifiers(key.modifiers),
                kind,
            ))
        }
        termina::Event::Mouse(mouse) => {
            let kind = match mouse.kind {
                vt::MouseEventKind::Down(btn) => MouseEventKind::Down(button(btn)),
                vt::MouseEventKind::Up(btn) => MouseEventKind::Up(button(btn)),
                vt::MouseEventKind::Drag(btn) => MouseEventKind::Drag(button(btn)),
                vt::MouseEventKind::Moved => MouseEventKind::Moved,
                vt::MouseEventKind::ScrollUp => MouseEventKind::ScrollUp,
                vt::MouseEventKind::ScrollDown => MouseEventKind::ScrollDown,
                vt::MouseEventKind::ScrollLeft => MouseEventKind::ScrollLeft,
                vt::MouseEventKind::ScrollRight => MouseEventKind::ScrollRight,
            };
            Event::Mouse(MouseEvent {
                kind,
                row: mouse.row,
                column: mouse.column,
                modifiers: modifiers(mouse.modifiers),
            })
        }
        termina::Event::FocusIn => Event::FocusGained,
        termina::Event::FocusOut => Event::FocusLost,
        termina::Event::Paste(text) => Event::Paste(text),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_reply_preserves_keys_mouse_and_exact_bracketed_paste() {
        let mut router = Router::default();
        let start = Instant::now();
        for (ms, bytes) in [
            (0, &b"+\x1b[20"[..]),
            (3, &b"0~q+?\x1b]11;rgb:00/00/00\x07\x1b[201~\x1b"[..]),
            (10, &b"]11;rgb:ff/"[..]),
            (65, &b"ff/ff\x1b"[..]),
            (75, &b"\\\x1b[1;2C\x1b[<64;2;3MZ"[..]),
        ] {
            router.feed(start + Duration::from_millis(ms), bytes);
        }
        assert!(
            matches!(router.events.pop_front(), Some(Input::User(Event::Key(key))) if key.code == KeyCode::Char('+'))
        );
        assert!(
            matches!(router.events.pop_front(), Some(Input::User(Event::Paste(text))) if text == "q+?\x1b]11;rgb:00/00/00\x07")
        );
        assert!(
            matches!(router.events.pop_front(), Some(Input::Background(color)) if color.r == 65535 && color.g == 65535 && color.b == 65535)
        );
        assert!(
            matches!(router.events.pop_front(), Some(Input::User(Event::Key(key))) if key.code == KeyCode::Right && key.modifiers == KeyModifiers::SHIFT)
        );
        assert!(
            matches!(router.events.pop_front(), Some(Input::User(Event::Mouse(mouse))) if mouse.kind == MouseEventKind::ScrollUp && (mouse.column, mouse.row) == (1, 2))
        );
        assert!(
            matches!(router.events.pop_front(), Some(Input::User(Event::Key(key))) if key.code == KeyCode::Char('Z'))
        );
        assert!(router.events.is_empty());
    }

    #[test]
    fn malformed_and_truncated_osc_never_become_actions() {
        let mut router = Router::default();
        let start = Instant::now();
        router.feed(start, b"\x1b]11;bad+q?\x07\x1b]11;rgb:aa");
        assert!(router.events.is_empty());
        router.feed(start + OSC_WAIT, b"q");
        assert!(
            matches!(router.events.pop_front(), Some(Input::User(Event::Key(key))) if key.code == KeyCode::Char('q'))
        );
        router.feed(start + OSC_WAIT, b"\x1b]11;rgb:00/00/00\x07\x1b");
        router.expire(start + OSC_WAIT + KEY_WAIT);
        assert!(
            matches!(router.events.pop_front(), Some(Input::Background(color)) if color.r == 0)
        );
        assert!(
            matches!(router.events.pop_front(), Some(Input::User(Event::Key(key))) if key.code == KeyCode::Esc)
        );
        assert!(router.events.is_empty());
    }
}
