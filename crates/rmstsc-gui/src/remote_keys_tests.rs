//! `--remote-keys`: the script parser, the key combinations and mouse steps as RDP events, and the
//! schedule.
#![allow(clippy::unwrap_used)]

use std::time::{Duration, Instant};

use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::{MousePdu, PointerFlags};
use rmstsc_input::InputTranslator;
use winit::event::MouseButton;
use winit::keyboard::KeyCode;

use super::{Due, EVENT_GAP, Input, RemoteKeys, Script, Step, combo_inputs, parse_combo, parse_script};

fn key(name: &str, keys: &[KeyCode]) -> Step {
    Step::Key { name: name.to_owned(), keys: keys.to_vec() }
}

// ---------------------------------------------------------------------------------------------
// Parser

#[test]
fn every_step_kind_is_parsed_in_order() {
    let script = parse_script("key:win+r;wait:1.5;text:https://example.com/a?b=c;key:enter;wait:2;key:f").unwrap();
    assert_eq!(
        script,
        Script(vec![
            key("win+r", &[KeyCode::SuperLeft, KeyCode::KeyR]),
            Step::Wait(1.5),
            Step::Text("https://example.com/a?b=c".to_owned()),
            key("enter", &[KeyCode::Enter]),
            Step::Wait(2.0),
            key("f", &[KeyCode::KeyF]),
        ])
    );
}

#[test]
fn text_runs_to_the_next_semicolon_exactly_as_written() {
    let script = parse_script("text: two  spaces ;wait:0").unwrap();
    assert_eq!(script.0[0], Step::Text(" two  spaces ".to_owned()));
    // Colons and plus signs inside the text are text.
    assert_eq!(parse_script("text:a:b+c").unwrap().0, [Step::Text("a:b+c".to_owned())]);
    // Any character, including ones no keyboard layout has.
    assert_eq!(parse_script("text:čćž ü 日本").unwrap().0, [Step::Text("čćž ü 日本".to_owned())]);
}

#[test]
fn backslash_escapes_a_semicolon_or_a_backslash() {
    assert_eq!(parse_script(r"text:a\;b;key:enter").unwrap().0, [Step::Text("a;b".to_owned()), key("enter", &[KeyCode::Enter])]);
    assert_eq!(parse_script(r"text:C:\\Temp\\x").unwrap().0, [Step::Text(r"C:\Temp\x".to_owned())]);
    assert_eq!(parse_script(r"text:\\;text:\;").unwrap().0, [Step::Text(r"\".to_owned()), Step::Text(";".to_owned())]);
    for bad in [r"text:a\nb", r"text:a\", r"text:\t"] {
        let error = parse_script(bad).unwrap_err();
        assert!(error.contains("escape"), "{bad:?}: {error}");
    }
}

#[test]
fn whitespace_around_steps_and_an_empty_last_step_are_allowed() {
    assert_eq!(
        parse_script(" key: Ctrl + L ; wait: 0.25 ;").unwrap().0,
        [key("ctrl+l", &[KeyCode::ControlLeft, KeyCode::KeyL]), Step::Wait(0.25)]
    );
}

#[test]
fn waits_take_finite_non_negative_seconds() {
    assert_eq!(parse_script("wait:0").unwrap().0, [Step::Wait(0.0)]);
    assert_eq!(parse_script("wait:.5").unwrap().0, [Step::Wait(0.5)]);
    for bad in ["wait:", "wait:abc", "wait:-1", "wait:inf", "wait:NaN", "wait:1e12", "wait:1s"] {
        assert!(parse_script(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn bad_scripts_are_rejected_with_the_step_named() {
    for (bad, expected) in [
        ("", "no steps"),
        (" ; ", "no steps"),
        ("press:a", "step 1"),
        ("key:enter;hello", "step 2"),
        ("key:enter;;key:enter", "step 2"),
        ("text:", "step 1"),
        ("key:", "step 1"),
        ("key:ctrl+", "step 1"),
        ("key:nosuchkey", "nosuchkey"),
        ("key:r+win", "modifier"),
        ("key:a+b", "modifier"),
        ("key:ctrl+ctrl+a", "twice"),
        ("key:pause", "pause"),
        ("text:a\tb", "control character"),
        ("TEXT:a", "step 1"),
        ("click", "move:"),
        ("wheel:1", "move:"),
        ("text:a;click:right;move:1,1", "step 2"),
    ] {
        let error = parse_script(bad).unwrap_err();
        assert!(error.contains(expected), "{bad:?}: {error}");
    }
}

#[test]
fn key_names_cover_the_common_keys_case_insensitively() {
    for (name, expected) in [
        ("enter", KeyCode::Enter),
        ("Return", KeyCode::Enter),
        ("esc", KeyCode::Escape),
        ("ESCAPE", KeyCode::Escape),
        ("space", KeyCode::Space),
        ("tab", KeyCode::Tab),
        ("backspace", KeyCode::Backspace),
        ("delete", KeyCode::Delete),
        ("del", KeyCode::Delete),
        ("insert", KeyCode::Insert),
        ("home", KeyCode::Home),
        ("end", KeyCode::End),
        ("pageup", KeyCode::PageUp),
        ("pgdn", KeyCode::PageDown),
        ("up", KeyCode::ArrowUp),
        ("down", KeyCode::ArrowDown),
        ("left", KeyCode::ArrowLeft),
        ("right", KeyCode::ArrowRight),
        ("f1", KeyCode::F1),
        ("F11", KeyCode::F11),
        ("f24", KeyCode::F24),
        ("a", KeyCode::KeyA),
        ("Z", KeyCode::KeyZ),
        ("0", KeyCode::Digit0),
        ("9", KeyCode::Digit9),
        ("menu", KeyCode::ContextMenu),
        ("win", KeyCode::SuperLeft),
        ("rwin", KeyCode::SuperRight),
        ("ctrl", KeyCode::ControlLeft),
        ("rctrl", KeyCode::ControlRight),
        ("shift", KeyCode::ShiftLeft),
        ("rshift", KeyCode::ShiftRight),
        ("alt", KeyCode::AltLeft),
        ("altgr", KeyCode::AltRight),
        ("semicolon", KeyCode::Semicolon),
        ("minus", KeyCode::Minus),
        ("period", KeyCode::Period),
        ("slash", KeyCode::Slash),
    ] {
        assert_eq!(parse_combo(name).unwrap(), [expected], "{name:?}");
    }
    assert!(parse_combo("f25").is_err());
    assert!(parse_combo("f0").is_err());
}

#[test]
fn mouse_steps_are_parsed_with_the_scripted_position() {
    let script = parse_script("move:100,200;click;wheel:3;move: 5 , 7 ;click:right;wheel:-2;move:0,0;click").unwrap();
    assert_eq!(
        script.0,
        [
            Step::Move { x: 100, y: 200 },
            Step::Click { button: MouseButton::Left, x: 100, y: 200 },
            Step::Wheel { notches: 3, x: 100, y: 200 },
            Step::Move { x: 5, y: 7 },
            Step::Click { button: MouseButton::Right, x: 5, y: 7 },
            Step::Wheel { notches: -2, x: 5, y: 7 },
            Step::Move { x: 0, y: 0 },
            Step::Click { button: MouseButton::Left, x: 0, y: 0 },
        ]
    );
    // The largest pixel a session can have; mixed with key steps.
    assert_eq!(
        parse_script("key:enter;move:65535,65535;wait:1;click").unwrap().0,
        [
            key("enter", &[KeyCode::Enter]),
            Step::Move { x: 65535, y: 65535 },
            Step::Wait(1.0),
            Step::Click { button: MouseButton::Left, x: 65535, y: 65535 },
        ]
    );
}

#[test]
fn bad_mouse_steps_are_rejected() {
    for (bad, expected) in [
        // A click or wheel needs a position from an earlier move.
        ("click", "move:"),
        ("click:right", "move:"),
        ("wheel:-1", "move:"),
        ("wheel:2;move:1,1", "move:"),
        // Positions: two non-negative whole pixels.
        ("move:-1,5", "negative"),
        ("move:5,-1", "negative"),
        ("move:1", "move:<x>,<y>"),
        ("move:", "move:<x>,<y>"),
        ("move:1,2,3", "move:<x>,<y>"),
        ("move:1.5,2", "pixel"),
        ("move:a,2", "pixel"),
        ("move:65536,0", "pixel"),
        // Buttons: left (the default) or right.
        ("move:1,1;click:middle", "click"),
        ("move:1,1;click:", "click"),
        // Notches: a non-zero whole number.
        ("move:1,1;wheel:0", "zero"),
        ("move:1,1;wheel:", "wheel"),
        ("move:1,1;wheel:1.5", "wheel"),
        ("move:1,1;wheel:up", "wheel"),
    ] {
        let error = parse_script(bad).unwrap_err();
        assert!(error.contains(expected), "{bad:?}: {error}");
    }
}

// ---------------------------------------------------------------------------------------------
// Combinations as RDP events

/// The fast-path events for `inputs`, through the window's own translator.
fn events(inputs: &[Input]) -> Vec<FastPathInputEvent> {
    let mut translator = InputTranslator::new();
    inputs.iter().flat_map(|input| input.events(&mut translator)).collect()
}

fn down(extended: bool, code: u8) -> FastPathInputEvent {
    FastPathInputEvent::KeyboardEvent(if extended { KeyboardFlags::EXTENDED } else { KeyboardFlags::empty() }, code)
}

fn up(extended: bool, code: u8) -> FastPathInputEvent {
    let flags = if extended { KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE } else { KeyboardFlags::RELEASE };
    FastPathInputEvent::KeyboardEvent(flags, code)
}

#[test]
fn modifiers_go_down_in_order_and_up_in_reverse_around_the_key() {
    let keys = parse_combo("ctrl+shift+esc").unwrap();
    assert_eq!(
        combo_inputs(&keys),
        [
            Input::Key(KeyCode::ControlLeft, true),
            Input::Key(KeyCode::ShiftLeft, true),
            Input::Key(KeyCode::Escape, true),
            Input::Key(KeyCode::Escape, false),
            Input::Key(KeyCode::ShiftLeft, false),
            Input::Key(KeyCode::ControlLeft, false),
        ]
    );
    assert_eq!(combo_inputs(&parse_combo("f11").unwrap()), [Input::Key(KeyCode::F11, true), Input::Key(KeyCode::F11, false)]);
}

#[test]
fn combinations_become_set1_scancodes_with_the_extended_flag_where_needed() {
    let cases: [(&str, Vec<FastPathInputEvent>); 9] = [
        // The Windows keys are extended (E0 5B, E0 5C).
        ("win+r", vec![down(true, 0x5B), down(false, 0x13), up(false, 0x13), up(true, 0x5B)]),
        ("rwin", vec![down(true, 0x5C), up(true, 0x5C)]),
        ("alt+f4", vec![down(false, 0x38), down(false, 0x3E), up(false, 0x3E), up(false, 0x38)]),
        ("ctrl+l", vec![down(false, 0x1D), down(false, 0x26), up(false, 0x26), up(false, 0x1D)]),
        // Right-hand Ctrl and Alt are the extended forms of the left ones.
        ("rctrl+altgr+e", vec![down(true, 0x1D), down(true, 0x38), down(false, 0x12), up(false, 0x12), up(true, 0x38), up(true, 0x1D)]),
        // The arrows and the navigation block are extended; the numeric keypad's twins are not.
        ("up", vec![down(true, 0x48), up(true, 0x48)]),
        ("shift+left", vec![down(false, 0x2A), down(true, 0x4B), up(true, 0x4B), up(false, 0x2A)]),
        ("delete", vec![down(true, 0x53), up(true, 0x53)]),
        ("enter", vec![down(false, 0x1C), up(false, 0x1C)]),
    ];
    for (combo, expected) in cases {
        assert_eq!(events(&combo_inputs(&parse_combo(combo).unwrap())), expected, "{combo}");
    }
}

#[test]
fn every_named_key_has_a_scancode() {
    // The parser accepts only keys the translator can send, so a script never silently drops one.
    for name in super::KEY_NAMES {
        let keys = parse_combo(name).unwrap();
        assert_eq!(events(&combo_inputs(&keys)).len(), 2, "{name}");
    }
}

#[test]
fn text_is_typed_as_unicode_key_events_down_then_up_per_character() {
    let steps = parse_script("text:Hé;").unwrap();
    let inputs = super::step_inputs(&steps.0[0]);
    assert_eq!(
        inputs,
        [Input::Unicode('H', true), Input::Unicode('H', false), Input::Unicode('é', true), Input::Unicode('é', false)]
    );
    assert_eq!(
        events(&inputs),
        [
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0x48),
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0x48),
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0xE9),
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0xE9),
        ]
    );
    assert!(super::step_inputs(&Step::Wait(1.0)).is_empty());
}

fn mouse(flags: PointerFlags, wheel: i16, x: u16, y: u16) -> FastPathInputEvent {
    FastPathInputEvent::MouseEvent(MousePdu { flags, number_of_wheel_rotation_units: wheel, x_position: x, y_position: y })
}

/// The inputs of every step of `script`, in order.
fn script_inputs(script: &str) -> Vec<Input> {
    parse_script(script).unwrap().0.iter().flat_map(super::step_inputs).collect()
}

#[test]
fn a_move_sends_the_pointer_to_that_session_pixel() {
    let inputs = script_inputs("move:100,200");
    assert_eq!(inputs, [Input::Move { x: 100, y: 200 }]);
    // Session pixels as they are: no window, viewport or desktop size is involved.
    assert_eq!(events(&inputs), [mouse(PointerFlags::MOVE, 0, 100, 200)]);
}

#[test]
fn a_click_presses_and_releases_the_button_at_the_scripted_position() {
    let inputs = script_inputs("move:100,200;click;move:7,8;click:right");
    let left = |pressed| Input::Button { button: MouseButton::Left, pressed, x: 100, y: 200 };
    let right = |pressed| Input::Button { button: MouseButton::Right, pressed, x: 7, y: 8 };
    assert_eq!(inputs, [Input::Move { x: 100, y: 200 }, left(true), left(false), Input::Move { x: 7, y: 8 }, right(true), right(false)]);
    assert_eq!(
        events(&inputs),
        [
            mouse(PointerFlags::MOVE, 0, 100, 200),
            mouse(PointerFlags::DOWN | PointerFlags::LEFT_BUTTON, 0, 100, 200),
            mouse(PointerFlags::LEFT_BUTTON, 0, 100, 200),
            mouse(PointerFlags::MOVE, 0, 7, 8),
            mouse(PointerFlags::DOWN | PointerFlags::RIGHT_BUTTON, 0, 7, 8),
            mouse(PointerFlags::RIGHT_BUTTON, 0, 7, 8),
        ]
    );
}

#[test]
fn a_click_first_brings_back_a_pointer_the_local_mouse_moved_away() {
    // The real mouse shares the translator: if it moved the remote pointer since the scripted
    // move, the click puts it back first, so the press lands where the script says.
    let mut translator = InputTranslator::new();
    let move_events = Input::Move { x: 100, y: 200 }.events(&mut translator);
    assert_eq!(move_events.as_slice(), [mouse(PointerFlags::MOVE, 0, 100, 200)]);
    let local = translator.mouse_move_to_desktop(5, 5);
    assert_eq!(local.as_slice(), [mouse(PointerFlags::MOVE, 0, 5, 5)]);
    let press = Input::Button { button: MouseButton::Left, pressed: true, x: 100, y: 200 }.events(&mut translator);
    assert_eq!(
        press.as_slice(),
        [mouse(PointerFlags::MOVE, 0, 100, 200), mouse(PointerFlags::DOWN | PointerFlags::LEFT_BUTTON, 0, 100, 200)]
    );
}

#[test]
fn a_wheel_step_sends_one_vertical_notch_of_120_units_per_event_positive_up() {
    let up = script_inputs("move:10,20;wheel:2");
    assert_eq!(up, [Input::Move { x: 10, y: 20 }, Input::Wheel { up: true, x: 10, y: 20 }, Input::Wheel { up: true, x: 10, y: 20 }]);
    assert_eq!(
        events(&up),
        [
            mouse(PointerFlags::MOVE, 0, 10, 20),
            mouse(PointerFlags::VERTICAL_WHEEL, 120, 10, 20),
            mouse(PointerFlags::VERTICAL_WHEEL, 120, 10, 20),
        ]
    );
    let down = script_inputs("move:10,20;wheel:-3");
    assert_eq!(down.len(), 4);
    assert_eq!(&events(&down)[1..], [mouse(PointerFlags::VERTICAL_WHEEL, -120, 10, 20); 3]);
}

#[test]
fn wheel_notches_go_on_the_wire_as_mstsc_sends_them() {
    // MS-RDPBCGR 2.2.8.1.1.3.1.1.3: the rotation is a 9-bit two's-complement value whose sign bit
    // is PTRFLAGS_WHEEL_NEGATIVE; positive turns the wheel away from the user (scrolls up), as a
    // positive WM_MOUSEWHEEL delta does on Windows.
    let wire = |notch: &str| {
        let inputs = script_inputs(&format!("move:1,2;wheel:{notch}"));
        let FastPathInputEvent::MouseEvent(pdu) = events(&inputs)[1] else { panic!("not a mouse event") };
        let bytes = ironrdp_pdu::encode_vec(&pdu).unwrap();
        u16::from_le_bytes([bytes[0], bytes[1]])
    };
    // VERTICAL_WHEEL (0x0200) | 120 (0x78).
    assert_eq!(wire("1"), 0x0278);
    // VERTICAL_WHEEL | WHEEL_NEGATIVE (0x0100) | -120 as 9 bits (0x188, low byte 0x88).
    assert_eq!(wire("-1"), 0x0388);
}

// ---------------------------------------------------------------------------------------------
// Schedule

/// Takes everything due from `t0` up to `until`, stepping 1 ms at a time, with the time each
/// came due at in milliseconds after `t0`.
fn run(keys: &mut RemoteKeys, t0: Instant, until: Duration) -> Vec<(u128, Due)> {
    let mut taken = Vec::new();
    let mut at = Duration::ZERO;
    while at <= until {
        for due in keys.take_due(t0 + at) {
            taken.push((at.as_millis(), due));
        }
        at += Duration::from_millis(1);
    }
    taken
}

#[test]
fn nothing_is_due_before_the_session_is_first_up() {
    let mut keys = RemoteKeys::new(parse_script("key:enter").unwrap());
    assert_eq!(keys.next_due(), None);
    assert!(keys.take_due(Instant::now() + Duration::from_secs(60)).is_empty());
    assert!(!keys.finished());
}

#[test]
fn events_are_due_in_order_with_the_scripted_waits_and_a_gap_between_events() {
    assert_eq!(EVENT_GAP, Duration::from_millis(30));
    let mut keys = RemoteKeys::new(parse_script("wait:1;key:win+r;wait:0.5;text:ab;key:enter").unwrap());
    let t0 = Instant::now();
    keys.connected(t0);
    assert_eq!(keys.next_due(), Some(t0), "the first step starts when the session is up");
    let taken = run(&mut keys, t0, Duration::from_secs(5));
    let k = |code, pressed| Due::Input(Input::Key(code, pressed));
    let u = |c, pressed| Due::Input(Input::Unicode(c, pressed));
    assert_eq!(
        taken,
        [
            (0, Due::Step(0)),
            // After the one-second wait.
            (1000, Due::Step(1)),
            (1000, k(KeyCode::SuperLeft, true)),
            (1030, k(KeyCode::KeyR, true)),
            (1060, k(KeyCode::KeyR, false)),
            (1090, k(KeyCode::SuperLeft, false)),
            // 30 ms after the last event of the step, then half a second.
            (1120, Due::Step(2)),
            (1620, Due::Step(3)),
            (1620, u('a', true)),
            (1650, u('a', false)),
            (1680, u('b', true)),
            (1710, u('b', false)),
            (1740, Due::Step(4)),
            (1740, k(KeyCode::Enter, true)),
            (1770, k(KeyCode::Enter, false)),
        ]
    );
    assert!(keys.finished());
    assert_eq!(keys.next_due(), None);
}

#[test]
fn mouse_steps_share_the_schedule_and_the_gap_with_key_steps() {
    let mut keys = RemoteKeys::new(parse_script("move:50,60;click;wait:0.5;wheel:-2;key:enter;click:right").unwrap());
    let t0 = Instant::now();
    keys.connected(t0);
    let taken = run(&mut keys, t0, Duration::from_secs(5));
    let i = Due::Input;
    let left = |pressed| i(Input::Button { button: MouseButton::Left, pressed, x: 50, y: 60 });
    let right = |pressed| i(Input::Button { button: MouseButton::Right, pressed, x: 50, y: 60 });
    let wheel_down = i(Input::Wheel { up: false, x: 50, y: 60 });
    assert_eq!(
        taken,
        [
            (0, Due::Step(0)),
            (0, i(Input::Move { x: 50, y: 60 })),
            (30, Due::Step(1)),
            (30, left(true)),
            (60, left(false)),
            (90, Due::Step(2)),
            // Half a second, then one event per notch, 30 ms apart.
            (590, Due::Step(3)),
            (590, wheel_down),
            (620, wheel_down),
            (650, Due::Step(4)),
            (650, i(Input::Key(KeyCode::Enter, true))),
            (680, i(Input::Key(KeyCode::Enter, false))),
            (710, Due::Step(5)),
            (710, right(true)),
            (740, right(false)),
        ]
    );
    assert!(keys.finished());
}

#[test]
fn a_reconnect_neither_restarts_nor_moves_the_script() {
    let mut keys = RemoteKeys::new(parse_script("key:a;wait:10;key:b").unwrap());
    let t0 = Instant::now();
    keys.connected(t0);
    assert_eq!(keys.take_due(t0 + Duration::from_secs(1)).len(), 4, "step 0, a down, a up, step 1");
    keys.connected(t0 + Duration::from_secs(5));
    assert_eq!(keys.next_due(), Some(t0 + Duration::from_millis(10_060)));
    let rest = keys.take_due(t0 + Duration::from_secs(60));
    assert_eq!(
        rest,
        [Due::Step(2), Due::Input(Input::Key(KeyCode::KeyB, true)), Due::Input(Input::Key(KeyCode::KeyB, false))]
    );
    assert!(keys.finished());
    keys.connected(t0 + Duration::from_secs(70));
    assert!(keys.take_due(t0 + Duration::from_secs(120)).is_empty(), "never run a second time");
}

#[test]
fn a_late_wakeup_takes_everything_due_in_order() {
    let mut keys = RemoteKeys::new(parse_script("key:ctrl+l;text:x").unwrap());
    let t0 = Instant::now();
    keys.connected(t0);
    let all = keys.take_due(t0 + Duration::from_secs(1));
    let inputs: Vec<Input> = all.iter().filter_map(|d| if let Due::Input(i) = d { Some(*i) } else { None }).collect();
    assert_eq!(
        events(&inputs),
        [
            down(false, 0x1D),
            down(false, 0x26),
            up(false, 0x26),
            up(false, 0x1D),
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), 0x78),
            FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0x78),
        ]
    );
}

#[test]
fn step_descriptions_do_not_contain_the_typed_text() {
    let script = parse_script("text:secret-ish;key:win+r;wait:2.5").unwrap();
    let described: Vec<String> = script.0.iter().map(Step::describe).collect();
    assert_eq!(described, ["text, 10 characters", "key win+r", "wait 2.5 s"]);
}

#[test]
fn mouse_step_descriptions_name_the_position() {
    let script = parse_script("move:10,20;click;click:right;wheel:3;wheel:-1").unwrap();
    let described: Vec<String> = script.0.iter().map(Step::describe).collect();
    assert_eq!(
        described,
        ["move to 10,20", "click left at 10,20", "click right at 10,20", "wheel up 3 at 10,20", "wheel down 1 at 10,20"]
    );
}
