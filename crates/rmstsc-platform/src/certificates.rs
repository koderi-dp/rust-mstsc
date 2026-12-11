//! Server certificates the user chose to trust for one computer ("Don't ask again for this
//! computer"): one SHA-256 fingerprint per host and port.
//!
//! A fingerprint is not a secret, but it decides which server gets the password, so the store must
//! be the user's own and closed to other users. On Windows it is the same Windows Credential
//! Manager that keeps saved passwords: per user, protected by the user's logon, removable by the
//! user in Control Panel > Credential Manager. Elsewhere, for now, a store that keeps fingerprints
//! for the life of the process.

use std::collections::HashMap;
use std::sync::Mutex;

/// Which computer a fingerprint belongs to. Host names are compared without regard to case, as DNS
/// does; the port counts (two servers behind one name have two certificates).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CertificateKey {
    pub host: String,
    pub port: u16,
}

impl CertificateKey {
    /// The name the fingerprint is stored under: `rmstsc-cert:host:port`, the host in lower case.
    /// Saved passwords use `rmstsc:host:port`, so the two never meet.
    pub fn service(&self) -> String {
        format!("rmstsc-cert:{}:{}", self.host.to_ascii_lowercase(), self.port)
    }
}

/// The remembered fingerprints.
pub trait CertificateStore: Send + Sync {
    /// Whether fingerprints outlive the process.
    fn is_persistent(&self) -> bool;
    /// The remembered fingerprint for this computer, if any. A stored value that is not a
    /// fingerprint is an error, never a fingerprint.
    fn load(&self, key: &CertificateKey) -> anyhow::Result<Option<[u8; 32]>>;
    /// Remembers `sha256` for this computer, replacing what was remembered.
    fn store(&self, key: &CertificateKey, sha256: &[u8; 32]) -> anyhow::Result<()>;
    /// Forgets this computer's fingerprint; nothing remembered is not an error.
    fn forget(&self, key: &CertificateKey) -> anyhow::Result<()>;
}

/// The stored form of a fingerprint: `sha256:` and 64 lower-case hex digits.
pub(crate) fn encode(sha256: &[u8; 32]) -> String {
    let hex: String = sha256.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// Reads the stored form back; anything else is refused.
pub(crate) fn decode(stored: &str) -> anyhow::Result<[u8; 32]> {
    let hex = stored.strip_prefix("sha256:").ok_or_else(|| anyhow::anyhow!("not a remembered SHA-256 fingerprint"))?;
    let digits = hex.as_bytes();
    if digits.len() != 64 || !digits.iter().all(u8::is_ascii_hexdigit) {
        anyhow::bail!("not a remembered SHA-256 fingerprint");
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(digits.chunks(2)) {
        let text = std::str::from_utf8(pair)?;
        *byte = u8::from_str_radix(text, 16)?;
    }
    Ok(out)
}

/// Keeps fingerprints in memory, for the life of the process.
#[derive(Default)]
pub struct MemoryCertificateStore(Mutex<HashMap<String, String>>);

impl MemoryCertificateStore {
    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl CertificateStore for MemoryCertificateStore {
    fn is_persistent(&self) -> bool {
        false
    }

    fn load(&self, key: &CertificateKey) -> anyhow::Result<Option<[u8; 32]>> {
        self.entries().get(&key.service()).map(|stored| decode(stored)).transpose()
    }

    fn store(&self, key: &CertificateKey, sha256: &[u8; 32]) -> anyhow::Result<()> {
        self.entries().insert(key.service(), encode(sha256));
        Ok(())
    }

    fn forget(&self, key: &CertificateKey) -> anyhow::Result<()> {
        self.entries().remove(&key.service());
        Ok(())
    }
}

/// The checks every store must pass, on keys under `host`, which nothing else may use. Leaves
/// nothing behind when they pass. For the tests of each implementation.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) fn exercise(store: &dyn CertificateStore, host: &str) {
    let key = CertificateKey { host: host.to_owned(), port: 3389 };
    let other_port = CertificateKey { host: host.to_owned(), port: 3390 };
    let other_host = CertificateKey { host: format!("other-{host}"), port: 3389 };
    let (first, second) = ([0x11; 32], [0x22; 32]);
    assert_eq!(store.load(&key).unwrap(), None, "nothing is remembered at first");
    store.store(&key, &first).unwrap();
    assert_eq!(store.load(&key).unwrap(), Some(first), "round trip");
    let upper = CertificateKey { host: host.to_ascii_uppercase(), port: 3389 };
    assert_eq!(store.load(&upper).unwrap(), Some(first), "host names ignore case");
    assert_eq!(store.load(&other_port).unwrap(), None, "the port matters");
    assert_eq!(store.load(&other_host).unwrap(), None, "another host does not match");
    store.store(&key, &second).unwrap();
    assert_eq!(store.load(&key).unwrap(), Some(second), "a new fingerprint replaces the old one");
    store.forget(&key).unwrap();
    assert_eq!(store.load(&key).unwrap(), None, "forgotten");
    store.forget(&key).unwrap();
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_memory_store_keeps_one_fingerprint_per_host_and_port() {
        exercise(&MemoryCertificateStore::default(), "memory.test");
    }

    #[test]
    fn the_memory_store_does_not_outlive_the_process() {
        assert!(!MemoryCertificateStore::default().is_persistent());
    }

    #[test]
    fn fingerprints_are_stored_as_prefixed_hex_and_nothing_else_is_read_back() {
        let mut sha256 = [0u8; 32];
        sha256[0] = 0xAB;
        sha256[31] = 0x01;
        let stored = encode(&sha256);
        assert_eq!(stored, format!("sha256:ab{}01", "0".repeat(60)));
        assert_eq!(decode(&stored).unwrap(), sha256);
        assert_eq!(decode(&stored.to_uppercase().replace("SHA256", "sha256")).unwrap(), sha256);
        for bad in ["", "sha256:", "ab".repeat(32).as_str(), &format!("sha256:{}", "zz".repeat(32)), &format!("sha256:{}", "ab".repeat(31)), &format!("md5:{}", "ab".repeat(32))] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_stored_name_is_apart_from_saved_passwords() {
        let key = CertificateKey { host: "Host.LAN".into(), port: 3389 };
        assert_eq!(key.service(), "rmstsc-cert:host.lan:3389");
        let password = crate::CredentialKey { host: "host.lan".into(), port: 3389, user: "u".into() };
        assert_ne!(key.service(), password.service());
    }
}
