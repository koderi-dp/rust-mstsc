//! "Remember password": what to store, prefill and forget. Pure over `CredentialStore`.

use rmstsc_platform::{CredentialKey, CredentialStore};
use zeroize::Zeroizing;

/// The saved password for this host and user, if any. Store errors count as none (logged).
pub fn prefill(store: &dyn CredentialStore, key: &CredentialKey) -> Option<Zeroizing<String>> {
    match store.load(key) {
        Ok(password) => password,
        Err(e) => {
            tracing::warn!(error = %e, "cannot read the saved password");
            None
        }
    }
}

/// After the user pressed Connect: save the password if "Remember password" is ticked, and remove
/// any saved one if it is not.
pub fn after_connect(store: &dyn CredentialStore, key: &CredentialKey, password: &str, remember: bool) {
    let result = if remember { store.store(key, password) } else { store.forget(key) };
    if let Err(e) = result {
        tracing::warn!(error = %e, "cannot update the saved password");
    }
}

/// The server rejected the password: never keep (and so never repeat) a password that failed.
pub fn after_auth_failure(store: &dyn CredentialStore, key: &CredentialKey) {
    if let Err(e) = store.forget(key) {
        tracing::warn!(error = %e, "cannot remove the rejected saved password");
    }
}
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use rmstsc_platform::{CredentialKey, CredentialStore};
    use zeroize::Zeroizing;

    use super::*;

    #[derive(Default)]
    struct FakeStore(Mutex<HashMap<(String, String), String>>);

    impl CredentialStore for FakeStore {
        fn is_available(&self) -> bool {
            true
        }
        fn load(&self, k: &CredentialKey) -> anyhow::Result<Option<Zeroizing<String>>> {
            Ok(self.0.lock().unwrap().get(&(k.service(), k.user.clone())).cloned().map(Zeroizing::new))
        }
        fn store(&self, k: &CredentialKey, p: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().insert((k.service(), k.user.clone()), p.to_owned());
            Ok(())
        }
        fn forget(&self, k: &CredentialKey) -> anyhow::Result<()> {
            self.0.lock().unwrap().remove(&(k.service(), k.user.clone()));
            Ok(())
        }
    }

    fn key(host: &str, user: &str) -> CredentialKey {
        CredentialKey { host: host.into(), port: 3389, user: user.into() }
    }

    #[test]
    fn password_is_not_stored_unless_remember_is_ticked() {
        let store = FakeStore::default();
        after_connect(&store, &key("h", "u"), "pw", false);
        assert!(prefill(&store, &key("h", "u")).is_none());
        after_connect(&store, &key("h", "u"), "pw", true);
        assert_eq!(prefill(&store, &key("h", "u")).unwrap().as_str(), "pw");
    }

    #[test]
    fn unticking_remember_forgets_the_stored_password() {
        let store = FakeStore::default();
        after_connect(&store, &key("h", "u"), "pw", true);
        after_connect(&store, &key("h", "u"), "pw", false);
        assert!(prefill(&store, &key("h", "u")).is_none());
    }

    #[test]
    fn stored_password_prefills_the_dialog_for_the_same_host_and_user_only() {
        let store = FakeStore::default();
        after_connect(&store, &key("h", "u"), "pw", true);
        assert!(prefill(&store, &key("h", "other")).is_none());
        assert!(prefill(&store, &key("other", "u")).is_none());
    }

    #[test]
    fn wrong_password_is_forgotten_not_retried() {
        // A saved password the server rejects is removed, so the next start asks again instead of
        // repeating it (which could lock the account).
        let store = FakeStore::default();
        after_connect(&store, &key("h", "u"), "old", true);
        after_auth_failure(&store, &key("h", "u"));
        assert!(prefill(&store, &key("h", "u")).is_none());
    }
}
