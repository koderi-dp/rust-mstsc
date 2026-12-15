//! `LogonUserW` and the security identifier of a token, for `crate::logon`.

use std::io;

use windows::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_SUCH_DOMAIN, ERROR_NONE_MAPPED, HANDLE};
use windows::Win32::Security::{
    GetLengthSid, GetTokenInformation, LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW, LookupAccountNameW, LookupAccountSidW,
    PSID, SID_NAME_USE, SidTypeUser, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{PCWSTR, PWSTR};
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

/// An account lookup's error, without the name looked up: `NotFound` for an account or domain the
/// OS does not know.
fn lookup_error(error: &windows::core::Error) -> io::Error {
    if [ERROR_NONE_MAPPED, ERROR_NO_SUCH_DOMAIN].iter().any(|code| error.code() == code.to_hresult()) {
        io::Error::new(io::ErrorKind::NotFound, "the account is not known on this machine or its domain")
    } else {
        os_error(error.clone())
    }
}

pub fn resolve_account(username: &str, domain: Option<&str>) -> io::Result<crate::logon::ResolvedAccount> {
    if username.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no user name"));
    }
    let account = match domain {
        Some(domain) if !domain.is_empty() && domain != "." => wide(&format!("{domain}\\{username}"))?,
        _ => wide(username)?,
    };
    let (mut sid_len, mut domain_len, mut kind) = (0u32, 0u32, SID_NAME_USE(0));
    // SAFETY: a size query: no buffers; the name is NUL-terminated UTF-16 that outlives the call;
    // the counts and `kind` are valid places for the answers. It fails with
    // ERROR_INSUFFICIENT_BUFFER by design when the account exists.
    let sized = unsafe { LookupAccountNameW(PCWSTR::null(), PCWSTR(account.as_ptr()), None, &mut sid_len, None, &mut domain_len, &mut kind) };
    match sized {
        Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
        Err(e) => return Err(lookup_error(&e)),
        Ok(()) => return Err(io::Error::other("LookupAccountNameW reported no size")),
    }
    let mut sid = vec![0u8; usize::try_from(sid_len).map_err(io::Error::other)?];
    let mut referenced = vec![0u16; usize::try_from(domain_len).map_err(io::Error::other)?.max(1)];
    domain_len = u32::try_from(referenced.len()).map_err(io::Error::other)?;
    // SAFETY: `sid` holds `sid_len` bytes and `referenced` `domain_len` UTF-16 units, both
    // writable and alive for the call; the name is NUL-terminated UTF-16; `kind` is a valid place.
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(account.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_len,
            Some(PWSTR(referenced.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
    }
    .map_err(|e| lookup_error(&e))?;
    if kind != SidTypeUser {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the name is not a user account's"));
    }
    let count = usize::from(*sid.get(1).ok_or_else(|| io::Error::other("an empty SID"))?);
    sid.truncate(8 + 4 * count);
    let sid = crate::session::Sid::from_bytes(sid)?;
    let (name, domain) = account_of(&sid)?;
    Ok(crate::logon::ResolvedAccount { name, domain, sid })
}

/// The name and domain of the account `sid` names.
fn account_of(sid: &crate::session::Sid) -> io::Result<(String, String)> {
    let mut bytes = sid.as_bytes().to_vec();
    let psid = PSID(bytes.as_mut_ptr().cast());
    let (mut name_len, mut domain_len, mut kind) = (0u32, 0u32, SID_NAME_USE(0));
    // SAFETY: a size query: no buffers; `psid` points at a well-formed SID (a `Sid` is checked
    // when made) in `bytes`, which outlives the call; the counts and `kind` are valid places.
    let sized = unsafe { LookupAccountSidW(PCWSTR::null(), psid, None, &mut name_len, None, &mut domain_len, &mut kind) };
    match sized {
        Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
        Err(e) => return Err(lookup_error(&e)),
        Ok(()) => return Err(io::Error::other("LookupAccountSidW reported no size")),
    }
    let mut name = vec![0u16; usize::try_from(name_len).map_err(io::Error::other)?.max(1)];
    let mut domain = vec![0u16; usize::try_from(domain_len).map_err(io::Error::other)?.max(1)];
    name_len = u32::try_from(name.len()).map_err(io::Error::other)?;
    domain_len = u32::try_from(domain.len()).map_err(io::Error::other)?;
    // SAFETY: `name` and `domain` hold `name_len` and `domain_len` UTF-16 units, writable and
    // alive for the call; `psid` as above.
    unsafe { LookupAccountSidW(PCWSTR::null(), psid, Some(PWSTR(name.as_mut_ptr())), &mut name_len, Some(PWSTR(domain.as_mut_ptr())), &mut domain_len, &mut kind) }
        .map_err(|e| lookup_error(&e))?;
    let text = |units: &[u16], len: u32| String::from_utf16_lossy(&units[..usize::try_from(len).unwrap_or(0).min(units.len())]);
    Ok((text(&name, name_len), text(&domain, domain_len)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This process's own account, by the name the environment gives, with and without its
    /// domain: the OS's spelling, the domain (the machine's name for a local account) and the SID
    /// this process runs as.
    #[test]
    fn an_account_name_resolves_to_its_domain_and_sid() {
        let me = crate::session::Sid::current_user().expect("this account");
        let user = std::env::var("USERNAME").expect("USERNAME");
        if me == crate::session::Sid::local_system() {
            println!("SKIPPED: SYSTEM's environment names the machine's account, not a user");
            return;
        }
        let plain = resolve_account(&user, None).expect("this account is known");
        assert_eq!(plain.sid, me);
        assert!(plain.name.eq_ignore_ascii_case(&user), "the same account");
        assert!(!plain.domain.is_empty(), "the domain is filled in");
        if let Ok(domain) = std::env::var("USERDOMAIN") {
            assert!(plain.domain.eq_ignore_ascii_case(&domain), "the environment's domain");
        }
        for (name, domain) in [(user.clone(), Some(plain.domain.clone())), (user.clone(), Some(".".to_owned())), (user.clone(), Some(String::new())), (format!("{}\\{user}", plain.domain), None)] {
            let again = resolve_account(&name, domain.as_deref()).expect("another spelling");
            assert_eq!(again, plain, "spelled {name:?} with domain {domain:?}");
        }
        assert!(!format!("{plain:?}").contains(&user), "the name stays out of debug output");
    }

    #[test]
    fn an_unknown_account_or_a_group_does_not_resolve() {
        let user = format!("rmstsc-no-such-user-{}", std::process::id());
        let error = resolve_account(&user, None).expect_err("unknown");
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(!error.to_string().contains(&user), "the name is not repeated: {error}");
        // S-1-5-32-544 by its name in the BUILTIN domain; the name is the same in every language
        // only through the SID, so it is looked up from there.
        let group = crate::session::Sid::from_bytes(vec![1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 0x02, 0, 0]).expect("a SID");
        let (name, domain) = account_of(&group).expect("the administrators group has a name");
        let error = resolve_account(&name, Some(&domain)).expect_err("a group is not a user");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        assert_eq!(resolve_account("a\0b", None).err().map(|e| e.kind()), Some(io::ErrorKind::InvalidInput));
    }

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
