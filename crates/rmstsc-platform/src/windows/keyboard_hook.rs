//! System-key capture with a low-level keyboard hook (`WH_KEYBOARD_LL`).
//!
//! The hook runs on its own thread with its own message loop: Windows calls a low-level hook on
//! the thread that installed it, through that thread's messages, and drops a hook that takes too
//! long to answer, so it must not share a thread that renders or waits on the clipboard. The hook
//! only looks at the key and hands captured keys to the sink. A captured key's release is always
//! captured too, even if capture ended in between, so no key stays down on either side.
//!
//! Windows asks the most recently installed low-level hook first, and other programs (launchers,
//! Copilot, vendor tools) install their own and may keep keys such as the Windows key or Alt+Tab
//! from the hooks behind them. mstsc therefore installs its hook again whenever its window gets
//! focus; so does this module, each time capture starts (`set_state`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, MSG, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_QUIT,
    WM_SYSKEYDOWN,
};
use winit::keyboard::KeyCode;

use crate::system_keys::{CaptureState, KeySink, SystemKeyCapture, is_system_combo, should_capture};

/// One capture per process: the hook procedure has no context pointer, so its state is global.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Focused and full screen right now.
static CAPTURING: AtomicBool = AtomicBool::new(false);
static SINK: Mutex<Option<KeySink>> = Mutex::new(None);
/// Virtual keys whose press was captured: their release must be captured too.
static HELD: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];

/// Asks the hook thread to install its hook again, so that it is asked first.
const WM_REARM: u32 = WM_APP + 1;

pub struct Capture {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

pub fn create(sink: KeySink) -> anyhow::Result<Capture> {
    if ACTIVE.swap(true, Ordering::SeqCst) {
        anyhow::bail!("system keys are already being captured");
    }
    *SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    let (ready_tx, ready_rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("rmstsc-keyboard-hook".into()).spawn(move || run(&ready_tx));
    let started = match spawned {
        Ok(thread) => match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Capture { thread_id, thread: Some(thread) }),
            Ok(Err(e)) => Err(anyhow::anyhow!("cannot install the keyboard hook: {e}")),
            Err(_) => Err(anyhow::anyhow!("the keyboard hook thread ended early")),
        },
        Err(e) => Err(anyhow::anyhow!("cannot start the keyboard hook thread: {e}")),
    };
    if started.is_err() {
        reset();
    }
    started
}

fn run(ready: &mpsc::Sender<Result<u32, String>>) {
    // SAFETY: with no module name, GetModuleHandleW returns this executable's handle; nothing is
    // passed in by pointer.
    let module = match unsafe { GetModuleHandleW(None) } {
        Ok(module) => module,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };
    let install = || {
        // SAFETY: `hook_proc` matches HOOKPROC and lives for the whole program; a thread id of 0
        // with WH_KEYBOARD_LL installs the global low-level hook, called on this thread.
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), Some(module.into()), 0) }
    };
    let mut hook = match install() {
        Ok(hook) => hook,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };
    let mut msg = MSG::default();
    // SAFETY: `msg` is a valid MSG to write to. Peeking creates this thread's message queue, so the
    // WM_QUIT that `Drop` posts cannot be lost.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    // SAFETY: no preconditions.
    let thread_id = unsafe { GetCurrentThreadId() };
    let _ = ready.send(Ok(thread_id));
    // The hook is called from inside GetMessageW. 0 means WM_QUIT, -1 an error; both end the loop.
    // SAFETY: `msg` is a valid MSG to write to; no window filter.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        if msg.message == WM_REARM {
            // Install first, then remove the old hook, so no key passes uncaptured in between.
            match install() {
                Ok(new) => {
                    // SAFETY: `hook` was installed on this thread and is removed exactly once;
                    // `new` replaces it.
                    let _ = unsafe { UnhookWindowsHookEx(hook) };
                    hook = new;
                }
                Err(e) => tracing::warn!(error = %e, "cannot reinstall the keyboard hook; keeping the old one"),
            }
        }
    }
    // SAFETY: `hook` was installed on this thread above and is removed exactly once.
    let _ = unsafe { UnhookWindowsHookEx(hook) };
}

/// The low-level keyboard hook. Returning 1 keeps the key from the OS and every other program.
unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, `lparam` points to a KBDLLHOOKSTRUCT that is valid for the
        // duration of this call; it is only read.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let pressed = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        if capture(info.vkCode, pressed, info.flags.0 & LLKHF_ALTDOWN.0 != 0) {
            return LRESULT(1);
        }
    }
    // SAFETY: passes the event on unchanged, as the hook contract requires for keys we keep out of.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Whether to capture this key event; forwards it to the sink when so.
fn capture(vk: u32, pressed: bool, alt: bool) -> bool {
    let Some(held) = HELD.get(vk as usize) else { return false };
    let Some(key) = key_code(vk) else { return false };
    if !pressed {
        if held.swap(false, Ordering::SeqCst) {
            forward(key, false);
            return true;
        }
        return false;
    }
    if held.load(Ordering::SeqCst) {
        // Auto-repeat of a captured key.
        forward(key, true);
        return true;
    }
    if !CAPTURING.load(Ordering::SeqCst) {
        return false;
    }
    // SAFETY: no preconditions; the high bit says whether Ctrl is down right now.
    let ctrl = unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) } < 0;
    if !is_system_combo(key, alt, ctrl) {
        return false;
    }
    held.store(true, Ordering::SeqCst);
    forward(key, true);
    true
}

fn forward(key: KeyCode, pressed: bool) {
    if let Some(sink) = SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
        sink(key, pressed);
    }
}

/// The virtual keys that can be part of a system combination (`is_system_combo`).
fn key_code(vk: u32) -> Option<KeyCode> {
    Some(match vk {
        0x5B => KeyCode::SuperLeft,  // VK_LWIN
        0x5C => KeyCode::SuperRight, // VK_RWIN
        0x09 => KeyCode::Tab,
        0x1B => KeyCode::Escape,
        0x20 => KeyCode::Space,
        0x73 => KeyCode::F4,
        _ => return None,
    })
}

fn reset() {
    CAPTURING.store(false, Ordering::SeqCst);
    for held in &HELD {
        held.store(false, Ordering::SeqCst);
    }
    *SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    ACTIVE.store(false, Ordering::SeqCst);
}

impl SystemKeyCapture for Capture {
    fn is_available(&self) -> bool {
        true
    }
    fn set_state(&self, state: CaptureState) {
        let capture = should_capture(state);
        let was = CAPTURING.swap(capture, Ordering::SeqCst);
        if capture && !was {
            // Capture starts (the window got focus in full screen): be the first hook again.
            // SAFETY: posts to the hook thread's queue, created before its id was sent.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_REARM, WPARAM(0), LPARAM(0)) };
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        CAPTURING.store(false, Ordering::SeqCst);
        // SAFETY: posts WM_QUIT to the hook thread's queue (created before its id was sent).
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_keys_of_system_combinations_are_mapped() {
        assert_eq!(key_code(0x5B), Some(KeyCode::SuperLeft));
        assert_eq!(key_code(0x5C), Some(KeyCode::SuperRight));
        assert_eq!(key_code(0x09), Some(KeyCode::Tab));
        assert_eq!(key_code(0x73), Some(KeyCode::F4));
        assert_eq!(key_code(0x41), None); // A
        assert_eq!(key_code(0x2E), None); // Delete: Ctrl+Alt+Del cannot be captured
    }
}
