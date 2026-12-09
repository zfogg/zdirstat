use std::io;

use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    System::Console::{
        GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
    },
};

pub(super) struct ConsoleModes {
    handles: [(HANDLE, u32); 2],
}

impl ConsoleModes {
    pub(super) fn capture() -> io::Result<Self> {
        let mode = |kind| {
            // Standard console handles are borrowed for the lifetime of the TUI.
            let handle = unsafe { GetStdHandle(kind) };
            let mut mode = 0;
            if handle.is_null()
                || handle == INVALID_HANDLE_VALUE
                || unsafe { GetConsoleMode(handle, &mut mode) } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok((handle, mode))
        };
        Ok(Self {
            handles: [mode(STD_INPUT_HANDLE)?, mode(STD_OUTPUT_HANDLE)?],
        })
    }

    pub(super) fn restore(&self) -> io::Result<()> {
        let mut result = Ok(());
        for (handle, original) in self.handles {
            // Each mode was read from this handle before the TUI modified it.
            if unsafe { SetConsoleMode(handle, original) } == 0 {
                result = result.and(Err(io::Error::last_os_error()));
            }
        }
        result
    }
}
