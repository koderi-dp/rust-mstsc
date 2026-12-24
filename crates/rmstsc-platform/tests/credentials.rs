#![allow(clippy::unwrap_used)]

use rmstsc_platform::{CredentialKey, fallback_credential_store};

fn key(host: &str) -> CredentialKey {
    CredentialKey { host: host.to_owned(), port: 3389, user: "test-user".to_owned() }
}

#[test]
fn fallback_credential_store_stores_nothing() {
    let store = fallback_credential_store();
    assert!(!store.is_available());
    store.store(&key("example.invalid"), "secret").unwrap();
    assert!(store.load(&key("example.invalid")).unwrap().is_none());
    store.forget(&key("example.invalid")).unwrap();
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn the_os_store_round_trips_and_forgets() {
    use rmstsc_platform::credential_store;

    /// Deletes the test entry even if an assertion fails.
    struct Cleanup(CredentialKey);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            drop(credential_store().forget(&self.0));
        }
    }

    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let k = key(&format!("rmstsc-test-{}-{nanos}.invalid", std::process::id()));
    let _cleanup = Cleanup(k.clone());
    let store = credential_store();
    assert!(store.is_available());
    assert!(store.load(&k).unwrap().is_none(), "nothing stored yet");
    store.store(&k, "correct horse").unwrap();
    assert_eq!(store.load(&k).unwrap().as_deref().map(String::as_str), Some("correct horse"));
    // A different user on the same host does not see it.
    let other = CredentialKey { user: "someone-else".to_owned(), ..k.clone() };
    assert!(store.load(&other).unwrap().is_none());
    store.forget(&k).unwrap();
    assert!(store.load(&k).unwrap().is_none(), "forgotten");
    store.forget(&k).unwrap(); // forgetting twice is fine
}
