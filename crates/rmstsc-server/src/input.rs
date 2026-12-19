//! The client's input: IronRDP's events turned into the platform's OS-neutral [`Input`] (pure),
//! and the input handler that puts them into this machine through an [`InputSink`]. Nothing here
//! logs what was typed or where the pointer went: no key codes, characters or coordinates.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_pdu::input::fast_path::{FastPathInputEvent, SynchronizeFlags};
use ironrdp_server::{KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler};
use rmstsc_platform::LockKeyState;
use rmstsc_platform::capture::OutputInfo;
use rmstsc_platform::inject::{Button, Injector, Input, ScreenMap};
use tracing::{debug, info, warn};

use crate::attention::{AttentionKeys, KeyAction, SecureAttention};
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
    /// The service's Ctrl+Alt+Del (see `attention`); `None` for plan 5's server, whose keys all
    /// go to the machine.
    pub attention: Option<AttentionFilter>,
}

/// The client's keys watched for Ctrl+Alt+Del and Ctrl+Alt+End, and what asks for the sequence.
pub(crate) struct AttentionFilter {
    pub keys: AttentionKeys,
    pub sequence: Arc<SecureAttention>,
}

impl AttentionFilter {
    pub(crate) fn new(sequence: Arc<SecureAttention>) -> Self {
        Self { keys: AttentionKeys::default(), sequence }
    }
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
                // No agent yet (the service waits for the session): nothing refused anything.
                Err(error) if error.kind() == std::io::ErrorKind::NotConnected => {
                    debug!(%error, "input dropped: nothing takes it yet");
                }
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
            let Some(input) = keyboard_input(event) else { return };
            if let Some(filter) = self.attention.as_mut() {
                match filter.keys.filter(&input) {
                    KeyAction::Pass => {}
                    KeyAction::Swallow => return,
                    KeyAction::Sequence => {
                        filter.sequence.ask();
                        return;
                    }
                }
            }
            self.inject(vec![input]);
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

/// The input handler, shared by the RDP server (fast-path and slow-path input) and the own
/// transport's input stream (plan 7), so both reach the same counting, filter and sink.
pub(crate) type SharedHandler = Arc<Mutex<dyn RdpServerInputHandler>>;

/// The shared handler as the RDP server's input handler.
pub(crate) struct SharedInputHandler(pub SharedHandler);

impl RdpServerInputHandler for SharedInputHandler {
    fn keyboard(&mut self, event: KeyboardEvent) {
        if let Ok(mut handler) = self.0.lock() {
            handler.keyboard(event);
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        if let Ok(mut handler) = self.0.lock() {
            handler.mouse(event);
        }
    }

    fn advanced_input_opened(&mut self) {
        if let Ok(mut handler) = self.0.lock() {
            handler.advanced_input_opened();
        }
    }
}

/// One fast-path input event from the input stream, given to `handler` as IronRDP gives the same
/// event on RDP's fast path (mouse events included: our client's mouse is the core input's).
pub(crate) fn fast_path_event(handler: &mut dyn RdpServerInputHandler, event: FastPathInputEvent) {
    match event {
        FastPathInputEvent::KeyboardEvent(flags, code) => handler.keyboard((code, flags).into()),
        FastPathInputEvent::UnicodeKeyboardEvent(flags, unit) => handler.keyboard((unit, flags).into()),
        FastPathInputEvent::SyncEvent(flags) => handler.keyboard(flags.into()),
        FastPathInputEvent::MouseEvent(pdu) => handler.mouse(pdu.into()),
        FastPathInputEvent::MouseEventEx(pdu) => handler.mouse(pdu.into()),
        FastPathInputEvent::MouseEventRel(pdu) => handler.mouse(pdu.into()),
        FastPathInputEvent::QoeEvent(_) => {}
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

    /// Records the attention sequences asked for, with the policy the test sets.
    struct FakeAttention {
        policy: Mutex<Option<u32>>,
        sent: std::sync::atomic::AtomicUsize,
        policy_reads: std::sync::atomic::AtomicUsize,
    }

    impl crate::attention::AttentionSequence for FakeAttention {
        fn policy(&self) -> io::Result<Option<u32>> {
            self.policy_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(*self.policy.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
        }
        fn send(&self) -> io::Result<()> {
            self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Default)]
    struct Recording(Vec<Input>);

    impl InputSink for Recording {
        fn send(&mut self, input: Input) -> io::Result<()> {
            self.0.push(input);
            Ok(())
        }
        fn holds_any(&self) -> bool {
            false
        }
        fn release_all(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn set_screen_map(&mut self, _map: ScreenMap) {}
    }

    /// Fails every event with the error kind it is given.
    struct Failing(io::ErrorKind);

    impl InputSink for Failing {
        fn send(&mut self, _input: Input) -> io::Result<()> {
            Err(io::Error::new(self.0, "test"))
        }
        fn holds_any(&self) -> bool {
            false
        }
        fn release_all(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn set_screen_map(&mut self, _map: ScreenMap) {}
    }

    /// Input while nothing takes it yet (the service's agent before the session is there) is not
    /// a refusal by the system, which is logged once as a warning.
    #[test]
    fn input_without_an_agent_is_not_taken_for_a_refusal() {
        let handler = |kind| InputHandler {
            stats: Arc::default(),
            injector: Some(Arc::new(Mutex::new(Failing(kind)))),
            echo: Arc::default(),
            failing: false,
            attention: None,
        };
        let key = || KeyboardEvent::Pressed { code: 0x1E, extended: false };
        let mut waiting = handler(io::ErrorKind::NotConnected);
        waiting.keyboard(key());
        assert!(!waiting.failing, "no agent yet: not a refusal");
        let mut refused = handler(io::ErrorKind::PermissionDenied);
        refused.keyboard(key());
        assert!(refused.failing, "the system refused it");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn ctrl_alt_end_asks_for_one_attention_sequence_and_the_last_key_is_not_injected() {
        use std::sync::atomic::Ordering::SeqCst;
        let fake = Arc::new(FakeAttention { policy: Mutex::new(Some(1)), sent: Default::default(), policy_reads: Default::default() });
        let sink = Arc::new(Mutex::new(Recording::default()));
        let mut handler = InputHandler {
            stats: Arc::default(),
            injector: Some(sink.clone()),
            echo: Arc::default(),
            failing: false,
            attention: Some(AttentionFilter::new(Arc::new(SecureAttention::new(fake.clone())))),
        };
        let press = |code, extended| KeyboardEvent::Pressed { code, extended };
        let release = |code, extended| KeyboardEvent::Released { code, extended };
        let key = |scancode, extended, down| Input::Key { scancode, extended, down };
        let take = || std::mem::take(&mut sink.lock().unwrap().0);

        // Ctrl+Alt+End, with End repeating while held: one sequence; Ctrl and Alt go to the
        // machine as the client holds and releases them, End never does.
        handler.keyboard(press(0x1D, false));
        handler.keyboard(press(0x38, false));
        handler.keyboard(press(0x4F, true));
        handler.keyboard(press(0x4F, true));
        handler.keyboard(press(0x4F, true));
        handler.keyboard(release(0x4F, true));
        handler.keyboard(release(0x38, false));
        handler.keyboard(release(0x1D, false));
        assert_eq!(fake.sent.load(SeqCst), 1, "one press, one sequence");
        assert_eq!(take(), vec![key(0x1D, false, true), key(0x38, false, true), key(0x38, false, false), key(0x1D, false, false)]);

        // Ctrl+Alt+Del, with the right-hand Ctrl and Alt.
        handler.keyboard(press(0x1D, true));
        handler.keyboard(press(0x38, true));
        handler.keyboard(press(0x53, true));
        handler.keyboard(release(0x53, true));
        handler.keyboard(release(0x38, true));
        handler.keyboard(release(0x1D, true));
        assert_eq!(fake.sent.load(SeqCst), 2);
        assert_eq!(take(), vec![key(0x1D, true, true), key(0x38, true, true), key(0x38, true, false), key(0x1D, true, false)]);

        // With Shift held as well: not the sequence; End reaches the machine.
        handler.keyboard(press(0x1D, false));
        handler.keyboard(press(0x2A, false));
        handler.keyboard(press(0x38, false));
        handler.keyboard(press(0x4F, true));
        handler.keyboard(release(0x4F, true));
        handler.keyboard(release(0x38, false));
        handler.keyboard(release(0x2A, false));
        handler.keyboard(release(0x1D, false));
        assert_eq!(fake.sent.load(SeqCst), 2, "no sequence with Shift held");
        assert!(take().contains(&key(0x4F, true, true)), "End was injected");

        // The policy does not allow services: nothing is sent, End is still not injected, and
        // the policy is read again at each press (it can change while the service runs).
        *fake.policy.lock().unwrap() = None;
        let reads = fake.policy_reads.load(SeqCst);
        for _ in 0..2 {
            handler.keyboard(press(0x1D, false));
            handler.keyboard(press(0x38, false));
            handler.keyboard(press(0x4F, true));
            handler.keyboard(release(0x4F, true));
            handler.keyboard(release(0x38, false));
            handler.keyboard(release(0x1D, false));
        }
        assert_eq!(fake.sent.load(SeqCst), 2, "nothing sent without the policy");
        assert_eq!(fake.policy_reads.load(SeqCst), reads + 2);
        assert!(!take().iter().any(|i| matches!(i, Input::Key { scancode: 0x4F, .. })), "End was not injected");

        // Plan 5's server (no attention filter): Ctrl+Alt+End goes to the machine as before.
        let mut plain = InputHandler { stats: Arc::default(), injector: Some(sink.clone()), echo: Arc::default(), failing: false, attention: None };
        plain.keyboard(press(0x1D, false));
        plain.keyboard(press(0x38, false));
        plain.keyboard(press(0x4F, true));
        assert_eq!(take(), vec![key(0x1D, false, true), key(0x38, false, true), key(0x4F, true, true)]);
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
