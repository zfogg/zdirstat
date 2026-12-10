use std::{io, time::Instant};

use crossterm::event::Event;

use crate::palette::Theme;

#[cfg(unix)]
use {
    crate::{
        appearance::{QueryCache, known_osc_terminal},
        tui::terminal_input,
    },
    std::{collections::VecDeque, io::Write},
};

/// The map and its Config route share this one reader for the full session.
pub(super) struct MapInput {
    #[cfg(unix)]
    reader: Option<terminal_input::Reader>,
    #[cfg(unix)]
    cache: Option<QueryCache>,
    #[cfg(unix)]
    handoff_events: VecDeque<Event>,
    #[cfg(unix)]
    handoff_theme: Option<Theme>,
    #[cfg(test)]
    events: Option<std::sync::mpsc::Receiver<Event>>,
}

impl MapInput {
    pub(super) fn new(_automatic: bool) -> io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            reader: Some(terminal_input::Reader::new()?),
            #[cfg(unix)]
            cache: _automatic.then(|| QueryCache::new(known_osc_terminal())),
            #[cfg(unix)]
            handoff_events: VecDeque::new(),
            #[cfg(unix)]
            handoff_theme: None,
            #[cfg(test)]
            events: None,
        })
    }

    #[cfg(test)]
    pub(super) fn from_test(events: std::sync::mpsc::Receiver<Event>) -> Self {
        Self {
            #[cfg(unix)]
            reader: None,
            #[cfg(unix)]
            cache: None,
            #[cfg(unix)]
            handoff_events: VecDeque::new(),
            #[cfg(unix)]
            handoff_theme: None,
            events: Some(events),
        }
    }

    pub(super) fn request(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(cache) = &mut self.cache {
            let now = Instant::now();
            cache.expire(now);
            if cache.due(now) {
                let mut stdout = io::stdout().lock();
                stdout.write_all(b"\x1b]11;?\x07")?;
                stdout.flush()?;
                cache.started(Instant::now());
            }
        }
        Ok(())
    }

    pub(super) fn read(
        &mut self,
        draw_at: Option<Instant>,
    ) -> io::Result<(Option<Event>, Option<Theme>)> {
        #[cfg(test)]
        if let Some(events) = &self.events {
            let result = match draw_at {
                Some(deadline) => events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .ok(),
                None => events.recv().ok(),
            };
            return Ok((result, None));
        }
        #[cfg(unix)]
        {
            if let Some(theme) = self.handoff_theme.take() {
                return Ok((None, Some(theme)));
            }
            if let Some(event) = self.handoff_events.pop_front() {
                return Ok((Some(event), None));
            }
            if let Some(cache) = &mut self.cache {
                cache.expire(Instant::now());
            }
            let pending = self.cache.as_ref().and_then(QueryCache::pending);
            let deadline = [draw_at, pending].into_iter().flatten().min();
            match self
                .reader
                .as_mut()
                .expect("terminal reader")
                .read(deadline)?
            {
                Some(terminal_input::Input::User(event)) => {
                    Ok((terminal_input::map_event(event), None))
                }
                Some(terminal_input::Input::Background(color)) => {
                    let theme = self
                        .cache
                        .as_mut()
                        .and_then(|cache| cache.reply(Instant::now(), &color));
                    Ok((None, theme))
                }
                None => Ok((None, None)),
            }
        }
        #[cfg(windows)]
        {
            use crossterm::event;
            if let Some(deadline) = draw_at
                && !event::poll(deadline.saturating_duration_since(Instant::now()))?
            {
                return Ok((None, None));
            }
            Ok((Some(event::read()?), None))
        }
    }

    pub(super) fn before_handoff(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(cache) = &mut self.cache {
            drain_handoff(
                cache,
                &mut self.handoff_events,
                &mut self.handoff_theme,
                |deadline| {
                    self.reader
                        .as_mut()
                        .expect("terminal reader")
                        .read(Some(deadline))
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        self.before_handoff()
    }
}

#[cfg(unix)]
fn drain_handoff(
    cache: &mut QueryCache,
    events: &mut VecDeque<Event>,
    theme: &mut Option<Theme>,
    mut read: impl FnMut(Instant) -> io::Result<Option<terminal_input::Input>>,
) -> io::Result<()> {
    if let Some(deadline) = cache.pending() {
        while Instant::now() < deadline {
            match read(deadline)? {
                Some(terminal_input::Input::User(event)) => {
                    events.extend(terminal_input::map_event(event));
                }
                Some(terminal_input::Input::Background(color)) => {
                    *theme = cache.reply(Instant::now(), &color);
                    break;
                }
                None => break,
            }
        }
        cache.expire(Instant::now());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn handoff_preserves_user_input_and_applies_pending_theme() {
        let mut cache = QueryCache::new(true);
        cache.started(Instant::now());
        let mut input = VecDeque::from([
            terminal_input::Input::User(termina::Event::Paste("queued input".into())),
            terminal_input::Input::Background(terminal_colorsaurus::Color::rgb(
                65535, 65535, 65535,
            )),
        ]);
        let mut events = VecDeque::new();
        let mut theme = None;
        drain_handoff(&mut cache, &mut events, &mut theme, |_| {
            Ok(input.pop_front())
        })
        .unwrap();
        assert_eq!(
            events.pop_front(),
            Some(Event::Paste("queued input".into()))
        );
        assert_eq!(theme, Some(Theme::Light));
        assert!(cache.pending().is_none());
    }
}
