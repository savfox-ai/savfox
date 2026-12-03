//! Negotiate framed paste with the persistent Crossterm reader before any
//! EventStream owns stdin. VT input needs Win32 key reports to preserve Shift+Enter.
use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::Mutex;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyModifiers, Win32InputMode};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::{
    ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
};

#[derive(Clone, Copy)]
struct InputSession {
    original_vt: bool,
    original_reporting: Option<Win32InputMode>,
}

static SESSION: Mutex<Option<InputSession>> = Mutex::new(None);

fn console_mode() -> io::Result<(HANDLE, u32)> {
    // SAFETY: the process owns its standard input and mode points to writable storage.
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let mut mode = 0;
    if handle.is_null()
        || handle == INVALID_HANDLE_VALUE
        || unsafe { GetConsoleMode(handle, &mut mode) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((handle, mode))
}

fn set_vt(handle: HANDLE, mode: u32, enabled: bool) -> io::Result<()> {
    let next = if enabled {
        mode | ENABLE_VIRTUAL_TERMINAL_INPUT
    } else {
        mode & !ENABLE_VIRTUAL_TERMINAL_INPUT
    };
    // SAFETY: handle and mode were obtained from the same live console.
    if next != mode && unsafe { SetConsoleMode(handle, next) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_reporting(mode: Win32InputMode) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(match mode {
        Win32InputMode::Enabled => b"\x1b[?9001h",
        Win32InputMode::Disabled => b"\x1b[?9001l",
    })?;
    out.flush()
}

pub(super) fn start() -> io::Result<()> {
    start_with(|| event::prepare_windows_framed_paste(Duration::from_millis(150)))
}

fn start_with(probe: impl FnOnce() -> io::Result<Option<Win32InputMode>>) -> io::Result<()> {
    let mut slot = SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.is_some() {
        return Ok(());
    }
    let (handle, mode) = console_mode()?;
    set_vt(handle, mode, false)?;
    let session = slot.insert(InputSession {
        original_vt: mode & ENABLE_VIRTUAL_TERMINAL_INPUT != 0,
        original_reporting: None,
    });
    if let Some(original) = probe()? {
        set_reporting(Win32InputMode::Enabled)?;
        session.original_reporting = Some(original);
        if let Err(err) = set_vt(handle, mode & !ENABLE_VIRTUAL_TERMINAL_INPUT, true) {
            set_reporting(original)?;
            session.original_reporting = None;
            return Err(err);
        }
    }
    Ok(())
}

pub(super) fn ensure_mode() -> io::Result<()> {
    if let Some(session) = *SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        let (handle, mode) = console_mode()?;
        set_vt(handle, mode, session.original_reporting.is_some())?;
    }
    Ok(())
}

pub(super) fn restore() -> io::Result<()> {
    let mut slot = SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(session) = *slot {
        let (handle, mode) = console_mode()?;
        set_vt(handle, mode, session.original_vt)?;
        if let Some(original) = session.original_reporting {
            set_reporting(original)?;
        }
        *slot = None;
    }
    Ok(())
}

/// Preserve input decoded beside Ctrl+G. Only a plain Enter queued before
/// the editor opened could submit its returned draft accidentally.
pub(super) fn prepare_editor(queued: &mut VecDeque<io::Result<Event>>) -> io::Result<()> {
    let busy = || {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "terminal input is incomplete; finish the paste before opening the editor",
        )
    };
    if !event::prepare_windows_input_handoff(Duration::from_millis(250))? {
        return Err(busy());
    }
    for _ in 0..256 {
        if !event::poll(Duration::ZERO)? {
            if !event::prepare_windows_input_handoff(Duration::ZERO)? {
                return Err(busy());
            }
            queued.retain(|item| !matches!(item, Ok(Event::Key(key)) if key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE));
            return Ok(());
        }
        queued.push_back(Ok(event::read()?));
    }
    Err(busy())
}

#[cfg(test)]
mod tests;
