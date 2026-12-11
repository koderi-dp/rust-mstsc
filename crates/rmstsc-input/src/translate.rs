use ironrdp_input::{Database, MouseButton as RdpButton, MousePosition, Operation, WheelRotations, synchronize_event};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use smallvec::SmallVec;
use winit::dpi::PhysicalPosition;
use winit::event::{MouseButton, MouseScrollDelta};
use winit::keyboard::KeyCode;

use crate::keymap::scancode;

/// Fast-path input events, ready for `SessionInput::FastPath`.
pub type Events = SmallVec<[FastPathInputEvent; 2]>;

/// Wheel rotation units per notch, as `WHEEL_DELTA` on Windows.
const UNITS_PER_LINE: f64 = 120.0;

/// Where the desktop is drawn inside the window, in physical window pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// The local state of the lock keys, sent to a new connection so its state matches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LockKeys {
    pub caps: bool,
    pub num: bool,
    pub scroll: bool,
}

/// Turns winit keyboard and mouse events into RDP fast-path input, and keeps which keys and buttons
/// are held, so they can be released when the window loses focus. Pure: no window, no I/O.
#[derive(Default)]
pub struct InputTranslator {
    db: Database,
    desktop: Option<(u16, u16)>,
    viewport: Option<Viewport>,
    /// The part of the desktop shown in the viewport, in desktop pixels; `None` = all of it.
    source: Option<Viewport>,
}

impl InputTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    /// The remote desktop size, from the framebuffer. Mouse input is ignored until it is known.
    pub fn set_desktop_size(&mut self, width: u16, height: u16) {
        self.desktop = (width > 0 && height > 0).then_some((width, height));
    }

    /// Where the renderer draws the desktop, so window positions can be mapped to desktop pixels.
    pub fn set_viewport(&mut self, viewport: Viewport) {
        self.set_view(viewport, None);
    }

    /// Like `set_viewport`, when the window shows only `source` (desktop pixels) of the desktop, as
    /// in native mode with a window smaller than the desktop.
    pub fn set_view(&mut self, viewport: Viewport, source: impl Into<Option<Viewport>>) {
        self.viewport = (viewport.width > 0.0 && viewport.height > 0.0).then_some(viewport);
        self.source = source.into().filter(|s| s.width > 0.0 && s.height > 0.0);
    }

    /// A key went down or up. Keys RDP cannot send (see `scancode`) produce nothing.
    pub fn key(&mut self, code: KeyCode, pressed: bool) -> Events {
        let Some(scancode) = scancode(code) else {
            return Events::new();
        };
        let operation = if pressed { Operation::KeyPressed(scancode) } else { Operation::KeyReleased(scancode) };
        self.db.apply([operation])
    }

    /// A character typed as a Unicode key event (fast-path `TS_FP_UNICODE_KEYBOARD_EVENT`), which
    /// the server turns into that character whatever its keyboard layout. Characters outside the
    /// Basic Multilingual Plane are sent as a surrogate pair, one event per UTF-16 code unit.
    pub fn unicode(&mut self, character: char, pressed: bool) -> Events {
        let operation =
            if pressed { Operation::UnicodeKeyPressed(character) } else { Operation::UnicodeKeyReleased(character) };
        self.db.apply([operation])
    }

    /// A mouse button went down or up. Buttons other than left, right, middle, back and forward
    /// produce nothing.
    pub fn mouse_button(&mut self, button: MouseButton, pressed: bool) -> Events {
        let button = match button {
            MouseButton::Left => RdpButton::Left,
            MouseButton::Right => RdpButton::Right,
            MouseButton::Middle => RdpButton::Middle,
            MouseButton::Back => RdpButton::X1,
            MouseButton::Forward => RdpButton::X2,
            MouseButton::Other(_) => return Events::new(),
        };
        let operation =
            if pressed { Operation::MouseButtonPressed(button) } else { Operation::MouseButtonReleased(button) };
        self.db.apply([operation])
    }

    /// The pointer moved to `position` in the window. Positions outside the drawn desktop are
    /// clamped to its edge, so a drag that leaves the desktop still ends at its border.
    pub fn mouse_move(&mut self, position: PhysicalPosition<f64>) -> Events {
        let (Some((width, height)), Some(view)) = (self.desktop, self.viewport) else {
            return Events::new();
        };
        let source = self.source.unwrap_or(Viewport { x: 0.0, y: 0.0, width: f32::from(width), height: f32::from(height) });
        let to_desktop = |window: f64, origin: f32, size: f32, src_origin: f32, src_size: f32, desktop: u16| -> u16 {
            let scaled = (window - f64::from(origin)) / f64::from(size) * f64::from(src_size) + f64::from(src_origin);
            let max = f64::from(desktop - 1);
            // In range after the clamp, so the conversion cannot overflow.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let pixel = scaled.floor().clamp(0.0, max) as u16;
            pixel
        };
        let x = to_desktop(position.x, view.x, view.width, source.x, source.width, width);
        let y = to_desktop(position.y, view.y, view.height, source.y, source.height, height);
        self.db.apply([Operation::MouseMove(MousePosition { x, y })])
    }

    /// The pointer moved to a desktop (session) pixel, given directly rather than as a window
    /// position: for scripted input. Not mapped through the viewport and not clamped; nothing is
    /// sent when the pointer is already there. The position is the same one window moves set, so a
    /// later button or wheel event happens at whichever of the two moved last.
    pub fn mouse_move_to_desktop(&mut self, x: u16, y: u16) -> Events {
        self.db.apply([Operation::MouseMove(MousePosition { x, y })])
    }

    /// The wheel or touchpad scrolled. One line (notch) is 120 rotation units; pixel deltas are
    /// sent as they are. IronRDP clamps the result to the protocol's range.
    pub fn wheel(&mut self, delta: MouseScrollDelta) -> Events {
        let (x, y) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (f64::from(x) * UNITS_PER_LINE, f64::from(y) * UNITS_PER_LINE),
            MouseScrollDelta::PixelDelta(p) => (p.x, p.y),
        };
        let rotation = |is_vertical: bool, units: f64| {
            // Saturating float-to-int conversion; IronRDP clamps further to the wire range.
            #[allow(clippy::cast_possible_truncation)]
            let rotation_units = units.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            (rotation_units != 0).then_some(Operation::WheelRotations(WheelRotations { is_vertical, rotation_units }))
        };
        self.db.apply([rotation(false, x), rotation(true, y)].into_iter().flatten())
    }

    /// The window lost focus: release every held key and button, so nothing stays pressed remotely.
    pub fn focus_lost(&mut self) -> Events {
        self.db.release_all()
    }

    /// A new connection started (`SessionEvent::InputReset`): it has nothing held, so forget the held
    /// keys and buttons without sending key-ups, and return the event that sets its lock keys.
    pub fn reset(&mut self, locks: LockKeys) -> Events {
        self.db = Database::new();
        let mut events = Events::new();
        events.push(synchronize_event(locks.scroll, locks.num, locks.caps, false));
        events
    }
}
