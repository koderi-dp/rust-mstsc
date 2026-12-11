//! A server certificate that strict validation rejected, described for the user who decides on it.
//!
//! IronRDP calls the validation callback during the TLS handshake, after strict validation failed,
//! with the leaf certificate's DER bytes and the validation error as text. Nothing about it is
//! secret: it is what the server shows every client before any credential is sent.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use x509_cert::der::Decode as _;

/// Why validation turned a certificate down, in categories the window can explain in plain words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertificateProblem {
    /// No authority this computer trusts issued it (a self-signed or private-CA certificate).
    UntrustedIssuer,
    /// It was issued to another name than the one connected to.
    WrongName,
    /// Its validity period is over.
    Expired,
    /// Its validity period has not begun.
    NotYetValid,
    /// Its issuer revoked it.
    Revoked,
    /// Something else (a bad signature, a purpose other than server authentication, ...); the
    /// validation error says what.
    Other,
}

/// The certificate a server presented and why it was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerCertificate {
    /// SHA-256 over the DER encoding: what a pin compares.
    pub sha256: [u8; 32],
    /// The distinguished names, as text (`CN=host,O=...`); empty when the certificate cannot be read.
    pub subject: String,
    pub issuer: String,
    /// The validity period, in seconds since 1970 (UTC); `None` when the certificate cannot be read.
    pub not_before: Option<u64>,
    pub not_after: Option<u64>,
    /// Never empty: at least `Other`.
    pub problems: Vec<CertificateProblem>,
    /// The validation error as the TLS library put it.
    pub error: String,
}

impl ServerCertificate {
    /// Describes the leaf certificate `der` that validation rejected with `error`, as of `now`.
    pub fn describe(der: &[u8], error: &str, now: SystemTime) -> Self {
        let sha256 = crate::pinning::sha256_of(der);
        let parsed = x509_cert::Certificate::from_der(der).ok();
        let (subject, issuer, not_before, not_after) = match &parsed {
            Some(certificate) => {
                let tbs = certificate.tbs_certificate();
                let validity = tbs.validity();
                (
                    tbs.subject().to_string(),
                    tbs.issuer().to_string(),
                    Some(validity.not_before.to_unix_duration().as_secs()),
                    Some(validity.not_after.to_unix_duration().as_secs()),
                )
            }
            None => (String::new(), String::new(), None, None),
        };
        let mut problems = problems_in(error);
        // The chain is checked before the dates, so a self-signed certificate that has also expired
        // reports only the unknown issuer; the dates are checked here as well.
        let now = now.duration_since(SystemTime::UNIX_EPOCH).unwrap_or(Duration::ZERO).as_secs();
        if not_after.is_some_and(|end| now > end) && !problems.contains(&CertificateProblem::Expired) {
            problems.push(CertificateProblem::Expired);
        }
        if not_before.is_some_and(|start| now < start) && !problems.contains(&CertificateProblem::NotYetValid) {
            problems.push(CertificateProblem::NotYetValid);
        }
        problems.retain(|p| *p != CertificateProblem::Other);
        if problems.is_empty() {
            problems.push(CertificateProblem::Other);
        }
        Self { sha256, subject, issuer, not_before, not_after, problems, error: error.to_owned() }
    }

    /// Whether subject and issuer are the same name: the server signed its own certificate.
    pub fn is_self_signed(&self) -> bool {
        !self.subject.is_empty() && self.subject == self.issuer
    }
}

/// The problems a validation error names. rustls words them as `invalid peer certificate: <kind>`,
/// where the kind is a variant name (`UnknownIssuer`) or a sentence (`certificate not valid for
/// name ...`, `certificate expired: ...`).
pub(crate) fn problems_in(error: &str) -> Vec<CertificateProblem> {
    let lower = error.to_ascii_lowercase();
    let mut problems = Vec::new();
    let mut add = |found: bool, problem| {
        if found && !problems.contains(&problem) {
            problems.push(problem);
        }
    };
    add(lower.contains("unknownissuer") || lower.contains("unknown issuer"), CertificateProblem::UntrustedIssuer);
    add(lower.contains("notvalidforname") || lower.contains("not valid for name"), CertificateProblem::WrongName);
    add(lower.contains("expired") && !lower.contains("revocation list expired"), CertificateProblem::Expired);
    add(lower.contains("notvalidyet") || lower.contains("not valid yet"), CertificateProblem::NotYetValid);
    add(lower.contains("revoked"), CertificateProblem::Revoked);
    if problems.is_empty() {
        problems.push(CertificateProblem::Other);
    }
    problems
}

/// A time in seconds since 1970 as `2026-12-11 08:05 UTC`.
pub fn format_utc(seconds: u64) -> String {
    let days = seconds / 86_400;
    let rest = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02} UTC", rest / 3600, rest % 3600 / 60)
}

/// The calendar date of a day count since 1970-01-01 (Howard Hinnant's `civil_from_days`, for
/// days on or after the epoch).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// Where the validation callback leaves the certificate it rejected, for the engine run to report.
/// Shared between the callback (on the handshake) and the run; each report takes it out.
#[derive(Clone, Default)]
pub(crate) struct RejectedSlot(Arc<Mutex<Option<ServerCertificate>>>);

impl RejectedSlot {
    pub(crate) fn put(&self, certificate: ServerCertificate) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(certificate);
    }

    pub(crate) fn take(&self) -> Option<ServerCertificate> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    pub(crate) fn is_set(&self) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).is_some()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn self_signed(names: &[&str], not_before: (i32, u8, u8), not_after: (i32, u8, u8)) -> Vec<u8> {
        let mut params = rcgen::CertificateParams::new(names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>()).unwrap();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params.distinguished_name.push(rcgen::DnType::CommonName, "test-host.example");
        params.not_before = rcgen::date_time_ymd(not_before.0, not_before.1, not_before.2);
        params.not_after = rcgen::date_time_ymd(not_after.0, not_after.1, not_after.2);
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().der().to_vec()
    }

    fn at(year_seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(year_seconds)
    }

    /// 2026-12-11 00:00 UTC.
    const NOW: u64 = 1_796_947_200;

    #[test]
    fn a_rejected_certificate_is_described_with_names_dates_and_fingerprint() {
        let der = self_signed(&["test-host.example"], (2026, 1, 2), (2027, 3, 4));
        let c = ServerCertificate::describe(&der, "invalid peer certificate: UnknownIssuer", at(NOW));
        assert_eq!(c.sha256, crate::pinning::sha256_of(&der));
        assert_eq!(c.subject, "CN=test-host.example");
        assert_eq!(c.issuer, "CN=test-host.example");
        assert!(c.is_self_signed());
        assert_eq!(c.not_before.map(format_utc).as_deref(), Some("2026-01-02 00:00 UTC"));
        assert_eq!(c.not_after.map(format_utc).as_deref(), Some("2027-03-04 00:00 UTC"));
        assert_eq!(c.problems, vec![CertificateProblem::UntrustedIssuer]);
        assert_eq!(c.error, "invalid peer certificate: UnknownIssuer");
    }

    #[test]
    fn an_expired_certificate_is_reported_as_expired_even_when_the_issuer_is_unknown_too() {
        let der = self_signed(&["h"], (2020, 1, 1), (2021, 1, 1));
        let c = ServerCertificate::describe(&der, "invalid peer certificate: UnknownIssuer", at(NOW));
        assert_eq!(c.problems, vec![CertificateProblem::UntrustedIssuer, CertificateProblem::Expired]);
        let der = self_signed(&["h"], (2030, 1, 1), (2031, 1, 1));
        let c = ServerCertificate::describe(&der, "invalid peer certificate: UnknownIssuer", at(NOW));
        assert_eq!(c.problems, vec![CertificateProblem::UntrustedIssuer, CertificateProblem::NotYetValid]);
    }

    #[test]
    fn an_unreadable_certificate_still_has_its_fingerprint_and_error() {
        let c = ServerCertificate::describe(b"not a certificate", "invalid peer certificate: BadEncoding", at(NOW));
        assert_eq!(c.sha256, crate::pinning::sha256_of(b"not a certificate"));
        assert_eq!((c.subject.as_str(), c.not_after), ("", None));
        assert!(!c.is_self_signed());
        assert_eq!(c.problems, vec![CertificateProblem::Other]);
    }

    #[test]
    fn rustls_errors_are_sorted_into_problems() {
        use CertificateProblem as P;
        let cases: [(&str, &[P]); 7] = [
            ("invalid peer certificate: UnknownIssuer", &[P::UntrustedIssuer]),
            (
                "invalid peer certificate: certificate not valid for name \"10.0.0.5\"; certificate is only valid for host.lan",
                &[P::WrongName],
            ),
            ("invalid peer certificate: NotValidForName", &[P::WrongName]),
            ("invalid peer certificate: certificate expired: verification time 1 (UNIX), but certificate is not valid after 0 (1 seconds ago)", &[P::Expired]),
            ("invalid peer certificate: certificate not valid yet: verification time 0 (UNIX), but ...", &[P::NotYetValid]),
            ("invalid peer certificate: Revoked", &[P::Revoked]),
            ("invalid peer certificate: BadSignature", &[P::Other]),
        ];
        for (error, expected) in cases {
            assert_eq!(problems_in(error), expected, "{error}");
        }
    }

    #[test]
    fn dates_are_formatted_in_utc() {
        assert_eq!(format_utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_utc(NOW + 8 * 3600 + 5 * 60 + 59), "2026-12-11 08:05 UTC");
        // 2024-02-29, a leap day.
        assert_eq!(format_utc(1_709_164_800), "2024-02-29 00:00 UTC");
    }

    #[test]
    fn the_slot_hands_its_certificate_out_once() {
        let slot = RejectedSlot::default();
        assert!(!slot.is_set());
        slot.put(ServerCertificate::describe(b"x", "e", at(NOW)));
        assert!(slot.is_set());
        assert!(slot.clone().take().is_some(), "clones share the slot");
        assert!(slot.take().is_none());
    }
}
