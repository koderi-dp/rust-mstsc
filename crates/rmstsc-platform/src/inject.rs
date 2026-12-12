//! Input injection for the standalone server: keys, characters, mouse moves, buttons and the
//! wheel, as if typed on this machine. Windows: `SendInput`. Every other OS: an `Unsupported` error.
//!
//! [`Input`] is the OS-neutral description. [`Injector`] remembers which keys and buttons it holds
//! down, so [`Injector::release_all`] can let go of them when the client disconnects or is
//! replaced. Injected input goes to whatever window is in front, like a real keyboard's.

use std::collections::BTreeSet;
use std::io;

use crate::LockKeyState;

/// A mouse button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Button {
    Left,
    Right,
    Middle,
    /// The first side button ("back").
    X1,
    /// The second side button ("forward").
    X2,
}

/// A lock key, for matching the client's lock state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockKey {
    Caps,
    Num,
    Scroll,
}

/// One input event, without OS details. Positions are pixels of the captured display (the
/// server's desktop), `0..width` x `0..height`; they are clamped to it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// A key by its scancode (set 1, as RDP sends it), with the extended (E0) prefix or not.
    Key { scancode: u8, extended: bool, down: bool },
    /// One UTF-16 code unit typed as a character (a surrogate pair is two events).
    Unicode { unit: u16, down: bool },
    /// The pointer moves to a pixel of the display.
    MoveTo { x: u32, y: u32 },
    /// The pointer moves by a distance (subject to the OS's pointer speed and acceleration).
    MoveBy { dx: i32, dy: i32 },
    /// A button goes down or up, at the pixel given (the pointer moves there first) or where the
    /// pointer is.
    Button { button: Button, down: bool, at: Option<(u32, u32)> },
    /// The wheel turns: 120 per notch, positive away from the user (vertical) or to the right
    /// (horizontal).
    Wheel { delta: i16, horizontal: bool },
    /// The lock keys (Caps, Num, Scroll) are made to match this state, by pressing those that
    /// differ.
    SyncLocks(LockKeyState),
    /// A lock key is pressed and released (how [`Input::SyncLocks`] is carried out).
    ToggleLock(LockKey),
}

/// Input carries what a user types: it must never be logged, so its debug form says only which
/// kind of event it is.
impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Key { .. } => "Key",
            Self::Unicode { .. } => "Unicode",
            Self::MoveTo { .. } => "MoveTo",
            Self::MoveBy { .. } => "MoveBy",
            Self::Button { .. } => "Button",
            Self::Wheel { .. } => "Wheel",
            Self::SyncLocks(_) => "SyncLocks",
            Self::ToggleLock(_) => "ToggleLock",
        };
        write!(f, "Input::{kind}(..)")
    }
}

/// Where the captured display lies on the virtual desktop, for absolute pointer positions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenMap {
    /// The display: left, top, width, height in desktop pixels.
    pub output: (i32, i32, u32, u32),
    /// The virtual desktop (every display): left, top, width, height.
    pub desktop: (i32, i32, u32, u32),
}

impl ScreenMap {
    /// A single display that is the whole desktop.
    pub fn single(width: u32, height: u32) -> Self {
        Self { output: (0, 0, width, height), desktop: (0, 0, width, height) }
    }

    pub fn from_output(output: &crate::capture::OutputInfo) -> Self {
        Self { output: (output.left, output.top, output.width, output.height), desktop: output.desktop }
    }

    /// The absolute coordinates (0..=65535 across the virtual desktop) that put the pointer on
    /// pixel `x, y` of the display. Windows turns them back into pixels as `value * size / 65536`,
    /// rounded down, so each value is rounded up here to land exactly on the pixel.
    pub fn normalize(&self, x: u32, y: u32) -> (i32, i32) {
        let (ol, ot, ow, oh) = self.output;
        let (dl, dt, dw, dh) = self.desktop;
        let axis = |pos: u32, output_start: i32, output_len: u32, desktop_start: i32, desktop_len: u32| -> i32 {
            let pos = i64::from(pos.min(output_len.saturating_sub(1)));
            let len = i64::from(desktop_len.max(1));
            let pixel = (i64::from(output_start) + pos - i64::from(desktop_start)).clamp(0, len - 1);
            let value = (pixel * 65536 + len - 1) / len;
            i32::try_from(value.clamp(0, 65535)).unwrap_or(0)
        };
        (axis(x, ol, ow, dl, dw), axis(y, ot, oh, dt, dh))
    }
}

/// The lock keys to press so that `current` becomes `wanted`.
pub fn lock_toggles(current: LockKeyState, wanted: LockKeyState) -> Vec<LockKey> {
    let mut keys = Vec::new();
    if current.caps != wanted.caps {
        keys.push(LockKey::Caps);
    }
    if current.num != wanted.num {
        keys.push(LockKey::Num);
    }
    if current.scroll != wanted.scroll {
        keys.push(LockKey::Scroll);
    }
    keys
}

/// What is held down through injected input.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    keys: BTreeSet<(u8, bool)>,
    units: BTreeSet<u16>,
    buttons: BTreeSet<Button>,
}

impl Held {
    /// Records the effect of `input` (sent successfully).
    pub fn note(&mut self, input: &Input) {
        match *input {
            Input::Key { scancode, extended, down: true } => {
                self.keys.insert((scancode, extended));
            }
            Input::Key { scancode, extended, down: false } => {
                self.keys.remove(&(scancode, extended));
            }
            Input::Unicode { unit, down: true } => {
                self.units.insert(unit);
            }
            Input::Unicode { unit, down: false } => {
                self.units.remove(&unit);
            }
            Input::Button { button, down: true, .. } => {
                self.buttons.insert(button);
            }
            Input::Button { button, down: false, .. } => {
                self.buttons.remove(&button);
            }
            Input::MoveTo { .. } | Input::MoveBy { .. } | Input::Wheel { .. } | Input::SyncLocks(_) | Input::ToggleLock(_) => {}
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.units.is_empty() && self.buttons.is_empty()
    }

    /// The events that release everything held (buttons first, then keys), and forgets it.
    pub fn take_releases(&mut self) -> Vec<Input> {
        let buttons = std::mem::take(&mut self.buttons).into_iter().map(|button| Input::Button { button, down: false, at: None });
        let units = std::mem::take(&mut self.units).into_iter().map(|unit| Input::Unicode { unit, down: false });
        let keys = std::mem::take(&mut self.keys)
            .into_iter()
            .map(|(scancode, extended)| Input::Key { scancode, extended, down: false });
        buttons.chain(units).chain(keys).collect()
    }
}

/// Sends input to this machine.
pub struct Injector {
    held: Held,
    map: ScreenMap,
}

impl Injector {
    /// An injector for the display at `map`. Fails where input cannot be injected (other OSes).
    pub fn new(map: ScreenMap) -> io::Result<Self> {
        if cfg!(windows) {
            Ok(Self { held: Held::default(), map })
        } else {
            Err(io::Error::new(io::ErrorKind::Unsupported, "input injection is not supported on this operating system"))
        }
    }

    /// The display moved or changed size.
    pub fn set_screen_map(&mut self, map: ScreenMap) {
        self.map = map;
    }

    pub fn screen_map(&self) -> ScreenMap {
        self.map
    }

    pub fn held(&self) -> &Held {
        &self.held
    }

    /// Sends one event. A refused event (for example while the secure desktop shows, or to a
    /// window of a program with higher rights) is an error; what is held is then unchanged.
    pub fn send(&mut self, input: Input) -> io::Result<()> {
        if let Input::SyncLocks(wanted) = input {
            for key in lock_toggles(crate::lock_keys(), wanted) {
                self.send(Input::ToggleLock(key))?;
            }
            return Ok(());
        }
        self.send_os(input)?;
        self.held.note(&input);
        Ok(())
    }

    /// Releases every key and button held through this injector. Everything is forgotten even if
    /// the OS refuses a release (there is nothing better to do with it); the first error is
    /// returned.
    pub fn release_all(&mut self) -> io::Result<()> {
        let mut result = Ok(());
        for release in self.held.take_releases() {
            if let Err(error) = self.send_os(release)
                && result.is_ok()
            {
                result = Err(error);
            }
        }
        result
    }

    fn send_os(&self, input: Input) -> io::Result<()> {
        #[cfg(windows)]
        {
            crate::windows::inject::send(&crate::windows::inject::to_inputs(input, &self.map))
        }
        #[cfg(not(windows))]
        {
            let _ = input;
            Err(io::Error::new(io::ErrorKind::Unsupported, "input injection is not supported on this operating system"))
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Windows does with an absolute coordinate: `value * size / 65536`, rounded down.
    fn windows_pixel(value: i32, len: u32) -> i64 {
        i64::from(value) * i64::from(len) / 65536
    }

    #[test]
    fn every_pixel_of_a_single_display_maps_back_to_itself() {
        for (w, h) in [(2560u32, 1600u32), (1920, 1080), (1366, 768), (800, 600), (3840, 2160), (7, 3)] {
            let map = ScreenMap::single(w, h);
            for x in 0..w {
                let (nx, _) = map.normalize(x, 0);
                assert!((0..=65535).contains(&nx));
                assert_eq!(windows_pixel(nx, w), i64::from(x), "{w}x{h}: x {x} -> {nx}");
            }
            for y in 0..h {
                let (_, ny) = map.normalize(0, y);
                assert_eq!(windows_pixel(ny, h), i64::from(y), "{w}x{h}: y {y} -> {ny}");
            }
        }
    }

    #[test]
    fn the_edges_are_zero_and_the_last_pixel() {
        let map = ScreenMap::single(2560, 1600);
        assert_eq!(map.normalize(0, 0), (0, 0));
        let (nx, ny) = map.normalize(2559, 1599);
        assert!(nx <= 65535 && ny <= 65535);
        assert_eq!((windows_pixel(nx, 2560), windows_pixel(ny, 1600)), (2559, 1599));
        // Past the edge is clamped to the last pixel.
        assert_eq!(map.normalize(9999, 9999), (nx, ny));
    }

    #[test]
    fn a_display_beside_another_maps_into_its_part_of_the_desktop() {
        // A 1920x1080 display at the origin and the captured 2560x1600 one to its left.
        let map = ScreenMap { output: (-2560, 0, 2560, 1600), desktop: (-2560, 0, 4480, 1600) };
        let (nx, ny) = map.normalize(0, 0);
        assert_eq!((nx, ny), (0, 0));
        let (nx, _) = map.normalize(2559, 0);
        assert_eq!(windows_pixel(nx, 4480), 2559, "the captured display's last column");
        // And the captured display at the origin with the other one to its right.
        let map = ScreenMap { output: (0, 0, 2560, 1600), desktop: (0, 0, 4480, 1600) };
        let (nx, _) = map.normalize(100, 0);
        assert_eq!(windows_pixel(nx, 4480), 100);
        // A desktop taller than the display (another display below).
        let map = ScreenMap { output: (0, 0, 1920, 1080), desktop: (0, 0, 1920, 2160) };
        let (_, ny) = map.normalize(0, 1079);
        assert_eq!(windows_pixel(ny, 2160), 1079);
    }

    #[test]
    fn held_keys_and_buttons_are_released_and_forgotten() {
        let mut held = Held::default();
        held.note(&Input::Key { scancode: 0x1D, extended: false, down: true });
        held.note(&Input::Key { scancode: 0x1D, extended: true, down: true });
        held.note(&Input::Key { scancode: 0x1D, extended: true, down: true }); // repeat
        held.note(&Input::Key { scancode: 0x2A, extended: false, down: true });
        held.note(&Input::Key { scancode: 0x2A, extended: false, down: false });
        held.note(&Input::Unicode { unit: 0x00E9, down: true });
        held.note(&Input::Button { button: Button::Left, down: true, at: Some((1, 2)) });
        held.note(&Input::Button { button: Button::X2, down: true, at: None });
        held.note(&Input::Button { button: Button::X2, down: false, at: None });
        held.note(&Input::Wheel { delta: 120, horizontal: false });
        let releases = held.take_releases();
        assert_eq!(
            releases,
            vec![
                Input::Button { button: Button::Left, down: false, at: None },
                Input::Unicode { unit: 0x00E9, down: false },
                Input::Key { scancode: 0x1D, extended: false, down: false },
                Input::Key { scancode: 0x1D, extended: true, down: false },
            ]
        );
        assert!(held.is_empty());
        assert!(held.take_releases().is_empty(), "released once only");
    }

    #[test]
    fn only_differing_lock_keys_are_pressed() {
        let off = LockKeyState::default();
        assert!(lock_toggles(off, off).is_empty());
        let caps = LockKeyState { caps: true, ..off };
        assert_eq!(lock_toggles(off, caps), vec![LockKey::Caps]);
        let all = LockKeyState { caps: true, num: true, scroll: true };
        assert_eq!(lock_toggles(caps, all), vec![LockKey::Num, LockKey::Scroll]);
        assert_eq!(lock_toggles(all, off), vec![LockKey::Caps, LockKey::Num, LockKey::Scroll]);
    }

    #[test]
    fn the_debug_form_shows_no_content() {
        let text = format!("{:?}", Input::Unicode { unit: u16::from(b'p'), down: true });
        assert_eq!(text, "Input::Unicode(..)");
        let text = format!("{:?}", Input::MoveTo { x: 1234, y: 567 });
        assert!(!text.contains("1234") && !text.contains("567"));
    }

    #[cfg(not(windows))]
    #[test]
    fn other_systems_say_injection_is_not_supported() {
        let error = Injector::new(ScreenMap::single(10, 10)).err().map(|e| e.kind());
        assert_eq!(error, Some(io::ErrorKind::Unsupported));
    }
}
