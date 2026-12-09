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
    theme: Option<Theme>,
    #[cfg(unix)]
    reader: terminal_input::Reader,
    #[cfg(unix)]
    cache: Option<QueryCache>,
    #[cfg(unix)]
    handoff_events: VecDeque<Event>,
    #[cfg(unix)]
    handoff_theme: Option<Theme>,
}

impl MapInput {
    pub(super) fn new(_automatic: bool) -> io::Result<Self> {
        Ok(Self {
            theme: None,
            #[cfg(unix)]
            reader: terminal_input::Reader::new()?,
            #[cfg(unix)]
            cache: _automatic.then(|| QueryCache::new(known_osc_terminal())),
            #[cfg(unix)]
            handoff_events: VecDeque::new(),
            #[cfg(unix)]
            handoff_theme: None,
        })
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
            match self.reader.read(deadline)? {
                Some(terminal_input::Input::User(event)) => {
                    Ok((terminal_input::map_event(event), None))
                }
                Some(terminal_input::Input::Background(color)) => {
                    let theme = self
                        .cache
                        .as_mut()
                        .and_then(|cache| cache.reply(Instant::now(), &color));
                    if theme.is_some() {
                        self.theme = theme;
                    }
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

    pub(super) fn theme(&self) -> Option<Theme> {
        self.theme
    }

    pub(super) fn before_handoff(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(cache) = &mut self.cache
            && let Some(deadline) = cache.pending()
        {
            while Instant::now() < deadline {
                match self.reader.read(Some(deadline))? {
                    Some(terminal_input::Input::Background(color)) => {
                        if let Some(theme) = cache.reply(Instant::now(), &color) {
                            self.theme = Some(theme);
                            self.handoff_theme = Some(theme);
                        }
                        break;
                    }
                    Some(terminal_input::Input::User(event)) => {
                        self.handoff_events.extend(terminal_input::map_event(event));
                    }
                    None => break,
                }
            }
            cache.expire(Instant::now());
        }
        Ok(())
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        self.before_handoff()
    }
}
