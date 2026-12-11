//! Mirrors the session title into the terminal window/tab title (native TUI only).

use std::io::stdout;

use crossterm::terminal::SetTitle;

/// Writes the terminal title only when it changes and resets it on exit.
///
/// crossterm's `SetTitle` sends OSC 0 on ANSI terminals and calls `SetConsoleTitleW`
/// on legacy Windows consoles. On exit, Windows gets back the console title it had at
/// startup, because shells there (PowerShell, cmd) do not reset it themselves. Other
/// platforms get an empty title so the terminal shows its own default again; there is
/// no portable way to read the previous title there.
pub struct TerminalTitle {
    supported: bool,
    shown: Option<String>,
    original: Option<String>,
}

impl TerminalTitle {
    pub fn new() -> Self {
        Self {
            supported: std::env::var("TERM").as_deref() != Ok("dumb"),
            shown: None,
            original: original_title(),
        }
    }

    /// Show `title`, or reset the title hrns set when `title` is `None`.
    /// A title hrns never wrote is left alone.
    pub fn show(&mut self, title: Option<String>) {
        if !self.supported || title == self.shown {
            return;
        }
        match &title {
            Some(text) => write(text),
            None => write(self.original.as_deref().unwrap_or("")),
        }
        self.shown = title;
    }

    /// Forget what was shown, so the next `show` writes the title again. Called after
    /// another program has owned the terminal and may have changed its title.
    pub fn forget(&mut self) {
        self.shown = None;
    }

    pub fn reset(&mut self) {
        self.show(None);
    }
}

fn write(title: &str) {
    // The title is cosmetic: a failed write must not end the session.
    let _ = crossterm::execute!(stdout(), SetTitle(title));
}

#[cfg(windows)]
fn original_title() -> Option<String> {
    use windows_sys::Win32::System::Console::GetConsoleTitleW;

    let mut buffer = vec![0u16; 1024];
    let capacity = u32::try_from(buffer.len()).ok()?;
    // SAFETY: the pointer and capacity describe `buffer`, which outlives the call.
    let length = unsafe { GetConsoleTitleW(buffer.as_mut_ptr(), capacity) };
    let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
    buffer.truncate(length.min(buffer.len()));
    String::from_utf16(&buffer).ok()
}

#[cfg(not(windows))]
fn original_title() -> Option<String> {
    None
}
