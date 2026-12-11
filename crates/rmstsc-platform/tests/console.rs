//! `console::attach_to_parent` in real processes: this test binary runs itself again as a child
//! (selected by `ROLE`), so each case has its own standard handles and console.
#![allow(clippy::unwrap_used)]

use std::process::{Command, Stdio};

use rmstsc_platform::console::{ConsoleAttach, attach_to_parent};

/// Set in a child to the part it plays; the `child` test does nothing without it.
const ROLE: &str = "RMSTSC_CONSOLE_TEST_ROLE";

/// Runs this test binary's `child` test with `role`.
fn spawn_child(role: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "child", "--nocapture", "--test-threads=1", "-q"]).env(ROLE, role);
    command
}

#[test]
fn child() {
    let Ok(role) = std::env::var(ROLE) else { return };
    match role.as_str() {
        "report" => report(),
        #[cfg(windows)]
        "relay" => windows_children::relay(),
        #[cfg(windows)]
        "relay-detached" => windows_children::relay_detached(),
        #[cfg(windows)]
        "without-stdout" => windows_children::without_stdout(),
        other => panic!("unknown role {other}"),
    }
}

/// Attaches and reports the outcome on both streams, and whether their handles changed.
fn report() {
    let handles = || {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            (std::io::stdout().as_raw_handle() as usize, std::io::stderr().as_raw_handle() as usize)
        }
        #[cfg(not(windows))]
        {
            use std::os::fd::AsRawFd;
            (std::io::stdout().as_raw_fd() as usize, std::io::stderr().as_raw_fd() as usize)
        }
    };
    let before = handles();
    let outcome = attach_to_parent();
    let unchanged = before == handles();
    println!("stdout: {outcome:?} unchanged={unchanged}");
    eprintln!("stderr: {outcome:?} unchanged={unchanged}");
}

#[test]
fn streams_redirected_to_pipes_are_left_alone() {
    let output = spawn_child("report").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = format!("{:?} unchanged=true", ConsoleAttach::AlreadyHad);
    assert!(stdout.contains(&format!("stdout: {expected}")), "stdout: {stdout}");
    assert!(stderr.contains(&format!("stderr: {expected}")), "stderr: {stderr}");
}

#[test]
fn streams_redirected_to_files_are_left_alone() {
    let dir = std::env::temp_dir().join(format!("rmstsc-console-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (out_path, err_path) = (dir.join("out.txt"), dir.join("err.txt"));
    let status = spawn_child("report")
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&out_path).unwrap())
        .stderr(std::fs::File::create(&err_path).unwrap())
        .status()
        .unwrap();
    let stdout = std::fs::read_to_string(&out_path).unwrap();
    let stderr = std::fs::read_to_string(&err_path).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(status.success());
    let expected = format!("{:?} unchanged=true", ConsoleAttach::AlreadyHad);
    assert!(stdout.contains(&format!("stdout: {expected}")), "stdout: {stdout}");
    assert!(stderr.contains(&format!("stderr: {expected}")), "stderr: {stderr}");
}

/// A stream without a handle gets the parent's console; the piped stream keeps its pipe.
#[cfg(windows)]
#[test]
fn a_missing_stream_gets_the_parents_console() {
    // The relay gets a console of its own (hidden), so the result does not depend on whether the
    // test runner has one.
    use std::os::windows::process::CommandExt as _;
    let hidden_console = windows::Win32::System::Threading::CREATE_NO_WINDOW.0;
    let output = spawn_child("relay")
        .creation_flags(hidden_console)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = format!("{:?}", ConsoleAttach::Attached { stdout: true, stderr: false });
    assert!(stderr.contains(&format!("outcome: {expected}")), "stderr: {stderr}");
    assert!(stderr.contains("stdout is a console with colours: true"), "stderr: {stderr}");
    assert!(stderr.contains("stderr unchanged: true"), "stderr: {stderr}");
}

/// Without a console in the parent nothing changes, and no console is created.
#[cfg(windows)]
#[test]
fn without_a_parent_console_nothing_changes() {
    use std::os::windows::process::CommandExt as _;
    let no_console = windows::Win32::System::Threading::DETACHED_PROCESS.0;
    let output = spawn_child("relay-detached")
        .creation_flags(no_console)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!("outcome: {:?}", ConsoleAttach::NoParentConsole)), "stderr: {stderr}");
    assert!(stderr.contains("stdout is a console with colours: false"), "stderr: {stderr}");
    assert!(stderr.contains("has a console: false"), "stderr: {stderr}");
    assert!(stderr.contains("stderr unchanged: true"), "stderr: {stderr}");
}

#[cfg(windows)]
mod windows_children {
    use std::io::Write as _;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt as _;
    use std::process::Stdio;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, FreeConsole, GetConsoleCP, GetConsoleMode,
        GetStdHandle, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows::Win32::System::Threading::DETACHED_PROCESS;

    use super::spawn_child;

    /// Runs `without-stdout` as its child, which inherits this process's console: the test starts
    /// this process with a hidden console of its own.
    pub fn relay() {
        run_without_stdout(0);
    }

    /// Like `relay`, but neither this process (started detached by the test) nor its child has a
    /// console.
    pub fn relay_detached() {
        run_without_stdout(DETACHED_PROCESS.0);
    }

    fn run_without_stdout(flags: u32) {
        let status = spawn_child("without-stdout")
            .creation_flags(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Leaves its console, drops its standard output handle (as a GUI-subsystem program started from
    /// a terminal has none), attaches, and reports on standard error, a pipe that must stay as is.
    pub fn without_stdout() {
        // SAFETY: no arguments; detaching from the console (if any) only affects this process.
        let _ = unsafe { FreeConsole() };
        // SAFETY: a null handle is what a GUI-subsystem program has when started without one; it
        // only changes this process's standard handle table.
        unsafe { SetStdHandle(STD_OUTPUT_HANDLE, HANDLE::default()) }.unwrap();
        let stderr_before = std::io::stderr().as_raw_handle() as usize;
        let outcome = super::attach_to_parent();
        let stderr_unchanged = stderr_before == std::io::stderr().as_raw_handle() as usize;
        // SAFETY: only reads the process's standard handle table.
        let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }.unwrap_or_default();
        let mut mode = CONSOLE_MODE::default();
        // SAFETY: `mode` is a valid place for the result; fails for a handle that is not a console.
        let console = !stdout.is_invalid() && unsafe { GetConsoleMode(stdout, &mut mode) }.is_ok();
        let colours = console && mode.contains(ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        // SAFETY: no arguments; fails (returns 0) when the process has no console.
        let has_console = unsafe { GetConsoleCP() } != 0;
        // Something written to standard output now must not fail.
        std::io::stdout().write_all(b"to the console\n").unwrap();
        eprintln!("outcome: {outcome:?}");
        eprintln!("stdout is a console with colours: {}", console && colours);
        eprintln!("has a console: {has_console}");
        eprintln!("stderr unchanged: {stderr_unchanged}");
    }
}
