//! Sessions on Windows, for `crate::session` and `crate::session::desktop`: Remote Desktop
//! Services' session queries (`WTSQuerySessionInformationW` with `WTSSessionInfoEx`), session
//! change notifications on a message-only window, the input desktop, and the helpers the other
//! session modules (`launch`, `pipe`) share.

use std::cell::RefCell;
use std::io;
use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, GENERIC_ALL, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Security::{CheckTokenMembership, LookupAccountNameW, PSID, SID_NAME_USE};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_ALL_SESSIONS, ProcessIdToSessionId, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK, WTSFreeMemory,
    WTSGetActiveConsoleSessionId, WTSINFOEXW, WTSQuerySessionInformationW, WTSQueryUserToken, WTSRegisterSessionNotification,
    WTSSessionInfoEx, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, OpenInputDesktop, SetThreadDesktop,
};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG, PostQuitMessage,
    PostThreadMessageW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_DESTROY, WM_WTSSESSION_CHANGE, WNDCLASSW,
};
use windows::core::{PCWSTR, PWSTR, w};

use crate::session::desktop::InputDesktop;
use crate::session::{SessionChange, SessionInfo, SessionState, SessionUser, Sid};

/// A `windows` error as an `io::Error` whose kind matches the Win32 code (`PermissionDenied` for
/// access denied, `NotFound`, `BrokenPipe`, ...).
pub(crate) fn io_error(error: &windows::core::Error) -> io::Error {
    let code = u32::from_ne_bytes(error.code().0.to_ne_bytes());
    if code & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error(i32::try_from(code & 0xFFFF).unwrap_or(0))
    } else {
        io::Error::other(error.clone())
    }
}

/// Whether `error` is the Win32 error `code`.
pub(crate) fn is_win32(error: &windows::core::Error, code: windows::Win32::Foundation::WIN32_ERROR) -> bool {
    error.code() == code.to_hresult()
}

/// NUL-terminated UTF-16; an embedded NUL is an error rather than a shorter string.
pub(crate) fn wide(text: &std::ffi::OsStr) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt as _;
    let mut wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"));
    }
    wide.push(0);
    Ok(wide)
}

/// Takes ownership of a handle the OS just returned to this process.
///
/// # Safety
/// `handle` must be a valid, open handle that nothing else owns or closes.
pub(crate) unsafe fn owned(handle: HANDLE) -> OwnedHandle {
    // SAFETY: the caller guarantees the handle is open and owned by no one else.
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

/// The text of a fixed-size UTF-16 field, up to its first NUL.
fn text(field: &[u16]) -> String {
    let len = field.iter().position(|c| *c == 0).unwrap_or(field.len());
    String::from_utf16_lossy(&field[..len])
}

pub fn current_session_id() -> io::Result<u32> {
    let mut session = 0u32;
    // SAFETY: `session` is a valid place for the session id.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.map_err(|e| io_error(&e))?;
    Ok(session)
}

pub fn console_session_id() -> Option<u32> {
    // SAFETY: no arguments.
    let id = unsafe { WTSGetActiveConsoleSessionId() };
    (id != u32::MAX).then_some(id)
}

/// Memory that a `WTS*` function allocated, freed on drop.
struct WtsMemory(PWSTR);

impl Drop for WtsMemory {
    fn drop(&mut self) {
        // SAFETY: the pointer came from WTSQuerySessionInformationW, is freed only here, once.
        unsafe { WTSFreeMemory(self.0.0.cast()) };
    }
}

pub fn session_info(id: u32) -> io::Result<SessionInfo> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    // SAFETY: `buffer` and `bytes` are valid places for the results; the buffer is freed by
    // `WtsMemory`. A null server handle means this machine.
    unsafe { WTSQuerySessionInformationW(None, id, WTSSessionInfoEx, &mut buffer, &mut bytes) }.map_err(|e| io_error(&e))?;
    let memory = WtsMemory(buffer);
    if memory.0.is_null() || usize::try_from(bytes).unwrap_or(0) < size_of::<WTSINFOEXW>() {
        return Err(io::Error::other("WTSQuerySessionInformationW returned less than a WTSINFOEXW"));
    }
    // SAFETY: the buffer holds at least one WTSINFOEXW (checked above); memory from the WTS
    // allocator is aligned for any type; it is copied out before `memory` frees it.
    let info = unsafe { memory.0.0.cast::<WTSINFOEXW>().read() };
    drop(memory);
    if info.Level != 1 {
        return Err(io::Error::other("WTSQuerySessionInformationW returned an unknown level"));
    }
    // SAFETY: level 1 means the union holds `WTSInfoExLevel1`.
    let level1 = unsafe { info.Data.WTSInfoExLevel1 };
    let state = SessionState::from_raw(level1.SessionState.0)
        .ok_or_else(|| io::Error::other("WTSQuerySessionInformationW returned an unknown session state"))?;
    let locked = match u32::from_ne_bytes(level1.SessionFlags.to_ne_bytes()) {
        WTS_SESSIONSTATE_LOCK => Some(true),
        WTS_SESSIONSTATE_UNLOCK => Some(false),
        _ => None,
    };
    let user_name = text(&level1.UserName);
    let user = if user_name.is_empty() {
        None
    } else {
        let domain = text(&level1.DomainName);
        let name = if domain.is_empty() { user_name } else { format!("{domain}\\{user_name}") };
        Some(SessionUser { sid: session_user_sid(id, &name)?, name })
    };
    Ok(SessionInfo { id, state, user, locked })
}

/// The SID of the user of session `id`: from the session's token where this process may have it
/// (SYSTEM), otherwise by looking the account's name up.
fn session_user_sid(id: u32, name: &str) -> io::Result<Sid> {
    let mut token = HANDLE::default();
    // SAFETY: `token` is a valid place for the handle, owned below when the call succeeds.
    if unsafe { WTSQueryUserToken(id, &mut token) }.is_ok() {
        // SAFETY: WTSQueryUserToken succeeded, so `token` is a new handle that only we own.
        let token = unsafe { owned(token) };
        use std::os::windows::io::AsRawHandle as _;
        return Sid::from_bytes(crate::windows::logon::user_sid(HANDLE(token.as_raw_handle()))?);
    }
    lookup_account_sid(name)
}

/// The SID of an account, by name (`DOMAIN\user`).
fn lookup_account_sid(name: &str) -> io::Result<Sid> {
    let name = wide(name.as_ref())?;
    // SECURITY_MAX_SID_SIZE is 68 bytes; `u32` storage keeps the SID aligned.
    let mut sid = [0u32; 17];
    let mut sid_len = u32::try_from(size_of_val(&sid)).unwrap_or(68);
    let mut domain = [0u16; 256];
    let mut domain_len = u32::try_from(domain.len()).unwrap_or(0);
    let mut kind = SID_NAME_USE::default();
    // SAFETY: the name is NUL-terminated UTF-16; the SID and domain buffers are writable for the
    // sizes passed, which the call updates; all outlive the call.
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
    }
    .map_err(|e| io_error(&e))?;
    // The size is not updated on success; the SID's own sub-authority count gives its length.
    let bytes: Vec<u8> = sid.iter().flat_map(|w| w.to_ne_bytes()).collect();
    let len = (8 + 4 * usize::from(bytes[1])).min(bytes.len());
    Sid::from_bytes(bytes[..len].to_vec())
}

/// `SERVICE` (`S-1-5-6`), the group the service manager puts into every service's token.
const SERVICE_SID: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 6, 0, 0, 0];

pub fn is_service_in_session_zero() -> io::Result<bool> {
    if current_session_id()? != 0 {
        return Ok(false);
    }
    let mut sid = SERVICE_SID;
    let mut member = windows::core::BOOL::default();
    // SAFETY: `sid` is a well-formed SID that outlives the call and is only read; with no token
    // the call checks this thread's (or process's) token; `member` is a valid place for the answer.
    unsafe { CheckTokenMembership(None, PSID(sid.as_mut_ptr().cast()), &mut member) }.map_err(|e| io_error(&e))?;
    Ok(member.as_bool())
}

pub fn lock_workstation(id: u32) -> io::Result<()> {
    if id != current_session_id()? {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a session's workstation can be locked only by a process inside that session",
        ));
    }
    // SAFETY: no arguments.
    unsafe { LockWorkStation() }.map_err(|e| io_error(&e))
}

/// A desktop handle, closed on drop.
struct Desktop(HDESK);

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenInputDesktop, is owned by this value alone and is closed
        // only here, after no thread of ours is attached to it any more (it fails harmlessly
        // otherwise).
        let _ = unsafe { CloseDesktop(self.0) };
    }
}

thread_local! {
    /// The desktop this thread was attached to by `attach_to_input_desktop`: a desktop handle may
    /// not be closed while a thread uses it.
    static ATTACHED: RefCell<Option<Desktop>> = const { RefCell::new(None) };
}

pub fn attach_to_input_desktop() -> io::Result<InputDesktop> {
    // SAFETY: no pointers; the handle returned is owned by `Desktop`.
    let desktop = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0)) }
        .map_err(|e| io_error(&e))?;
    let desktop = Desktop(desktop);
    let name = crate::windows::capture::desktop_name(HANDLE(desktop.0.0))
        .ok_or_else(|| io::Error::other("the input desktop has no name"))?;
    // SAFETY: the handle is open and stays open while the thread uses it (kept in `ATTACHED`).
    unsafe { SetThreadDesktop(desktop.0) }.map_err(|e| io_error(&e))?;
    // The desktop the thread used before is no longer in use by it and is closed here.
    ATTACHED.with(|attached| attached.replace(Some(desktop)));
    Ok(InputDesktop::from_name(&name))
}

/// The name of the calling thread's desktop (`Default`, `Winlogon`).
#[cfg(test)]
pub(crate) fn thread_desktop_name() -> Option<String> {
    // SAFETY: no pointers; the thread's desktop handle is not owned by the caller and must not be
    // closed.
    let desktop = unsafe { windows::Win32::System::StationsAndDesktops::GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    crate::windows::capture::desktop_name(HANDLE(desktop.0))
}

/// Asks the watcher's thread to destroy its window and end.
const WM_STOP: u32 = WM_APP + 1;

thread_local! {
    /// Where the watcher's window procedure sends changes; set on the watcher's thread only.
    static CHANGES: RefCell<Option<mpsc::Sender<SessionChange>>> = const { RefCell::new(None) };
}

/// The thread with the message-only window that receives `WM_WTSSESSION_CHANGE`.
pub struct ChangeWatcher {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    changes: mpsc::Receiver<SessionChange>,
}

impl ChangeWatcher {
    pub fn start() -> io::Result<Self> {
        let (changes_tx, changes) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("rmstsc-session-changes".into())
            .spawn(move || watch(changes_tx, &ready_tx))?;
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self { thread_id, thread: Some(thread), changes }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(io::Error::other("the session change thread ended early"))
            }
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> io::Result<Option<SessionChange>> {
        match self.changes.recv_timeout(timeout) {
            Ok(change) => Ok(Some(change)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::other("the session change thread ended")),
        }
    }
}

impl Drop for ChangeWatcher {
    fn drop(&mut self) {
        // SAFETY: no pointers; the thread has a message queue (it made a window before saying it
        // was ready), so the message is not lost.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_STOP, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn watch(changes: mpsc::Sender<SessionChange>, ready: &mpsc::Sender<io::Result<u32>>) {
    CHANGES.with(|c| c.replace(Some(changes)));
    let window = match make_window() {
        Ok(window) => window,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    // SAFETY: `window` is this thread's own window.
    if let Err(e) = unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_ALL_SESSIONS) } {
        // SAFETY: `window` is this thread's own window, destroyed once.
        let _ = unsafe { DestroyWindow(window) };
        let _ = ready.send(Err(io_error(&e)));
        return;
    }
    // SAFETY: no preconditions.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
    let mut msg = MSG::default();
    // 0 means WM_QUIT, -1 an error; both end the loop.
    // SAFETY: `msg` is a valid MSG to write to; no window filter.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        if msg.hwnd.is_invalid() && msg.message == WM_STOP {
            // WM_DESTROY unregisters and ends the loop.
            // SAFETY: `window` is this thread's own window, destroyed once.
            let _ = unsafe { DestroyWindow(window) };
            continue;
        }
        // SAFETY: `msg` came from GetMessageW on this thread.
        unsafe { DispatchMessageW(&msg) };
    }
}

fn make_window() -> io::Result<HWND> {
    let class = w!("rmstsc-session-changes");
    // SAFETY: with no module name, GetModuleHandleW returns this executable's handle.
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|e| io_error(&e))?;
    let class_info =
        WNDCLASSW { lpfnWndProc: Some(window_proc), hInstance: instance.into(), lpszClassName: class, ..Default::default() };
    // SAFETY: `class_info` is valid for the call; its class name is a static string and its window
    // procedure lives for the whole program. Registered once per process; later calls fail with
    // ERROR_CLASS_ALREADY_EXISTS, which is fine.
    if unsafe { RegisterClassW(&class_info) } == 0 {
        let error = windows::core::Error::from_thread();
        if !is_win32(&error, ERROR_CLASS_ALREADY_EXISTS) {
            return Err(io_error(&error));
        }
    }
    // SAFETY: the class is registered above; a message-only window (parent HWND_MESSAGE) is never
    // shown; no creation parameter.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )
    }
    .map_err(|e| io_error(&e))
}

extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_WTSSESSION_CHANGE => {
            let event = u32::try_from(wparam.0).unwrap_or(0);
            let session = u32::try_from(lparam.0).unwrap_or(u32::MAX);
            if let Some(change) = SessionChange::from_raw(event, session) {
                CHANGES.with(|c| {
                    if let Some(sender) = c.borrow().as_ref() {
                        let _ = sender.send(change);
                    }
                });
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: `window` is the window being destroyed, registered in `watch`.
            let _ = unsafe { WTSUnRegisterSessionNotification(window) };
            // SAFETY: no pointers; ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: the arguments are passed on unchanged, as the window procedure contract requires.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_sessions_id_user_and_state_are_reported() {
        let id = current_session_id().expect("the session of this process");
        let info = session_info(id).expect("this session's information");
        assert_eq!(info.id, id);
        let me = Sid::current_user().expect("this process's account");
        if id == 0 {
            // Session 0 (a service, SSH, a SYSTEM task): no user is logged on there.
            assert_eq!(info.user, None, "session 0 has no user");
            return;
        }
        // Tests run in the desktop session of the account they run as.
        assert_eq!(info.state, SessionState::Active, "{info:?}");
        let user = info.user.expect("a user is logged on in this session");
        assert_eq!(user.sid, me, "the session's user is this process's account");
        let name = crate::logon::current_account_name().expect("the account's name");
        assert!(user.name.eq_ignore_ascii_case(&name), "{} against {name}", user.name);
        assert!(info.locked.is_some(), "Windows 10 and later report the lock state");
        // This process is not a service, and runs outside session 0.
        assert!(!is_service_in_session_zero().expect("asked"));
    }

    #[test]
    fn the_console_session_is_a_session_windows_knows() {
        if let Some(console) = console_session_id() {
            let info = session_info(console).expect("the console session's information");
            assert_eq!(info.id, console);
        }
        assert!(session_info(0xFFFF_FFF0).is_err(), "no such session");
    }

    #[test]
    fn an_account_is_found_by_name_with_its_sid() {
        let name = crate::logon::current_account_name().expect("the account's name");
        assert_eq!(lookup_account_sid(&name).expect("looked up"), Sid::current_user().expect("this account"));
        assert!(lookup_account_sid("rmstsc-no-such-domain\\rmstsc-no-such-user").is_err());
    }

    #[test]
    fn another_sessions_workstation_is_not_locked_from_here() {
        // Never the own session: that would lock this machine.
        let other = current_session_id().expect("this session").wrapping_add(1);
        let error = lock_workstation(other).expect_err("refused before asking Windows");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn session_changes_can_be_watched_and_the_watch_ends_on_drop() {
        let changes = ChangeWatcher::start().expect("watching session changes");
        // Nothing is expected to happen in 20 ms; the call must just come back.
        assert!(changes.recv_timeout(Duration::from_millis(20)).is_ok());
        drop(changes);
        // A second watcher in the same process registers the same window class again.
        let again = ChangeWatcher::start().expect("watching again");
        drop(again);
    }

    #[test]
    fn a_thread_attaches_to_the_input_desktop() {
        // On its own thread: attaching changes the calling thread's desktop, and a thread that owns
        // a window may not change it.
        let attached = std::thread::spawn(|| attach_to_input_desktop().map(|d| (d, thread_desktop_name())))
            .join()
            .expect("the thread ran");
        match attached {
            // Whichever desktop is in front (the user's, or a screen saver's while the machine is
            // idle), the thread is now on it.
            Ok((desktop, name)) => {
                let name = name.expect("the thread's desktop has a name");
                assert_eq!(InputDesktop::from_name(&name), desktop, "the thread is on the desktop reported");
                assert_ne!(desktop, InputDesktop::Secure, "a user's process cannot open the secure desktop");
            }
            // A user's process may not open the secure desktop; that is the only acceptable refusal.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && crate::windows::capture::secure_desktop_in_front() == Some(true) => {
                eprintln!("SKIPPED: the secure desktop takes the input ({e})");
            }
            Err(e) => panic!("attaching to the input desktop: {e}"),
        }
    }
}
