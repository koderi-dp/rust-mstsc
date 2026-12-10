//! System keys (the Windows key, Alt+Tab, ...) for the remote session: the policy every OS module
//! shares, and the interface the window uses.

use winit::keyboard::KeyCode;

/// What decides whether system keys go to the remote side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureState {
    pub focused: bool,
    pub fullscreen: bool,
}

/// Capture only while the window is focused and full screen, as mstsc does by default (plan 2,
/// decision 2). In a normal window the keys act locally.
pub fn should_capture(state: CaptureState) -> bool {
    state.focused && state.fullscreen
}

/// Whether `key`, with Alt or Ctrl held, is a combination the local OS would act on instead of
/// passing it to the window: the Windows keys, Alt+Tab, Alt+Esc, Alt+Space, Alt+F4 and Ctrl+Esc.
/// Ctrl+Alt+Del is not among them: Windows reserves it and no program can intercept it.
pub fn is_system_combo(key: KeyCode, alt: bool, ctrl: bool) -> bool {
    match key {
        KeyCode::SuperLeft | KeyCode::SuperRight => true,
        KeyCode::Tab | KeyCode::Space | KeyCode::F4 => alt,
        KeyCode::Escape => alt || ctrl,
        _ => false,
    }
}

/// Sends captured system keys to the remote side instead of the local OS.
pub trait SystemKeyCapture {
    /// Whether this OS can capture system keys at all.
    fn is_available(&self) -> bool;
    /// Called by the window whenever focus or full screen changes.
    fn set_state(&self, state: CaptureState);
}

/// Receives each captured key as (key, pressed). Called on the capture's own thread; it must not
/// block.
pub type KeySink = Box<dyn Fn(KeyCode, bool) + Send>;
