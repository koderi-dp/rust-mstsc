//! `--remote-keys SCRIPT`: a diagnostic that sends a scripted sequence of keys and mouse actions to
//! the remote session, so an unattended measurement can make the remote desktop do things (open a
//! page, go full screen, scroll) without a person and without pressing keys on the local machine.
//!
//! # Script
//!
//! Steps separated by `;`, run in order from the first time the session is up (a reconnect neither
//! restarts nor moves them):
//!
//! - `wait:<seconds>`: pause, decimals allowed (`wait:1.5`).
//! - `text:<string>`: type the string as Unicode key events, so the remote keyboard layout does not
//!   matter. The string runs to the next `;`, exactly as written; `\;` is a semicolon and `\\` a
//!   backslash. Control characters are refused (use `key:enter`, `key:tab`).
//! - `key:<combo>`: press and release a combination such as `win+r`, `ctrl+l`, `alt+f4`, `f11`.
//!   Names are case-insensitive and joined by `+`; every name but the last must be a modifier.
//!   Modifiers go down in order, then the key goes down and up, then the modifiers go up in reverse.
//! - `move:<x>,<y>`: move the remote pointer to that pixel of the session (whole, non-negative).
//! - `click` / `click:right`: press and release the left (or right) button at the position of the
//!   last `move:`.
//! - `wheel:<notches>`: turn the vertical wheel at the position of the last `move:`, one event of
//!   120 units per notch; positive scrolls up (away from the user), negative down.
//!
//! `click` and `wheel` need a `move:` earlier in the script. Whitespace around a step is ignored,
//! and the script may end with `;`.
//!
//! # Path
//!
//! The events go through the window's [`InputTranslator`] and its session input queue, the same
//! path as the real keyboard and mouse, and only while the session is connected. Keys are set-1
//! scancodes (with the extended flag where the key has one); text is
//! `TS_FP_UNICODE_KEYBOARD_EVENT`; mouse steps are `TS_FP_POINTER_EVENT`. The real mouse shares the
//! translator's pointer position, so a click or wheel event first moves the pointer back to the
//! scripted position if the local mouse moved it (no extra event otherwise). Each event is
//! [`EVENT_GAP`] after the one before, so the server sees them in order and as separate key strokes
//! and notches.

use std::time::{Duration, Instant};

use rmstsc_input::{Events, InputTranslator};
use winit::event::{MouseButton, MouseScrollDelta};
use winit::keyboard::KeyCode;

/// The pause after each key or mouse event.
pub const EVENT_GAP: Duration = Duration::from_millis(30);

/// One step of a script.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Seconds to wait.
    Wait(f64),
    /// Characters to type.
    Text(String),
    /// A combination: `name` as written (lower case, no spaces), `keys` with the modifiers first.
    Key { name: String, keys: Vec<KeyCode> },
    /// Move the pointer to a session pixel.
    Move { x: u16, y: u16 },
    /// Press and release `button` (left or right) at the scripted position (`x`, `y`).
    Click { button: MouseButton, x: u16, y: u16 },
    /// Turn the vertical wheel by `notches` (positive = up, never 0) at the scripted position.
    Wheel { notches: i32, x: u16, y: u16 },
}

impl Step {
    /// For the log: what the step does, without the text it types.
    pub fn describe(&self) -> String {
        match self {
            Step::Wait(seconds) => format!("wait {seconds} s"),
            Step::Text(text) => format!("text, {} characters", text.chars().count()),
            Step::Key { name, .. } => format!("key {name}"),
            Step::Move { x, y } => format!("move to {x},{y}"),
            Step::Click { button, x, y } => {
                let side = if *button == MouseButton::Right { "right" } else { "left" };
                format!("click {side} at {x},{y}")
            }
            Step::Wheel { notches, x, y } => {
                let direction = if *notches > 0 { "up" } else { "down" };
                format!("wheel {direction} {} at {x},{y}", notches.unsigned_abs())
            }
        }
    }
}

/// A parsed `--remote-keys` script.
#[derive(Clone, Debug, PartialEq)]
pub struct Script(pub Vec<Step>);

/// One scripted input event: a key or button going down or up, a pointer move, or a wheel notch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// A key by its position (scancode), `true` when pressed.
    Key(KeyCode, bool),
    /// A character (Unicode key event), `true` when pressed.
    Unicode(char, bool),
    /// The pointer moves to a session pixel.
    Move { x: u16, y: u16 },
    /// A button goes down or up at a session pixel.
    Button { button: MouseButton, pressed: bool, x: u16, y: u16 },
    /// One vertical wheel notch (120 units) at a session pixel, `up` away from the user.
    Wheel { up: bool, x: u16, y: u16 },
}

impl Input {
    /// The fast-path events for this input, through the window's translator (which keeps track of
    /// what is held, so a focus loss releases scripted keys and buttons too). A button or wheel
    /// event first moves the pointer to its position, which sends nothing unless the local mouse
    /// moved it away since the scripted move.
    pub fn events(self, translator: &mut InputTranslator) -> Events {
        match self {
            Input::Key(code, pressed) => translator.key(code, pressed),
            Input::Unicode(character, pressed) => translator.unicode(character, pressed),
            Input::Move { x, y } => translator.mouse_move_to_desktop(x, y),
            Input::Button { button, pressed, x, y } => {
                let mut events = translator.mouse_move_to_desktop(x, y);
                events.extend(translator.mouse_button(button, pressed));
                events
            }
            Input::Wheel { up, x, y } => {
                let mut events = translator.mouse_move_to_desktop(x, y);
                // The same path as a real wheel's line delta: positive lines are away from the user.
                let lines = if up { 1.0 } else { -1.0 };
                events.extend(translator.wheel(MouseScrollDelta::LineDelta(0.0, lines)));
                events
            }
        }
    }
}

/// Parses a script; the error names the step. Used by clap for `--remote-keys`.
pub fn parse_script(text: &str) -> Result<Script, String> {
    let mut raw = split(text)?;
    if raw.iter().all(|step| step.trim().is_empty()) {
        return Err("the script has no steps".to_owned());
    }
    // A `;` at the end is allowed.
    if raw.last().is_some_and(|step| step.trim().is_empty()) {
        raw.pop();
    }
    // The position of the last `move:`, for the clicks and wheel turns after it.
    let mut position = None;
    let steps = raw
        .iter()
        .enumerate()
        .map(|(i, step)| {
            parse_step(step, &mut position).map_err(|e| format!("step {} ({:?}): {e}", i + 1, step.trim()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Script(steps))
}

/// The most notches one `wheel:` step may turn, so a typo cannot schedule hours of scrolling.
const MAX_NOTCHES: u32 = 1000;

/// Splits at unescaped `;` and resolves the `\;` and `\\` escapes.
fn split(text: &str) -> Result<Vec<String>, String> {
    let mut steps = vec![String::new()];
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let current = steps.last_mut().ok_or("unreachable")?;
        match c {
            ';' => steps.push(String::new()),
            '\\' => match chars.next() {
                Some(escaped @ (';' | '\\')) => current.push(escaped),
                Some(other) => return Err(format!("unknown escape \"\\{other}\" (only \\; and \\\\ are escapes)")),
                None => return Err("the script ends in the middle of an escape (a lone \\)".to_owned()),
            },
            _ => current.push(c),
        }
    }
    Ok(steps)
}

/// Parses one step; `position` is the last scripted pointer position, updated by `move:`.
fn parse_step(step: &str, position: &mut Option<(u16, u16)>) -> Result<Step, String> {
    let step = step.trim_start();
    if step.trim().is_empty() {
        return Err("the step is empty".to_owned());
    }
    let needs_position = |kind: &str| {
        position.ok_or_else(|| format!("{kind} needs a position: put a move:<x>,<y> step before it"))
    };
    if step.trim_end() == "click" {
        let (x, y) = needs_position("click")?;
        return Ok(Step::Click { button: MouseButton::Left, x, y });
    }
    let Some((kind, value)) = step.split_once(':') else {
        return Err(
            "expected wait:<seconds>, text:<string>, key:<combo>, move:<x>,<y>, click, click:right or wheel:<notches>"
                .to_owned(),
        );
    };
    match kind.trim_end() {
        "wait" => crate::dump::parse_seconds(value).map(Step::Wait),
        "text" => {
            if value.is_empty() {
                return Err("text: needs at least one character".to_owned());
            }
            if let Some(c) = value.chars().find(|c| c.is_control()) {
                return Err(format!("text: cannot type the control character {c:?}; use key:enter or key:tab"));
            }
            Ok(Step::Text(value.to_owned()))
        }
        "key" => {
            let keys = parse_combo(value)?;
            let name = value.split('+').map(|n| n.trim().to_ascii_lowercase()).collect::<Vec<_>>().join("+");
            Ok(Step::Key { name, keys })
        }
        "move" => {
            let (x, y) = parse_pixel_pair(value)?;
            *position = Some((x, y));
            Ok(Step::Move { x, y })
        }
        "click" => {
            if value.trim() != "right" {
                return Err(format!("expected click or click:right, not click:{}", value.trim()));
            }
            let (x, y) = needs_position("click")?;
            Ok(Step::Click { button: MouseButton::Right, x, y })
        }
        "wheel" => {
            let notches = value
                .trim()
                .parse::<i32>()
                .map_err(|_| format!("wheel: expected a whole number of notches (negative scrolls down), not {:?}", value.trim()))?;
            if notches == 0 {
                return Err("wheel: the number of notches cannot be zero".to_owned());
            }
            if notches.unsigned_abs() > MAX_NOTCHES {
                return Err(format!("wheel: at most {MAX_NOTCHES} notches in one step"));
            }
            let (x, y) = needs_position("wheel")?;
            Ok(Step::Wheel { notches, x, y })
        }
        other => Err(format!("unknown step kind {other:?}; expected wait, text, key, move, click or wheel")),
    }
}

/// Parses `<x>,<y>`: a session pixel, two whole non-negative numbers.
fn parse_pixel_pair(value: &str) -> Result<(u16, u16), String> {
    let parts: Vec<&str> = value.split(',').map(str::trim).collect();
    let [x, y] = parts.as_slice() else {
        return Err(format!("expected move:<x>,<y>, not move:{}", value.trim()));
    };
    let pixel = |text: &str| {
        if text.starts_with('-') {
            return Err(format!("move: a position cannot be negative ({text})"));
        }
        text.parse::<u16>().map_err(|_| format!("move: {text:?} is not a pixel (a whole number from 0 to 65535)"))
    };
    Ok((pixel(x)?, pixel(y)?))
}

/// Parses a combination such as `ctrl+shift+esc`: the keys in pressing order.
pub fn parse_combo(text: &str) -> Result<Vec<KeyCode>, String> {
    let names: Vec<&str> = text.split('+').map(str::trim).collect();
    let mut keys = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        if name.is_empty() {
            return Err(format!("key: missing a key name in {:?}", text.trim()));
        }
        let key = key_by_name(name).ok_or_else(|| format!("unknown key {name:?}; {KNOWN_KEYS}"))?;
        if i + 1 < names.len() && !is_modifier(key) {
            return Err(format!("{name:?} is not a modifier; only the last key of a combination may be one"));
        }
        if keys.contains(&key) {
            return Err(format!("{name:?} appears twice in {:?}", text.trim()));
        }
        keys.push(key);
    }
    Ok(keys)
}

/// The events of a combination: every key down in order, then up in reverse.
pub fn combo_inputs(keys: &[KeyCode]) -> Vec<Input> {
    let downs = keys.iter().map(|&k| Input::Key(k, true));
    let ups = keys.iter().rev().map(|&k| Input::Key(k, false));
    downs.chain(ups).collect()
}

/// The input events of a step, in order; none for a wait.
pub fn step_inputs(step: &Step) -> Vec<Input> {
    match step {
        Step::Wait(_) => Vec::new(),
        Step::Text(text) => text.chars().flat_map(|c| [Input::Unicode(c, true), Input::Unicode(c, false)]).collect(),
        Step::Key { keys, .. } => combo_inputs(keys),
        &Step::Move { x, y } => vec![Input::Move { x, y }],
        &Step::Click { button, x, y } => {
            vec![Input::Button { button, pressed: true, x, y }, Input::Button { button, pressed: false, x, y }]
        }
        &Step::Wheel { notches, x, y } => {
            let notch = Input::Wheel { up: notches > 0, x, y };
            // At most `MAX_NOTCHES`, so the conversion cannot fail.
            std::iter::repeat_n(notch, usize::try_from(notches.unsigned_abs()).unwrap_or(0)).collect()
        }
    }
}

fn is_modifier(key: KeyCode) -> bool {
    matches!(
        key,
        KeyCode::ControlLeft
            | KeyCode::ControlRight
            | KeyCode::ShiftLeft
            | KeyCode::ShiftRight
            | KeyCode::AltLeft
            | KeyCode::AltRight
            | KeyCode::SuperLeft
            | KeyCode::SuperRight
    )
}

/// The key names, in short, for error messages.
const KNOWN_KEYS: &str = "known keys: ctrl, shift, alt, win (rctrl, rshift, ralt or altgr, rwin for the right-hand ones), \
    enter, esc, space, tab, backspace, delete, insert, home, end, pageup, pagedown, up, down, left, right, menu, \
    printscreen, capslock, numlock, scrolllock, minus, equal, comma, period, slash, backslash, semicolon, quote, \
    backquote, bracketleft, bracketright, f1 to f24, a to z, 0 to 9";

/// Every key name the parser knows (aliases included), so the tests can check each has a scancode.
#[cfg(test)]
pub const KEY_NAMES: &[&str] = &[
    "ctrl", "control", "lctrl", "rctrl", "shift", "lshift", "rshift", "alt", "lalt", "ralt", "altgr", "win", "lwin", "rwin",
    "super", "enter", "return", "esc", "escape", "space", "tab", "backspace", "delete", "del", "insert", "ins", "home",
    "end", "pageup", "pgup", "pagedown", "pgdn", "up", "down", "left", "right", "menu", "apps", "printscreen", "capslock",
    "numlock", "scrolllock", "minus", "equal", "comma", "period", "slash", "backslash", "semicolon", "quote", "backquote",
    "bracketleft", "bracketright",
    "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12", "f13", "f14", "f15", "f16", "f17", "f18", "f19", "f20", "f21", "f22", "f23", "f24",
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z",
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9",
];

/// The key for a name (case-insensitive); the names are listed in `KEY_NAMES`.
fn key_by_name(name: &str) -> Option<KeyCode> {
    const LETTERS: [KeyCode; 26] = [
        KeyCode::KeyA, KeyCode::KeyB, KeyCode::KeyC, KeyCode::KeyD, KeyCode::KeyE, KeyCode::KeyF, KeyCode::KeyG,
        KeyCode::KeyH, KeyCode::KeyI, KeyCode::KeyJ, KeyCode::KeyK, KeyCode::KeyL, KeyCode::KeyM, KeyCode::KeyN,
        KeyCode::KeyO, KeyCode::KeyP, KeyCode::KeyQ, KeyCode::KeyR, KeyCode::KeyS, KeyCode::KeyT, KeyCode::KeyU,
        KeyCode::KeyV, KeyCode::KeyW, KeyCode::KeyX, KeyCode::KeyY, KeyCode::KeyZ,
    ];
    const DIGITS: [KeyCode; 10] = [
        KeyCode::Digit0, KeyCode::Digit1, KeyCode::Digit2, KeyCode::Digit3, KeyCode::Digit4, KeyCode::Digit5,
        KeyCode::Digit6, KeyCode::Digit7, KeyCode::Digit8, KeyCode::Digit9,
    ];
    const FUNCTION: [KeyCode; 24] = [
        KeyCode::F1, KeyCode::F2, KeyCode::F3, KeyCode::F4, KeyCode::F5, KeyCode::F6, KeyCode::F7, KeyCode::F8,
        KeyCode::F9, KeyCode::F10, KeyCode::F11, KeyCode::F12, KeyCode::F13, KeyCode::F14, KeyCode::F15, KeyCode::F16,
        KeyCode::F17, KeyCode::F18, KeyCode::F19, KeyCode::F20, KeyCode::F21, KeyCode::F22, KeyCode::F23, KeyCode::F24,
    ];
    let name = name.to_ascii_lowercase();
    if let [c] = name.as_bytes() {
        return match c {
            b'a'..=b'z' => Some(LETTERS[usize::from(c - b'a')]),
            b'0'..=b'9' => Some(DIGITS[usize::from(c - b'0')]),
            _ => None,
        };
    }
    if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<usize>().ok())
        && !name[1..].starts_with(['0', '+'])
    {
        return n.checked_sub(1).and_then(|i| FUNCTION.get(i)).copied();
    }
    Some(match name.as_str() {
        "ctrl" | "control" | "lctrl" => KeyCode::ControlLeft,
        "rctrl" => KeyCode::ControlRight,
        "shift" | "lshift" => KeyCode::ShiftLeft,
        "rshift" => KeyCode::ShiftRight,
        "alt" | "lalt" => KeyCode::AltLeft,
        "ralt" | "altgr" => KeyCode::AltRight,
        "win" | "lwin" | "super" => KeyCode::SuperLeft,
        "rwin" => KeyCode::SuperRight,
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Escape,
        "space" => KeyCode::Space,
        "tab" => KeyCode::Tab,
        "backspace" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "insert" | "ins" => KeyCode::Insert,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        "up" => KeyCode::ArrowUp,
        "down" => KeyCode::ArrowDown,
        "left" => KeyCode::ArrowLeft,
        "right" => KeyCode::ArrowRight,
        "menu" | "apps" => KeyCode::ContextMenu,
        "printscreen" => KeyCode::PrintScreen,
        "capslock" => KeyCode::CapsLock,
        "numlock" => KeyCode::NumLock,
        "scrolllock" => KeyCode::ScrollLock,
        "minus" => KeyCode::Minus,
        "equal" => KeyCode::Equal,
        "comma" => KeyCode::Comma,
        "period" => KeyCode::Period,
        "slash" => KeyCode::Slash,
        "backslash" => KeyCode::Backslash,
        "semicolon" => KeyCode::Semicolon,
        "quote" => KeyCode::Quote,
        "backquote" => KeyCode::Backquote,
        "bracketleft" => KeyCode::BracketLeft,
        "bracketright" => KeyCode::BracketRight,
        _ => return None,
    })
}

/// What falls due: the start of a step (for the log), or a key event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    /// Step `n` (from 0) starts.
    Step(usize),
    Input(Input),
}

/// The script as a timetable, counted from the first time the session is up.
pub struct RemoteKeys {
    pub script: Script,
    /// Offsets from the connection, in order.
    timetable: Vec<(Duration, Due)>,
    /// The first entry not yet taken.
    next: usize,
    connected_at: Option<Instant>,
}

impl RemoteKeys {
    pub fn new(script: Script) -> Self {
        let mut timetable = Vec::new();
        let mut at = Duration::ZERO;
        for (i, step) in script.0.iter().enumerate() {
            timetable.push((at, Due::Step(i)));
            if let Step::Wait(seconds) = step {
                at += Duration::from_secs_f64(*seconds);
            }
            for input in step_inputs(step) {
                timetable.push((at, Due::Input(input)));
                at += EVENT_GAP;
            }
        }
        Self { script, timetable, next: 0, connected_at: None }
    }

    /// The session is up; only the first call counts.
    pub fn connected(&mut self, now: Instant) {
        self.connected_at.get_or_insert(now);
    }

    fn due_at(&self, index: usize) -> Option<Instant> {
        let (offset, _) = self.timetable.get(index)?;
        self.connected_at.map(|at| at + *offset)
    }

    /// When the next entry falls due; `None` before the session is up and after the last entry.
    pub fn next_due(&self) -> Option<Instant> {
        self.due_at(self.next)
    }

    /// The entries due at `now`, in order; each is returned once.
    pub fn take_due(&mut self, now: Instant) -> Vec<Due> {
        let mut due = Vec::new();
        while self.due_at(self.next).is_some_and(|at| at <= now) {
            due.push(self.timetable[self.next].1);
            self.next += 1;
        }
        due
    }

    /// Every entry has been taken.
    pub fn finished(&self) -> bool {
        self.next >= self.timetable.len()
    }
}

#[cfg(test)]
#[path = "remote_keys_tests.rs"]
mod tests;
