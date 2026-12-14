//! `LogonUserW` and the security identifier of a token, for `crate::logon`.

use std::io;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    GetLengthSid, GetTokenInformation, LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::PCWSTR;
use zeroize::Zeroizing;

use crate::logon::AccountCheck;

/// A token handle, closed on drop.
struct Token(HANDLE);

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: the handle came from `OpenProcessToken` or `LogonUserW`, is owned by this value
        // alone and is closed only here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn os_error(error: windows::core::Error) -> io::Error {
    io::Error::other(error)
}

fn wide(text: &str) -> io::Result<Vec<u16>> {
    if text.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"));
    }
    Ok(text.encode_utf16().chain(std::iter::once(0)).collect())
}

/// The token of this process.
fn process_token() -> io::Result<Token> {
    let mut handle = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns a pseudo handle that needs no closing; `handle` is a
    // valid place for the token handle.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) }.map_err(os_error)?;
    Ok(Token(handle))
}

/// The security identifier of the token's user, as bytes. Two SIDs are the same account exactly
/// when their bytes are equal (this is what `EqualSid` compares). `token` must be a valid token
/// handle with `TOKEN_QUERY` access, open for the whole call.
pub(crate) fn user_sid(token: HANDLE) -> io::Result<Vec<u8>> {
    let mut needed = 0u32;
    // SAFETY: a size query: no buffer is passed and `needed` is a valid place for the size. It
    // fails with ERROR_INSUFFICIENT_BUFFER by design; `needed` tells whether it worked.
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    let needed = usize::try_from(needed).map_err(io::Error::other)?;
    if needed < size_of::<TOKEN_USER>() {
        return Err(io::Error::other("GetTokenInformation(TokenUser) reported no size"));
    }
    // `u64` storage keeps the TOKEN_USER at the start (it holds a pointer) aligned.
    let mut buffer = vec![0u64; needed.div_ceil(size_of::<u64>())];
    let byte_len = buffer.len() * size_of::<u64>();
    let len = u32::try_from(byte_len).map_err(io::Error::other)?;
    let mut written = 0u32;
    // SAFETY: `buffer` is writable for `len` bytes, aligned for TOKEN_USER, and outlives the call.
    unsafe { GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), len, &mut written) }
        .map_err(os_error)?;
    // SAFETY: on success the buffer starts with a TOKEN_USER (aligned, see above).
    let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    // SAFETY: `sid` points at the valid SID that GetTokenInformation stored in `buffer`.
    let sid_len = usize::try_from(unsafe { GetLengthSid(sid) }).map_err(io::Error::other)?;
    let start = buffer.as_ptr() as usize;
    let sid_at = sid.0 as usize;
    if sid_len == 0 || sid_at < start || sid_at.saturating_add(sid_len) > start + byte_len {
        return Err(io::Error::other("the token's SID lies outside the buffer"));
    }
    // SAFETY: the SID's `sid_len` bytes lie inside `buffer` (checked above), which is alive and
    // not written to while the slice exists.
    let bytes = unsafe { std::slice::from_raw_parts(sid.0.cast::<u8>(), sid_len) }.to_vec();
    Ok(bytes)
}

/// The SID of the account this process runs as.
pub(crate) fn current_user_sid() -> io::Result<Vec<u8>> {
    user_sid(process_token()?.0)
}

pub fn check_account(username: &str, domain: Option<&str>, password: &str) -> io::Result<AccountCheck> {
    match logon_sid(username, domain, password)? {
        Ok(sid) if sid == current_user_sid()? => Ok(AccountCheck::CurrentUser),
        Ok(_) => Ok(AccountCheck::OtherAccount),
        Err(code) => Ok(AccountCheck::Refused { code }),
    }
}

/// As [`check_account`], against the account whose SID is `expected`.
pub fn check_account_against(username: &str, domain: Option<&str>, password: &str, expected: &[u8]) -> io::Result<AccountCheck> {
    match logon_sid(username, domain, password)? {
        Ok(sid) if sid == expected => Ok(AccountCheck::CurrentUser),
        Ok(_) => Ok(AccountCheck::OtherAccount),
        Err(code) => Ok(AccountCheck::Refused { code }),
    }
}

/// A network logon: the SID of the account, or the OS's error code when it refused the logon.
fn logon_sid(username: &str, domain: Option<&str>, password: &str) -> io::Result<Result<Vec<u8>, u32>> {
    let user = wide(username)?;
    let domain = domain.map(wide).transpose()?;
    let password = Zeroizing::new(wide(password)?);
    let mut handle = HANDLE::default();
    // SAFETY: the strings are NUL-terminated UTF-16 and live until the call returns; a null domain
    // is allowed (the user name is then a UPN or a plain account name); `handle` is a valid place
    // for the token handle, which is owned by `Token` below when the call succeeds.
    let result = unsafe {
        LogonUserW(
            PCWSTR(user.as_ptr()),
            domain.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            PCWSTR(password.as_ptr()),
            LOGON32_LOGON_NETWORK,
            LOGON32_PROVIDER_DEFAULT,
            &mut handle,
        )
    };
    drop(password);
    if let Err(error) = result {
        return Ok(Err(u32::from_ne_bytes(error.code().0.to_ne_bytes())));
    }
    let token = Token(handle);
    Ok(Ok(user_sid(token.0)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_sid_of_the_current_user() {
        let sid = current_user_sid().expect("the process token has a user");
        // Revision 1, then the sub-authority count, the 6-byte authority and 4 bytes per
        // sub-authority (MS-DTYP 2.4.2.2).
        assert_eq!(sid[0], 1, "SID revision");
        assert_eq!(sid.len(), 8 + 4 * usize::from(sid[1]));
        assert_eq!(current_user_sid().expect("again"), sid, "the same account twice");
    }

    #[test]
    fn an_unknown_account_is_refused() {
        // An account that does not exist, so no real account's lockout counter moves.
        let user = format!("rmstsc-no-such-user-{}", std::process::id());
        let check = check_account(&user, None, "not-a-password").expect("LogonUserW answers");
        assert!(matches!(check, AccountCheck::Refused { .. }), "got {check:?}");
        let me = current_user_sid().expect("this account");
        let check = check_account_against(&user, None, "not-a-password", &me).expect("LogonUserW answers");
        assert!(matches!(check, AccountCheck::Refused { .. }), "against a named account too: {check:?}");
    }

    #[test]
    fn an_embedded_nul_is_an_error_not_a_logon() {
        let error = check_account("a\0b", None, "x").expect_err("NUL in the user name");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
