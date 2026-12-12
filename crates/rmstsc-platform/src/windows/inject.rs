//! `SendInput` for `crate::inject`: [`to_inputs`] turns an [`Input`] into `INPUT` structures (pure),
//! and [`send`] is the only call into the OS.

use std::io;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_CAPITAL,
    VK_NUMLOCK, VK_SCROLL,
};

use crate::inject::{Button, Input, LockKey, ScreenMap};

/// `XBUTTON1` and `XBUTTON2` (winuser.h), for `mouseData`.
const XBUTTON1: u32 = 0x0001;
const XBUTTON2: u32 = 0x0002;

fn key(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

fn mouse(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

fn absolute(map: &ScreenMap, x: u32, y: u32) -> (i32, i32, MOUSE_EVENT_FLAGS) {
    let (nx, ny) = map.normalize(x, y);
    (nx, ny, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)
}

/// The `INPUT` structures for `input`. [`Input::SyncLocks`] gives none: the injector resolves it
/// into [`Input::ToggleLock`]s first, from the current lock state.
pub fn to_inputs(input: Input, map: &ScreenMap) -> Vec<INPUT> {
    match input {
        Input::Key { scancode, extended, down } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !down {
                flags |= KEYEVENTF_KEYUP;
            }
            vec![key(VIRTUAL_KEY(0), u16::from(scancode), flags)]
        }
        Input::Unicode { unit, down } => {
            let flags = if down { KEYEVENTF_UNICODE } else { KEYEVENTF_UNICODE | KEYEVENTF_KEYUP };
            vec![key(VIRTUAL_KEY(0), unit, flags)]
        }
        Input::MoveTo { x, y } => {
            let (nx, ny, flags) = absolute(map, x, y);
            vec![mouse(nx, ny, 0, flags)]
        }
        Input::MoveBy { dx, dy } => vec![mouse(dx, dy, 0, MOUSEEVENTF_MOVE)],
        Input::Button { button, down, at } => {
            let (button_flags, data) = match (button, down) {
                (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (Button::X1, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
                (Button::X1, false) => (MOUSEEVENTF_XUP, XBUTTON1),
                (Button::X2, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
                (Button::X2, false) => (MOUSEEVENTF_XUP, XBUTTON2),
            };
            // A position goes in the same event, so the press happens exactly there.
            match at {
                Some((x, y)) => {
                    let (nx, ny, move_flags) = absolute(map, x, y);
                    vec![mouse(nx, ny, data, move_flags | button_flags)]
                }
                None => vec![mouse(0, 0, data, button_flags)],
            }
        }
        Input::Wheel { delta, horizontal } => {
            let flags = if horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL };
            // `mouseData` is a DWORD holding a signed amount.
            vec![mouse(0, 0, u32::from_ne_bytes(i32::from(delta).to_ne_bytes()), flags)]
        }
        Input::SyncLocks(_) => Vec::new(),
        Input::ToggleLock(lock) => {
            let vk = match lock {
                LockKey::Caps => VK_CAPITAL,
                LockKey::Num => VK_NUMLOCK,
                LockKey::Scroll => VK_SCROLL,
            };
            // Num Lock is an extended key when given by virtual-key code.
            let extended = if lock == LockKey::Num { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
            vec![key(vk, 0, extended), key(vk, 0, extended | KEYEVENTF_KEYUP)]
        }
    }
}

/// Puts `inputs` into the system's input stream. The only call to `SendInput`.
pub fn send(inputs: &[INPUT]) -> io::Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let size = i32::try_from(size_of::<INPUT>()).map_err(io::Error::other)?;
    // SAFETY: `inputs` is a valid slice of fully initialised INPUT structures and `size` is the
    // size of one; SendInput only reads them.
    let sent = unsafe { SendInput(inputs, size) };
    if usize::try_from(sent).ok() == Some(inputs.len()) {
        Ok(())
    } else {
        let os = io::Error::last_os_error();
        Err(io::Error::new(os.kind(), format!("the system took {sent} of {} input events: {os}", inputs.len())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAP: ScreenMap = ScreenMap { output: (0, 0, 2560, 1600), desktop: (0, 0, 2560, 1600) };

    fn keyboard(input: &INPUT) -> KEYBDINPUT {
        assert_eq!(input.r#type, INPUT_KEYBOARD);
        // SAFETY: the type says the keyboard member is the one written.
        unsafe { input.Anonymous.ki }
    }

    fn pointer(input: &INPUT) -> MOUSEINPUT {
        assert_eq!(input.r#type, INPUT_MOUSE);
        // SAFETY: the type says the mouse member is the one written.
        unsafe { input.Anonymous.mi }
    }

    #[test]
    fn keys_go_by_scancode_with_the_extended_and_release_flags() {
        let down = to_inputs(Input::Key { scancode: 0x1D, extended: true, down: true }, &MAP);
        assert_eq!(down.len(), 1);
        let k = keyboard(&down[0]);
        assert_eq!((k.wVk, k.wScan), (VIRTUAL_KEY(0), 0x1D));
        assert_eq!(k.dwFlags, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY);

        let up = keyboard(&to_inputs(Input::Key { scancode: 0x1E, extended: false, down: false }, &MAP)[0]);
        assert_eq!(up.wScan, 0x1E);
        assert_eq!(up.dwFlags, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
    }

    #[test]
    fn characters_go_as_unicode_units() {
        let k = keyboard(&to_inputs(Input::Unicode { unit: 0xD83D, down: true }, &MAP)[0]);
        assert_eq!((k.wVk, k.wScan, k.dwFlags), (VIRTUAL_KEY(0), 0xD83D, KEYEVENTF_UNICODE));
        let k = keyboard(&to_inputs(Input::Unicode { unit: 0x00E9, down: false }, &MAP)[0]);
        assert_eq!(k.dwFlags, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
    }

    #[test]
    fn moves_are_absolute_on_the_virtual_desktop() {
        let m = pointer(&to_inputs(Input::MoveTo { x: 0, y: 0 }, &MAP)[0]);
        assert_eq!((m.dx, m.dy), (0, 0));
        assert_eq!(m.dwFlags, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
        let m = pointer(&to_inputs(Input::MoveTo { x: 2559, y: 1599 }, &MAP)[0]);
        assert_eq!((m.dx, m.dy), MAP.normalize(2559, 1599));
        assert!(m.dx <= 65535 && m.dy <= 65535);
        let m = pointer(&to_inputs(Input::MoveBy { dx: -3, dy: 4 }, &MAP)[0]);
        assert_eq!((m.dx, m.dy, m.dwFlags), (-3, 4, MOUSEEVENTF_MOVE));
    }

    #[test]
    fn buttons_map_to_their_flags_and_carry_their_position() {
        let cases = [
            (Button::Left, true, MOUSEEVENTF_LEFTDOWN, 0),
            (Button::Left, false, MOUSEEVENTF_LEFTUP, 0),
            (Button::Right, true, MOUSEEVENTF_RIGHTDOWN, 0),
            (Button::Right, false, MOUSEEVENTF_RIGHTUP, 0),
            (Button::Middle, true, MOUSEEVENTF_MIDDLEDOWN, 0),
            (Button::Middle, false, MOUSEEVENTF_MIDDLEUP, 0),
            (Button::X1, true, MOUSEEVENTF_XDOWN, XBUTTON1),
            (Button::X1, false, MOUSEEVENTF_XUP, XBUTTON1),
            (Button::X2, true, MOUSEEVENTF_XDOWN, XBUTTON2),
            (Button::X2, false, MOUSEEVENTF_XUP, XBUTTON2),
        ];
        for (button, down, flags, data) in cases {
            let m = pointer(&to_inputs(Input::Button { button, down, at: None }, &MAP)[0]);
            assert_eq!((m.dwFlags, m.mouseData, m.dx, m.dy), (flags, data, 0, 0), "{button:?} down {down}");
            let m = pointer(&to_inputs(Input::Button { button, down, at: Some((100, 200)) }, &MAP)[0]);
            assert_eq!(m.dwFlags, flags | MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
            assert_eq!((m.dx, m.dy, m.mouseData), (MAP.normalize(100, 200).0, MAP.normalize(100, 200).1, data));
        }
    }

    #[test]
    fn the_wheel_keeps_its_sign_and_direction() {
        let m = pointer(&to_inputs(Input::Wheel { delta: 120, horizontal: false }, &MAP)[0]);
        assert_eq!((m.dwFlags, m.mouseData), (MOUSEEVENTF_WHEEL, 120));
        let m = pointer(&to_inputs(Input::Wheel { delta: -240, horizontal: false }, &MAP)[0]);
        assert_eq!(i32::from_ne_bytes(m.mouseData.to_ne_bytes()), -240);
        let m = pointer(&to_inputs(Input::Wheel { delta: -120, horizontal: true }, &MAP)[0]);
        assert_eq!(m.dwFlags, MOUSEEVENTF_HWHEEL);
        assert_eq!(i32::from_ne_bytes(m.mouseData.to_ne_bytes()), -120);
    }

    #[test]
    fn a_lock_key_is_pressed_and_released_by_its_virtual_key() {
        let inputs = to_inputs(Input::ToggleLock(LockKey::Caps), &MAP);
        let (down, up) = (keyboard(&inputs[0]), keyboard(&inputs[1]));
        assert_eq!((down.wVk, down.dwFlags), (VK_CAPITAL, KEYBD_EVENT_FLAGS(0)));
        assert_eq!((up.wVk, up.dwFlags), (VK_CAPITAL, KEYEVENTF_KEYUP));
        let inputs = to_inputs(Input::ToggleLock(LockKey::Num), &MAP);
        assert_eq!(keyboard(&inputs[1]).dwFlags, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP);
        assert!(to_inputs(Input::SyncLocks(crate::LockKeyState::default()), &MAP).is_empty());
    }

    /// The one real `SendInput` call a test may make: a relative move by nothing, which reaches no
    /// program and leaves the pointer where it is (CLAUDE.md: no key, button or wheel event).
    #[test]
    fn the_system_takes_a_move_by_nothing() {
        let before = cursor();
        let result = send(&to_inputs(Input::MoveBy { dx: 0, dy: 0 }, &MAP));
        match result {
            // Not asserted: the person at the machine may move the mouse meanwhile.
            Ok(()) => println!("pointer before {before:?}, after {:?}", cursor()),
            // While another desktop takes the input (the lock screen, a screen saver, a UAC prompt)
            // the system refuses input from this one ("Access is denied"); only then is the test
            // skipped. With this session's own desktop in front the refusal is a failure.
            Err(error) if crate::windows::capture::secure_desktop_in_front() == Some(true) => {
                eprintln!("SKIPPED: another desktop takes the input (lock screen, screen saver or UAC prompt): {error}");
            }
            // Without an interactive desktop (SSH, a service) the system takes no input at all.
            Err(error) => assert!(
                crate::windows::capture::check_interactive().is_err(),
                "SendInput refused a move by nothing in an interactive session: {error}"
            ),
        }
        assert!(send(&[]).is_ok(), "nothing to send is not an error");
    }

    fn cursor() -> Option<(i32, i32)> {
        let mut point = windows::Win32::Foundation::POINT::default();
        // SAFETY: `point` is a valid place for the position.
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point) }.ok().map(|()| (point.x, point.y))
    }
}
