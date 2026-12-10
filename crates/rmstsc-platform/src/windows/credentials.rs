//! Windows Credential Manager through `keyring` (no `unsafe` here; `keyring` owns the OS calls).

use anyhow::Context as _;
use zeroize::Zeroizing;

use crate::credentials::{CredentialKey, CredentialStore};

pub struct CredentialManager;

fn entry(key: &CredentialKey) -> anyhow::Result<keyring::Entry> {
    keyring::Entry::new(&key.service(), &key.user).context("cannot open Windows Credential Manager")
}

impl CredentialStore for CredentialManager {
    fn is_available(&self) -> bool {
        true
    }

    fn load(&self, key: &CredentialKey) -> anyhow::Result<Option<Zeroizing<String>>> {
        match entry(key)?.get_password() {
            Ok(password) => Ok(Some(Zeroizing::new(password))),
            Err(keyring::Error::NoEntry) => Ok(None),
            // The error text never contains the password.
            Err(e) => Err(e).context("cannot read the saved password"),
        }
    }

    fn store(&self, key: &CredentialKey, password: &str) -> anyhow::Result<()> {
        entry(key)?.set_password(password).context("cannot save the password")
    }

    fn forget(&self, key: &CredentialKey) -> anyhow::Result<()> {
        match entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e).context("cannot remove the saved password"),
        }
    }
}
