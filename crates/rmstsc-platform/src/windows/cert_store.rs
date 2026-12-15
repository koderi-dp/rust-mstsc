//! The local machine's certificate stores, for `crate::install`: whether a certificate is in a
//! store (found by its SHA-1 thumbprint), adding one, removing one. CryptoAPI's system store
//! provider (`CertOpenStore`, `CertAddEncodedCertificateToStore`, `CertFindCertificateInStore`,
//! `CertDeleteCertificateFromStore`). Tests use an in-memory store, never a real one.

use std::io;

use windows::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_FIND_SHA1_HASH, CERT_OPEN_STORE_FLAGS, CERT_QUERY_ENCODING_TYPE, CERT_STORE_ADD_NEW, CERT_STORE_OPEN_EXISTING_FLAG,
    CERT_STORE_PROV_SYSTEM_W, CERT_SYSTEM_STORE_LOCAL_MACHINE, CRYPT_INTEGER_BLOB, CertAddEncodedCertificateToStore, CertCloseStore,
    CertDeleteCertificateFromStore, CertFindCertificateInStore, CertFreeCertificateContext, CertOpenStore, HCERTSTORE, PKCS_7_ASN_ENCODING,
    X509_ASN_ENCODING,
};
use windows::core::PCWSTR;

use crate::windows::session::{io_error, wide};

const ENCODING: CERT_QUERY_ENCODING_TYPE = CERT_QUERY_ENCODING_TYPE(X509_ASN_ENCODING.0 | PKCS_7_ASN_ENCODING.0);

/// An open store, closed on drop.
struct Store(HCERTSTORE);

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: the handle came from CertOpenStore, is owned by this value alone and is closed
        // only here.
        let _ = unsafe { CertCloseStore(Some(self.0), 0) };
    }
}

fn check_store_name(name: &str) -> io::Result<()> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a certificate store name of letters and digits"));
    }
    Ok(())
}

/// The local machine's system store `name` (`Root`, `TrustedPublisher`), which must exist.
fn open_machine(name: &str) -> io::Result<Store> {
    check_store_name(name)?;
    let name = wide(name.as_ref())?;
    // SAFETY: the system store provider takes the store's name as a NUL-terminated UTF-16 string,
    // which outlives the call; the handle returned is owned right after.
    let store = unsafe {
        CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            CERT_QUERY_ENCODING_TYPE(0),
            None,
            CERT_OPEN_STORE_FLAGS(CERT_SYSTEM_STORE_LOCAL_MACHINE | CERT_STORE_OPEN_EXISTING_FLAG.0),
            Some(PCWSTR(name.as_ptr()).0.cast()),
        )
    }
    .map_err(|e| io_error(&e))?;
    Ok(Store(store))
}

/// The certificate whose SHA-1 thumbprint is `sha1`, freed on drop; null when there is none.
struct Found(*mut CERT_CONTEXT);

impl Drop for Found {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the context came from CertFindCertificateInStore, is owned by this value and
            // freed only here.
            let _ = unsafe { CertFreeCertificateContext(Some(self.0)) };
        }
    }
}

fn find(store: &Store, sha1: &[u8; 20]) -> Found {
    let blob = CRYPT_INTEGER_BLOB { cbData: 20, pbData: sha1.as_ptr().cast_mut() };
    // SAFETY: the store is open; `blob` points at the 20 bytes of `sha1`, which outlive the call
    // and are only read; no previous context.
    Found(unsafe { CertFindCertificateInStore(store.0, ENCODING, 0, CERT_FIND_SHA1_HASH, Some(std::ptr::from_ref(&blob).cast()), None) })
}

fn contains(store: &Store, sha1: &[u8; 20]) -> bool {
    !find(store, sha1).0.is_null()
}

fn add(store: &Store, der: &[u8]) -> io::Result<()> {
    // SAFETY: the store is open; `der` is read during the call only; no context is asked for.
    // CERT_STORE_ADD_NEW refuses a certificate the store holds already.
    unsafe { CertAddEncodedCertificateToStore(Some(store.0), X509_ASN_ENCODING, der, CERT_STORE_ADD_NEW, None) }.map_err(|e| io_error(&e))
}

fn remove(store: &Store, sha1: &[u8; 20]) -> io::Result<bool> {
    let found = find(store, sha1);
    if found.0.is_null() {
        return Ok(false);
    }
    // CertDeleteCertificateFromStore frees the context it is given, even when it fails, so the
    // `Found` must not free it again.
    let context = found.0;
    std::mem::forget(found);
    // SAFETY: `context` is a context of this open store, from CertFindCertificateInStore, and is
    // not used after the call.
    unsafe { CertDeleteCertificateFromStore(context) }.map_err(|e| io_error(&e))?;
    Ok(true)
}

pub fn machine_store_contains(store: &str, sha1: &[u8; 20]) -> io::Result<bool> {
    Ok(contains(&open_machine(store)?, sha1))
}

pub fn add_to_machine_store(store: &str, der: &[u8]) -> io::Result<()> {
    add(&open_machine(store)?, der)
}

pub fn remove_from_machine_store(store: &str, sha1: &[u8; 20]) -> io::Result<bool> {
    remove(&open_machine(store)?, sha1)
}

#[cfg(test)]
mod tests {
    use windows::Win32::Security::Cryptography::{CERT_STORE_PROV_MEMORY, CertGetCertificateContextProperty, CERT_SHA1_HASH_PROP_ID};

    use super::*;

    fn memory_store() -> Store {
        // SAFETY: the memory provider takes no parameter; the handle returned is owned right after.
        let store = unsafe { CertOpenStore(CERT_STORE_PROV_MEMORY, CERT_QUERY_ENCODING_TYPE(0), None, CERT_OPEN_STORE_FLAGS(0), None) };
        Store(store.expect("an in-memory store"))
    }

    /// The thumbprint Windows computes for the only certificate in `store`.
    fn windows_thumbprint(store: &Store) -> [u8; 20] {
        // SAFETY: the store is open; with no find parameter the first certificate is returned.
        let found = Found(unsafe { CertFindCertificateInStore(store.0, ENCODING, 0, windows::Win32::Security::Cryptography::CERT_FIND_ANY, None, None) });
        assert!(!found.0.is_null(), "the certificate is there");
        let mut hash = [0u8; 20];
        let mut size = 20u32;
        // SAFETY: `found` is a valid context; `hash` is writable for `size` bytes.
        unsafe { CertGetCertificateContextProperty(found.0, CERT_SHA1_HASH_PROP_ID, Some(hash.as_mut_ptr().cast()), &mut size) }.expect("the thumbprint");
        hash
    }

    #[test]
    fn a_certificate_is_added_found_by_its_thumbprint_and_removed() {
        let key = rcgen::KeyPair::generate().expect("a key");
        let der = rcgen::CertificateParams::new(vec!["rmstsc-test".to_owned()]).expect("params").self_signed(&key).expect("signed").der().to_vec();
        let store = memory_store();
        add(&store, &der).expect("added");
        let sha1 = windows_thumbprint(&store);
        assert!(contains(&store, &sha1));
        assert!(add(&store, &der).is_err(), "not added twice");
        assert!(!contains(&store, &[0u8; 20]), "another thumbprint is not found");
        assert!(remove(&store, &sha1).expect("removed"));
        assert!(!contains(&store, &sha1));
        assert!(!remove(&store, &sha1).expect("asked"), "gone");
    }

    #[test]
    fn a_store_name_that_is_not_one_is_not_opened() {
        for name in ["", "My Store", "Root\\..\\x"] {
            assert_eq!(machine_store_contains(name, &[0; 20]).err().map(|e| e.kind()), Some(io::ErrorKind::InvalidInput), "{name}");
        }
    }
}
