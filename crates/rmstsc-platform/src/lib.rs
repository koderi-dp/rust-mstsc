//! OS integration that cannot avoid `unsafe` or OS-specific APIs. The only crate in the workspace
//! where `unsafe` is allowed; every block needs a `// SAFETY:` comment. Each capability has one
//! module per OS and a fallback for every other OS (see "Platform adapters" in plan 2), so the
//! window never calls an OS API itself.

mod fallback;
#[cfg(windows)]
mod windows;

/// Whether the lock keys are on locally. A new remote connection is told this state, so Caps Lock
/// and Num Lock behave the same on both sides.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LockKeyState {
    pub caps: bool,
    pub num: bool,
    pub scroll: bool,
}

/// The local lock-key state. Windows asks the OS; other platforms report all keys off for now.
pub fn lock_keys() -> LockKeyState {
    #[cfg(windows)]
    {
        windows::lock_keys::read()
    }
    #[cfg(not(windows))]
    {
        fallback::lock_keys()
    }
}
