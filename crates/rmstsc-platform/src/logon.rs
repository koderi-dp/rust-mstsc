//! Checking a user name and password against the account this process runs as: the standalone
//! server lets in only the user whose session it shares.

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
