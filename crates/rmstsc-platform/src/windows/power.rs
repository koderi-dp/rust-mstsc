//! The display's power on Windows, for `crate::power`.
//!
//! - State: a notification for `GUID_CONSOLE_DISPLAY_STATE`, registered once with a callback and
//!   kept for the life of the process. Windows calls it with the current value right after
//!   registering ("Immediately after registration, the callback will be invoked with the current
//!   value", `PowerSettingRegisterNotification`), and again at each change.
//! - Keeping it on: a power request (`PowerCreateRequest`) with `PowerRequestDisplayRequired` and
//!   `PowerRequestSystemRequired` (Microsoft: the display request alone does not stop the system
//!   from sleeping). Unlike `SetThreadExecutionState`, it is not tied to the calling thread: it
//!   lasts until it is cleared or its handle is closed.
//! - Waking: a request does not turn on a display that is already off; input does. A relative
//!   move by one pixel and back, through `crate::windows::inject`.

use std::io;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
use windows::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, POWER_REQUEST_TYPE, POWERBROADCAST_SETTING, PowerClearRequest, PowerCreateRequest,
    PowerRequestDisplayRequired, PowerRequestSystemRequired, PowerSetRequest, PowerSettingRegisterNotification,
};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
use windows::Win32::System::SystemServices::{GUID_CONSOLE_DISPLAY_STATE, POWER_REQUEST_CONTEXT_VERSION};
use windows::Win32::System::Threading::{GetCurrentProcessId, POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};
use windows::Win32::UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_POWERSETTINGCHANGE};
use windows::core::PWSTR;

use crate::inject::{Input, ScreenMap};
use crate::power::DisplayState;

/// No value received yet.
const UNKNOWN: u32 = u32::MAX;
/// How long to wait for the first value after registering.
const FIRST_VALUE_WAIT: Duration = Duration::from_millis(500);

/// The latest `MONITOR_DISPLAY_STATE` of the console display, written by [`on_setting`].
static CONSOLE_DISPLAY: AtomicU32 = AtomicU32::new(UNKNOWN);
/// Whether the notification was registered (tried once per process).
static REGISTERED: OnceLock<bool> = OnceLock::new();

/// The power-setting callback. Runs on a thread of the system's; only stores the value.
unsafe extern "system" fn on_setting(_context: *const core::ffi::c_void, kind: u32, setting: *const core::ffi::c_void) -> u32 {
    if kind == PBT_POWERSETTINGCHANGE && !setting.is_null() {
        let setting = setting.cast::<POWERBROADCAST_SETTING>();
        // SAFETY: for PBT_POWERSETTINGCHANGE the system passes a POWERBROADCAST_SETTING, valid
        // during this call, whose `Data` is followed by `DataLength` bytes in all. The fields are
        // read through the raw pointer (no reference is made that would be too short for `Data`),
        // and the value only if at least 4 bytes are there; `read_unaligned` needs no alignment.
        unsafe {
            if (*setting).PowerSetting == GUID_CONSOLE_DISPLAY_STATE && (*setting).DataLength >= 4 {
                let value = std::ptr::addr_of!((*setting).Data).cast::<u32>().read_unaligned();
                CONSOLE_DISPLAY.store(value, Ordering::Relaxed);
            }
        }
    }
    ERROR_SUCCESS.0
}

/// Registers [`on_setting`] once; the registration is kept until the process ends.
fn registered() -> bool {
    *REGISTERED.get_or_init(|| {
        // The parameters must outlive the registration, which lasts as long as the process.
        let params: &'static mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_setting),
            Context: std::ptr::null_mut(),
        }));
        let mut handle = std::ptr::null_mut();
        // SAFETY: the GUID is a constant; with DEVICE_NOTIFY_CALLBACK the recipient is a pointer to
        // DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, here leaked so it lives for the whole process; the
        // callback has the documented signature; `handle` is a valid place for the registration.
        let status = unsafe {
            PowerSettingRegisterNotification(
                &GUID_CONSOLE_DISPLAY_STATE,
                DEVICE_NOTIFY_CALLBACK,
                HANDLE(std::ptr::from_mut(params).cast()),
                &mut handle,
            )
        };
        status == ERROR_SUCCESS
    })
}

/// Whether this process runs in the session shown on the console display.
fn in_console_session() -> bool {
    let mut session = 0u32;
    // SAFETY: `session` is a valid place for the session id.
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.is_err() {
        return false;
    }
    // SAFETY: no arguments; 0xFFFFFFFF when no session is attached to the console.
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    console != u32::MAX && console == session
}

pub(crate) fn display_state() -> Option<DisplayState> {
    if !in_console_session() || !registered() {
        return None;
    }
    let deadline = Instant::now() + FIRST_VALUE_WAIT;
    loop {
        let value = CONSOLE_DISPLAY.load(Ordering::Relaxed);
        if value != UNKNOWN {
            return DisplayState::from_raw(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(crate) fn wake_display() -> io::Result<()> {
    // Relative moves ignore the map.
    let map = ScreenMap::single(1, 1);
    let mut inputs = crate::windows::inject::to_inputs(Input::MoveBy { dx: 1, dy: 0 }, &map);
    inputs.extend(crate::windows::inject::to_inputs(Input::MoveBy { dx: -1, dy: 0 }, &map));
    crate::windows::inject::send(&inputs)
}

/// A power request holding the display and the system on; cleared and closed on drop.
pub struct Request {
    handle: HANDLE,
    set: Vec<POWER_REQUEST_TYPE>,
    /// The reason text, kept for as long as the request in case the OS refers to it.
    _reason: Vec<u16>,
}

impl Request {
    pub fn new(reason: &str) -> io::Result<Self> {
        let mut text: Vec<u16> = reason.encode_utf16().chain(std::iter::once(0)).collect();
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(text.as_mut_ptr()) },
        };
        // SAFETY: `context` is complete and outlives the call; its string is NUL-terminated and
        // lives in `text`, which the request keeps.
        let handle = unsafe { PowerCreateRequest(&context) }.map_err(io::Error::other)?;
        // From here the handle is closed on drop, even if setting a request type fails.
        let mut request = Self { handle, set: Vec::new(), _reason: text };
        for kind in [PowerRequestDisplayRequired, PowerRequestSystemRequired] {
            // SAFETY: a valid power request handle, owned by `request`.
            unsafe { PowerSetRequest(request.handle, kind) }.map_err(io::Error::other)?;
            request.set.push(kind);
        }
        Ok(request)
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        for kind in self.set.drain(..) {
            // SAFETY: a valid handle on which this request type was set.
            let _ = unsafe { PowerClearRequest(self.handle, kind) };
        }
        // SAFETY: the handle was returned by PowerCreateRequest and is closed once, here.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_console_display_state_is_known_in_the_console_session() {
        let state = display_state();
        println!("console display: {state:?}");
        if in_console_session() {
            // Not asserted to be on: the display may idle while the tests run.
            assert!(state.is_some(), "no display state in the console session");
        } else {
            assert_eq!(state, None, "another session cannot tell the console display's state");
        }
    }

    #[test]
    fn a_display_request_is_made_and_released() {
        let request = Request::new("rmstsc-platform test").expect("a power request");
        assert_eq!(request.set, vec![PowerRequestDisplayRequired, PowerRequestSystemRequired]);
        drop(request);
        // A second one after the first is gone works the same.
        drop(Request::new("rmstsc-platform test").expect("a second power request"));
    }

    /// The one real `SendInput` call this module's tests make: one pixel right and back, which
    /// reaches no program as a click or key (CLAUDE.md allows exactly this).
    #[test]
    fn the_wake_nudge_is_taken_in_an_interactive_session() {
        match wake_display() {
            Ok(()) => {}
            // Without an interactive desktop (SSH, a service) the system takes no input at all;
            // a secure desktop in front (the screen locked while the tests run) refuses it too.
            Err(error) => assert!(
                crate::windows::capture::check_interactive().is_err()
                    || crate::windows::capture::secure_desktop_in_front() == Some(true),
                "SendInput refused the wake nudge in an interactive session: {error}"
            ),
        }
    }
}
