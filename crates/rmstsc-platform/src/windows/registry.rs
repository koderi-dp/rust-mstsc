//! Registry keys for `crate::install`: read with all their values and subkeys, created with a list
//! of writes made in order, removed with everything in them. The registry functions
//! (`RegOpenKeyExW`, `RegEnumValueW`, `RegEnumKeyExW`, `RegCreateKeyExW`, `RegSetValueExW`,
//! `RegDeleteTreeW`). The process is 64-bit (x64 or ARM64), so it sees the 64-bit registry.

use std::io;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ALL_ACCESS, KEY_READ, REG_CREATE_KEY_DISPOSITION, REG_OPENED_EXISTING_KEY,
    REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegEnumKeyExW, RegEnumValueW,
    RegOpenKeyExW, RegQueryInfoKeyW, RegSetValueExW,
};
use windows::core::{PCWSTR, PWSTR};

use crate::install::{RegistryKey, RegistryValue, RegistryWrite};
use crate::windows::session::{io_error, wide};

/// The hive a path is under. Install uses the machine's; tests use the current user's, which
/// they may change without rights.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Root {
    LocalMachine,
    #[cfg_attr(not(test), allow(dead_code))]
    CurrentUser,
}

impl Root {
    fn hkey(self) -> HKEY {
        match self {
            Self::LocalMachine => HKEY_LOCAL_MACHINE,
            Self::CurrentUser => HKEY_CURRENT_USER,
        }
    }
}

/// An open key, closed on drop.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle came from RegOpenKeyExW or RegCreateKeyExW, is owned by this value
        // alone and is closed only here.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn check(status: WIN32_ERROR) -> io::Result<()> {
    status.ok().map_err(|e| io_error(&e))
}

/// The subkey `path` of `parent`, or `None` when there is none.
fn open(parent: HKEY, path: &str, access: REG_SAM_FLAGS) -> io::Result<Option<Key>> {
    let path = wide(path.as_ref())?;
    let mut key = HKEY::default();
    // SAFETY: `parent` is a predefined or open key; the path is NUL-terminated UTF-16 that outlives
    // the call; `key` is a valid place for the handle, owned right after.
    let status = unsafe { RegOpenKeyExW(parent, PCWSTR(path.as_ptr()), None, access, &mut key) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(status)?;
    Ok(Some(Key(key)))
}

pub(crate) fn read_key(root: Root, path: &str) -> io::Result<Option<RegistryKey>> {
    match open(root.hkey(), path, KEY_READ)? {
        Some(key) => read_open(&key).map(Some),
        None => Ok(None),
    }
}

fn utf16(units: &[u16]) -> io::Result<String> {
    String::from_utf16(units).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a registry name that is not valid UTF-16"))
}

/// Grows a buffer size after `ERROR_MORE_DATA` (the key changed while it was read).
fn grow(size: u32) -> u32 {
    size.saturating_mul(2).saturating_add(256)
}

fn read_open(key: &Key) -> io::Result<RegistryKey> {
    let mut max_subkey = 0u32;
    let mut max_name = 0u32;
    let mut max_data = 0u32;
    // SAFETY: the key is open with KEY_READ (KEY_QUERY_VALUE among it); the three places are
    // valid; every other result is not asked for.
    check(unsafe {
        RegQueryInfoKeyW(key.0, None, None, None, None, Some(&mut max_subkey), None, None, Some(&mut max_name), Some(&mut max_data), None, None)
    })?;
    let mut result = RegistryKey::default();

    let mut index = 0u32;
    loop {
        // In characters, with room for the NUL.
        let mut name = vec![0u16; usize::try_from(max_name).unwrap_or(0) + 1];
        let mut data = vec![0u8; usize::try_from(max_data).unwrap_or(0).max(1)];
        let mut name_len = u32::try_from(name.len()).unwrap_or(u32::MAX);
        let mut data_len = u32::try_from(data.len()).unwrap_or(u32::MAX);
        let mut kind = 0u32;
        // SAFETY: the key is open with KEY_READ; `name` is writable for `name_len` characters and
        // `data` for `data_len` bytes; the other places are valid.
        let status = unsafe {
            RegEnumValueW(
                key.0,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status == ERROR_MORE_DATA {
            max_name = grow(max_name);
            max_data = grow(max_data.max(data_len));
            continue;
        }
        check(status)?;
        name.truncate(usize::try_from(name_len).unwrap_or(0));
        data.truncate(usize::try_from(data_len).unwrap_or(0));
        result.values.insert(utf16(&name)?, RegistryValue::from_raw(kind, data));
        index += 1;
    }

    let mut index = 0u32;
    loop {
        let mut name = vec![0u16; usize::try_from(max_subkey).unwrap_or(0) + 1];
        let mut name_len = u32::try_from(name.len()).unwrap_or(u32::MAX);
        // SAFETY: the key is open with KEY_READ (KEY_ENUMERATE_SUB_KEYS among it); `name` is
        // writable for `name_len` characters; class and time are not asked for.
        let status = unsafe { RegEnumKeyExW(key.0, index, Some(PWSTR(name.as_mut_ptr())), &mut name_len, None, None, None, None) };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status == ERROR_MORE_DATA {
            max_subkey = grow(max_subkey);
            continue;
        }
        check(status)?;
        name.truncate(usize::try_from(name_len).unwrap_or(0));
        let name = utf16(&name)?;
        // A subkey removed meanwhile is simply not there.
        if let Some(child) = open(key.0, &name, KEY_READ)? {
            result.subkeys.insert(name, read_open(&child)?);
        }
        index += 1;
    }
    Ok(result)
}

/// Creates (or opens) the subkey `path` of `parent`; whether it existed.
fn create(parent: HKEY, path: &str) -> io::Result<(Key, bool)> {
    let path = wide(path.as_ref())?;
    let mut key = HKEY::default();
    let mut disposition = REG_CREATE_KEY_DISPOSITION::default();
    // SAFETY: `parent` is a predefined or open key; the path is NUL-terminated UTF-16 that outlives
    // the call; no class, default security; `key` and `disposition` are valid places, the handle
    // owned right after.
    check(unsafe {
        RegCreateKeyExW(
            parent,
            PCWSTR(path.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_ALL_ACCESS,
            None,
            &mut key,
            Some(&mut disposition),
        )
    })?;
    Ok((Key(key), disposition == REG_OPENED_EXISTING_KEY))
}

fn set_value(key: &Key, name: &str, value: &RegistryValue) -> io::Result<()> {
    let name = wide(name.as_ref())?;
    let (kind, data) = value.to_raw();
    // SAFETY: the key is open with KEY_ALL_ACCESS (KEY_SET_VALUE among it); the name is
    // NUL-terminated UTF-16 and `data` the value's bytes, both outliving the call.
    check(unsafe { RegSetValueExW(key.0, PCWSTR(name.as_ptr()), None, REG_VALUE_TYPE(kind), Some(&data)) })
}

pub(crate) fn create_key(root: Root, path: &str, writes: &[RegistryWrite]) -> io::Result<()> {
    let (key, existed) = create(root.hkey(), path)?;
    if existed {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("the registry key {path} exists already")));
    }
    let result = writes.iter().try_for_each(|write| match write {
        RegistryWrite::Key { subkey } if subkey.is_empty() => Ok(()),
        RegistryWrite::Key { subkey } => create(key.0, subkey).map(drop),
        RegistryWrite::Value { subkey, name, value } if subkey.is_empty() => set_value(&key, name, value),
        RegistryWrite::Value { subkey, name, value } => set_value(&create(key.0, subkey)?.0, name, value),
    });
    if let Err(error) = result {
        drop(key);
        // Made just now: not left half written.
        let _ = delete_key(root, path);
        return Err(error);
    }
    Ok(())
}

pub(crate) fn delete_key(root: Root, path: &str) -> io::Result<bool> {
    if open(root.hkey(), path, KEY_READ)?.is_none() {
        return Ok(false);
    }
    let path = wide(path.as_ref())?;
    // SAFETY: a predefined key; the path is NUL-terminated UTF-16 that outlives the call.
    let status = unsafe { RegDeleteTreeW(root.hkey(), PCWSTR(path.as_ptr())) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    check(status)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::REG_SZ;

    fn value(subkey: &str, name: &str, value: RegistryValue) -> RegistryWrite {
        RegistryWrite::Value { subkey: subkey.into(), name: name.into(), value }
    }

    /// A key of the test's own under the current user's hive: created, read back, refused a second
    /// time, removed.
    #[test]
    fn a_key_is_created_in_order_read_back_and_removed() {
        let path = format!(r"Software\rmstsc-platform-test-registry-{}", std::process::id());
        let _ = delete_key(Root::CurrentUser, &path);
        let binary = RegistryValue::Other { kind: 3, data: vec![1, 2, 3] };
        // A string with a NUL inside (terminated, so Windows reads it back as stored). An
        // unterminated one is not used: reading it, Windows sometimes adds the missing NUL.
        let odd_string = RegistryValue::Other { kind: REG_SZ, data: vec![b'a', 0, 0, 0, b'b', 0, 0, 0] };
        let writes = [
            value("", "fEnableWinStation", RegistryValue::Dword(0)),
            value("", "", RegistryValue::String("default".into())),
            value("", "Security", binary.clone()),
            value("", "Odd", odd_string.clone()),
            RegistryWrite::Key { subkey: "Empty".into() },
            value(r"Inner\Deeper", "Name", RegistryValue::String("x".into())),
            value("", "fEnableWinStation", RegistryValue::Dword(1)),
        ];
        create_key(Root::CurrentUser, &path, &writes).expect("created");
        let outcome = std::panic::catch_unwind(|| {
            let key = read_key(Root::CurrentUser, &path).expect("read").expect("there");
            assert_eq!(key.value("fenablewinstation"), Some(&RegistryValue::Dword(1)), "the last write wins");
            assert_eq!(key.value(""), Some(&RegistryValue::String("default".into())));
            assert_eq!(key.value("Security"), Some(&binary));
            assert_eq!(key.value("Odd"), Some(&odd_string), "kept byte for byte");
            assert_eq!(key.values.len(), 4);
            assert_eq!(key.subkey("Empty"), Some(&RegistryKey::default()));
            let deeper = key.subkey("Inner").and_then(|k| k.subkey("Deeper")).expect("the nested subkey");
            assert_eq!(deeper.value("Name"), Some(&RegistryValue::String("x".into())));
            let again = create_key(Root::CurrentUser, &path, &[value("", "Other", RegistryValue::Dword(7))]);
            assert_eq!(again.err().map(|e| e.kind()), Some(io::ErrorKind::AlreadyExists));
            assert_eq!(read_key(Root::CurrentUser, &path).expect("read").expect("there"), key, "nothing written into an existing key");
        });
        let deleted = delete_key(Root::CurrentUser, &path);
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
        assert!(deleted.expect("removed"));
        assert!(!delete_key(Root::CurrentUser, &path).expect("asked"), "gone");
        assert_eq!(read_key(Root::CurrentUser, &path).expect("read"), None);
    }

    #[test]
    fn a_write_that_fails_leaves_no_key_behind() {
        let path = format!(r"Software\rmstsc-platform-test-registry-fail-{}", std::process::id());
        let _ = delete_key(Root::CurrentUser, &path);
        // Value names are limited to 16,383 characters.
        let too_long = "n".repeat(20_000);
        let writes = [value("", "First", RegistryValue::Dword(1)), value("", &too_long, RegistryValue::Dword(2))];
        assert!(create_key(Root::CurrentUser, &path, &writes).is_err());
        assert_eq!(read_key(Root::CurrentUser, &path).expect("read"), None, "removed again");
    }

    /// Read only: Windows' listeners on this machine.
    #[test]
    fn the_machine_registry_can_be_read() {
        let key = read_key(Root::LocalMachine, r"SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations").expect("read");
        if let Some(key) = key {
            println!("listeners: {:?}", key.subkeys.keys().collect::<Vec<_>>());
        }
        assert_eq!(read_key(Root::LocalMachine, r"SOFTWARE\rmstsc-no-such-key").expect("read"), None);
    }
}
