use std::{
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

#[cfg(unix)]
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers},
    execute, terminal,
};
use zdirstat::tui::FrameError;

pub fn inspect(query: bool) -> Result<(), FrameError> {
    let mut output = io::stdout();
    if !io::stdin().is_terminal() || !output.is_terminal() {
        return Err(io::Error::other("the input probe requires a terminal").into());
    }
    let size = terminal::window_size();
    println!("window: {size:?}");
    let raw = RawMode::enter()?;
    let observed = (|| -> io::Result<_> {
        #[cfg(unix)]
        execute!(output, EnableBracketedPaste)?;
        execute!(output, EnableMouseCapture)?;
        if query {
            output.write_all(b"\x1b]11;?\x1b\\")?;
        }
        output.write_all(b"input ready\r\n")?;
        output.flush()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut observed = Vec::new();
        while event::poll(deadline.saturating_duration_since(Instant::now()))? {
            let event = event::read()?;
            let quit = matches!(event, Event::Key(key) if key.code == KeyCode::Char('c')
                && key.modifiers.contains(KeyModifiers::CONTROL));
            observed.push(event);
            if quit || Instant::now() >= deadline {
                break;
            }
        }
        Ok(observed)
    })();
    let mouse = execute!(output, DisableMouseCapture);
    #[cfg(unix)]
    let paste = execute!(output, DisableBracketedPaste);
    let restored = raw.restore();
    mouse?;
    #[cfg(unix)]
    paste?;
    restored?;
    for event in observed? {
        println!("{event:?}");
    }
    Ok(())
}

pub struct RawMode(bool);

impl RawMode {
    pub fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self(true))
    }

    pub fn restore(mut self) -> io::Result<()> {
        terminal::disable_raw_mode()?;
        self.0 = false;
        Ok(())
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if self.0 {
            let _ = terminal::disable_raw_mode();
        }
    }
}
