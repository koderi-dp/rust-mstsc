#![allow(clippy::unwrap_used)]

use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags, SynchronizeFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::input::mouse_x::PointerXFlags;
use rmstsc_input::{InputTranslator, LockKeys, Viewport, scancode};
use winit::dpi::PhysicalPosition;
use winit::event::{MouseButton, MouseScrollDelta};
use winit::keyboard::KeyCode;

fn sc(code: KeyCode) -> (bool, u8) {
    scancode(code).unwrap().as_u8()
}

/// A translator for an 800x600 desktop shown unscaled at the window's top left.
fn translator() -> InputTranslator {
    let mut t = InputTranslator::new();
    t.set_desktop_size(800, 600);
    t.set_viewport(Viewport { x: 0.0, y: 0.0, width: 800.0, height: 600.0 });
    t
}

/// (x, y) of every mouse event in `events`.
fn positions(events: &[FastPathInputEvent]) -> Vec<(u16, u16)> {
    events
        .iter()
        .filter_map(|e| match e {
            FastPathInputEvent::MouseEvent(m) => Some((m.x_position, m.y_position)),
            _ => None,
        })
        .collect()
}

fn keyboard(events: &[FastPathInputEvent]) -> Vec<(KeyboardFlags, u8)> {
    events
        .iter()
        .filter_map(|e| match e {
            FastPathInputEvent::KeyboardEvent(flags, code) => Some((*flags, *code)),
            _ => None,
        })
        .collect()
}

#[test]
fn letters_digits_and_modifiers_map_to_set1_scancodes() {
    for (code, expected) in [
        (KeyCode::Escape, 0x01),
        (KeyCode::Digit1, 0x02),
        (KeyCode::Digit0, 0x0B),
        (KeyCode::KeyQ, 0x10),
        (KeyCode::KeyA, 0x1E),
        (KeyCode::KeyZ, 0x2C),
        (KeyCode::Enter, 0x1C),
        (KeyCode::Space, 0x39),
        (KeyCode::Backspace, 0x0E),
        (KeyCode::Tab, 0x0F),
        (KeyCode::ShiftLeft, 0x2A),
        (KeyCode::ShiftRight, 0x36),
        (KeyCode::ControlLeft, 0x1D),
        (KeyCode::AltLeft, 0x38),
        (KeyCode::CapsLock, 0x3A),
        (KeyCode::F1, 0x3B),
        (KeyCode::F12, 0x58),
        (KeyCode::IntlBackslash, 0x56),
    ] {
        assert_eq!(sc(code), (false, expected), "{code:?}");
    }
}

#[test]
fn extended_keys_set_the_extended_flag() {
    for (code, expected) in [
        (KeyCode::ArrowUp, 0x48),
        (KeyCode::ArrowDown, 0x50),
        (KeyCode::ArrowLeft, 0x4B),
        (KeyCode::ArrowRight, 0x4D),
        (KeyCode::ControlRight, 0x1D),
        (KeyCode::AltRight, 0x38),
        (KeyCode::SuperLeft, 0x5B),
        (KeyCode::SuperRight, 0x5C),
        (KeyCode::Insert, 0x52),
        (KeyCode::Delete, 0x53),
        (KeyCode::Home, 0x47),
        (KeyCode::End, 0x4F),
        (KeyCode::PageUp, 0x49),
        (KeyCode::PageDown, 0x51),
        (KeyCode::NumpadEnter, 0x1C),
        (KeyCode::NumpadDivide, 0x35),
        (KeyCode::ContextMenu, 0x5D),
    ] {
        assert_eq!(sc(code), (true, expected), "{code:?}");
    }
}

#[test]
fn pause_is_not_mapped() {
    // Pause needs a four-event sequence with EXTENDED1 ([MS-RDPBCGR] 2.2.8.1.2.2.1); IronRDP's
    // viewer leaves it out for the same reason.
    assert!(scancode(KeyCode::Pause).is_none());
    assert!(translator().key(KeyCode::Pause, true).is_empty());
}

#[test]
fn key_press_and_release_become_keyboard_events() {
    let mut t = translator();
    assert_eq!(keyboard(&t.key(KeyCode::KeyA, true)), [(KeyboardFlags::empty(), 0x1E)]);
    assert_eq!(keyboard(&t.key(KeyCode::KeyA, false)), [(KeyboardFlags::RELEASE, 0x1E)]);
    assert_eq!(keyboard(&t.key(KeyCode::ArrowUp, true)), [(KeyboardFlags::EXTENDED, 0x48)]);
}

#[test]
fn repeated_press_is_sent_as_repeat_not_ignored() {
    let mut t = translator();
    t.key(KeyCode::KeyA, true);
    let repeat = keyboard(&t.key(KeyCode::KeyA, true));
    assert!(repeat.contains(&(KeyboardFlags::empty(), 0x1E)), "a held key's repeat must reach the server: {repeat:?}");
}

#[test]
fn mouse_position_is_mapped_through_a_letterboxed_viewport() {
    let mut t = InputTranslator::new();
    t.set_desktop_size(800, 600);
    // A 1000x600 window shows the desktop unscaled with 100-pixel bars left and right.
    t.set_viewport(Viewport { x: 100.0, y: 0.0, width: 800.0, height: 600.0 });
    assert_eq!(positions(&t.mouse_move(PhysicalPosition::new(500.0, 300.0))), [(400, 300)]);
    assert_eq!(positions(&t.mouse_move(PhysicalPosition::new(100.0, 0.0))), [(0, 0)]);
    // The same desktop shrunk to half size at (0, 150).
    t.set_viewport(Viewport { x: 0.0, y: 150.0, width: 400.0, height: 300.0 });
    assert_eq!(positions(&t.mouse_move(PhysicalPosition::new(200.0, 300.0))), [(400, 300)]);
}

#[test]
fn positions_outside_the_desktop_are_clamped() {
    let mut t = translator();
    assert_eq!(positions(&t.mouse_move(PhysicalPosition::new(-50.0, 10_000.0))), [(0, 599)]);
    assert_eq!(positions(&t.mouse_move(PhysicalPosition::new(10_000.0, -1.0))), [(799, 0)]);
}

#[test]
fn no_mouse_input_without_a_desktop() {
    // Before the first frame the desktop size is unknown; a move must not send (0, 0) clicks.
    let mut t = InputTranslator::new();
    assert!(t.mouse_move(PhysicalPosition::new(10.0, 10.0)).is_empty());
}

#[test]
fn a_move_in_session_pixels_is_sent_as_it_is_and_shared_with_the_window_pointer() {
    // A scripted move: no window, viewport or desktop size needed, no mapping, no clamp.
    let mut t = InputTranslator::new();
    assert_eq!(positions(&t.mouse_move_to_desktop(1234, 567)), [(1234, 567)]);
    assert!(t.mouse_move_to_desktop(1234, 567).is_empty(), "no event when the pointer is already there");
    // The same pointer as the window's: a button press lands at the last position of either.
    let mut t = translator();
    t.mouse_move_to_desktop(30, 40);
    assert_eq!(positions(&t.mouse_button(MouseButton::Left, true)), [(30, 40)]);
    t.mouse_move(PhysicalPosition::new(5.0, 6.0));
    assert_eq!(positions(&t.mouse_button(MouseButton::Left, false)), [(5, 6)]);
}

#[test]
fn wheel_lines_and_pixels_become_rotations() {
    let mut t = translator();
    let vertical = |events: &[FastPathInputEvent]| -> Vec<i16> {
        events
            .iter()
            .filter_map(|e| match e {
                FastPathInputEvent::MouseEvent(m) if m.flags.contains(PointerFlags::VERTICAL_WHEEL) => {
                    Some(m.number_of_wheel_rotation_units)
                }
                _ => None,
            })
            .collect()
    };
    // One notch is 120 units, as WHEEL_DELTA on Windows.
    assert_eq!(vertical(&t.wheel(MouseScrollDelta::LineDelta(0.0, 1.0))), [120]);
    assert_eq!(vertical(&t.wheel(MouseScrollDelta::LineDelta(0.0, -1.0))), [-120]);
    assert_eq!(vertical(&t.wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 30.0)))), [30]);
    assert!(t.wheel(MouseScrollDelta::LineDelta(0.0, 0.0)).is_empty());
}

#[test]
fn mouse_buttons_become_pointer_events() {
    let mut t = translator();
    let down = t.mouse_button(MouseButton::Left, true);
    assert!(matches!(
        down.as_slice(),
        [FastPathInputEvent::MouseEvent(m)] if m.flags.contains(PointerFlags::DOWN | PointerFlags::LEFT_BUTTON)
    ));
    let back = t.mouse_button(MouseButton::Back, true);
    assert!(matches!(
        back.as_slice(),
        [FastPathInputEvent::MouseEventEx(m)] if m.flags.contains(PointerXFlags::DOWN | PointerXFlags::BUTTON1)
    ));
    assert!(t.mouse_button(MouseButton::Other(9), true).is_empty());
}

#[test]
fn focus_loss_releases_everything() {
    let mut t = translator();
    t.key(KeyCode::AltLeft, true);
    t.mouse_button(MouseButton::Left, true);
    let released = t.focus_lost();
    assert!(keyboard(&released).contains(&(KeyboardFlags::RELEASE, 0x38)), "Alt stays held: {released:?}");
    assert!(
        released.iter().any(|e| matches!(e, FastPathInputEvent::MouseEvent(m)
            if m.flags.contains(PointerFlags::LEFT_BUTTON) && !m.flags.contains(PointerFlags::DOWN))),
        "left button stays held: {released:?}"
    );
    assert!(t.focus_lost().is_empty(), "nothing is held any more");
}

#[test]
fn reset_forgets_held_keys_and_synchronizes_lock_keys() {
    let mut t = translator();
    t.key(KeyCode::KeyA, true);
    let sync = t.reset(LockKeys { caps: true, num: true, scroll: false });
    assert_eq!(
        sync.as_slice(),
        [FastPathInputEvent::SyncEvent(SynchronizeFlags::CAPS_LOCK | SynchronizeFlags::NUM_LOCK)]
    );
    // The new connection never saw A pressed, so its release must not be sent.
    assert!(t.key(KeyCode::KeyA, false).is_empty());
    assert!(t.focus_lost().is_empty());
}

#[test]
fn mouse_position_is_mapped_through_a_cropped_source() {
    // Native mode in a 400x300 window showing the bottom-right quarter of an 800x600 desktop.
    let mut t = InputTranslator::new();
    t.set_desktop_size(800, 600);
    t.set_view(
        Viewport { x: 0.0, y: 0.0, width: 400.0, height: 300.0 },
        Viewport { x: 400.0, y: 300.0, width: 400.0, height: 300.0 },
    );
    assert_eq!(positions(&t.mouse_move(PhysicalPosition::new(10.0, 20.0))), [(410, 320)]);
    assert_eq!(positions(&t.mouse_move(PhysicalPosition::new(399.0, 299.0))), [(799, 599)]);
}

#[test]
fn unicode_characters_are_sent_as_unicode_key_events_independent_of_the_layout() {
    let mut t = translator();
    assert_eq!(t.unicode('a', true).as_slice(), [FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0x61)]);
    assert_eq!(t.unicode('a', false).as_slice(), [FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0x61)]);
    assert_eq!(t.unicode('é', true).as_slice(), [FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0xE9)]);
    assert_eq!(t.unicode('é', false).as_slice(), [FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0xE9)]);
    // Outside the Basic Multilingual Plane: one event per UTF-16 code unit (a surrogate pair).
    assert_eq!(
        t.unicode('\u{1F600}', true).as_slice(),
        [
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0xD83D),
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0xDE00),
        ]
    );
    assert_eq!(
        t.unicode('\u{1F600}', false).as_slice(),
        [
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0xD83D),
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0xDE00),
        ]
    );
    // A release of a character that is not held sends nothing.
    assert!(t.unicode('b', false).is_empty());
}

#[test]
fn held_unicode_characters_are_released_on_focus_loss_and_forgotten_on_reset() {
    let mut t = translator();
    t.unicode('x', true);
    assert_eq!(t.focus_lost().as_slice(), [FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0x78)]);
    assert!(t.focus_lost().is_empty());
    t.unicode('x', true);
    t.reset(LockKeys::default());
    assert!(t.unicode('x', false).is_empty());
}
