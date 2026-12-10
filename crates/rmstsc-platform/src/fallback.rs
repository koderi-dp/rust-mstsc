//! Fallbacks for capabilities an OS has no implementation of yet. They compile everywhere and do
//! nothing harmful.

use crate::LockKeyState;

/// Without an OS implementation the lock keys are reported off.
#[cfg_attr(windows, allow(dead_code))]
pub fn lock_keys() -> LockKeyState {
    LockKeyState::default()
}

/// Shares nothing: without an OS implementation the session runs without clipboard redirection.
pub struct NoClipboard;

impl crate::clipboard::ClipboardAdapter for NoClipboard {
    fn is_available(&self) -> bool {
        false
    }
    fn backend_factory(&self) -> Option<Box<dyn ironrdp_cliprdr::backend::CliprdrBackendFactory + Send>> {
        None
    }
}

/// Captures nothing: system keys keep acting locally.
pub struct NoSystemKeyCapture;

impl crate::system_keys::SystemKeyCapture for NoSystemKeyCapture {
    fn is_available(&self) -> bool {
        false
    }
    fn set_state(&self, _state: crate::system_keys::CaptureState) {}
}

/// Stores nothing: without an OS store, "Remember password" is hidden and passwords stay in memory.
pub struct NoCredentialStore;

impl crate::credentials::CredentialStore for NoCredentialStore {
    fn is_available(&self) -> bool {
        false
    }
    fn load(&self, _key: &crate::CredentialKey) -> anyhow::Result<Option<zeroize::Zeroizing<String>>> {
        Ok(None)
    }
    fn store(&self, _key: &crate::CredentialKey, _password: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn forget(&self, _key: &crate::CredentialKey) -> anyhow::Result<()> {
        Ok(())
    }
}
