//! Checking a user name and password against the account this process runs as: the standalone
//! server lets in only the user whose session it shares.
//!
//! Everything OS-specific about logons is here, so the server names none of it: the CredSSP
//! provider that lets the OS check passwords ([`credssp_backend`]), the password check itself
//! ([`check_account`]) and the account's name ([`current_account_name`]). Windows: Negotiate and
//! `LogonUserW`. Every other OS: not supported (on Linux the equivalent would be PAM).

/// What checking a user name and password against the local system found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountCheck {
    /// The password is right and the account is the one this process runs as.
    CurrentUser,
    /// The password is right, but for another account.
    OtherAccount,
    /// The system refused the logon: a wrong password, an unknown user, a disabled or locked
    /// account, or an account without the right to log on over the network. `code` is the OS
    /// error code, for the log; it says nothing about the password.
    Refused { code: u32 },
}

/// Whether this OS can check the session user's password at all ([`check_account`] works, and
/// with the `credssp` feature [`credssp_backend`] gives a provider). A server that relies on it
/// cannot run where it is `false`.
pub fn is_supported() -> bool {
    cfg!(windows)
}

/// The CredSSP provider through which the OS checks the password of a logon (Windows: Negotiate,
/// as for Windows' own Remote Desktop). `None` where IronRDP has none for this OS.
#[cfg(feature = "credssp")]
pub fn credssp_backend() -> Option<ironrdp_acceptor::CredsspBackend> {
    #[cfg(windows)]
    {
        Some(ironrdp_acceptor::CredsspBackend::Windows)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Logs `username` on with `password` (a network logon, as Windows does for an RDP client before
/// the desktop) and says whether the account is the one this process runs as. Accounts are
/// compared by their security identifier, so every spelling of the user name (`DOMAIN\user`,
/// `user@domain`, `.\user`) gives the same answer.
///
/// A failed check counts against the account's lockout policy like any failed logon, so call it
/// once per logon attempt, never in a loop. The password is not kept: its UTF-16 copy is wiped
/// after the call. Windows only; elsewhere this returns an `Unsupported` error.
pub fn check_account(username: &str, domain: Option<&str>, password: &str) -> std::io::Result<AccountCheck> {
    #[cfg(windows)]
    {
        crate::windows::logon::check_account(username, domain, password)
    }
    #[cfg(not(windows))]
    {
        let _ = (username, domain, password);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "checking a Windows account is possible on Windows only",
        ))
    }
}

/// As [`check_account`], but compares the account with `expected` instead of this process's:
/// [`AccountCheck::CurrentUser`] then means "the account `expected` names". For a service that
/// runs as SYSTEM and lets in only the user of the session it serves (plan 6). The same rules
/// hold: once per logon attempt, the password wiped after the call. Windows only; elsewhere an
/// `Unsupported` error.
pub fn check_account_against(
    username: &str,
    domain: Option<&str>,
    password: &str,
    expected: &crate::session::Sid,
) -> std::io::Result<AccountCheck> {
    #[cfg(windows)]
    {
        crate::windows::logon::check_account_against(username, domain, password, expected.as_bytes())
    }
    #[cfg(not(windows))]
    {
        let _ = (username, domain, password, expected);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "checking a Windows account is possible on Windows only",
        ))
    }
}

/// The name of the account this process runs as, for messages only (the check compares security
/// identifiers, not names). Windows: `DOMAIN\user` from the environment, or the user name alone
/// without a domain. `None` where it cannot be told.
pub fn current_account_name() -> Option<String> {
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME").unwrap_or_default();
        match std::env::var("USERDOMAIN") {
            Ok(domain) if !domain.is_empty() && !user.is_empty() => Some(format!("{domain}\\{user}")),
            _ if !user.is_empty() => Some(user),
            _ => None,
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn other_systems_say_the_account_check_is_not_supported() {
        let error = check_account("user", None, "not-a-password").err().map(|e| e.kind());
        assert_eq!(error, Some(std::io::ErrorKind::Unsupported));
        let system = crate::session::Sid::local_system();
        let error = check_account_against("user", None, "not-a-password", &system).err().map(|e| e.kind());
        assert_eq!(error, Some(std::io::ErrorKind::Unsupported));
        assert_eq!(current_account_name(), None);
    }
}
