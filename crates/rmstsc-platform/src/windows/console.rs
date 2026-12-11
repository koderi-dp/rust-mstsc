//! Attaching a GUI-subsystem program to its parent's console (see `crate::console`).
//!
//! Rust's `std::io::stdout()` and `stderr()` ask `GetStdHandle` on every write and cache no handle,
//! so a handle set here with `SetStdHandle` is used by everything that writes through them later
//! (clap, `eprintln!`, the tracing subscriber's `std::io::stderr` writer).

use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, NO_ERROR};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_UNKNOWN, GetFileType,
    OPEN_EXISTING,
};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode,
    GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode, SetStdHandle,
};
use windows::core::w;

use crate::console::{ConsoleAttach, Usable};

pub fn attach_to_parent() -> ConsoleAttach {
    let before = Usable { stdout: is_usable(std_handle(STD_OUTPUT_HANDLE)), stderr: is_usable(std_handle(STD_ERROR_HANDLE)) };
    if !before.needs_console() {
        return ConsoleAttach::AlreadyHad;
    }
    // SAFETY: `AttachConsole` takes no pointers; it fails if the parent has no console or this
    // process already has one, and changes nothing then.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_err() {
        return ConsoleAttach::NoParentConsole;
    }
    // Attaching may already have filled in missing standard handles with the console's; a stream
    // that led somewhere before is never touched.
    let mut console_out = None;
    let mut bind = |which: STD_HANDLE| -> bool {
        let current = std_handle(which);
        if is_console(current) {
            enable_colours(current);
            return true;
        }
        let Some(out) = *console_out.get_or_insert_with(open_console_output) else {
            return false;
        };
        // SAFETY: `out` is a valid console handle opened above and kept open for the rest of the
        // process; `SetStdHandle` only stores it in the process's standard handle table.
        unsafe { SetStdHandle(which, out) }.is_ok()
    };
    let stdout = !before.stdout && bind(STD_OUTPUT_HANDLE);
    let stderr = !before.stderr && bind(STD_ERROR_HANDLE);
    ConsoleAttach::Attached { stdout, stderr }
}

/// The process's standard handle; null when there is none.
fn std_handle(which: STD_HANDLE) -> HANDLE {
    // SAFETY: `GetStdHandle` only reads the process's standard handle table.
    unsafe { GetStdHandle(which) }.unwrap_or_default()
}

/// Whether `handle` leads somewhere: a console, file, pipe or device. A null handle, or a stale
/// value that names no open object, does not.
pub(crate) fn is_usable(handle: HANDLE) -> bool {
    if handle.is_invalid() {
        return false;
    }
    // SAFETY: `GetFileType` accepts any handle value; for one that names no open object it returns
    // FILE_TYPE_UNKNOWN and sets the last error. `GetLastError` reads this thread's last error.
    unsafe { GetFileType(handle) != FILE_TYPE_UNKNOWN || GetLastError() == NO_ERROR }
}

/// Whether `handle` is a console screen buffer this process can use.
fn is_console(handle: HANDLE) -> bool {
    let mut mode = CONSOLE_MODE::default();
    // SAFETY: `mode` is a valid place for the result; `GetConsoleMode` fails for a handle that is
    // not a console of this process.
    !handle.is_invalid() && unsafe { GetConsoleMode(handle, &mut mode) }.is_ok()
}

/// The attached console's screen buffer, opened for the rest of the process, with colours on.
fn open_console_output() -> Option<HANDLE> {
    // SAFETY: the name is a NUL-terminated wide string literal; no security attributes or template
    // file are passed. The handle is deliberately never closed: it becomes a standard handle.
    let out = unsafe {
        CreateFileW(
            w!("CONOUT$"),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .ok()?;
    enable_colours(out);
    Some(out)
}

/// Turns on ANSI escape sequences (virtual terminal processing) for a console screen buffer, so
/// the log's colours render instead of showing as escape codes. Returns whether they are on.
pub(crate) fn enable_colours(handle: HANDLE) -> bool {
    let mut mode = CONSOLE_MODE::default();
    // SAFETY: `mode` is a valid place for the result; the call fails for a handle that is not a
    // console screen buffer.
    if handle.is_invalid() || unsafe { GetConsoleMode(handle, &mut mode) }.is_err() {
        return false;
    }
    if mode.contains(ENABLE_VIRTUAL_TERMINAL_PROCESSING) {
        return true;
    }
    // SAFETY: `handle` is a console screen buffer (checked above); the mode only adds a flag.
    unsafe { SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) }.is_ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::os::windows::io::AsRawHandle;

    use super::*;

    #[test]
    fn a_pipe_is_usable_and_not_a_console() {
        let (reader, writer) = std::io::pipe().unwrap();
        let handle = HANDLE(writer.as_raw_handle());
        assert!(is_usable(handle));
        assert!(!is_console(handle));
        assert!(!enable_colours(handle), "colours are only switched on for a console");
        drop(reader);
    }

    #[test]
    fn a_file_is_usable() {
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        assert!(is_usable(HANDLE(file.as_raw_handle())));
    }

    #[test]
    fn no_handle_is_not_usable() {
        assert!(!is_usable(HANDLE::default()));
        assert!(!is_usable(HANDLE(-1isize as *mut _)));
    }
}
