//! Certificate pinning by SHA-256 fingerprint.
//!
//! IronRDP calls the validation callback only after its normal strict validation (platform roots and
//! server name) has failed, so a pin can only add an exception for one exact certificate; it never
//! rejects a certificate that strict validation accepts.

use ironrdp_tls::CertificateValidationCallback;

use crate::certificate::{RejectedSlot, ServerCertificate};
use sha2::{Digest as _, Sha256};
use std::sync::Arc;

/// SHA-256 over the DER encoding of a certificate.
pub fn sha256_of(der: &[u8]) -> [u8; 32] {
    Sha256::digest(der).into()
}

/// Lowercase hex, no separators: the form `--cert-sha256` accepts.
pub fn format_sha256(digest: &[u8; 32]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parses 64 hex digits (any case), ignoring `:` and whitespace separators.
pub fn parse_sha256_hex(input: &str) -> Result<[u8; 32], String> {
    let digits: Vec<char> = input.chars().filter(|c| *c != ':' && !c.is_whitespace()).collect();
    if let Some(bad) = digits.iter().find(|c| !c.is_ascii_hexdigit()) {
        return Err(format!("invalid character {bad:?}: a SHA-256 fingerprint is hexadecimal (0-9, a-f)"));
    }
    if digits.len() != 64 {
        return Err(format!("expected 64 hex digits (32 bytes), got {}", digits.len()));
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(digits.chunks(2)) {
        let hi = pair[0].to_digit(16).unwrap_or(0);
        let lo = pair[1].to_digit(16).unwrap_or(0);
        *byte = u8::try_from(hi * 16 + lo).unwrap_or(0);
    }
    Ok(out)
}

/// Callback for `ConfigBuilder::with_certificate_validation_callback`: accepts exactly the leaf
/// whose SHA-256 equals `pin`. Every rejection logs the presented leaf's fingerprint at warn level so
/// it can be copied into `--cert-sha256`, and, with `rejected`, leaves a description of the
/// certificate there for the engine run to report.
pub(crate) fn validation_callback(pin: Option<[u8; 32]>, rejected: Option<RejectedSlot>) -> CertificateValidationCallback {
    Arc::new(move |der: &[u8], endpoint: &str, error: &str| {
        let fingerprint = sha256_of(der);
        if pin == Some(fingerprint) {
            tracing::warn!(endpoint, "accepting the server certificate because it matches the pinned SHA-256 fingerprint");
            return true;
        }
        if let Some(slot) = &rejected {
            slot.put(ServerCertificate::describe(der, error, std::time::SystemTime::now()));
        }
        let fingerprint = format_sha256(&fingerprint);
        match pin {
            Some(_) => tracing::warn!(endpoint, error, sha256 = %fingerprint, "server certificate rejected: it does not match the pinned fingerprint"),
            None => tracing::warn!(endpoint, error, sha256 = %fingerprint, "server certificate rejected; to trust exactly this certificate, pass --cert-sha256 {fingerprint}"),
        }
        false
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const HEX: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    fn expected() -> [u8; 32] {
        let mut b = [0u8; 32];
        for (i, v) in b.iter_mut().enumerate() {
            *v = u8::try_from(i % 16 * 17).unwrap();
        }
        b
    }

    #[test] fn parses_plain_hex() { assert_eq!(parse_sha256_hex(HEX).unwrap(), expected()); }
    #[test] fn parsing_is_case_insensitive() { assert_eq!(parse_sha256_hex(&HEX.to_uppercase()).unwrap(), expected()); }
    #[test] fn parses_colon_separated() {
        let colons: Vec<String> = HEX.as_bytes().chunks(2).map(|c| String::from_utf8_lossy(c).into_owned()).collect();
        assert_eq!(parse_sha256_hex(&colons.join(":")).unwrap(), expected());
    }
    #[test] fn parses_space_separated_and_padded() {
        assert_eq!(parse_sha256_hex(&format!("  {} {}\t", &HEX[..32], &HEX[32..])).unwrap(), expected());
    }
    #[test] fn rejects_wrong_length() {
        assert!(parse_sha256_hex(&HEX[..62]).unwrap_err().contains("64"));
        assert!(parse_sha256_hex(&format!("{HEX}00")).unwrap_err().contains("64"));
        assert!(parse_sha256_hex("").is_err());
    }
    #[test] fn rejects_non_hex() {
        let bad = format!("{}zz", &HEX[..62]);
        assert!(parse_sha256_hex(&bad).unwrap_err().contains("invalid character"));
    }
    #[test] fn format_round_trips() { assert_eq!(format_sha256(&expected()), HEX); }
    #[test] fn callback_accepts_only_the_pinned_certificate() {
        let der = b"not really a certificate";
        let cb = validation_callback(Some(sha256_of(der)), None);
        assert!(cb(der, "h:3389", "UnknownIssuer"));
        assert!(!cb(b"another certificate", "h:3389", "UnknownIssuer"));
    }
    #[test] fn callback_without_a_pin_rejects_everything() {
        let cb = validation_callback(None, None);
        assert!(!cb(b"anything", "h:3389", "UnknownIssuer"));
    }
    #[test] fn a_rejected_certificate_is_left_for_the_run_and_an_accepted_one_is_not() {
        let slot = RejectedSlot::default();
        let pinned = b"the pinned certificate";
        let cb = validation_callback(Some(sha256_of(pinned)), Some(slot.clone()));
        assert!(cb(pinned, "h:3389", "invalid peer certificate: UnknownIssuer"));
        assert!(slot.take().is_none(), "an accepted certificate is not reported");
        assert!(!cb(b"another certificate", "h:3389", "invalid peer certificate: UnknownIssuer"));
        let reported = slot.take().expect("the rejected certificate");
        assert_eq!(reported.sha256, sha256_of(b"another certificate"));
        assert_eq!(reported.error, "invalid peer certificate: UnknownIssuer");
    }
}
