//! Saved passwords in the user's login keychain, one generic password per computer and user, as
//! `CredentialKey` names them. The keychain gives a password only to the program that saved it and
//! asks the user before any other (a new build of an unsigned program counts as another).

use anyhow::Context as _;
use security_framework::passwords::{delete_generic_password, get_generic_password, set_generic_password};
use zeroize::Zeroizing;

use crate::credentials::{CredentialKey, CredentialStore};

/// `errSecItemNotFound`.
const NOT_FOUND: i32 = -25300;

pub struct Keychain;

impl CredentialStore for Keychain {
    fn is_available(&self) -> bool {
        true
    }

    fn load(&self, key: &CredentialKey) -> anyhow::Result<Option<Zeroizing<String>>> {
        match get_generic_password(&key.service(), &key.user) {
            Ok(password) => {
                let password = Zeroizing::new(password);
                // The error must not carry the bytes, as `FromUtf8Error` would.
                let text = std::str::from_utf8(&password).ok().context("the saved password is not text")?;
                Ok(Some(Zeroizing::new(text.to_owned())))
            }
            Err(e) if e.code() == NOT_FOUND => Ok(None),
            Err(e) => Err(e).context("cannot read the saved password"),
        }
    }

    fn store(&self, key: &CredentialKey, password: &str) -> anyhow::Result<()> {
        set_generic_password(&key.service(), &key.user, password.as_bytes()).context("cannot save the password")
    }

    fn forget(&self, key: &CredentialKey) -> anyhow::Result<()> {
        match delete_generic_password(&key.service(), &key.user) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == NOT_FOUND => Ok(()),
            Err(e) => Err(e).context("cannot remove the saved password"),
        }
    }
}
