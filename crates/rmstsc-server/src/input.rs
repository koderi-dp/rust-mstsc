//! The client's input: IronRDP's events turned into the platform's OS-neutral [`Input`] (pure),
//! and the input handler that puts them into this machine through an [`InputSink`]. Nothing here
//! logs what was typed or where the pointer went: no key codes, characters or coordinates.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_pdu::input::fast_path::SynchronizeFlags;
use ironrdp_server::{KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler};
use rmstsc_platform::LockKeyState;
use rmstsc_platform::capture::OutputInfo;
use rmstsc_platform::inject::{Button, Injector, Input, ScreenMap};
use tracing::{info, warn};

use crate::stats::ServerStats;

/// The platform's input for a keyboard event.
pub fn keyboard_input(event: KeyboardEvent) -> Option<Input> {
    Some(match event {
        KeyboardEvent::Pressed { code, extended } => Input::Key { scancode: code, extended, down: true },
        KeyboardEvent::Released { code, extended } => Input::Key { scancode: code, extended, down: false },
        KeyboardEvent::UnicodePressed(unit) => Input::Unicode { unit, down: true },
        KeyboardEvent::UnicodeReleased(unit) => Input::Unicode { unit, down: false },
        KeyboardEvent::Synchronize(flags) => Input::SyncLocks(LockKeyState {
            caps: flags.contains(SynchronizeFlags::CAPS_LOCK),
            num: flags.contains(SynchronizeFlags::NUM_LOCK),
            scroll: flags.contains(SynchronizeFlags::SCROLL_LOCK),
        }),
    })
}

fn button(button: MouseButton) -> Option<Button> {
    Some(match button {
        MouseButton::Left => Button::Left,
        MouseButton::Right => Button::Right,
        MouseButton::Middle => Button::Middle,
        MouseButton::X1 => Button::X1,
        MouseButton::X2 => Button::X2,
        _ => return None,
    })
}

fn wheel(value: i32, horizontal: bool) -> Option<Input> {
    let delta = i16::try_from(value.clamp(i32::from(i16::MIN), i32::from(i16::MAX))).ok()?;
    (delta != 0).then_some(Input::Wheel { delta, horizontal })
}

/// The platform's input for a mouse event. Positions are desktop pixels, which are the captured
/// display's pixels (the server's desktop is the display, decision 5).
pub fn mouse_input(event: MouseEvent) -> Vec<Input> {
    match event {
        MouseEvent::Move { x, y } => vec![Input::MoveTo { x: x.into(), y: y.into() }],
        MouseEvent::Button { x, y, button: b, pressed } => {
            button(b).map(|button| Input::Button { button, down: pressed, at: Some((x.into(), y.into())) }).into_iter().collect()
        }
        MouseEvent::ButtonRel { x, y, button: b, pressed } => {
            let Some(button) = button(b) else { return Vec::new() };
            let mut inputs = Vec::new();
            if (x, y) != (0, 0) {
                inputs.push(Input::MoveBy { dx: x, dy: y });
            }
            inputs.push(Input::Button { button, down: pressed, at: None });
            inputs
        }
        MouseEvent::VerticalScroll { value } => wheel(value.into(), false).into_iter().collect(),
        MouseEvent::HorizontalScroll { value } => wheel(value.into(), true).into_iter().collect(),
        MouseEvent::Scroll { x, y } => wheel(y, false).into_iter().chain(wheel(x, true)).collect(),
        MouseEvent::RelMove { x, y } => vec![Input::MoveBy { dx: x, dy: y }],
        _ => Vec::new(),
    }
}

/// Where the client's input goes: this machine's input ([`Injector`], from the platform crate), or
/// a fake in tests. It remembers what it holds down, so that it can let go of it.
pub trait InputSink: Send + 'static {
    /// Sends one event. A refused event (for example while a secure desktop shows) is an error;
    /// what is held is then unchanged.
    fn send(&mut self, input: Input) -> io::Result<()>;
    /// Whether any key or button is held down through this sink.
    fn holds_any(&self) -> bool;
    /// Lets go of every key and button held; everything is forgotten even if a release is refused
    /// (the first error is returned).
    fn release_all(&mut self) -> io::Result<()>;
    /// The display moved or changed size.
    fn set_screen_map(&mut self, map: ScreenMap);
}

impl InputSink for Injector {
    fn send(&mut self, input: Input) -> io::Result<()> {
        Injector::send(self, input)
    }

    fn holds_any(&self) -> bool {
        !self.held().is_empty()
    }

    fn release_all(&mut self) -> io::Result<()> {
        Injector::release_all(self)
    }

    fn set_screen_map(&mut self, map: ScreenMap) {
        Injector::set_screen_map(self, map);
    }
}

/// The sink shared by the input handler, the connection hooks and the capture thread.
pub(crate) type SharedInput = Arc<Mutex<dyn InputSink>>;

/// This machine's input, for the display `output`. Fails where input cannot be injected.
pub(crate) fn platform_input(output: &OutputInfo) -> io::Result<SharedInput> {
    platform_input_mapped(ScreenMap::from_output(output))
}

/// This machine's input, for the displays `map` describes (until told otherwise).
pub(crate) fn platform_input_mapped(map: ScreenMap) -> io::Result<SharedInput> {
    Ok(Arc::new(Mutex::new(Injector::new(map)?)))
}

/// Recent pointer positions the server injected, so that the pointer position the screen capture
/// reports back for them is not sent to the client: the client's own pointer is already there,
/// and an echo arriving a frame late would pull it back while it moves.
#[derive(Debug, Default)]
pub struct PointerEcho {
    recent: VecDeque<(Instant, u32, u32)>,
}

impl PointerEcho {
    /// How long an injected position is remembered.
    pub const WINDOW: Duration = Duration::from_millis(500);
    const MAX: usize = 128;

    pub fn injected(&mut self, now: Instant, x: u32, y: u32) {
        if self.recent.len() == Self::MAX {
            self.recent.pop_front();
        }
        self.recent.push_back((now, x, y));
    }

    /// Whether a reported position is (within a pixel, for rounding) one injected in the last
    /// [`Self::WINDOW`].
    pub fn is_echo(&mut self, now: Instant, x: u32, y: u32) -> bool {
        while self.recent.front().is_some_and(|(at, ..)| now.saturating_duration_since(*at) > Self::WINDOW) {
            self.recent.pop_front();
        }
        self.recent.iter().any(|(_, ix, iy)| ix.abs_diff(x) <= 1 && iy.abs_diff(y) <= 1)
    }
}

/// Counts input and, with an injector, puts it into this machine's input.
pub(crate) struct InputHandler {
    pub stats: Arc<ServerStats>,
    pub injector: Option<SharedInput>,
    pub echo: Arc<Mutex<PointerEcho>>,
    /// Whether the last injection failed, so a refusal is logged once, not per event.
    pub failing: bool,
}

impl InputHandler {
    fn inject(&mut self, inputs: Vec<Input>) {
        let Some(injector) = &self.injector else { return };
        let Ok(mut injector) = injector.lock() else { return };
        for input in inputs {
            match input {
                Input::MoveTo { x, y } | Input::Button { at: Some((x, y)), .. } => {
                    if let Ok(mut echo) = self.echo.lock() {
                        echo.injected(Instant::now(), x, y);
                    }
                }
                _ => {}
            }
            match injector.send(input) {
                Ok(()) if self.failing => {
                    self.failing = false;
                    info!("input is accepted again");
                }
                Ok(()) => {}
                Err(error) if !self.failing => {
                    self.failing = true;
                    // The error names the number of events, never their content.
                    warn!(%error, "the system refused injected input (a secure desktop or a program with higher rights in front?)");
                }
                Err(_) => {}
            }
        }
    }
}

impl RdpServerInputHandler for InputHandler {
    fn keyboard(&mut self, event: KeyboardEvent) {
        ServerStats::bump(&self.stats.keyboard_events);
        if self.injector.is_some() {
            let input = keyboard_input(event);
            self.inject(input.into_iter().collect());
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        ServerStats::bump(&self.stats.mouse_events);
        if self.injector.is_some() {
            let inputs = mouse_input(event);
            self.inject(inputs);
        }
    }
}

/// Lets go of every key and button the client held, when it disconnects or is replaced.
pub(crate) fn release_all(injector: Option<&SharedInput>) {
    let Some(injector) = injector else { return };
    let Ok(mut injector) = injector.lock() else { return };
    if !injector.holds_any() {
        return;
    }
    match injector.release_all() {
        Ok(()) => info!("released the keys and buttons the client held"),
        Err(error) => warn!(%error, "could not release every key and button the client held"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_keep_their_scancode_extended_flag_and_direction() {
        assert_eq!(
            keyboard_input(KeyboardEvent::Pressed { code: 0x1D, extended: true }),
            Some(Input::Key { scancode: 0x1D, extended: true, down: true })
        );
        assert_eq!(
            keyboard_input(KeyboardEvent::Released { code: 0x1E, extended: false }),
            Some(Input::Key { scancode: 0x1E, extended: false, down: false })
        );
    }

    #[test]
    fn characters_stay_utf16_units() {
        assert_eq!(keyboard_input(KeyboardEvent::UnicodePressed(0xD83D)), Some(Input::Unicode { unit: 0xD83D, down: true }));
        assert_eq!(keyboard_input(KeyboardEvent::UnicodeReleased(0x00E9)), Some(Input::Unicode { unit: 0x00E9, down: false }));
    }

    #[test]
    fn synchronize_sets_the_lock_keys() {
        let flags = SynchronizeFlags::CAPS_LOCK | SynchronizeFlags::SCROLL_LOCK | SynchronizeFlags::KANA_LOCK;
        assert_eq!(
            keyboard_input(KeyboardEvent::Synchronize(flags)),
            Some(Input::SyncLocks(LockKeyState { caps: true, num: false, scroll: true }))
        );
        assert_eq!(
            keyboard_input(KeyboardEvent::Synchronize(SynchronizeFlags::empty())),
            Some(Input::SyncLocks(LockKeyState::default()))
        );
    }

    #[test]
    fn moves_and_buttons_carry_desktop_pixels() {
        assert_eq!(mouse_input(MouseEvent::Move { x: 2559, y: 0 }), vec![Input::MoveTo { x: 2559, y: 0 }]);
        let cases = [
            (MouseButton::Left, Button::Left),
            (MouseButton::Right, Button::Right),
            (MouseButton::Middle, Button::Middle),
            (MouseButton::X1, Button::X1),
            (MouseButton::X2, Button::X2),
        ];
        for (rdp, ours) in cases {
            for pressed in [true, false] {
                assert_eq!(
                    mouse_input(MouseEvent::Button { x: 10, y: 20, button: rdp, pressed }),
                    vec![Input::Button { button: ours, down: pressed, at: Some((10, 20)) }]
                );
            }
        }
    }

    #[test]
    fn relative_buttons_move_first_unless_the_move_is_nothing() {
        assert_eq!(
            mouse_input(MouseEvent::ButtonRel { x: 3, y: -2, button: MouseButton::Right, pressed: true }),
            vec![Input::MoveBy { dx: 3, dy: -2 }, Input::Button { button: Button::Right, down: true, at: None }]
        );
        assert_eq!(
            mouse_input(MouseEvent::ButtonRel { x: 0, y: 0, button: MouseButton::Left, pressed: false }),
            vec![Input::Button { button: Button::Left, down: false, at: None }]
        );
        assert_eq!(mouse_input(MouseEvent::RelMove { x: -5, y: 7 }), vec![Input::MoveBy { dx: -5, dy: 7 }]);
    }

    #[test]
    fn the_wheel_keeps_its_sign_and_axis() {
        assert_eq!(mouse_input(MouseEvent::VerticalScroll { value: 120 }), vec![Input::Wheel { delta: 120, horizontal: false }]);
        assert_eq!(mouse_input(MouseEvent::VerticalScroll { value: -120 }), vec![Input::Wheel { delta: -120, horizontal: false }]);
        assert_eq!(mouse_input(MouseEvent::HorizontalScroll { value: -240 }), vec![Input::Wheel { delta: -240, horizontal: true }]);
        assert_eq!(mouse_input(MouseEvent::HorizontalScroll { value: 0 }), vec![], "no turn, no event");
        assert_eq!(
            mouse_input(MouseEvent::Scroll { x: 120, y: -360 }),
            vec![Input::Wheel { delta: -360, horizontal: false }, Input::Wheel { delta: 120, horizontal: true }]
        );
        assert_eq!(
            mouse_input(MouseEvent::Scroll { x: 0, y: 100_000 }),
            vec![Input::Wheel { delta: i16::MAX, horizontal: false }],
            "clamped, not wrapped"
        );
    }

    #[test]
    fn an_injected_position_reported_back_is_an_echo_for_a_while() {
        let mut echo = PointerEcho::default();
        let start = Instant::now();
        echo.injected(start, 100, 200);
        assert!(echo.is_echo(start, 100, 200));
        assert!(echo.is_echo(start, 101, 199), "within a pixel of rounding");
        assert!(!echo.is_echo(start, 103, 200), "somewhere else");
        assert!(!echo.is_echo(start + PointerEcho::WINDOW + Duration::from_millis(1), 100, 200), "forgotten");
    }

    #[test]
    fn the_echo_list_is_bounded() {
        let mut echo = PointerEcho::default();
        let now = Instant::now();
        for i in 0..1000 {
            echo.injected(now, i, i);
        }
        assert!(echo.recent.len() <= PointerEcho::MAX);
        assert!(echo.is_echo(now, 999, 999));
        assert!(!echo.is_echo(now, 0, 0), "the oldest fell out");
    }
}
