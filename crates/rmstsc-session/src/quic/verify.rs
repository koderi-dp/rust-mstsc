//! QUIC's TLS on the client: the server's certificate is checked by the rule RDP's TLS uses today
//! (strict validation against the current user's roots and the server name, then the pinned or
//! remembered fingerprint through `pinning::validation_callback`), and a rejection is told apart
//! from a handshake that went unanswered, so it ends the attempt instead of falling back to TCP.
//!
//! The configuration is IronRDP's own for RDP's TLS (`ironrdp_tls::rustls_client_config`), so both
//! layers apply one rule. It is built on the process's rustls provider (IronRDP offers no way to
//! name one), which is aws-lc-rs: rustls is built with that provider alone (plan 7, task 1), and
//! the configuration is refused when its suites and key exchange groups are not aws-lc-rs's. A
//! configuration built here by hand would need the roots from `rustls-native-certs`, which this
//! crate does not depend on. On top of it: TLS 1.3 only
//! (QUIC), application protocol `rmstsc/1`, no early data, no resumption and no key log.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ironrdp_tls::{CertificateValidation, CertificateValidationCallback};
use quinn::crypto::rustls::QuicClientConfig;
use quinn::rustls;

/// The application protocol our client and server agree on in QUIC's TLS handshake (the server's
/// `rmstsc_server::quic::ALPN`).
pub(crate) const ALPN: &[u8] = b"rmstsc/1";

/// Set when the certificate callback turned the server's certificate down during a handshake.
#[derive(Clone, Debug, Default)]
pub(crate) struct Rejection(Arc<AtomicBool>);

impl Rejection {
    pub(crate) fn clear(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    pub(crate) fn happened(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// `callback` (the engine's pin rule), noting in `rejection` every certificate it turns down.
pub(crate) fn noting(callback: CertificateValidationCallback, rejection: Rejection) -> CertificateValidationCallback {
    Arc::new(move |der: &[u8], endpoint: &str, error: &str| {
        let accepted = callback(der, endpoint, error);
        if !accepted {
            rejection.0.store(true, Ordering::SeqCst);
        }
        accepted
    })
}

/// The rustls configuration of QUIC's handshake. `callback` is required with strict validation and
/// not allowed without it, as for RDP's TLS.
pub(crate) fn tls_config(
    validation: CertificateValidation,
    endpoint: &str,
    callback: Option<CertificateValidationCallback>,
) -> std::io::Result<rustls::ClientConfig> {
    let mut config = ironrdp_tls::rustls_client_config(validation, endpoint, callback)?;
    if !is_aws_lc_rs(config.crypto_provider()) {
        return Err(std::io::Error::other("QUIC's TLS would not use the aws-lc-rs crypto provider"));
    }
    config.alpn_protocols = vec![ALPN.to_vec()];
    // A logon must never be replayable; resumption is off in IronRDP's configuration already.
    config.enable_early_data = false;
    config.resumption = rustls::client::Resumption::disabled();
    // IronRDP writes RDP's TLS keys where SSLKEYLOGFILE says; QUIC's are never written.
    config.key_log = Arc::new(rustls::NoKeyLog);
    Ok(config)
}

/// Whether `provider` has aws-lc-rs's default cipher suites and key exchange groups. IronRDP builds
/// its configuration on the process's provider and offers no way to name one, so this guard keeps a
/// second provider in the build from changing QUIC's crypto unnoticed.
fn is_aws_lc_rs(provider: &rustls::crypto::CryptoProvider) -> bool {
    let ours = rustls::crypto::aws_lc_rs::default_provider();
    let suites = |p: &rustls::crypto::CryptoProvider| p.cipher_suites.iter().map(|s| s.suite()).collect::<Vec<_>>();
    let groups = |p: &rustls::crypto::CryptoProvider| p.kx_groups.iter().map(|g| g.name()).collect::<Vec<_>>();
    suites(provider) == suites(&ours) && groups(provider) == groups(&ours)
}

/// The QUIC client configuration: `tls`, and `transport` (keep-alive and idle time).
pub(crate) fn client_config(tls: rustls::ClientConfig, transport: quinn::TransportConfig) -> std::io::Result<quinn::ClientConfig> {
    let crypto = QuicClientConfig::try_from(tls).map_err(std::io::Error::other)?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(Arc::new(transport));
    Ok(config)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_configuration_is_aws_lc_rs_with_our_protocol_and_no_early_data() {
        let config = tls_config(CertificateValidation::Strict, "h:3389", Some(Arc::new(|_: &[u8], _: &str, _: &str| false))).unwrap();
        let ours = rustls::crypto::aws_lc_rs::default_provider();
        let suites = |p: &rustls::crypto::CryptoProvider| p.cipher_suites.iter().map(|s| s.suite()).collect::<Vec<_>>();
        assert_eq!(suites(config.crypto_provider()), suites(&ours), "the provider is aws-lc-rs");
        assert_eq!(config.alpn_protocols, vec![b"rmstsc/1".to_vec()]);
        assert!(!config.enable_early_data);
        assert!(!config.key_log.will_log("CLIENT_HANDSHAKE_TRAFFIC_SECRET"));
        assert!(client_config(config, quinn::TransportConfig::default()).is_ok(), "QUIC takes it");
    }

    #[test]
    fn another_provider_is_refused() {
        assert!(is_aws_lc_rs(&rustls::crypto::aws_lc_rs::default_provider()));
        let mut other = rustls::crypto::aws_lc_rs::default_provider();
        other.cipher_suites.truncate(1);
        assert!(!is_aws_lc_rs(&other));
        let mut other = rustls::crypto::aws_lc_rs::default_provider();
        other.kx_groups.reverse();
        assert!(!is_aws_lc_rs(&other));
    }

    #[test]
    fn a_callback_rejection_is_noted_and_an_acceptance_is_not() {
        let rejection = Rejection::default();
        let accept = noting(Arc::new(|der: &[u8], _: &str, _: &str| der == b"pinned"), rejection.clone());
        assert!(accept(b"pinned", "h", "UnknownIssuer"));
        assert!(!rejection.happened());
        assert!(!accept(b"other", "h", "UnknownIssuer"));
        assert!(rejection.happened());
        rejection.clear();
        assert!(!rejection.happened());
    }
}
