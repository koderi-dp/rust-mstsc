//! Starting a program in a session on Windows, for `crate::session::launch`.
//!
//! - As SYSTEM: this process's token duplicated as a primary token, its session set with
//!   `SetTokenInformation(TokenSessionId)` (needs `SeTcbPrivilege`).
//! - As the session's user: `WTSQueryUserToken` (needs `SeTcbPrivilege` too).
//! - Then `CreateProcessAsUserW` (needs `SeAssignPrimaryTokenPrivilege` for a token that is not
//!   derived from the caller's), with `bInheritHandles` false, an environment block made by
//!   `CreateEnvironmentBlock` for the token with nothing taken from this process, the desktop
//!   named in `STARTUPINFOW`, and no console window.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::io::{AsRawHandle as _, OwnedHandle};
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_PRIVILEGE_NOT_HELD, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityIdentification, SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary,
    TokenSessionId,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, INFINITE,
    OpenProcessToken, PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use crate::session::launch::{Launch, RunAs};
use crate::windows::session::{io_error, is_win32, owned, wide};

/// An OS error, with a missing privilege reported as `PermissionDenied` (std leaves it
/// uncategorised).
fn launch_error(error: &windows::core::Error) -> io::Error {
    if is_win32(error, ERROR_PRIVILEGE_NOT_HELD) {
        io::Error::new(io::ErrorKind::PermissionDenied, "a privilege only SYSTEM holds is needed")
    } else {
        io_error(error)
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// A started process, ended on drop if it still runs.
pub struct Process {
    process: OwnedHandle,
    id: u32,
}

impl Process {
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<u32>> {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE - 1).min(INFINITE - 1);
        // SAFETY: the process handle is open; no pointers.
        let waited = unsafe { WaitForSingleObject(raw(&self.process), ms) };
        if waited == WAIT_TIMEOUT {
            return Ok(None);
        }
        if waited != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        let mut code = 0u32;
        // SAFETY: the process handle is open; `code` is a valid place for the exit code.
        unsafe { GetExitCodeProcess(raw(&self.process), &mut code) }.map_err(|e| io_error(&e))?;
        Ok(Some(code))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.wait_timeout(Duration::ZERO), Ok(None)) {
            // SAFETY: the process handle is open (with PROCESS_TERMINATE, as CreateProcess gives
            // it); no pointers.
            let _ = unsafe { TerminateProcess(raw(&self.process), 1) };
        }
    }
}

pub fn start(spec: &Launch) -> io::Result<Process> {
    let token = match spec.run_as {
        RunAs::System => system_token(spec.session)?,
        RunAs::SessionUser => user_token(spec.session)?,
    };
    start_with_token(&token, spec)
}

/// This process's token, duplicated as a primary token.
fn own_primary_token() -> io::Result<OwnedHandle> {
    let mut own = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns a pseudo handle that needs no closing; `own` is a valid
    // place for the token handle, owned right after.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut own) }.map_err(|e| launch_error(&e))?;
    // SAFETY: OpenProcessToken succeeded: a new handle that only we own.
    let own = unsafe { owned(own) };
    let mut duplicate = HANDLE::default();
    // SAFETY: `own` is open with TOKEN_DUPLICATE; `duplicate` is a valid place for the new handle,
    // owned right after.
    unsafe { DuplicateTokenEx(raw(&own), TOKEN_ALL_ACCESS, None, SecurityIdentification, TokenPrimary, &mut duplicate) }
        .map_err(|e| launch_error(&e))?;
    // SAFETY: DuplicateTokenEx succeeded: a new handle that only we own.
    Ok(unsafe { owned(duplicate) })
}

/// SYSTEM's token (this process's, which must be SYSTEM's) moved to `session`.
fn system_token(session: u32) -> io::Result<OwnedHandle> {
    let token = own_primary_token()?;
    // SAFETY: the token is open with TOKEN_ALL_ACCESS (TOKEN_ADJUST_SESSIONID among it); the value
    // is a `u32` that outlives the call, of the size passed.
    unsafe {
        SetTokenInformation(raw(&token), TokenSessionId, std::ptr::from_ref(&session).cast(), size_of::<u32>() as u32)
    }
    .map_err(|e| launch_error(&e))?;
    Ok(token)
}

/// The token of the user logged on in `session`.
fn user_token(session: u32) -> io::Result<OwnedHandle> {
    let mut token = HANDLE::default();
    // SAFETY: `token` is a valid place for the handle, owned right after.
    unsafe { WTSQueryUserToken(session, &mut token) }.map_err(|e| launch_error(&e))?;
    // SAFETY: WTSQueryUserToken succeeded: a new primary token handle that only we own.
    Ok(unsafe { owned(token) })
}

/// An environment block made for a token, destroyed on drop.
struct Environment(*mut core::ffi::c_void);

impl Environment {
    fn for_token(token: &OwnedHandle) -> io::Result<Self> {
        let mut block = std::ptr::null_mut();
        // SAFETY: `block` is a valid place for the pointer, which `Environment` frees; the token is
        // open with TOKEN_QUERY and TOKEN_DUPLICATE; `false`: nothing from this process's
        // environment.
        unsafe { CreateEnvironmentBlock(&mut block, Some(raw(token)), false) }.map_err(|e| launch_error(&e))?;
        Ok(Self(block))
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        // SAFETY: the block came from CreateEnvironmentBlock and is destroyed once, here.
        let _ = unsafe { DestroyEnvironmentBlock(self.0) };
    }
}

/// Starts `spec`'s program with `token`, in the token's session (`spec.session` is applied by the
/// caller when it makes the token).
pub(crate) fn start_with_token(token: &OwnedHandle, spec: &Launch) -> io::Result<Process> {
    let environment = Environment::for_token(token)?;
    let program = wide(spec.program.as_os_str())?;
    let mut command_line = wide(&command_line(spec.program.as_os_str(), &spec.args))?;
    let mut desktop = wide(spec.desktop.as_ref())?;
    let current_dir = spec.current_dir.as_ref().map(|d| wide(d.as_os_str())).transpose()?;
    let startup = STARTUPINFOW {
        cb: u32::try_from(size_of::<STARTUPINFOW>()).unwrap_or(0),
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: every string is NUL-terminated UTF-16 and outlives the call, the command line
    // writable as the call requires; the environment block is a Unicode block (flag set) that
    // outlives the call; `startup` and `info` are valid. No handles are inherited. The two
    // handles returned are owned right after.
    unsafe {
        CreateProcessAsUserW(
            Some(raw(token)),
            PCWSTR(program.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            Some(environment.0.cast_const()),
            current_dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            &startup,
            &mut info,
        )
    }
    .map_err(|e| launch_error(&e))?;
    // SAFETY: CreateProcessAsUserW succeeded: both handles are new and only we own them.
    let (process, thread) = unsafe { (owned(info.hProcess), owned(info.hThread)) };
    drop(thread);
    Ok(Process { process, id: info.dwProcessId })
}

/// The command line: the program, then each argument, quoted so that `CommandLineToArgvW` and the
/// C runtime split it back into the same arguments.
fn command_line(program: &OsStr, args: &[OsString]) -> OsString {
    let mut line = OsString::from("\"");
    line.push(program);
    line.push("\"");
    for arg in args {
        line.push(" ");
        line.push(quote(&arg.to_string_lossy()));
    }
    line
}

fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return arg.to_owned();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, and the quote escaped.
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(c);
                backslashes = 0;
            }
        }
    }
    // Backslashes before the closing quote are doubled.
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

/// The test binary's own helper mode, which the launch tests start in another session or under
/// another token. It acts only when its working directory holds the launching test's request
/// file, so running it by name, or every ignored test, does nothing.
#[cfg(test)]
mod launch_helper {
    use std::io::{Read as _, Write as _};
    use std::time::Duration;

    use crate::pipe::PipeClientEnd;
    use crate::session::Sid;

    pub(super) const REQUEST_FILE: &str = "rmstsc-launch-helper.request";
    pub(super) const MAGIC: &str = "rmstsc-launch-helper 1";
    pub(super) const TEST_NAME: &str = "windows::launch::launch_helper::launched_helper_reports_its_identity";

    #[test]
    #[ignore = "helper mode of the launch tests: they start it; without their request file in the working directory it does nothing"]
    fn launched_helper_reports_its_identity() {
        let Ok(request) = std::fs::read_to_string(REQUEST_FILE) else { return };
        let mut lines = request.lines();
        if lines.next() != Some(MAGIC) {
            return;
        }
        let (Some(pipe), Some(parent), Some(marker)) = (lines.next(), lines.next(), lines.next()) else {
            panic!("an incomplete request");
        };
        let parent: u32 = parent.parse().expect("the parent's process id");
        let mut link = PipeClientEnd::connect(pipe, Duration::from_secs(30)).expect("the launching test's pipe");
        assert_eq!(link.server_process_id().expect("the pipe's server"), parent, "the pipe belongs to the launching test");
        let present = |name: &str| if std::env::var_os(name).is_some() { "present" } else { "absent" };
        let report = format!(
            "sid={}\nsession={}\ndesktop={}\nmarker={}\nsystemroot={}\nend\n",
            Sid::current_user().expect("this process's account"),
            crate::session::current_session_id().expect("this process's session"),
            crate::windows::session::thread_desktop_name().unwrap_or_default(),
            present(marker),
            present("SystemRoot"),
        );
        link.write_all(report.as_bytes()).expect("the report");
        // Stay alive until the test has looked, then end when it closes the pipe.
        let mut rest = Vec::new();
        let _ = link.read_to_end(&mut rest);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::Read as _;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use windows::Win32::Foundation::{HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};

    use super::launch_helper::{MAGIC, REQUEST_FILE, TEST_NAME};
    use super::*;
    use crate::pipe::{Instances, PipeListener};
    use crate::session::Sid;
    use crate::session::launch::Launched;

    /// What the helper reported, and what the test saw of it.
    pub(crate) struct Report {
        pub fields: HashMap<String, String>,
        /// The session the pipe saw the helper's process in.
        pub client_session: u32,
        /// Whether the helper held a handle this process had marked inheritable.
        pub inherited_handle: bool,
        pub exit_code: Option<u32>,
    }

    impl Report {
        pub fn get(&self, key: &str) -> &str {
            self.fields.get(key).map_or("", String::as_str)
        }
    }

    /// A variable this process has and a fresh environment block lacks: the one `just
    /// system-test` sets, or one of cargo's.
    fn parent_only_variable() -> &'static str {
        ["RMSTSC_SYSTEM_TEST", "CARGO_MANIFEST_DIR", "CARGO_PKG_NAME"]
            .into_iter()
            .find(|name| std::env::var_os(name).is_some())
            .expect("the test needs a variable of its own to look for")
    }

    /// Starts the helper with `start(program, args, working directory)`, links to it over a pipe
    /// that admits `clients`, and reads its report.
    pub(crate) fn run_helper(clients: &[Sid], start: impl FnOnce(&Path, Vec<OsString>, &Path) -> io::Result<Launched>) -> Report {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let exe = std::env::current_exe().expect("the test binary");
        // Beside the binary, where the helper's account may read (not this account's temp folder).
        let dir: PathBuf = exe.parent().expect("a folder").join(format!("launch-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("the working folder");
        let pipe = format!("rmstsc-launch-test-{}-{n}", std::process::id());
        let marker = parent_only_variable();
        std::fs::write(dir.join(REQUEST_FILE), format!("{MAGIC}\n{pipe}\n{}\n{marker}\n", std::process::id())).expect("request");
        let mut listener = PipeListener::create(&pipe, clients, Instances::Single).expect("the helper's pipe");

        // An inheritable handle: the write end of an anonymous pipe, open only here. If the helper
        // inherited it, the read end would see a writer after this process closed its own.
        let mut read = HANDLE::default();
        let mut write = HANDLE::default();
        let inheritable = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        // SAFETY: `read` and `write` are valid places for the handles, owned right after;
        // `inheritable` outlives the call.
        unsafe { CreatePipe(&mut read, &mut write, Some(&inheritable), 0) }.expect("CreatePipe");
        // SAFETY: CreatePipe succeeded: two new handles only we own.
        let (read, write) = unsafe { (owned(read), owned(write)) };
        // SAFETY: `read` is open; only its inherit flag changes.
        unsafe { SetHandleInformation(raw(&read), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }.expect("read end not inherited");

        let args = ["--exact", TEST_NAME, "--ignored", "--test-threads=1"].map(OsString::from).to_vec();
        let child = start(&exe, args, &dir).expect("the helper starts");
        drop(write);

        let mut link = match listener.accept_timeout(Duration::from_secs(60)) {
            Ok(link) => link,
            Err(e) => panic!("the helper did not connect ({e}); its exit code: {:?}", child.try_wait()),
        };
        assert_eq!(link.client_process_id().expect("the client's process"), child.id(), "the helper is the client");
        let client_session = link.client_session_id().expect("the client's session");
        let mut text = String::new();
        while !text.ends_with("end\n") {
            let mut chunk = [0u8; 512];
            let n = link.read(&mut chunk).expect("the report");
            assert!(n > 0, "the helper closed the pipe before its report ended: {text:?}");
            text.push_str(&String::from_utf8_lossy(&chunk[..n]));
        }
        // SAFETY: `read` is open; only counts are asked for, no buffer.
        let peeked = unsafe { PeekNamedPipe(raw(&read), None, 0, None, None, None) };
        assert_eq!(child.try_wait().expect("asked"), None, "the helper is still running while the handle is looked at");
        drop(link);
        let exit_code = child.wait_timeout(Duration::from_secs(30)).expect("waited");
        let _ = std::fs::remove_dir_all(&dir);
        let fields = text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
        Report { fields, client_session, inherited_handle: peeked.is_ok(), exit_code }
    }

    #[test]
    fn arguments_are_quoted_for_the_c_runtime() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote(""), "\"\"");
        assert_eq!(quote("two words"), "\"two words\"");
        assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote(r"C:\plain\path"), r"C:\plain\path");
        let line = command_line(OsStr::new(r"C:\a b\x.exe"), &[OsString::from("--exact"), OsString::from("a b")]);
        assert_eq!(line, OsString::from(r#""C:\a b\x.exe" --exact "a b""#));
    }

    #[test]
    fn a_launched_program_inherits_no_handles_and_no_variables() {
        // This account's own token in this session: what the SYSTEM tests do in another session,
        // without the privileges.
        let session = crate::session::current_session_id().expect("this session");
        let me = Sid::current_user().expect("this account");
        let report = run_helper(&[], |exe, args, dir| {
            let spec = Launch::new(exe, session, RunAs::System).args(args).current_dir(dir);
            let token = own_primary_token()?;
            Ok(Launched { inner: start_with_token(&token, &spec)? })
        });
        assert_eq!(report.get("sid"), me.to_string());
        assert_eq!(report.get("session"), session.to_string());
        assert_eq!(report.client_session, session);
        assert!(report.get("desktop").eq_ignore_ascii_case("Default"), "desktop {:?}", report.get("desktop"));
        assert_eq!(report.get("marker"), "absent", "no variable of this process reaches the program");
        assert_eq!(report.get("systemroot"), "present", "the environment is built for the token");
        assert!(!report.inherited_handle, "no handle reaches the program");
        assert_eq!(report.exit_code, Some(0), "the helper passed");
    }

    #[test]
    fn an_ordinary_account_may_start_nothing_as_system_or_as_the_session_user() {
        if Sid::current_user().expect("this account") == Sid::local_system() {
            return;
        }
        let exe = std::env::current_exe().expect("the test binary");
        let session = crate::session::current_session_id().expect("this session");
        for run_as in [RunAs::System, RunAs::SessionUser] {
            // The helper by name: harmless even if it started (no request file in its folder).
            let spec = Launch::new(&exe, session, run_as).args(["--exact", TEST_NAME, "--ignored"]);
            let error = spec.start().err().map(|e| e.kind());
            assert_eq!(error, Some(io::ErrorKind::PermissionDenied), "{run_as:?}");
        }
    }

    #[test]
    fn a_dropped_program_is_ended() {
        let session = crate::session::current_session_id().expect("this session");
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot")).join(r"System32\cmd.exe");
        // `pause` waits for a key on a console that has none: it runs until ended.
        let spec = Launch::new(&cmd, session, RunAs::System).args(["/c", "pause"]);
        let token = own_primary_token().expect("own token");
        let process = start_with_token(&token, &spec).expect("started");
        let id = process.id();
        assert_eq!(process.wait_timeout(Duration::from_millis(200)).expect("waited"), None, "still running");
        // Keep a handle of our own to see it end after the drop.
        let watcher = {
            use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE};
            // SAFETY: no pointers; the handle returned is owned right after.
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, id) }.expect("open");
            // SAFETY: OpenProcess succeeded: a new handle only we own.
            Process { process: unsafe { owned(handle) }, id }
        };
        drop(process);
        assert_eq!(watcher.wait_timeout(Duration::from_secs(10)).expect("waited"), Some(1), "ended with exit code 1");
    }
}

/// Tests that need SYSTEM in session 0 and a user logged on at the console: `just system-test`
/// runs them on `nuck10` through a scheduled task. Ignored under `just test`.
#[cfg(test)]
mod system_tests {
    use super::tests::run_helper;
    use crate::session::launch::{Launch, RunAs};
    use crate::session::{Sid, console_session_id, current_session_id, session_info};

    fn console() -> u32 {
        assert_eq!(current_session_id().expect("this session"), 0, "run as SYSTEM in session 0 (just system-test)");
        assert_eq!(Sid::current_user().expect("this account"), Sid::local_system(), "run as SYSTEM");
        console_session_id().expect("asked").expect("a session at the console")
    }

    #[test]
    #[ignore = "needs SYSTEM in session 0 and a user at the console: run by `just system-test` on nuck10"]
    fn a_program_started_as_system_lands_in_the_console_session() {
        let console = console();
        let report =
            run_helper(&[], |exe, args, dir| Launch::new(exe, console, RunAs::System).args(args).current_dir(dir).start());
        assert_eq!(report.get("sid"), Sid::local_system().to_string());
        assert_eq!(report.get("session"), console.to_string());
        assert_eq!(report.client_session, console);
        assert!(report.get("desktop").eq_ignore_ascii_case("Default"), "desktop {:?}", report.get("desktop"));
        assert_eq!(report.get("marker"), "absent");
        assert!(!report.inherited_handle);
        assert_eq!(report.exit_code, Some(0), "the helper passed");
    }

    #[test]
    #[ignore = "needs SYSTEM in session 0 and a user at the console: run by `just system-test` on nuck10"]
    fn a_program_started_as_the_user_runs_as_that_user_and_inherits_nothing() {
        let console = console();
        let user = session_info(console).expect("the console session").user.expect("a user at the console");
        let report = run_helper(std::slice::from_ref(&user.sid), |exe, args, dir| {
            Launch::new(exe, console, RunAs::SessionUser).args(args).current_dir(dir).start()
        });
        assert_eq!(report.get("sid"), user.sid.to_string(), "runs as {}", user.name);
        assert_eq!(report.get("session"), console.to_string());
        assert_eq!(report.client_session, console);
        assert!(report.get("desktop").eq_ignore_ascii_case("Default"), "desktop {:?}", report.get("desktop"));
        assert_eq!(report.get("marker"), "absent", "no variable of the service reaches the program");
        assert_eq!(report.get("systemroot"), "present", "the environment is built for the user");
        assert!(!report.inherited_handle, "no handle of the service reaches the program");
        assert_eq!(report.exit_code, Some(0), "the helper passed");
    }

    #[test]
    #[ignore = "needs SYSTEM in session 0: run by `just system-test` on nuck10"]
    fn locking_from_session_zero_is_refused() {
        // Session 0 has no interactive desktop, so LockWorkStation fails there; never call it from
        // a user's session under `just test`, which would lock the machine.
        assert_eq!(current_session_id().expect("this session"), 0, "run in session 0 (just system-test)");
        assert!(crate::session::lock_workstation(0).is_err());
    }
}
