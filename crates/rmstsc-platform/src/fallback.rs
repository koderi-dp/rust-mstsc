//! Fallbacks for capabilities an OS has no implementation of yet. They compile everywhere and do
//! nothing harmful.

use crate::LockKeyState;

/// Without an OS implementation the lock keys are reported off.
#[cfg_attr(windows, allow(dead_code))]
pub fn lock_keys() -> LockKeyState {
    LockKeyState::default()
}
