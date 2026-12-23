//! OS integration that cannot avoid `unsafe` or OS-specific APIs. The only crate in the workspace
//! where `unsafe` is allowed; every block needs a `// SAFETY:` comment. Each capability has one
//! module per OS and a fallback for every other OS (see "Platform adapters" in plan 2), so the
//! window never calls an OS API itself.

mod accent;
pub mod capture;
mod certificates;
mod clipboard;
pub mod console;
pub mod encode;
mod credentials;
mod system_keys;
mod fallback;
mod gpu_share;
pub mod inject;
pub mod install;
mod link;
pub mod logon;
pub mod pipe;
pub mod power;
pub mod service;
pub mod session;
pub mod sound;
mod ui_font;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

pub use certificates::{CertificateKey, CertificateStore, MemoryCertificateStore};
pub use credentials::{CredentialKey, CredentialStore};
pub use accent::AccentColours;
pub use clipboard::{ClipboardAdapter, ServerClipboard, server_clipboard_supported};
pub use gpu_share::{AdapterLuid, GpuShareError, ImportedNv12, Nv12Importer, SharedFenceValue, SharedNv12Texture, adapter_luid};
pub use link::{LinkStats, Liveness, apply_liveness, keepalive_idle, link_stats, unacked_limit};
pub use system_keys::{CaptureState, KeySink, SystemKeyCapture, is_system_combo, should_capture};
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

/// The OS clipboard for the session (IronRDP's `WinClipboard` or `MacClipboard`). Call it on the window's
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
    #[cfg(target_os = "macos")]
    {
        match macos::clipboard::create(proxy) {
            Ok(clipboard) => Box::new(clipboard),
            Err(e) => {
                tracing::warn!(error = %e, "the clipboard cannot be shared with the session");
                fallback_clipboard()
            }
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        drop(proxy);
        fallback_clipboard()
    }
}

/// Sends system keys (the Windows key, Alt+Tab, ...) to `sink` instead of the local OS while the
/// window is focused and full screen (`SystemKeyCapture::set_state`). Windows: a low-level
/// keyboard hook on its own thread, removed on drop; one capture per process. macOS: an event tap,
/// likewise, once the user allows it. Elsewhere: the fallback, keys stay local.
pub fn system_key_capture(sink: KeySink) -> anyhow::Result<Box<dyn SystemKeyCapture>> {
    #[cfg(windows)]
    {
        Ok(Box::new(windows::keyboard_hook::create(sink)?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::system_keys::create(sink)?))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Ok(fallback_system_key_capture(sink))
    }
}

/// A capture that captures nothing; `sink` is never called.
pub fn fallback_system_key_capture(sink: KeySink) -> Box<dyn SystemKeyCapture> {
    drop(sink);
    Box::new(fallback::NoSystemKeyCapture)
}

/// A clipboard that shares nothing.
pub fn fallback_clipboard() -> Box<dyn ClipboardAdapter> {
    Box::new(fallback::NoClipboard)
}

/// The OS store for saved passwords: Windows Credential Manager on Windows, the login keychain on
/// macOS, the fallback (stores nothing) elsewhere for now.
pub fn credential_store() -> Box<dyn CredentialStore> {
    #[cfg(windows)]
    {
        Box::new(windows::credentials::CredentialManager)
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::credentials::Keychain)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        fallback_credential_store()
    }
}

/// Where certificates the user chose to trust are remembered ("Don't ask again for this
/// computer"): Windows Credential Manager on Windows, like saved passwords (per user, closed to
/// other users); on macOS a file only the user can read and write; elsewhere, for now, memory for
/// the life of the process.
pub fn certificate_store() -> Box<dyn CertificateStore> {
    #[cfg(windows)]
    {
        Box::new(windows::certificates::CredentialManagerCertificates)
    }
    #[cfg(target_os = "macos")]
    {
        match macos::certificates::FileCertificates::of_user() {
            Some(store) => Box::new(store),
            None => Box::new(MemoryCertificateStore::default()),
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Box::new(MemoryCertificateStore::default())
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

/// Where the window keeps what it remembers between runs (no secrets). macOS only for now: `None`
/// elsewhere remembers nothing.
pub fn settings_dir() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    {
        macos::support_dir()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// The directory for a program's data that belongs to the user and this machine, when the
/// environment names an absolute one: `%LOCALAPPDATA%` on Windows; elsewhere `$XDG_DATA_HOME`,
/// or `~/.local/share`.
pub fn local_data_dir() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("share")));
    base.filter(|b| b.is_absolute())
}
