//! System-key capture with an event tap: Cmd with any key, and Ctrl with the arrows or Space
//! (Mission Control, input sources), go to the session instead of macOS.
//!
//! The tap needs the user's permission (System Settings > Privacy & Security > Accessibility),
//! which is asked for when capture first starts, not before. It has a thread of its own, since every
//! key press on this machine waits for it, and it is switched off whenever nothing is captured, so
//! it sees no key meant for another program.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFMachPort, CFRetained, CFRunLoop, CFString, kCFRunLoopCommonModes};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::platform::scancode::PhysicalKeyExtScancode as _;

use crate::system_keys::{CaptureState, KeySink, SystemKeyCapture, should_capture};

/// The left and right Cmd key in an event's flags (`NX_DEVICELCMDKEYMASK`, `NX_DEVICERCMDKEYMASK`):
/// a modifier's press and release are the same event otherwise.
const LEFT_CMD: u64 = 0x08;
const RIGHT_CMD: u64 = 0x10;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: &'static CFString;
    fn AXIsProcessTrustedWithOptions(options: Option<&CFDictionary>) -> u8;
}

/// Whether macOS would act on this key. Two combinations stay local, as Ctrl+Alt+Del does on
/// Windows: Cmd+Option+Esc (Force Quit), the way out of a program that hangs in full screen, and
/// Ctrl+Cmd+Q, which locks this Mac.
fn is_system_combo(key: KeyCode, flags: CGEventFlags) -> bool {
    let (cmd, ctrl, alt) =
        (flags.contains(CGEventFlags::MaskCommand), flags.contains(CGEventFlags::MaskControl), flags.contains(CGEventFlags::MaskAlternate));
    match key {
        KeyCode::SuperLeft | KeyCode::SuperRight => true,
        KeyCode::Escape if cmd && alt => false,
        KeyCode::KeyQ if cmd && ctrl => false,
        KeyCode::ArrowLeft | KeyCode::ArrowRight | KeyCode::ArrowUp | KeyCode::ArrowDown | KeyCode::Space => cmd || ctrl,
        _ => cmd,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Not ours: macOS and the window get the event.
    Local,
    Captured(KeyCode, bool),
}

/// What is captured now.
#[derive(Default)]
struct Keys {
    capturing: bool,
    /// The captured keys that are down. Their release is captured too, even if capture ended in
    /// between, so no key stays down on either side.
    held: Vec<KeyCode>,
}

impl Keys {
    fn event(&mut self, key: KeyCode, pressed: bool, flags: CGEventFlags) -> Verdict {
        let held = self.held.iter().position(|k| *k == key);
        match (pressed, held) {
            (false, Some(index)) => {
                self.held.swap_remove(index);
                Verdict::Captured(key, false)
            }
            (false, None) => Verdict::Local,
            (true, Some(_)) => Verdict::Captured(key, true), // auto-repeat
            (true, None) if self.capturing && is_system_combo(key, flags) => {
                self.held.push(key);
                Verdict::Captured(key, true)
            }
            (true, None) => Verdict::Local,
        }
    }

    fn is_idle(&self) -> bool {
        !self.capturing && self.held.is_empty()
    }
}

struct Port(CFRetained<CFMachPort>);
// SAFETY: Mach ports of Core Foundation may be used from any thread; only enabling, disabling and
// invalidating is done with it.
unsafe impl Send for Port {}
// SAFETY: As above.
unsafe impl Sync for Port {}

struct Shared {
    sink: Mutex<KeySink>,
    keys: Mutex<Keys>,
    port: OnceLock<Port>,
}

impl Shared {
    fn enable(&self, enable: bool) {
        if let Some(port) = self.port.get() {
            CGEvent::tap_enable(&port.0, enable);
        }
    }

    /// Whether the event is captured.
    fn event(&self, kind: CGEventType, code: i64, flags: CGEventFlags) -> bool {
        let Some(key) = u32::try_from(code).ok().and_then(|code| match PhysicalKey::from_scancode(code) {
            PhysicalKey::Code(key) => Some(key),
            PhysicalKey::Unidentified(_) => None,
        }) else {
            return false;
        };
        let pressed = match (kind, key) {
            (CGEventType::KeyDown, _) => true,
            (CGEventType::KeyUp, _) => false,
            (CGEventType::FlagsChanged, KeyCode::SuperLeft) => flags.0 & LEFT_CMD != 0,
            (CGEventType::FlagsChanged, KeyCode::SuperRight) => flags.0 & RIGHT_CMD != 0,
            _ => return false,
        };
        let (verdict, idle) = {
            let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
            (keys.event(key, pressed, flags), keys.is_idle())
        };
        if idle {
            self.enable(false);
        }
        match verdict {
            Verdict::Local => false,
            Verdict::Captured(key, pressed) => {
                (self.sink.lock().unwrap_or_else(PoisonError::into_inner))(key, pressed);
                true
            }
        }
    }
}

/// Called for each key event while the tap is on. Returning null keeps the event from everyone else.
unsafe extern "C-unwind" fn on_event(_: CGEventTapProxy, kind: CGEventType, event: NonNull<CGEvent>, shared: *mut c_void) -> *mut CGEvent {
    // SAFETY: `shared` is the `Shared` the tap's thread keeps alive for as long as it runs the tap.
    let shared = unsafe { &*shared.cast::<Shared>() };
    if matches!(kind, CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput) {
        // macOS switched the tap off (the machine was stalled): what was released meanwhile is
        // not known, so everything is.
        let released = {
            let mut keys = shared.keys.lock().unwrap_or_else(PoisonError::into_inner);
            shared.enable(keys.capturing);
            std::mem::take(&mut keys.held)
        };
        let sink = shared.sink.lock().unwrap_or_else(PoisonError::into_inner);
        released.into_iter().for_each(|key| sink(key, false));
        return event.as_ptr();
    }
    // SAFETY: The event is valid during this call; it is only read.
    let read = unsafe { event.as_ref() };
    let code = CGEvent::integer_value_field(Some(read), CGEventField::KeyboardEventKeycode);
    if shared.event(kind, code, CGEvent::flags(Some(read))) { null_mut() } else { event.as_ptr() }
}

/// One capture per process, as on Windows.
static ACTIVE: AtomicBool = AtomicBool::new(false);

pub struct Capture {
    shared: Arc<Shared>,
    /// The tap could be made.
    tapped: Cell<bool>,
    /// The user was asked for the permission in this run.
    asked: Cell<bool>,
    thread: RefCell<Option<std::thread::JoinHandle<()>>>,
}

pub fn create(sink: KeySink) -> anyhow::Result<Capture> {
    if ACTIVE.swap(true, Ordering::SeqCst) {
        anyhow::bail!("system keys are already being captured");
    }
    let shared = Shared { sink: Mutex::new(sink), keys: Mutex::default(), port: OnceLock::new() };
    Ok(Capture { shared: Arc::new(shared), tapped: Cell::new(false), asked: Cell::new(false), thread: RefCell::new(None) })
}

/// Whether the user allows this program to capture keys; with `ask`, macOS asks them if not.
fn is_allowed(ask: bool) -> bool {
    // SAFETY: A constant of the framework, set before the program starts.
    let prompt = unsafe { kAXTrustedCheckOptionPrompt };
    let options = CFDictionary::from_slices(&[prompt], &[CFBoolean::new(ask)]);
    // SAFETY: A valid dictionary with the one key and value type the function knows.
    unsafe { AXIsProcessTrustedWithOptions(Some(options.as_opaque())) != 0 }
}

/// Makes the tap and serves it until its port is invalidated.
fn run(shared: &Arc<Shared>, ready: &mpsc::Sender<bool>) {
    let mask = [CGEventType::KeyDown, CGEventType::KeyUp, CGEventType::FlagsChanged].iter().fold(0, |mask, kind| mask | 1u64 << kind.0);
    let context = Arc::as_ptr(shared).cast_mut().cast::<c_void>();
    // SAFETY: `on_event` has the callback's signature, and `context` outlives the tap: this
    // function's caller holds the `Arc` until the run loop below has ended.
    let port = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::Default,
            mask,
            Some(on_event),
            context,
        )
    };
    let source = port.as_ref().and_then(|port| CFMachPort::new_run_loop_source(None, Some(port), 0));
    let (Some(port), Some(source), Some(run_loop)) = (port, source, CFRunLoop::current()) else {
        let _ = ready.send(false);
        return;
    };
    CGEvent::tap_enable(&port, false);
    // SAFETY: A constant of the framework.
    run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
    let _ = shared.port.set(Port(port));
    let _ = ready.send(true);
    // Ends once the port is invalidated, which leaves the run loop without a source.
    CFRunLoop::run();
}

impl Capture {
    /// Makes the tap if there is none yet and the user allows it.
    fn tap(&self) -> bool {
        if self.tapped.get() {
            return true;
        }
        if !is_allowed(!self.asked.replace(true)) {
            tracing::warn!("system keys stay local: allow rmstsc in System Settings > Privacy & Security > Accessibility");
            return false;
        }
        let shared = self.shared.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let made = match std::thread::Builder::new().name("rmstsc-event-tap".into()).spawn(move || run(&shared, &ready_tx)) {
            Ok(thread) => {
                *self.thread.borrow_mut() = Some(thread);
                ready_rx.recv().unwrap_or(false)
            }
            Err(_) => false,
        };
        if made {
            tracing::info!("system keys go to the session in full screen");
        } else {
            tracing::warn!("system keys stay local: macOS refused the event tap");
        }
        self.tapped.set(made);
        made
    }
}

impl SystemKeyCapture for Capture {
    fn is_available(&self) -> bool {
        true
    }

    fn set_state(&self, state: CaptureState) {
        let capture = should_capture(state);
        let idle = {
            let mut keys = self.shared.keys.lock().unwrap_or_else(PoisonError::into_inner);
            if std::mem::replace(&mut keys.capturing, capture) == capture {
                return;
            }
            keys.is_idle()
        };
        if capture {
            if self.tap() {
                self.shared.enable(true);
            }
        } else if idle {
            self.shared.enable(false);
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(port) = self.shared.port.get() {
            CGEvent::tap_enable(&port.0, false);
            port.0.invalidate();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        ACTIVE.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CMD: CGEventFlags = CGEventFlags::MaskCommand;
    const CTRL: CGEventFlags = CGEventFlags::MaskControl;
    const ALT: CGEventFlags = CGEventFlags::MaskAlternate;
    const NONE: CGEventFlags = CGEventFlags(0);

    #[test]
    fn what_macos_would_act_on_is_captured() {
        for key in [KeyCode::Tab, KeyCode::KeyQ, KeyCode::KeyH, KeyCode::Space, KeyCode::Backquote, KeyCode::Escape] {
            assert!(is_system_combo(key, CMD), "Cmd+{key:?}");
        }
        assert!(is_system_combo(KeyCode::SuperLeft, NONE));
        assert!(is_system_combo(KeyCode::ArrowUp, CTRL), "Mission Control");
        assert!(is_system_combo(KeyCode::Space, CTRL), "input sources");
    }

    #[test]
    fn other_keys_and_the_ways_out_stay_local() {
        for key in [KeyCode::KeyA, KeyCode::Tab, KeyCode::ArrowUp, KeyCode::Escape] {
            assert!(!is_system_combo(key, NONE), "{key:?}");
        }
        assert!(!is_system_combo(KeyCode::KeyC, CTRL));
        assert!(!is_system_combo(KeyCode::Enter, CTRL | ALT), "the window's own full-screen chord");
        assert!(!is_system_combo(KeyCode::Escape, CMD | ALT), "Force Quit");
        assert!(!is_system_combo(KeyCode::KeyQ, CMD | CTRL), "Lock Screen");
    }

    #[test]
    fn a_captured_key_is_released_there_even_after_capture_ended() {
        let mut keys = Keys { capturing: true, ..Keys::default() };
        assert_eq!(keys.event(KeyCode::SuperLeft, true, CMD), Verdict::Captured(KeyCode::SuperLeft, true));
        assert_eq!(keys.event(KeyCode::Tab, true, CMD), Verdict::Captured(KeyCode::Tab, true));
        assert_eq!(keys.event(KeyCode::Tab, true, CMD), Verdict::Captured(KeyCode::Tab, true), "auto-repeat");
        keys.capturing = false;
        assert!(!keys.is_idle());
        assert_eq!(keys.event(KeyCode::KeyH, true, CMD), Verdict::Local, "nothing new is captured");
        assert_eq!(keys.event(KeyCode::SuperLeft, false, NONE), Verdict::Captured(KeyCode::SuperLeft, false));
        assert_eq!(keys.event(KeyCode::Tab, false, NONE), Verdict::Captured(KeyCode::Tab, false));
        assert!(keys.is_idle());
    }

    /// Only that the call works; the answer is the user's. Asks them nothing.
    #[test]
    fn the_permission_can_be_looked_up() {
        let _ = is_allowed(false);
    }

    #[test]
    fn a_key_pressed_before_capture_is_released_locally() {
        let mut keys = Keys { capturing: true, ..Keys::default() };
        assert_eq!(keys.event(KeyCode::SuperLeft, false, NONE), Verdict::Local);
    }

    #[test]
    fn mac_key_codes_and_the_cmd_keys_sides_are_understood() {
        let (tx, rx) = mpsc::channel();
        let sink: KeySink = Box::new(move |key, pressed| {
            let _ = tx.send((key, pressed));
        });
        let shared = Shared { sink: Mutex::new(sink), keys: Mutex::new(Keys { capturing: true, ..Keys::default() }), port: OnceLock::new() };
        assert!(shared.event(CGEventType::FlagsChanged, 55, CMD | CGEventFlags(LEFT_CMD)));
        assert!(shared.event(CGEventType::KeyDown, 48, CMD | CGEventFlags(LEFT_CMD)));
        assert!(shared.event(CGEventType::KeyUp, 48, CMD | CGEventFlags(LEFT_CMD)));
        assert!(shared.event(CGEventType::FlagsChanged, 54, CMD | CGEventFlags(LEFT_CMD | RIGHT_CMD)));
        assert!(shared.event(CGEventType::FlagsChanged, 55, CMD | CGEventFlags(RIGHT_CMD)));
        assert!(shared.event(CGEventType::FlagsChanged, 54, NONE));
        assert!(!shared.event(CGEventType::KeyDown, 0, NONE), "A");
        assert!(!shared.event(CGEventType::FlagsChanged, 56, CGEventFlags::MaskShift), "Shift");
        let got: Vec<_> = rx.try_iter().collect();
        use KeyCode::{SuperLeft, SuperRight, Tab};
        assert_eq!(got, [(SuperLeft, true), (Tab, true), (Tab, false), (SuperRight, true), (SuperLeft, false), (SuperRight, false)]);
    }
}
