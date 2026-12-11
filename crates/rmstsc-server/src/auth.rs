//! Who may log on.

use ironrdp_server::{
    CredentialDecision, CredentialOrigin, CredentialValidationError, CredentialValidator, Credentials,
};
use tracing::{info, warn};

/// How the server checks a logon. Every mode runs inside TLS with CredSSP (NLA); there is no mode
/// without authentication.
#[derive(Clone)]
pub enum Authentication {
    /// Windows checks the user name and password (Negotiate, as for Windows' own Remote Desktop),
    /// and only the account this server runs as is let in: the user whose session it shares. The
    /// account is checked a second time from the credentials the client delegates (a network
    /// logon, compared by security identifier), since Windows' check alone lets in any account it
    /// knows. Windows only: starting a server with it elsewhere fails.
    WindowsCurrentUser,
    /// For tests only: CredSSP checks the client against these accounts itself (no OS involved).
    /// With `allowed_user`, only that user name may log on, though the others' passwords are right,
    /// as only the session's user may under `WindowsCurrentUser`. Never built from a command line.
    FixedForTests { accounts: Vec<Credentials>, allowed_user: Option<String> },
}

impl core::fmt::Debug for Authentication {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::WindowsCurrentUser => f.write_str("WindowsCurrentUser"),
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

/// Checks the delegated credentials with Windows and lets in only the account the server runs as.
pub(crate) struct CurrentUserValidator;

#[async_trait::async_trait]
impl CredentialValidator for CurrentUserValidator {
    async fn validate(&self, _credentials: &Credentials) -> Result<CredentialDecision, CredentialValidationError> {
        Ok(CredentialDecision::Reject)
    }

    async fn validate_received(
        &self,
        credentials: &Credentials,
        origin: CredentialOrigin,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        use rmstsc_platform::logon::AccountCheck;

        if origin != CredentialOrigin::CredSspDelegated {
            warn!("logon refused: the credentials did not come through CredSSP");
            return Ok(CredentialDecision::Reject);
        }
        let credentials = credentials.clone();
        // A logon is a blocking call; the password is dropped with `credentials` when it returns.
        let check = tokio::task::spawn_blocking(move || {
            rmstsc_platform::logon::check_account(&credentials.username, credentials.domain.as_deref(), &credentials.password)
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
                info!(code = format_args!("{code:#010x}"), "logon refused: Windows did not accept the delegated credentials");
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
    async fn current_user_mode_refuses_credentials_that_did_not_come_through_credssp() {
        let decision = CurrentUserValidator.validate_received(&creds("anyone"), CredentialOrigin::ClientInfo).await;
        assert_eq!(decision.ok(), Some(CredentialDecision::Reject));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn current_user_mode_refuses_an_account_windows_does_not_know() {
        // An invented account, so no real account's lockout counter moves.
        let user = format!("rmstsc-no-such-user-{}", std::process::id());
        let decision = CurrentUserValidator.validate_received(&creds(&user), CredentialOrigin::CredSspDelegated).await;
        assert_eq!(decision.ok(), Some(CredentialDecision::Reject));
    }

    #[test]
    fn debug_output_leaves_the_password_out() {
        let auth = Authentication::FixedForTests { accounts: vec![creds("alice")], allowed_user: None };
        let text = format!("{auth:?}");
        assert!(text.contains("alice"));
        assert!(!text.contains("secret-password"), "{text}");
    }
}
