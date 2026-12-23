//! Remembered server certificates in a file of the user's own, like SSH's `known_hosts`:
//! `~/Library/Application Support/rmstsc/trusted-certificates`, readable and writable by the user
//! only. One line per computer: `CertificateKey::service`, a space, `sha256:<hex>`.
//!
//! Not the keychain: a fingerprint is no secret, and the keychain asks again for every new build of
//! a program that is not signed.

use std::fs;
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::Context as _;

use crate::certificates::{CertificateKey, CertificateStore, decode, encode};

pub struct FileCertificates {
    path: PathBuf,
    /// Held over each read-change-write.
    lock: Mutex<()>,
}

impl FileCertificates {
    /// The user's store; `None` without an absolute home directory.
    pub fn of_user() -> Option<Self> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        home.is_absolute().then(|| Self::at(home.join("Library/Application Support/rmstsc/trusted-certificates")))
    }

    fn at(path: PathBuf) -> Self {
        Self { path, lock: Mutex::new(()) }
    }

    fn locked(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self) -> anyhow::Result<String> {
        match fs::read_to_string(&self.path) {
            Ok(text) => Ok(text),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", self.path.display())),
        }
    }

    /// Replaces the line of `key` (`None`: removes it) and keeps every other line as it is. The
    /// new file takes the old one's place at once, so it is never seen half written.
    fn replace(&self, key: &CertificateKey, sha256: Option<&[u8; 32]>) -> anyhow::Result<()> {
        let service = key.service();
        anyhow::ensure!(!service.contains(char::is_control), "not a computer name");
        let _locked = self.locked();
        let old = self.read()?;
        let mut new: String = old.lines().filter(|line| name_of(line) != Some(&service)).flat_map(|line| [line, "\n"]).collect();
        if let Some(sha256) = sha256 {
            new.push_str(&format!("{service} {}\n", encode(sha256)));
        }
        if new == old {
            return Ok(());
        }
        let dir = self.path.parent().context("the store has no directory")?;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let temporary = self.path.with_extension(format!("new-{}", std::process::id()));
        // Left over from a crash, if it exists; a new file gets the mode below.
        drop(fs::remove_file(&temporary));
        let written = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary).and_then(|mut file| {
            file.write_all(new.as_bytes())?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)
        });
        if written.is_err() {
            drop(fs::remove_file(&temporary));
        }
        written.with_context(|| format!("cannot write {}", self.path.display()))
    }
}

/// The computer a line is about.
fn name_of(line: &str) -> Option<&str> {
    line.rsplit_once(' ').map(|(name, _)| name)
}

impl CertificateStore for FileCertificates {
    fn is_persistent(&self) -> bool {
        true
    }

    fn load(&self, key: &CertificateKey) -> anyhow::Result<Option<[u8; 32]>> {
        let service = key.service();
        let _locked = self.locked();
        let text = self.read()?;
        text.lines().filter_map(|line| line.rsplit_once(' ')).find(|(name, _)| *name == service).map(|(_, stored)| decode(stored)).transpose()
    }

    fn store(&self, key: &CertificateKey, sha256: &[u8; 32]) -> anyhow::Result<()> {
        self.replace(key, Some(sha256)).context("cannot remember the certificate")
    }

    fn forget(&self, key: &CertificateKey) -> anyhow::Result<()> {
        self.replace(key, None).context("cannot forget the remembered certificate")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    /// A directory of the test's own, removed again however it ends.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(what: &str) -> Self {
            Self(std::env::temp_dir().join(format!("rmstsc-test-{what}-{}", std::process::id())))
        }
        fn store(&self) -> FileCertificates {
            FileCertificates::at(self.0.join("rmstsc/trusted-certificates"))
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    fn key(host: &str) -> CertificateKey {
        CertificateKey { host: host.to_owned(), port: 3389 }
    }

    #[test]
    fn the_file_keeps_one_fingerprint_per_host_and_port() {
        let dir = TestDir::new("exercise");
        crate::certificates::exercise(&dir.store(), "file.test");
    }

    #[test]
    fn remembered_certificates_outlive_the_process_and_are_the_users_own() {
        let dir = TestDir::new("persist");
        dir.store().store(&key("a.test"), &[1; 32]).unwrap();
        dir.store().store(&key("fe80::1"), &[2; 32]).unwrap();
        dir.store().store(&key("a.test"), &[3; 32]).unwrap();
        let again = dir.store();
        assert!(again.is_persistent());
        assert_eq!(again.load(&key("a.test")).unwrap(), Some([3; 32]));
        assert_eq!(again.load(&key("fe80::1")).unwrap(), Some([2; 32]), "other computers are kept");
        assert_eq!(fs::metadata(&again.path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(again.path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn a_damaged_line_is_an_error_for_its_computer_only() {
        let dir = TestDir::new("damaged");
        let store = dir.store();
        store.store(&key("good.test"), &[1; 32]).unwrap();
        let text = fs::read_to_string(&store.path).unwrap();
        fs::write(&store.path, format!("rmstsc-cert:bad.test:3389 nonsense\n{text}")).unwrap();
        assert!(store.load(&key("bad.test")).is_err());
        assert_eq!(store.load(&key("good.test")).unwrap(), Some([1; 32]));
        store.store(&key("bad.test"), &[2; 32]).unwrap();
        assert_eq!(store.load(&key("bad.test")).unwrap(), Some([2; 32]));
    }

    #[test]
    fn a_name_cannot_add_a_line_for_another_computer() {
        let dir = TestDir::new("newline");
        assert!(dir.store().store(&key("x\nrmstsc-cert:victim"), &[1; 32]).is_err());
    }
}
