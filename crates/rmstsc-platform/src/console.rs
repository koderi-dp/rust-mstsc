//! Console output for a program without a console of its own.
//!
//! On Windows, `rmstsc-gui` is a GUI-subsystem program: Windows gives it no console, so a double
//! click opens no console window. Started from a terminal, its standard output and error then lead
//! nowhere unless the terminal redirected them. [`attach_to_parent`] borrows the console of the
//! process that started it, for the streams that have nowhere else to go.

/// What [`attach_to_parent`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleAttach {
    /// Standard output and error both already lead somewhere (a console, a file, a pipe or the
    /// null device); nothing was changed. Always the answer on other OSes, where a program keeps
    /// the streams it was started with.
    AlreadyHad,
    /// Attached to the parent's console. `stdout` and `stderr` say which streams now write to it;
    /// a stream that already led somewhere was left alone.
    Attached { stdout: bool, stderr: bool },
    /// A stream led nowhere, but the parent has no console to attach to (started from Explorer, or
    /// the parent is itself a GUI program); nothing was changed and that output is discarded.
    NoParentConsole,
}

/// Which standard streams already lead somewhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct Usable {
    pub stdout: bool,
    pub stderr: bool,
}

impl Usable {
    /// Whether the parent's console is needed: some stream leads nowhere.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn needs_console(self) -> bool {
        !self.stdout || !self.stderr
    }
}

/// Gives standard output and error the parent's console where they lead nowhere, so output of a
/// GUI-subsystem program started from a terminal appears in that terminal. Streams redirected to a
/// file or pipe, or already writing to a console, are never touched. Never creates a console. Call
/// it once, first thing in `main`, before anything writes to the streams. A no-op on other OSes.
pub fn attach_to_parent() -> ConsoleAttach {
    #[cfg(windows)]
    {
        crate::windows::console::attach_to_parent()
    }
    #[cfg(not(windows))]
    {
        ConsoleAttach::AlreadyHad
    }
}

#[cfg(test)]
mod tests {
    use super::Usable;

    #[test]
    fn the_console_is_needed_only_when_a_stream_leads_nowhere() {
        assert!(!Usable { stdout: true, stderr: true }.needs_console());
        assert!(Usable { stdout: false, stderr: true }.needs_console());
        assert!(Usable { stdout: true, stderr: false }.needs_console());
        assert!(Usable { stdout: false, stderr: false }.needs_console());
    }
}
