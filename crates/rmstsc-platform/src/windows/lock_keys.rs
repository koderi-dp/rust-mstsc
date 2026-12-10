use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VIRTUAL_KEY, VK_CAPITAL, VK_NUMLOCK, VK_SCROLL};

use crate::LockKeyState;

/// Whether a toggle key is on: the low bit of `GetKeyState`'s result.
fn toggled(key: VIRTUAL_KEY) -> bool {
    // SAFETY: `GetKeyState` only reads the calling thread's keyboard state; any virtual-key code is
    // a valid argument and no pointers are involved.
    let state = unsafe { GetKeyState(i32::from(key.0)) };
    state & 1 == 1
}

pub fn read() -> LockKeyState {
    LockKeyState { caps: toggled(VK_CAPITAL), num: toggled(VK_NUMLOCK), scroll: toggled(VK_SCROLL) }
}
