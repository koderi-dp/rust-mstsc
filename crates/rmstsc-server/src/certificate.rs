//! The server's self-signed TLS certificate: made on the first run, kept in the data directory,
//! and read again on later runs, so a client that accepted it once keeps recognising it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use ironrdp_server::TlsIdentityCtx;
use sha2::Digest as _;
use tokio_rustls::TlsAcceptor;

const CERT_FILE: &str = "server-cert.pem";
const KEY_FILE: &str = "server-key.pem";

/// The certificate and what the server needs from it.
pub struct Identity {
    pub acceptor: TlsAcceptor,
    /// The same certificate for QUIC's TLS 1.3 (the own transport, plan 7).
    pub quic: Arc<rustls::ServerConfig>,
    /// The certificate's public key, which CredSSP binds the logon to.
    pub public_key: Vec<u8>,
    /// SHA-256 over the certificate's DER bytes, as the client shows and pins it.
    pub sha256: [u8; 32],
    /// The certificate was made on this run.
    pub created: bool,
    pub cert_path: PathBuf,
}

/// Lowercase hex, no separators: the form our client shows and `--cert-sha256` accepts.
pub fn format_sha256(digest: &[u8; 32]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The data directory a user's server keeps its certificate in, when none is given:
/// `rmstsc-server` in the user's local data directory ([`rmstsc_platform::local_data_dir`]:
/// `%LOCALAPPDATA%` on Windows).
pub fn default_data_dir() -> Option<PathBuf> {
    rmstsc_platform::local_data_dir().map(|b| b.join("rmstsc-server"))
}

/// Reads the certificate kept in `dir`, or makes one there if there is none (or only half of one).
pub fn load_or_create(dir: &Path) -> anyhow::Result<Identity> {
    let cert_path = dir.join(CERT_FILE);
    let key_path = dir.join(KEY_FILE);
    let created = if cert_path.is_file() && key_path.is_file() {
        false
    } else {
        create(dir, &cert_path, &key_path)?;
        true
    };
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path)
        .with_context(|| format!("cannot read the server certificate in {}", dir.display()))?;
    let leaf = identity.certs.first().context("the certificate file holds no certificate")?;
    let sha256: [u8; 32] = sha2::Sha256::digest(leaf.as_ref()).into();
    let acceptor = tls_acceptor(&identity)?;
    let quic = Arc::new(quic_tls(&identity)?);
    Ok(Identity { acceptor, quic, public_key: identity.pub_key.clone(), sha256, created, cert_path })
}

/// The SHA-256 of the certificate kept in `dir`, without making one: `None` when there is none
/// (or only half of one).
pub fn existing_sha256(dir: &Path) -> anyhow::Result<Option<[u8; 32]>> {
    let cert_path = dir.join(CERT_FILE);
    let key_path = dir.join(KEY_FILE);
    if !(cert_path.is_file() && key_path.is_file()) {
        return Ok(None);
    }
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path)
        .with_context(|| format!("cannot read the server certificate in {}", dir.display()))?;
    let leaf = identity.certs.first().context("the certificate file holds no certificate")?;
    Ok(Some(sha2::Sha256::digest(leaf.as_ref()).into()))
}

/// The names of the certificate's two files in the data directory (the service's uninstall removes them).
#[cfg(test)]
pub(crate) const FILES: [&str; 2] = [CERT_FILE, KEY_FILE];

/// TLS with aws-lc-rs named explicitly (no process default is needed or installed), TLS 1.2 and
/// 1.3, no client certificates. Unlike IronRDP's helper it writes no key log, even with
/// `SSLKEYLOGFILE` set: a server's session keys stay in the process.
fn tls_acceptor(identity: &TlsIdentityCtx) -> anyhow::Result<TlsAcceptor> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(identity.certs.clone(), identity.priv_key.clone_key())
        .context("the certificate and its key do not fit together")?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// QUIC's TLS: 1.3 only (QUIC has no other), aws-lc-rs named, the application protocol
/// [`crate::quic::ALPN`] and nothing else, no client certificates, no key log, and no early data
/// (set here, not left to a default): a logon must never be replayable. Never `quinn`'s
/// convenience constructors, which pick a provider themselves and accept 0-RTT.
fn quic_tls(identity: &TlsIdentityCtx) -> anyhow::Result<rustls::ServerConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("TLS 1.3 for QUIC")?
        .with_no_client_auth()
        .with_single_cert(identity.certs.clone(), identity.priv_key.clone_key())
        .context("the certificate and its key do not fit together")?;
    config.alpn_protocols = vec![crate::quic::ALPN.to_vec()];
    config.max_early_data_size = 0;
    Ok(config)
}

/// An RSA 2048 key (what Windows' own RDP certificate uses, so every client takes it) and a
/// certificate for this computer's name and `localhost`.
fn create(dir: &Path, cert_path: &Path, key_path: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let key = rcgen::KeyPair::generate_rsa_for(&rcgen::PKCS_RSA_SHA256, rcgen::RsaKeySize::_2048)
        .context("cannot make a key for the certificate")?;
    let mut names = vec!["localhost".to_owned()];
    let host = gethostname::gethostname().to_string_lossy().into_owned();
    if !host.is_empty() && !names.contains(&host) {
        names.insert(0, host);
    }
    let mut params = rcgen::CertificateParams::new(names).context("certificate names")?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, "rmstsc-server");
    let cert = params.self_signed(&key).context("cannot sign the certificate")?;
    write_private(key_path, key.serialize_pem().as_bytes())?;
    std::fs::write(cert_path, cert.pem()).with_context(|| format!("cannot write {}", cert_path.display()))?;
    Ok(())
}

/// Writes the private key readable by its owner only. On Windows the per-user data directory
/// (under `%LOCALAPPDATA%`) is already closed to other users.
fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path).with_context(|| format!("cannot write {}", path.display()))?;
    file.write_all(bytes).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rmstsc-server-cert-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        dir
    }

    #[test]
    fn made_on_the_first_run_and_the_same_on_the_next() {
        let dir = temp_dir("reuse");
        let first = load_or_create(&dir).expect("first run");
        assert!(first.created);
        assert!(dir.join(CERT_FILE).is_file() && dir.join(KEY_FILE).is_file());
        let second = load_or_create(&dir).expect("second run");
        assert!(!second.created, "the kept certificate is used again");
        assert_eq!(first.sha256, second.sha256);
        assert_eq!(first.public_key, second.public_key);
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn a_missing_key_makes_a_new_certificate() {
        let dir = temp_dir("half");
        let first = load_or_create(&dir).expect("first run");
        std::fs::remove_file(dir.join(KEY_FILE)).expect("remove the key");
        let second = load_or_create(&dir).expect("second run");
        assert!(second.created);
        assert_ne!(first.sha256, second.sha256);
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn quic_gets_the_same_certificate_with_tls_1_3_our_protocol_name_and_no_early_data() {
        let dir = temp_dir("quic");
        let identity = load_or_create(&dir).expect("first run");
        let quic = &identity.quic;
        assert_eq!(quic.max_early_data_size, 0, "no 0-RTT: a logon must never be replayable");
        assert_eq!(quic.alpn_protocols, vec![b"rmstsc/1".to_vec()]);
        assert!(!quic.key_log.will_log("CLIENT_RANDOM"), "no key log");
        // What QUIC needs of it: TLS 1.3 with the provider named.
        assert!(quinn::crypto::rustls::QuicServerConfig::try_from(quic.clone()).is_ok());
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn the_fingerprint_is_lowercase_hex_without_separators() {
        let mut digest = [0u8; 32];
        digest[0] = 0xAB;
        digest[31] = 0x01;
        let text = format_sha256(&digest);
        assert_eq!(text.len(), 64);
        assert!(text.starts_with("ab00"));
        assert!(text.ends_with("01"));
        assert!(text.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
    }

    #[cfg(unix)]
    #[test]
    fn the_key_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = temp_dir("mode");
        load_or_create(&dir).expect("first run");
        let mode = std::fs::metadata(dir.join(KEY_FILE)).expect("key").permissions().mode();
        assert_eq!(mode & 0o077, 0, "mode {mode:o}");
        drop(std::fs::remove_dir_all(&dir));
    }
}
