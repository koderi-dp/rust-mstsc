//! Remembered server certificates in Windows Credential Manager, through `keyring` like saved
//! passwords (no `unsafe` here). One generic credential per computer, named after
//! `CertificateKey::service`, holding `sha256:<hex>`. Credential Manager keeps it per user under
//! the user's logon; other users cannot read or change it.

use anyhow::Context as _;

use crate::certificates::{CertificateKey, CertificateStore, decode, encode};

/// The credential's user name: the fingerprint is not a user's, but `keyring` needs one.
const ACCOUNT: &str = "sha256";

pub struct CredentialManagerCertificates;

fn entry(key: &CertificateKey) -> anyhow::Result<keyring::Entry> {
    keyring::Entry::new(&key.service(), ACCOUNT).context("cannot open Windows Credential Manager")
}

impl CertificateStore for CredentialManagerCertificates {
    fn is_persistent(&self) -> bool {
        true
    }

    fn load(&self, key: &CertificateKey) -> anyhow::Result<Option<[u8; 32]>> {
        match entry(key)?.get_password() {
            Ok(stored) => decode(&stored).map(Some),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e).context("cannot read the remembered certificate"),
        }
    }

    fn store(&self, key: &CertificateKey, sha256: &[u8; 32]) -> anyhow::Result<()> {
        entry(key)?.set_password(&encode(sha256)).context("cannot remember the certificate")
    }

    fn forget(&self, key: &CertificateKey) -> anyhow::Result<()> {
        match entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e).context("cannot forget the remembered certificate"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A host name no real entry uses, removed again however the test ends.
    struct TestHost(String);

    impl TestHost {
        fn new(what: &str) -> Self {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            Self(format!("rmstsc-test-{what}-{}-{nanos}.invalid", std::process::id()))
        }
    }

    impl Drop for TestHost {
        fn drop(&mut self) {
            for host in [self.0.clone(), format!("other-{}", self.0)] {
                for port in [3389, 3390] {
                    drop(CredentialManagerCertificates.forget(&CertificateKey { host: host.clone(), port }));
                }
            }
        }
    }

    #[test]
    fn credential_manager_keeps_one_fingerprint_per_host_and_port() {
        let host = TestHost::new("roundtrip");
        crate::certificates::exercise(&CredentialManagerCertificates, &host.0);
    }

    #[test]
    fn a_stored_value_that_is_not_a_fingerprint_is_an_error() {
        let host = TestHost::new("garbage");
        let key = CertificateKey { host: host.0.clone(), port: 3389 };
        entry(&key).unwrap().set_password("not a fingerprint").unwrap();
        assert!(CredentialManagerCertificates.load(&key).is_err());
    }

    #[test]
    fn remembered_certificates_outlive_the_process() {
        assert!(CredentialManagerCertificates.is_persistent());
    }
}
