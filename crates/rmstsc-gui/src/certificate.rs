//! A server certificate the system does not trust: what the window says about it, what the user
//! decided, and where that decision is kept. Pure apart from the store and logging; the drawing is
//! in `ui.rs`.
//!
//! The session reports a rejected certificate before anything but the TLS handshake was sent (see
//! `rmstsc_session::Target::ask_about_certificate`). The window asks; on "Connect" it starts a new
//! session with that certificate pinned. Accepted certificates are kept for this process (so
//! reconnects never ask), and with "Don't ask again for this computer" in the platform's
//! certificate store (Windows Credential Manager).

use std::collections::HashMap;

use rmstsc_platform::{CertificateKey, CertificateStore};
use rmstsc_session::{CertificateProblem, ServerCertificate, format_sha256, format_utc};

/// How the server's certificate is checked for one computer, for the dialog's and the info panel's
/// "Certificate" row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertificateMode {
    /// `--insecure-accept-any-certificate`.
    Insecure,
    /// `--cert-sha256`.
    CommandLinePin([u8; 32]),
    /// Only the system's trusted roots; an untrusted certificate is asked about.
    System,
    /// The user accepted this certificate earlier in this run.
    Session([u8; 32]),
    /// The user accepted this certificate with "Don't ask again for this computer".
    Remembered([u8; 32]),
}

impl CertificateMode {
    pub fn row_text(&self) -> String {
        match self {
            CertificateMode::Insecure => "Not checked (insecure)".to_owned(),
            CertificateMode::CommandLinePin(pin) => {
                let hex = format_sha256(pin);
                format!("Pinned · {}…{}", &hex[..4], &hex[hex.len() - 4..])
            }
            CertificateMode::System => "Checked against the system's trusted roots".to_owned(),
            CertificateMode::Session(sha256) => format!("Accepted for this session: {}…", fingerprint_start(sha256)),
            CertificateMode::Remembered(sha256) => format!("Remembered for this computer: {}…", fingerprint_start(sha256)),
        }
    }

    /// The fingerprint a new connection pins, if any.
    pub fn pin(&self) -> Option<[u8; 32]> {
        match *self {
            CertificateMode::CommandLinePin(pin) | CertificateMode::Session(pin) | CertificateMode::Remembered(pin) => Some(pin),
            CertificateMode::Insecure | CertificateMode::System => None,
        }
    }

    /// Whether a rejected certificate is asked about: not when the command line decided.
    pub fn asks(&self) -> bool {
        !matches!(self, CertificateMode::Insecure | CertificateMode::CommandLinePin(_))
    }
}

/// What the command line decided about certificates, if anything: `--insecure-accept-any-certificate`
/// or `--cert-sha256`, exactly as before the prompt existed. Otherwise the user decides.
pub fn command_line_mode(pinned: Option<[u8; 32]>, insecure: bool) -> Option<CertificateMode> {
    if insecure { Some(CertificateMode::Insecure) } else { pinned.map(CertificateMode::CommandLinePin) }
}

/// A SHA-256 fingerprint as 16 groups of four upper-case hex digits, eight groups per line.
pub fn grouped_fingerprint(sha256: &[u8; 32]) -> String {
    let hex = format_sha256(sha256).to_ascii_uppercase();
    let groups: Vec<&str> = (0..16).map(|i| &hex[i * 4..i * 4 + 4]).collect();
    format!("{}\n{}", groups[..8].join(" "), groups[8..].join(" "))
}

/// The first two groups of the grouped fingerprint.
fn fingerprint_start(sha256: &[u8; 32]) -> String {
    let hex = format_sha256(sha256).to_ascii_uppercase();
    format!("{} {}", &hex[..4], &hex[4..8])
}

/// The certificates the user accepted: for this run, and remembered in the store. Looks are cached,
/// since the dialog asks on every frame.
pub struct CertificateTrust {
    store: Box<dyn CertificateStore>,
    session: HashMap<CertificateKey, [u8; 32]>,
    remembered: HashMap<CertificateKey, Option<[u8; 32]>>,
}

/// One computer, host names compared without regard to case.
fn key(host: &str, port: u16) -> CertificateKey {
    CertificateKey { host: host.to_ascii_lowercase(), port }
}

impl CertificateTrust {
    pub fn new(store: Box<dyn CertificateStore>) -> Self {
        Self { store, session: HashMap::new(), remembered: HashMap::new() }
    }

    /// The exception the user made for this computer, if any: this run's first, then the store's.
    /// A store that cannot be read counts as nothing remembered (logged once).
    pub fn mode(&mut self, host: &str, port: u16) -> CertificateMode {
        let key = key(host, port);
        if let Some(sha256) = self.session.get(&key) {
            return CertificateMode::Session(*sha256);
        }
        let store = &self.store;
        let remembered = *self.remembered.entry(key).or_insert_with_key(|key| {
            store.load(key).unwrap_or_else(|e| {
                tracing::warn!(error = %format!("{e:#}"), "cannot read the remembered certificate");
                None
            })
        });
        remembered.map_or(CertificateMode::System, CertificateMode::Remembered)
    }

    /// The user accepted `sha256` for this computer: for this run, and with `remember` also in the
    /// store (replacing an older one; a failure is logged and the acceptance still holds for this run).
    pub fn accept(&mut self, host: &str, port: u16, sha256: [u8; 32], remember: bool) {
        let key = key(host, port);
        let mut remembered = false;
        if remember {
            match self.store.store(&key, &sha256) {
                Ok(()) => {
                    remembered = true;
                    self.remembered.insert(key.clone(), Some(sha256));
                }
                Err(e) => tracing::warn!(error = %format!("{e:#}"), "cannot remember the certificate; it is accepted for this session only"),
            }
        }
        tracing::info!(host, port, sha256 = %format_sha256(&sha256), remembered, "server certificate accepted by the user");
        self.session.insert(key, sha256);
    }
}

/// Which warning the prompt shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    /// No exception was made for this computer yet.
    Untrusted,
    /// The computer presents another certificate than the one accepted before.
    Changed { previous: [u8; 32] },
}

/// The question about one rejected certificate, while it is shown.
#[derive(Clone, Debug)]
pub struct CertificatePrompt {
    pub host: String,
    pub port: u16,
    pub certificate: ServerCertificate,
    pub kind: PromptKind,
    /// "Don't ask again for this computer".
    pub remember: bool,
}

/// What the user chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Cancel,
    Accept { sha256: [u8; 32], remember: bool },
}

impl CertificatePrompt {
    /// The prompt for `certificate`, rejected while `mode` was in effect for the computer.
    pub fn new(host: &str, port: u16, certificate: ServerCertificate, mode: CertificateMode) -> Self {
        let kind = match mode.pin() {
            Some(previous) if previous != certificate.sha256 => PromptKind::Changed { previous },
            _ => PromptKind::Untrusted,
        };
        if let PromptKind::Changed { previous } = kind {
            tracing::warn!(
                host,
                port,
                previous = %format_sha256(&previous),
                presented = %format_sha256(&certificate.sha256),
                "the certificate of this computer has changed since it was accepted"
            );
        }
        Self { host: host.to_owned(), port, certificate, kind, remember: false }
    }

    /// "Connect" (`true`) or "Cancel" (`false`), with the checkbox as it stands.
    pub fn decide(&self, connect: bool) -> Decision {
        if connect { Decision::Accept { sha256: self.certificate.sha256, remember: self.remember } } else { Decision::Cancel }
    }

    /// The computer as the user typed it: the port only when it is not the default.
    pub fn computer(&self) -> String {
        if self.port == 3389 { self.host.clone() } else { format!("{}:{}", self.host, self.port) }
    }

    pub fn title(&self) -> &'static str {
        match self.kind {
            PromptKind::Untrusted => "This computer's identity can't be verified",
            PromptKind::Changed { .. } => "The certificate of this computer has changed since you last connected",
        }
    }

    pub fn intro(&self) -> String {
        let computer = self.computer();
        match self.kind {
            PromptKind::Untrusted => format!(
                "{computer} presented a certificate that this computer does not trust. Nothing has been sent to it yet. \
                 Connect only if you know that this is the right certificate."
            ),
            PromptKind::Changed { .. } => format!(
                "{computer} presented a different certificate than the one you accepted before. Someone may be \
                 intercepting the connection, or the certificate was replaced. Nothing has been sent to it yet. \
                 Connect only if you know why it changed."
            ),
        }
    }

    /// Why the certificate is not trusted, one sentence per problem.
    pub fn reasons(&self) -> Vec<String> {
        let c = &self.certificate;
        c.problems
            .iter()
            .map(|problem| match problem {
                CertificateProblem::UntrustedIssuer if c.is_self_signed() => {
                    "It is self-signed: the computer issued it to itself, so no authority vouches for it.".to_owned()
                }
                CertificateProblem::UntrustedIssuer => "It was not issued by an authority this computer trusts.".to_owned(),
                CertificateProblem::WrongName => format!("It was issued to another name than {}.", self.host),
                CertificateProblem::Expired => "It has expired.".to_owned(),
                CertificateProblem::NotYetValid => "It is not valid yet.".to_owned(),
                CertificateProblem::Revoked => "Its issuer has revoked it.".to_owned(),
                CertificateProblem::Other => format!("It could not be verified ({}).", c.error),
            })
            .collect()
    }

    /// The label and value rows under the explanation.
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let c = &self.certificate;
        let or_unknown = |text: &str| if text.is_empty() { "Unreadable".to_owned() } else { text.to_owned() };
        let date = |seconds: Option<u64>| seconds.map_or_else(|| "Unknown".to_owned(), format_utc);
        let mut rows = vec![
            ("Computer", self.computer()),
            ("Issued to", or_unknown(&c.subject)),
            ("Issued by", or_unknown(&c.issuer)),
            ("Valid from", date(c.not_before)),
            ("Valid until", date(c.not_after)),
        ];
        match self.kind {
            PromptKind::Untrusted => rows.push(("SHA-256", grouped_fingerprint(&c.sha256))),
            PromptKind::Changed { previous } => {
                rows.push(("Previous SHA-256", grouped_fingerprint(&previous)));
                rows.push(("New SHA-256", grouped_fingerprint(&c.sha256)));
            }
        }
        rows
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;
    use std::time::SystemTime;

    use rmstsc_platform::MemoryCertificateStore;

    use super::*;

    /// A store shared between "runs" of the window, as the real one outlives the process.
    #[derive(Clone, Default)]
    struct SharedStore(Arc<MemoryCertificateStore>);

    impl CertificateStore for SharedStore {
        fn is_persistent(&self) -> bool {
            true
        }
        fn load(&self, key: &CertificateKey) -> anyhow::Result<Option<[u8; 32]>> {
            self.0.load(key)
        }
        fn store(&self, key: &CertificateKey, sha256: &[u8; 32]) -> anyhow::Result<()> {
            self.0.store(key, sha256)
        }
        fn forget(&self, key: &CertificateKey) -> anyhow::Result<()> {
            self.0.forget(key)
        }
    }

    fn certificate(first: u8) -> ServerCertificate {
        let mut c = ServerCertificate::describe(b"certificate", "invalid peer certificate: UnknownIssuer", SystemTime::UNIX_EPOCH);
        c.sha256 = [first; 32];
        c.subject = "CN=host.lan".into();
        c.issuer = "CN=host.lan".into();
        c.not_before = Some(1_767_225_600);
        c.not_after = Some(1_798_761_600);
        c
    }

    #[test]
    fn asking_then_accepting_once_lasts_for_this_run_only() {
        let store = SharedStore::default();
        let mut trust = CertificateTrust::new(Box::new(store.clone()));
        let mode = trust.mode("host.lan", 3389);
        assert_eq!(mode, CertificateMode::System);
        let prompt = CertificatePrompt::new("host.lan", 3389, certificate(0xAA), mode);
        assert_eq!(prompt.kind, PromptKind::Untrusted);
        let Decision::Accept { sha256, remember } = prompt.decide(true) else { panic!("connect accepts") };
        assert!(!remember, "the box starts unticked");
        trust.accept("host.lan", 3389, sha256, remember);
        assert_eq!(trust.mode("host.lan", 3389), CertificateMode::Session([0xAA; 32]));
        assert_eq!(trust.mode("HOST.lan", 3389), CertificateMode::Session([0xAA; 32]), "host names ignore case");
        assert_eq!(trust.mode("host.lan", 3390), CertificateMode::System, "the port counts");
        // The next run asks again.
        assert_eq!(CertificateTrust::new(Box::new(store)).mode("host.lan", 3389), CertificateMode::System);
    }

    #[test]
    fn accepting_with_dont_ask_again_is_remembered_for_later_runs() {
        let store = SharedStore::default();
        let mut trust = CertificateTrust::new(Box::new(store.clone()));
        let mut prompt = CertificatePrompt::new("host.lan", 3389, certificate(0xAA), trust.mode("host.lan", 3389));
        prompt.remember = true;
        let Decision::Accept { sha256, remember } = prompt.decide(true) else { panic!("connect accepts") };
        trust.accept("host.lan", 3389, sha256, remember);
        let mut later = CertificateTrust::new(Box::new(store));
        assert_eq!(later.mode("host.lan", 3389), CertificateMode::Remembered([0xAA; 32]));
        assert_eq!(later.mode("other.lan", 3389), CertificateMode::System);
    }

    #[test]
    fn cancelling_accepts_nothing() {
        let mut trust = CertificateTrust::new(Box::new(SharedStore::default()));
        let mut prompt = CertificatePrompt::new("host.lan", 3389, certificate(0xAA), trust.mode("host.lan", 3389));
        prompt.remember = true;
        assert_eq!(prompt.decide(false), Decision::Cancel);
        assert_eq!(trust.mode("host.lan", 3389), CertificateMode::System);
    }

    #[test]
    fn another_certificate_than_the_remembered_one_is_a_change_and_can_replace_it() {
        let store = SharedStore::default();
        let mut trust = CertificateTrust::new(Box::new(store.clone()));
        trust.accept("host.lan", 3389, [0xAA; 32], true);
        let mut trust = CertificateTrust::new(Box::new(store.clone()));
        let mode = trust.mode("host.lan", 3389);
        let mut prompt = CertificatePrompt::new("host.lan", 3389, certificate(0xBB), mode);
        assert_eq!(prompt.kind, PromptKind::Changed { previous: [0xAA; 32] });
        assert_eq!(prompt.title(), "The certificate of this computer has changed since you last connected");
        let rows = prompt.rows();
        assert!(rows.contains(&("Previous SHA-256", grouped_fingerprint(&[0xAA; 32]))));
        assert!(rows.contains(&("New SHA-256", grouped_fingerprint(&[0xBB; 32]))));
        // Accepted once: this run uses the new one, the store still has the old one.
        trust.accept("host.lan", 3389, [0xBB; 32], false);
        assert_eq!(trust.mode("host.lan", 3389), CertificateMode::Session([0xBB; 32]));
        assert_eq!(CertificateTrust::new(Box::new(store.clone())).mode("host.lan", 3389), CertificateMode::Remembered([0xAA; 32]));
        // Accepted for good: it replaces the old one.
        prompt.remember = true;
        let Decision::Accept { sha256, remember } = prompt.decide(true) else { panic!("connect accepts") };
        trust.accept("host.lan", 3389, sha256, remember);
        assert_eq!(CertificateTrust::new(Box::new(store)).mode("host.lan", 3389), CertificateMode::Remembered([0xBB; 32]));
    }

    #[test]
    fn a_certificate_accepted_in_this_run_and_then_changed_is_a_change_too() {
        let mut trust = CertificateTrust::new(Box::new(SharedStore::default()));
        trust.accept("host.lan", 3389, [0xAA; 32], false);
        let prompt = CertificatePrompt::new("host.lan", 3389, certificate(0xBB), trust.mode("host.lan", 3389));
        assert_eq!(prompt.kind, PromptKind::Changed { previous: [0xAA; 32] });
    }

    #[test]
    fn the_command_line_decides_without_asking() {
        assert!(!CertificateMode::Insecure.asks());
        assert!(!CertificateMode::CommandLinePin([1; 32]).asks());
        assert!(CertificateMode::System.asks());
        assert!(CertificateMode::Session([1; 32]).asks());
        assert!(CertificateMode::Remembered([1; 32]).asks());
        assert_eq!(CertificateMode::CommandLinePin([1; 32]).pin(), Some([1; 32]));
        assert_eq!(CertificateMode::System.pin(), None);
    }

    #[test]
    fn the_command_line_options_still_decide_alone() {
        assert_eq!(command_line_mode(None, false), None);
        assert_eq!(command_line_mode(None, true), Some(CertificateMode::Insecure));
        assert_eq!(command_line_mode(Some([7; 32]), false), Some(CertificateMode::CommandLinePin([7; 32])));
    }

    #[test]
    fn the_certificate_row_says_what_is_in_effect() {
        let mut sha256 = [0u8; 32];
        sha256[..4].copy_from_slice(&[0x1A, 0x2B, 0x3C, 0x4D]);
        assert_eq!(CertificateMode::System.row_text(), "Checked against the system's trusted roots");
        assert_eq!(CertificateMode::Session(sha256).row_text(), "Accepted for this session: 1A2B 3C4D…");
        assert_eq!(CertificateMode::Remembered(sha256).row_text(), "Remembered for this computer: 1A2B 3C4D…");
        // The command-line rows as before.
        assert_eq!(CertificateMode::Insecure.row_text(), "Not checked (insecure)");
        assert_eq!(CertificateMode::CommandLinePin(sha256).row_text(), "Pinned · 1a2b…0000");
    }

    #[test]
    fn fingerprints_are_shown_in_groups_of_four() {
        let sha256: [u8; 32] = std::array::from_fn(|i| u8::try_from(i).unwrap());
        assert_eq!(
            grouped_fingerprint(&sha256),
            "0001 0203 0405 0607 0809 0A0B 0C0D 0E0F\n1011 1213 1415 1617 1819 1A1B 1C1D 1E1F"
        );
    }

    #[test]
    fn the_prompt_explains_the_certificate_in_plain_words() {
        let prompt = CertificatePrompt::new("host.lan", 3390, certificate(0xAA), CertificateMode::System);
        assert_eq!(prompt.title(), "This computer's identity can't be verified");
        assert!(prompt.intro().starts_with("host.lan:3390 presented a certificate"));
        assert!(prompt.intro().contains("Nothing has been sent to it yet."));
        assert_eq!(prompt.reasons(), ["It is self-signed: the computer issued it to itself, so no authority vouches for it."]);
        assert_eq!(
            prompt.rows(),
            [
                ("Computer", "host.lan:3390".to_owned()),
                ("Issued to", "CN=host.lan".to_owned()),
                ("Issued by", "CN=host.lan".to_owned()),
                ("Valid from", "2026-01-01 00:00 UTC".to_owned()),
                ("Valid until", "2027-01-01 00:00 UTC".to_owned()),
                ("SHA-256", grouped_fingerprint(&[0xAA; 32])),
            ]
        );
        let mut other = certificate(0xAA);
        other.issuer = "CN=Corp CA".into();
        other.problems = vec![CertificateProblem::UntrustedIssuer, CertificateProblem::WrongName, CertificateProblem::Expired];
        let prompt = CertificatePrompt::new("10.0.0.5", 3389, other, CertificateMode::System);
        assert_eq!(
            prompt.reasons(),
            [
                "It was not issued by an authority this computer trusts.",
                "It was issued to another name than 10.0.0.5.",
                "It has expired.",
            ]
        );
        assert_eq!(prompt.rows()[0], ("Computer", "10.0.0.5".to_owned()));
    }
}
