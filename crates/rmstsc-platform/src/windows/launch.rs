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
pub(crate) fn command_line(program: &OsStr, args: &[OsString]) -> OsString {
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

/// The test binary's own helper modes, which the launch tests start in another session or under
/// another token. Each acts only when its working directory holds the launching test's request
/// file with that helper's own first line, so running one by name, or every ignored test, does
/// nothing.
#[cfg(test)]
mod launch_helper {
    use std::io::{Read as _, Write as _};
    use std::time::{Duration, Instant};

    use crate::pipe::PipeClientEnd;
    use crate::session::Sid;

    pub(super) const REQUEST_FILE: &str = "rmstsc-launch-helper.request";

    /// A helper: the test that is its entry point, and the first line its request must have.
    pub(crate) struct Helper {
        pub test_name: &'static str,
        pub magic: &'static str,
    }

    /// Reports the account, session, desktop and environment it got.
    pub(crate) const IDENTITY: Helper = Helper {
        test_name: "windows::launch::launch_helper::launched_helper_reports_its_identity",
        magic: "rmstsc-launch-helper 1",
    };

    /// Also captures the screen and encodes it, as the server does.
    pub(crate) const CAPTURE: Helper = Helper {
        test_name: "windows::launch::launch_helper::launched_helper_captures_and_encodes_the_screen",
        magic: "rmstsc-capture-helper 1",
    };

    /// The link to the launching test, if this process was started by one with `magic`: the pipe
    /// (checked to belong to the launching process) and the name of the variable to look for.
    fn link_to_parent(magic: &str) -> Option<(PipeClientEnd, String)> {
        let request = std::fs::read_to_string(REQUEST_FILE).ok()?;
        let mut lines = request.lines();
        if lines.next() != Some(magic) {
            return None;
        }
        let (Some(pipe), Some(parent), Some(marker)) = (lines.next(), lines.next(), lines.next()) else {
            panic!("an incomplete request");
        };
        let parent: u32 = parent.parse().expect("the parent's process id");
        let link = PipeClientEnd::connect(pipe, Duration::from_secs(30)).expect("the launching test's pipe");
        assert_eq!(link.server_process_id().expect("the pipe's server"), parent, "the pipe belongs to the launching test");
        Some((link, marker.to_owned()))
    }

    /// Writes `key=value` as one line of the report; line breaks in the value become spaces.
    fn put(link: &mut PipeClientEnd, key: &str, value: impl std::fmt::Display) {
        let value = value.to_string().replace(['\r', '\n'], " ");
        link.write_all(format!("{key}={value}\n").as_bytes()).expect("the report");
    }

    /// The first lines of every report: who and where this process is.
    fn put_identity(link: &mut PipeClientEnd, marker: &str) {
        let present = |name: &str| if std::env::var_os(name).is_some() { "present" } else { "absent" };
        put(link, "sid", Sid::current_user().expect("this process's account"));
        put(link, "session", crate::session::current_session_id().expect("this process's session"));
        put(link, "desktop", crate::windows::session::thread_desktop_name().unwrap_or_default());
        put(link, "marker", present(marker));
        put(link, "systemroot", present("SystemRoot"));
    }

    /// Ends the report, then stays alive until the test has looked and closes the pipe.
    fn finish(mut link: PipeClientEnd) {
        link.write_all(b"end\n").expect("the report");
        let mut rest = Vec::new();
        let _ = link.read_to_end(&mut rest);
    }

    #[test]
    #[ignore = "helper mode of the launch tests: they start it; without their request file in the working directory it does nothing"]
    fn launched_helper_reports_its_identity() {
        let Some((mut link, marker)) = link_to_parent(IDENTITY.magic) else { return };
        put_identity(&mut link, &marker);
        finish(link);
    }

    /// After its identity, in order, each step's result or error text (never a panic, so one run
    /// tells how far it got): attaching to the input desktop, opening the capture as the server
    /// does (`ScreenCapture::open`), the first frame (the first acquire after opening brings the
    /// whole picture; no input is sent), the GPU encoder on the capture's device as the server
    /// opens it (`GpuEncoder::for_capture`, `EncoderChoice::Auto`, the display's size), and one key
    /// frame of the latest picture.
    #[test]
    #[ignore = "helper mode of the capture tests: they start it; without their request file in the working directory it does nothing"]
    fn launched_helper_captures_and_encodes_the_screen() {
        use windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC;

        use crate::capture::{CaptureError, CaptureEvent, ScreenCapture};
        use crate::encode::{EncoderChoice, GpuEncoder};

        let Some((mut link, marker)) = link_to_parent(CAPTURE.magic) else { return };
        put_identity(&mut link, &marker);
        match crate::session::desktop::attach_to_input_desktop() {
            Ok(desktop) => put(&mut link, "attach", format!("{desktop:?}")),
            Err(e) => put(&mut link, "attach_error", e),
        }
        let mut capture = match ScreenCapture::open() {
            Ok(capture) => capture,
            Err(e) => {
                put(&mut link, "capture_error", &e);
                if let CaptureError::Refused(refusal) = e {
                    put(&mut link, "capture_refused", refusal);
                }
                return finish(link);
            }
        };
        let output = capture.output().clone();
        put(&mut link, "capture", "open");
        put(&mut link, "display", &output.name);
        put(&mut link, "display_size", format!("{}x{}", output.width, output.height));

        let started = Instant::now();
        let mut last_unavailable = None;
        let mut frame_size = None;
        while frame_size.is_none() && started.elapsed() < Duration::from_secs(10) {
            match capture.next_frame(Duration::from_millis(200)) {
                Ok(CaptureEvent::Frame(frame)) if frame.info().desktop_updated => {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    // SAFETY: the texture of a frame that is held while it is looked at.
                    unsafe { frame.gpu().d3d11_texture().GetDesc(&mut desc) };
                    frame_size = Some((desc.Width, desc.Height));
                }
                Ok(CaptureEvent::Unavailable(e)) => last_unavailable = Some(e),
                Ok(_) => {}
                Err(e) => {
                    last_unavailable = Some(e);
                    break;
                }
            }
        }
        match frame_size {
            Some((width, height)) => {
                put(&mut link, "frame", "yes");
                put(&mut link, "frame_size", format!("{width}x{height}"));
                put(&mut link, "frame_after_ms", started.elapsed().as_millis());
            }
            None => {
                put(&mut link, "frame", "no");
                if let Some(e) = last_unavailable {
                    put(&mut link, "frame_error", &e);
                    if let CaptureError::Refused(refusal) = e {
                        put(&mut link, "capture_refused", refusal);
                    }
                }
                return finish(link);
            }
        }

        let Some(device) = capture.gpu_device() else {
            put(&mut link, "encoder_error", "the capture has no GPU device");
            return finish(link);
        };
        let mut encoder = match GpuEncoder::for_capture(&device, output.width, output.height, EncoderChoice::Auto) {
            Ok(encoder) => encoder,
            Err(e) => {
                put(&mut link, "encoder_error", e);
                return finish(link);
            }
        };
        let info = encoder.info().clone();
        put(&mut link, "encoder", &info);
        put(&mut link, "encoder_hardware", info.hardware);
        put(&mut link, "encoder_gpu_input", info.gpu_input);
        match encoder.encode(capture.latest_gpu(), true, 22) {
            Ok(frame) => {
                put(&mut link, "encoded_bytes", frame.data.len());
                put(&mut link, "encoded_key", frame.key);
                put(&mut link, "encode_ms", format!("{:.1}", (frame.convert + frame.encode).as_secs_f64() * 1000.0));
            }
            Err(e) => put(&mut link, "encode_error", e),
        }
        finish(link);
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

    use super::launch_helper::{CAPTURE, Helper, IDENTITY, REQUEST_FILE};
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

    /// Starts `helper` with `start(program, args, working directory)`, links to it over a pipe
    /// that admits `clients`, and reads its report.
    pub(crate) fn run_helper(
        helper: &Helper,
        clients: &[Sid],
        start: impl FnOnce(&Path, Vec<OsString>, &Path) -> io::Result<Launched>,
    ) -> Report {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let exe = std::env::current_exe().expect("the test binary");
        // Beside the binary, where the helper's account may read (not this account's temp folder).
        let dir: PathBuf = exe.parent().expect("a folder").join(format!("launch-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("the working folder");
        let pipe = format!("rmstsc-launch-test-{}-{n}", std::process::id());
        let marker = parent_only_variable();
        std::fs::write(dir.join(REQUEST_FILE), format!("{}\n{pipe}\n{}\n{marker}\n", helper.magic, std::process::id())).expect("request");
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

        let args = ["--exact", helper.test_name, "--ignored", "--test-threads=1"].map(OsString::from).to_vec();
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

    /// Prints the capture helper's report in full, then checks it: run as `sid` in `session`,
    /// capture opened and a frame of non-zero size arrived. `false` (after printing SKIPPED and
    /// the reason) when Windows refused capture: the display asleep, or for an account other than
    /// SYSTEM the lock screen or a UAC prompt in front.
    pub(crate) fn check_capture(report: &Report, sid: &Sid, session: u32) -> bool {
        let mut lines: Vec<_> = report.fields.iter().map(|(k, v)| format!("  {k}={v}")).collect();
        lines.sort();
        println!("the capture helper's report:\n{}", lines.join("\n"));
        println!("  (seen by the pipe: session {}, exit code {:?})", report.client_session, report.exit_code);
        assert_eq!(report.get("sid"), sid.to_string(), "the helper's account");
        assert_eq!(report.get("session"), session.to_string(), "the helper's session");
        assert_eq!(report.client_session, session);
        assert!(!report.inherited_handle, "no handle reaches the program");
        if !report.get("capture_refused").is_empty() {
            println!("SKIPPED: Windows refused to duplicate the screen: {}", report.get("capture_refused"));
            return false;
        }
        assert_eq!(report.get("capture"), "open", "capture opened: {}", report.get("capture_error"));
        assert_eq!(report.get("frame"), "yes", "a first frame arrived: {}", report.get("frame_error"));
        let size = report.get("frame_size");
        let (width, height) = size.split_once('x').expect("a frame size");
        assert!(width.parse::<u32>().is_ok_and(|w| w > 0) && height.parse::<u32>().is_ok_and(|h| h > 0), "frame size {size}");
        assert_eq!(report.exit_code, Some(0), "the helper passed");
        true
    }

    /// The capture helper started with this account's own token in this session: the path the
    /// SYSTEM test takes, without the privileges. Skipped, as the capture tests are, where this
    /// session cannot be captured (SSH, a disconnected session) or Windows refuses it (the lock
    /// screen, the display asleep).
    #[test]
    fn capture_works_in_a_program_started_with_this_accounts_token() {
        if crate::windows::capture::check_interactive().is_err() {
            eprintln!("SKIPPED: this process does not run in an interactive session");
            return;
        }
        let session = crate::session::current_session_id().expect("this session");
        let me = Sid::current_user().expect("this account");
        let report = run_helper(&CAPTURE, &[], |exe, args, dir| {
            let spec = Launch::new(exe, session, RunAs::System).args(args).current_dir(dir);
            let token = own_primary_token()?;
            Ok(Launched { inner: start_with_token(&token, &spec)? })
        });
        check_capture(&report, &me, session);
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
        let report = run_helper(&IDENTITY, &[], |exe, args, dir| {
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
            let spec = Launch::new(&exe, session, run_as).args(["--exact", IDENTITY.test_name, "--ignored"]);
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
    use super::launch_helper::{CAPTURE, IDENTITY};
    use super::tests::{check_capture, run_helper};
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
            run_helper(&IDENTITY, &[], |exe, args, dir| Launch::new(exe, console, RunAs::System).args(args).current_dir(dir).start());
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
        let report = run_helper(&IDENTITY, std::slice::from_ref(&user.sid), |exe, args, dir| {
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

    /// The check stage 1 rests on: Desktop Duplication and the GPU encoder in a process that runs
    /// as SYSTEM, started from session 0 into the console session, on the user's desktop.
    #[test]
    #[ignore = "needs SYSTEM in session 0 and a user at the console: run by `just system-test` on nuck10"]
    fn capture_works_as_system_in_the_console_session() {
        let console = console();
        let report = run_helper(&CAPTURE, &[], |exe, args, dir| {
            Launch::new(exe, console, RunAs::System).args(args).desktop(r"winsta0\default").current_dir(dir).start()
        });
        check_capture(&report, &Sid::local_system(), console);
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
