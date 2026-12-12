//! The display's power for the standalone server: whether it is on, waking it, and keeping it on
//! while a client is connected. Windows: the console display state, a power request and a mouse
//! nudge. Every other OS: unknown state and `Unsupported` errors.
//!
//! Nothing here changes the user's power settings. A power request only holds the display (and
//! the system) on while it exists, as a video player does; dropping it lets the usual idle timers
//! run again.

use std::io;

/// The state of the display (Windows: `MONITOR_DISPLAY_STATE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayState {
    /// Turned off, usually by the idle timer ("Turn off my screen after").
    Off,
    On,
    /// Dimmed before it turns off; it still shows the desktop.
    Dimmed,
}

impl DisplayState {
    /// From the OS value: 0 off, 1 on, 2 dimmed.
    pub fn from_raw(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Off),
            1 => Some(Self::On),
            2 => Some(Self::Dimmed),
            _ => None,
        }
    }
}

/// The state of the display of the console, if this process runs in the console session (the one
/// shown on the machine's own display). `None` when it cannot be told: another session (Remote
/// Desktop), another OS, or the OS did not say.
pub fn display_state() -> Option<DisplayState> {
    #[cfg(windows)]
    {
        crate::windows::power::display_state()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Wakes a display that the idle timer turned off. A request to keep the display on does not turn
/// on one that is already off, but input does: this moves the pointer by one pixel and back,
/// which reaches no program as a click or key. Refused while a secure desktop (the lock screen,
/// a UAC prompt) takes the input.
pub fn wake_display() -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::power::wake_display()
    }
    #[cfg(not(windows))]
    {
        Err(io::Error::new(io::ErrorKind::Unsupported, "waking the display is not supported on this operating system"))
    }
}

/// Keeps the display (and the system) on while it lives; dropping it lets them idle again.
pub struct DisplayRequest {
    #[cfg(windows)]
    _inner: crate::windows::power::Request,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

/// Asks the OS to keep the display on, with `reason` shown to the user (Windows:
/// `powercfg /requests`). Windows: a power request (`PowerCreateRequest`), which belongs to the
/// process, not to the calling thread.
pub fn keep_display_on(reason: &str) -> io::Result<DisplayRequest> {
    #[cfg(windows)]
    {
        Ok(DisplayRequest { _inner: crate::windows::power::Request::new(reason)? })
    }
    #[cfg(not(windows))]
    {
        let _ = reason;
        Err(io::Error::new(io::ErrorKind::Unsupported, "keeping the display on is not supported on this operating system"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_states_come_from_the_os_values() {
        assert_eq!(DisplayState::from_raw(0), Some(DisplayState::Off));
        assert_eq!(DisplayState::from_raw(1), Some(DisplayState::On));
        assert_eq!(DisplayState::from_raw(2), Some(DisplayState::Dimmed));
        assert_eq!(DisplayState::from_raw(3), None);
        assert_eq!(DisplayState::from_raw(u32::MAX), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn other_systems_cannot_tell_wake_or_hold_the_display() {
        assert_eq!(display_state(), None);
        assert_eq!(wake_display().err().map(|e| e.kind()), Some(io::ErrorKind::Unsupported));
        assert_eq!(keep_display_on("test").err().map(|e| e.kind()), Some(io::ErrorKind::Unsupported));
    }
}
