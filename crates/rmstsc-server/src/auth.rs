//! Who may log on.
//!
//! The account check is reached through [`SessionLogon`]; the OS's own implementation, and every
//! OS-specific part of it (the CredSSP provider, the password check), is in
//! `rmstsc_platform::logon` (Windows: Negotiate and `LogonUserW`; on Linux it would be PAM).

use std::sync::Arc;

use ironrdp_server::{
    CredentialDecision, CredentialOrigin, CredentialValidationError, CredentialValidator, Credentials,
};
use rmstsc_platform::logon::AccountCheck;
use rmstsc_platform::session::Sid;
use tracing::{info, warn};

/// Which account may log on now, for [`Authentication::SessionAccount`].
pub trait AllowedAccount: Send + Sync + 'static {
    /// The account let in at this moment; `None` lets nobody in.
    fn allowed(&self) -> Option<Sid>;
    /// A logon as `account` (the one [`AllowedAccount::allowed`] named) was let in. Called on a
    /// thread that may block, before the connection goes on.
    fn accepted(&self, account: &Sid) {
        let _ = account;
    }
    /// Whether a client that came back with the reconnect cookie may keep its session. The cookie
    /// can let a client in without the logon check (`ironrdp-server` skips the credential
    /// validator for a verified cookie under plain HYBRID security), so a session resumed with it
    /// is ended unless this says yes.
    fn may_resume(&self) -> bool {
        true
    }
}

/// How the server checks a logon. Every mode runs inside TLS with CredSSP (NLA); there is no mode
/// without authentication.
#[derive(Clone)]
pub enum Authentication {
    /// The OS checks the user name and password, and only the account this server runs as is let
    /// in: the user whose session it shares. The account is checked a second time from the
    /// credentials the client delegates ([`SessionLogon`]), since the OS's check alone lets in
    /// any account it knows. On Windows: Negotiate, as for Windows' own Remote Desktop, then a
    /// network logon compared by security identifier. Where the OS cannot check passwords
    /// (`rmstsc_platform::logon::is_supported`), starting a server with it fails.
    SessionUser,
    /// As [`Authentication::SessionUser`], but the one account let in is the one `AllowedAccount`
    /// names at the time of the logon, not the account the server runs as: the service (plan 6)
    /// runs as SYSTEM and lets in only the user of the session it serves. With no account named
    /// (nobody logged on there), every logon is refused without asking the OS.
    SessionAccount(Arc<dyn AllowedAccount>),
    /// For tests only: CredSSP checks the client against these accounts itself (no OS involved).
    /// With `allowed_user`, only that user name may log on, though the others' passwords are right,
    /// as only the session's user may under `SessionUser`. Never built from a command line.
    FixedForTests { accounts: Vec<Credentials>, allowed_user: Option<String> },
    /// For tests only: CredSSP checks the client against `accounts` itself (no OS involved), and
    /// the account let in is decided as under [`Authentication::SessionAccount`], each user name
    /// standing for the SID `sids` gives it. Never built from a command line.
    SessionAccountForTests { accounts: Vec<Credentials>, sids: Vec<(String, Sid)>, allowed: Arc<dyn AllowedAccount> },
    /// Real Windows sessions (plan 6, stage 2): the OS checks the password inside CredSSP, as
    /// under [`Authentication::SessionUser`], and every logon it lets in is handed to Windows
    /// (`crate::sessions::LogonHandoff`), which decides whether the account may log on and in
    /// which session. A refused password never reaches Windows' logon. While a client is
    /// connected, only its own account is let in (it replaces that connection). The reconnect
    /// cookie lets the same account rejoin the session of a dropped link, inside its grace period,
    /// without a new logon in Windows (see `crate::sessions`).
    WindowsSessions(Arc<dyn crate::sessions::LogonHandoff>),
    /// For tests only: as [`Authentication::WindowsSessions`], but CredSSP checks the client
    /// against `accounts` itself (no OS involved). Never built from a command line.
    WindowsSessionsForTests { accounts: Vec<Credentials>, handoff: Arc<dyn crate::sessions::LogonHandoff> },
}

impl core::fmt::Debug for Authentication {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::SessionUser => f.write_str("SessionUser"),
            Self::SessionAccount(_) => f.write_str("SessionAccount(..)"),
            Self::WindowsSessions(_) => f.write_str("WindowsSessions(..)"),
            Self::WindowsSessionsForTests { accounts, .. } => f.debug_struct("WindowsSessionsForTests").field("accounts", accounts).finish_non_exhaustive(),
            Self::SessionAccountForTests { accounts, sids, .. } => {
                f.debug_struct("SessionAccountForTests").field("accounts", accounts).field("sids", sids).finish_non_exhaustive()
            }
            // `Credentials`' own Debug leaves the password out.
            Self::FixedForTests { accounts, allowed_user } => f
                .debug_struct("FixedForTests")
                .field("accounts", accounts)
                .field("allowed_user", allowed_user)
                .finish(),
        }
    }
}

/// Lets in only credentials CredSSP delegated (so the exchange authenticated them) for the one
/// allowed user, when one is named.
pub(crate) struct FixedValidator {
    pub allowed_user: Option<String>,
}

#[async_trait::async_trait]
impl CredentialValidator for FixedValidator {
    async fn validate(&self, _credentials: &Credentials) -> Result<CredentialDecision, CredentialValidationError> {
        // Only `validate_received` is called by the server; without an origin nothing is let in.
        Ok(CredentialDecision::Reject)
    }

    async fn validate_received(
        &self,
        credentials: &Credentials,
        origin: CredentialOrigin,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        if origin != CredentialOrigin::CredSspDelegated {
            warn!("logon refused: the credentials did not come through CredSSP");
            return Ok(CredentialDecision::Reject);
        }
        match &self.allowed_user {
            Some(allowed) if !allowed.eq_ignore_ascii_case(&credentials.username) => {
                info!("logon refused: the account is not the one this server lets in");
                Ok(CredentialDecision::Reject)
            }
            _ => Ok(CredentialDecision::Accept),
        }
    }
}

/// Whether a user name and password belong to the account whose session the server shares. The
/// OS's implementation is [`PlatformLogon`]; tests put a fake in its place.
pub(crate) trait SessionLogon: Send + Sync + 'static {
    /// Checks the password with the OS and compares the account with the session's. A blocking
    /// call. A failed check counts against the account's lockout policy: call it once per logon.
    fn check(&self, username: &str, domain: Option<&str>, password: &str) -> std::io::Result<AccountCheck>;
}

/// The OS's account check (`rmstsc_platform::logon`).
#[derive(Clone, Copy)]
pub(crate) struct PlatformLogon;

impl SessionLogon for PlatformLogon {
    fn check(&self, username: &str, domain: Option<&str>, password: &str) -> std::io::Result<AccountCheck> {
        rmstsc_platform::logon::check_account(username, domain, password)
    }
}

/// Lets in only credentials CredSSP delegated, and only for the account `logon` says is the
/// session's.
async fn validate_session_user<L: SessionLogon + Clone>(
    logon: &L,
    credentials: &Credentials,
    origin: CredentialOrigin,
) -> Result<CredentialDecision, CredentialValidationError> {
    if origin != CredentialOrigin::CredSspDelegated {
        warn!("logon refused: the credentials did not come through CredSSP");
        return Ok(CredentialDecision::Reject);
    }
    let credentials = credentials.clone();
    let logon = logon.clone();
    // A logon is a blocking call; the password is dropped with `credentials` when it returns.
    let check = tokio::task::spawn_blocking(move || {
        logon.check(&credentials.username, credentials.domain.as_deref(), &credentials.password)
    })
    .await
    .map_err(CredentialValidationError::new)?
    .map_err(CredentialValidationError::new)?;
    match check {
        AccountCheck::CurrentUser => Ok(CredentialDecision::Accept),
        AccountCheck::OtherAccount => {
            info!("logon refused: the account is not the one whose session this server shares");
            Ok(CredentialDecision::Reject)
        }
        AccountCheck::Refused { code } => {
            info!(code = format_args!("{code:#010x}"), "logon refused: the system did not accept the delegated credentials");
            Ok(CredentialDecision::Reject)
        }
    }
}

/// Checks the delegated credentials with the OS ([`PlatformLogon`]) and lets in only the account
/// the server runs as.
pub(crate) struct SessionUserValidator;

#[async_trait::async_trait]
impl CredentialValidator for SessionUserValidator {
    async fn validate(&self, _credentials: &Credentials) -> Result<CredentialDecision, CredentialValidationError> {
        Ok(CredentialDecision::Reject)
    }

    async fn validate_received(
        &self,
        credentials: &Credentials,
        origin: CredentialOrigin,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        validate_session_user(&PlatformLogon, credentials, origin).await
    }
}

/// Whether a user name and password belong to a given account. The OS's implementation is
/// [`PlatformAccountCheck`]; tests put a fake in its place.
pub(crate) trait AccountChecker: Clone + Send + Sync + 'static {
    /// Checks the password with the OS and compares the account with `expected`
    /// ([`AccountCheck::CurrentUser`]: it is that account). A blocking call, once per logon.
    fn check_against(&self, username: &str, domain: Option<&str>, password: &str, expected: &Sid) -> std::io::Result<AccountCheck>;
}

/// The OS's check (`rmstsc_platform::logon::check_account_against`).
#[derive(Clone, Copy)]
pub(crate) struct PlatformAccountCheck;

impl AccountChecker for PlatformAccountCheck {
    fn check_against(&self, username: &str, domain: Option<&str>, password: &str, expected: &Sid) -> std::io::Result<AccountCheck> {
        rmstsc_platform::logon::check_account_against(username, domain, password, expected)
    }
}

/// Lets in only credentials CredSSP delegated, and only for the account `allowed` names when the
/// logon is checked; tells `allowed` about a logon let in.
pub(crate) async fn validate_allowed_account<C: AccountChecker>(
    allowed: &Arc<dyn AllowedAccount>,
    checker: &C,
    credentials: &Credentials,
    origin: CredentialOrigin,
) -> Result<CredentialDecision, CredentialValidationError> {
    if origin != CredentialOrigin::CredSspDelegated {
        warn!("logon refused: the credentials did not come through CredSSP");
        return Ok(CredentialDecision::Reject);
    }
    let Some(expected) = allowed.allowed() else {
        info!("logon refused: nobody is logged on in the session this server serves");
        return Ok(CredentialDecision::Reject);
    };
    let credentials = credentials.clone();
    let (checker, allowed) = (checker.clone(), allowed.clone());
    // A logon is a blocking call, and so may be what `accepted` does; the password is dropped
    // with `credentials` when it returns.
    let check = tokio::task::spawn_blocking(move || {
        let check = checker.check_against(&credentials.username, credentials.domain.as_deref(), &credentials.password, &expected)?;
        if check == AccountCheck::CurrentUser {
            allowed.accepted(&expected);
        }
        Ok::<_, std::io::Error>(check)
    })
    .await
    .map_err(CredentialValidationError::new)?
    .map_err(CredentialValidationError::new)?;
    match check {
        AccountCheck::CurrentUser => Ok(CredentialDecision::Accept),
        AccountCheck::OtherAccount => {
            info!("logon refused: the account is not the one logged on in the session this server serves");
            Ok(CredentialDecision::Reject)
        }
        AccountCheck::Refused { code } => {
            info!(code = format_args!("{code:#010x}"), "logon refused: the system did not accept the delegated credentials");
            Ok(CredentialDecision::Reject)
        }
    }
}

/// For [`Authentication::SessionAccountForTests`]: the test's accounts (CredSSP has checked the
/// password already) with the SIDs the test gave them.
#[derive(Clone)]
pub(crate) struct NamedAccounts(pub Arc<Vec<(String, Sid)>>);

impl AccountChecker for NamedAccounts {
    fn check_against(&self, username: &str, _domain: Option<&str>, _password: &str, expected: &Sid) -> std::io::Result<AccountCheck> {
        Ok(match self.0.iter().find(|(name, _)| name.eq_ignore_ascii_case(username)) {
            Some((_, sid)) if sid == expected => AccountCheck::CurrentUser,
            Some(_) => AccountCheck::OtherAccount,
            None => AccountCheck::Refused { code: 0x52E },
        })
    }
}

/// Checks the delegated credentials with `checker` (the OS's by default) and lets in only the
/// account `allowed` names.
pub(crate) struct AllowedAccountValidator<C: AccountChecker = PlatformAccountCheck> {
    pub allowed: Arc<dyn AllowedAccount>,
    pub checker: C,
}

#[async_trait::async_trait]
impl<C: AccountChecker> CredentialValidator for AllowedAccountValidator<C> {
    async fn validate(&self, _credentials: &Credentials) -> Result<CredentialDecision, CredentialValidationError> {
        Ok(CredentialDecision::Reject)
    }

    async fn validate_received(
        &self,
        credentials: &Credentials,
        origin: CredentialOrigin,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        validate_allowed_account(&self.allowed, &self.checker, credentials, origin).await
    }
}

/// Hands every logon CredSSP authenticated to Windows (`crate::sessions::LogonHandoff`); only
/// credentials CredSSP delegated count.
pub(crate) struct HandoffValidator {
    pub handoff: Arc<dyn crate::sessions::LogonHandoff>,
}

#[async_trait::async_trait]
impl CredentialValidator for HandoffValidator {
    async fn validate(&self, _credentials: &Credentials) -> Result<CredentialDecision, CredentialValidationError> {
        Ok(CredentialDecision::Reject)
    }

    async fn validate_received(
        &self,
        credentials: &Credentials,
        origin: CredentialOrigin,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        if origin != CredentialOrigin::CredSspDelegated {
            warn!("logon refused: the credentials did not come through CredSSP");
            return Ok(CredentialDecision::Reject);
        }
        // Our copy, wiped when dropped (the server's own copy is not ours to wipe).
        let delegated = crate::sessions::DelegatedCredentials::new(&credentials.username, credentials.domain.as_deref().unwrap_or(""), &credentials.password);
        let handoff = self.handoff.clone();
        // Looking the account up and announcing the logon may block.
        match tokio::task::spawn_blocking(move || handoff.delegated(delegated)).await.map_err(CredentialValidationError::new)? {
            Ok(()) => Ok(CredentialDecision::Accept),
            Err(error) => {
                // The handoff's errors name no user.
                info!(%error, "logon refused: it cannot be handed to Windows");
                Ok(CredentialDecision::Reject)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(user: &str) -> Credentials {
        Credentials { username: user.to_owned(), password: "secret-password".to_owned(), domain: None }
    }

    #[tokio::test]
    async fn fixed_mode_lets_in_only_the_allowed_user_and_only_through_credssp() {
        let v = FixedValidator { allowed_user: Some("alice".to_owned()) };
        let delegated = CredentialOrigin::CredSspDelegated;
        assert_eq!(v.validate_received(&creds("alice"), delegated).await.ok(), Some(CredentialDecision::Accept));
        assert_eq!(v.validate_received(&creds("ALICE"), delegated).await.ok(), Some(CredentialDecision::Accept));
        assert_eq!(v.validate_received(&creds("bob"), delegated).await.ok(), Some(CredentialDecision::Reject));
        assert_eq!(
            v.validate_received(&creds("alice"), CredentialOrigin::ClientInfo).await.ok(),
            Some(CredentialDecision::Reject)
        );
        assert_eq!(v.validate(&creds("alice")).await.ok(), Some(CredentialDecision::Reject));
    }

    #[tokio::test]
    async fn session_user_mode_refuses_credentials_that_did_not_come_through_credssp() {
        let decision = SessionUserValidator.validate_received(&creds("anyone"), CredentialOrigin::ClientInfo).await;
        assert_eq!(decision.ok(), Some(CredentialDecision::Reject));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn session_user_mode_refuses_an_account_the_os_does_not_know() {
        // An invented account, so no real account's lockout counter moves.
        let user = format!("rmstsc-no-such-user-{}", std::process::id());
        let decision = SessionUserValidator.validate_received(&creds(&user), CredentialOrigin::CredSspDelegated).await;
        assert_eq!(decision.ok(), Some(CredentialDecision::Reject));
    }

    /// Answers as told and records how often it was asked.
    #[derive(Clone)]
    struct FakeLogon {
        answer: AccountCheck,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FakeLogon {
        fn new(answer: AccountCheck) -> Self {
            Self { answer, calls: Default::default() }
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl SessionLogon for FakeLogon {
        fn check(&self, _username: &str, _domain: Option<&str>, _password: &str) -> std::io::Result<AccountCheck> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.answer)
        }
    }

    #[tokio::test]
    async fn session_user_mode_lets_in_only_the_sessions_account_once_checked() {
        let delegated = CredentialOrigin::CredSspDelegated;
        let user = FakeLogon::new(AccountCheck::CurrentUser);
        assert_eq!(validate_session_user(&user, &creds("me"), delegated).await.ok(), Some(CredentialDecision::Accept));
        assert_eq!(user.calls(), 1, "one check per logon");
        let other = FakeLogon::new(AccountCheck::OtherAccount);
        assert_eq!(validate_session_user(&other, &creds("you"), delegated).await.ok(), Some(CredentialDecision::Reject));
        let refused = FakeLogon::new(AccountCheck::Refused { code: 0x52E });
        assert_eq!(validate_session_user(&refused, &creds("me"), delegated).await.ok(), Some(CredentialDecision::Reject));
        // Not through CredSSP: refused without asking the system.
        let unasked = FakeLogon::new(AccountCheck::CurrentUser);
        let decision = validate_session_user(&unasked, &creds("me"), CredentialOrigin::ClientInfo).await;
        assert_eq!(decision.ok(), Some(CredentialDecision::Reject));
        assert_eq!(unasked.calls(), 0);
    }

    #[test]
    fn the_session_users_password_can_be_checked_exactly_where_the_os_has_a_credssp_provider() {
        assert_eq!(rmstsc_platform::logon::is_supported(), rmstsc_platform::logon::credssp_backend().is_some());
    }

    #[test]
    fn debug_output_leaves_the_password_out() {
        let auth = Authentication::FixedForTests { accounts: vec![creds("alice")], allowed_user: None };
        let text = format!("{auth:?}");
        assert!(text.contains("alice"));
        assert!(!text.contains("secret-password"), "{text}");
    }
}
