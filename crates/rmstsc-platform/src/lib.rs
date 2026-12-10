//! OS integration that cannot avoid `unsafe` or OS-specific APIs. The only crate in the workspace
//! where `unsafe` is allowed; every block needs a `// SAFETY:` comment. Each capability has one
//! module per OS and a fallback for every other OS (see "Platform adapters" in plan 2), so the
//! window never calls an OS API itself.

mod accent;
mod clipboard;
mod credentials;
mod fallback;
mod ui_font;
#[cfg(windows)]
mod windows;

pub use credentials::{CredentialKey, CredentialStore};
pub use accent::AccentColours;
pub use clipboard::ClipboardAdapter;
pub use ui_font::UiFont;

/// The user's accent colours (Windows: Settings > Personalisation > Colours); `None` uses the
/// Fluent default blue.
pub fn accent_colours() -> Option<AccentColours> {
    #[cfg(windows)]
    {
        windows::accent::read()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The system's UI font (Segoe UI on Windows); `None` keeps egui's built-in font.
pub fn ui_font() -> Option<UiFont> {
    #[cfg(windows)]
    {
        windows::ui_font::read()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The system's icon font (Windows: Segoe Fluent Icons, or Segoe MDL2 Assets on Windows 10);
/// `None` means text labels instead of icons.
pub fn icon_font() -> Option<UiFont> {
    #[cfg(windows)]
    {
        windows::ui_font::read_icons()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The OS clipboard for the session (Windows: IronRDP's `WinClipboard`). Call it on the window's
/// thread, which must pump window messages; `proxy` carries the clipboard's messages to the
/// session. Without an implementation, or if it cannot be set up (logged), the session runs
/// without clipboard redirection.
pub fn clipboard(proxy: impl ironrdp_cliprdr::backend::ClipboardMessageProxy + 'static) -> Box<dyn ClipboardAdapter> {
    #[cfg(windows)]
    {
        match windows::clipboard::create(proxy) {
            Ok(clipboard) => Box::new(clipboard),
            Err(e) => {
                tracing::warn!(error = %e, "the clipboard cannot be shared with the session");
                fallback_clipboard()
            }
        }
    }
    #[cfg(not(windows))]
    {
        drop(proxy);
        fallback_clipboard()
    }
}

/// A clipboard that shares nothing.
pub fn fallback_clipboard() -> Box<dyn ClipboardAdapter> {
    Box::new(fallback::NoClipboard)
}

/// The OS store for saved passwords: Windows Credential Manager on Windows, the fallback (stores
/// nothing) elsewhere for now.
pub fn credential_store() -> Box<dyn CredentialStore> {
    #[cfg(windows)]
    {
        Box::new(windows::credentials::CredentialManager)
    }
    #[cfg(not(windows))]
    {
        fallback_credential_store()
    }
}

/// The store that stores nothing; also used by tests.
pub fn fallback_credential_store() -> Box<dyn CredentialStore> {
    Box::new(fallback::NoCredentialStore)
}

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
