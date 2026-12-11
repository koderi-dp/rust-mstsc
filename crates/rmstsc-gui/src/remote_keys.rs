//! `--remote-keys SCRIPT`: a diagnostic that types a scripted key sequence into the remote session,
//! so an unattended measurement can make the remote desktop do things (open a page, go full
//! screen) without a person and without pressing keys on the local machine.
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
//!
//! Whitespace around a step is ignored, and the script may end with `;`.
//!
//! # Path
//!
//! The events go through the window's [`InputTranslator`] and its session input queue, the same
//! path as the real keyboard, and only while the session is connected. Keys are set-1 scancodes
//! (with the extended flag where the key has one); text is `TS_FP_UNICODE_KEYBOARD_EVENT`. Each
//! event is [`EVENT_GAP`] after the one before, so the server sees them in order and as separate
//! key strokes.

use std::time::{Duration, Instant};

use rmstsc_input::{Events, InputTranslator};
use winit::keyboard::KeyCode;

/// The pause after each key event.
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
}

impl Step {
    /// For the log: what the step does, without the text it types.
    pub fn describe(&self) -> String {
        match self {
            Step::Wait(seconds) => format!("wait {seconds} s"),
            Step::Text(text) => format!("text, {} characters", text.chars().count()),
            Step::Key { name, .. } => format!("key {name}"),
        }
    }
}

/// A parsed `--remote-keys` script.
#[derive(Clone, Debug, PartialEq)]
pub struct Script(pub Vec<Step>);

/// One key going down or up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyInput {
    /// A key by its position (scancode), `true` when pressed.
    Key(KeyCode, bool),
    /// A character (Unicode key event), `true` when pressed.
    Unicode(char, bool),
}

impl KeyInput {
    /// The fast-path events for this input, through the window's translator (which keeps track of
    /// what is held, so a focus loss releases scripted keys too).
    pub fn events(self, translator: &mut InputTranslator) -> Events {
        match self {
            KeyInput::Key(code, pressed) => translator.key(code, pressed),
            KeyInput::Unicode(character, pressed) => translator.unicode(character, pressed),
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
    let steps = raw
        .iter()
        .enumerate()
        .map(|(i, step)| parse_step(step).map_err(|e| format!("step {} ({:?}): {e}", i + 1, step.trim())))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Script(steps))
}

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

fn parse_step(step: &str) -> Result<Step, String> {
    let step = step.trim_start();
    if step.trim().is_empty() {
        return Err("the step is empty".to_owned());
    }
    let Some((kind, value)) = step.split_once(':') else {
        return Err("expected wait:<seconds>, text:<string> or key:<combo>".to_owned());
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
        other => Err(format!("unknown step kind {other:?}; expected wait, text or key")),
    }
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
pub fn combo_inputs(keys: &[KeyCode]) -> Vec<KeyInput> {
    let downs = keys.iter().map(|&k| KeyInput::Key(k, true));
    let ups = keys.iter().rev().map(|&k| KeyInput::Key(k, false));
    downs.chain(ups).collect()
}

/// The key events of a step, in order; none for a wait.
pub fn step_inputs(step: &Step) -> Vec<KeyInput> {
    match step {
        Step::Wait(_) => Vec::new(),
        Step::Text(text) => text.chars().flat_map(|c| [KeyInput::Unicode(c, true), KeyInput::Unicode(c, false)]).collect(),
        Step::Key { keys, .. } => combo_inputs(keys),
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
    Input(KeyInput),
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
