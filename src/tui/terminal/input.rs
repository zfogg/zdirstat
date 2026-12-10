use std::{io, time::Instant};

use crossterm::event::Event;

use crate::palette::Theme;

#[cfg(unix)]
use {
    crate::{
        appearance::{QueryCache, known_osc_terminal},
        tui::terminal_input,
    },
    std::io::Write,
};

/// The map and its Config route share this one reader for the full session.
pub(super) struct MapInput {
    #[cfg(unix)]
    reader: Option<terminal_input::Reader>,
    #[cfg(unix)]
    cache: Option<QueryCache>,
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

    pub(super) fn finish(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(deadline) = self.cache.as_ref().and_then(QueryCache::pending) {
            while Instant::now() < deadline {
                if matches!(
                    self.reader
                        .as_mut()
                        .expect("terminal reader")
                        .read(Some(deadline))?,
                    Some(terminal_input::Input::Background(_)) | None
                ) {
                    break;
                }
            }
        }
        Ok(())
    }
}
