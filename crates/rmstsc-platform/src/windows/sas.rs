//! The secure attention sequence on Windows, for `crate::session::sas`: the documented `SendSAS`
//! from `sas.dll` (through the `windows` crate's binding), and the policy value that decides
//! whether a service may call it, read and written with the registry functions.

use std::io;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::Security::Authentication::Identity::SendSAS;
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, REG_DWORD, RRF_RT_REG_DWORD, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW};
use windows::core::PCWSTR;

use crate::session::sas::{POLICY_KEY, POLICY_VALUE};
use crate::windows::session::{io_error, wide};

fn check(status: WIN32_ERROR) -> io::Result<()> {
    status.ok().map_err(|e| io_error(&e))
}

pub fn read_policy() -> io::Result<Option<u32>> {
    let key = wide(POLICY_KEY.as_ref())?;
    let value = wide(POLICY_VALUE.as_ref())?;
    let mut data = 0u32;
    let mut size = u32::try_from(size_of::<u32>()).unwrap_or(4);
    // SAFETY: the key and value names are NUL-terminated UTF-16 that outlive the call; `data` is
    // writable for `size` bytes (a DWORD, the only type asked for); `size` is a valid place.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut data).cast()),
            Some(&mut size),
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(status)?;
    Ok(Some(data))
}

pub fn write_policy(value: Option<u32>) -> io::Result<()> {
    let key = wide(POLICY_KEY.as_ref())?;
    let name = wide(POLICY_VALUE.as_ref())?;
    match value {
        Some(value) => {
            let bytes = value.to_le_bytes();
            // SAFETY: the key and value names are NUL-terminated UTF-16 that outlive the call;
            // the data is the 4 bytes of a DWORD, read only. The key exists on every Windows.
            check(unsafe {
                RegSetKeyValueW(
                    HKEY_LOCAL_MACHINE,
                    PCWSTR(key.as_ptr()),
                    PCWSTR(name.as_ptr()),
                    REG_DWORD.0,
                    Some(bytes.as_ptr().cast()),
                    u32::try_from(bytes.len()).unwrap_or(4),
                )
            })
        }
        None => {
            // SAFETY: the key and value names are NUL-terminated UTF-16 that outlive the call.
            let status = unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr())) };
            if status == ERROR_FILE_NOT_FOUND { Ok(()) } else { check(status) }
        }
    }
}

pub fn send_sas() {
    // SAFETY: no pointers. `FALSE`: the caller is a service, not the current user. Windows does
    // nothing (and says nothing) when the caller may not simulate the sequence.
    unsafe { SendSAS(false) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read only: the policy's value on this machine (absent on most). Writing it is never tested
    /// here: it is the machine owner's setting.
    #[test]
    fn the_software_sas_policy_can_be_read() {
        let value = read_policy().expect("reading the policy (absent is not an error)");
        println!("SoftwareSASGeneration on this machine: {value:?}");
    }
}
