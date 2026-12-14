//! The secure attention sequence (Ctrl+Alt+Del) for the server's service (plan 6 task 7).
//! Windows: the documented `SendSAS` from `sas.dll`, which a service may call only while the
//! machine's policy "software secure attention sequence" allows services
//! (`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System`, value
//! `SoftwareSASGeneration`: 0 none, 1 services, 2 ease of access programs, 3 both). The
//! undocumented `wmsgapi.dll` call is not used. Every other OS: `Unsupported` errors.
//!
//! From session 0 without impersonation, `SendSAS` acts on the session attached to the console
//! only. Microsoft's page says a service that impersonates another process's token reaches that
//! token's session; serving other sessions that way is a later task.

use std::io;

/// The policy's key, under `HKEY_LOCAL_MACHINE`.
pub const POLICY_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
/// The policy's value (a DWORD).
pub const POLICY_VALUE: &str = "SoftwareSASGeneration";
/// The value that allows services only.
pub const SERVICES: u32 = 1;
/// The value that allows services and ease of access programs.
pub const SERVICES_AND_EASE_OF_ACCESS: u32 = 3;

/// Whether the policy's value (`None`: absent, which Windows reads as "none") lets a service
/// simulate the sequence.
pub fn allows_services(value: Option<u32>) -> bool {
    matches!(value, Some(SERVICES | SERVICES_AND_EASE_OF_ACCESS))
}

/// The value that lets services simulate the sequence and keeps what `previous` allowed: 3 where
/// ease of access programs were allowed (2 or 3), else 1.
pub fn allowing_services(previous: Option<u32>) -> u32 {
    match previous {
        Some(2 | SERVICES_AND_EASE_OF_ACCESS) => SERVICES_AND_EASE_OF_ACCESS,
        _ => SERVICES,
    }
}

/// The policy's value now; `None` when it is absent.
pub fn read_policy() -> io::Result<Option<u32>> {
    #[cfg(windows)]
    {
        crate::windows::sas::read_policy()
    }
    #[cfg(not(windows))]
    {
        Err(super::unsupported())
    }
}

/// Sets the policy's value, or removes it (`None`). Needs an elevated administrator.
pub fn write_policy(value: Option<u32>) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::sas::write_policy(value)
    }
    #[cfg(not(windows))]
    {
        let _ = value;
        Err(super::unsupported())
    }
}

/// Simulates the secure attention sequence in the session attached to the console (Windows
/// shows its security screen there). Only a service may, and only while [`allows_services`] holds
/// for the policy; otherwise Windows ignores the call without an error, so callers check the
/// policy first.
pub fn send_sas() -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::sas::send_sas();
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err(super::unsupported())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_values_one_and_three_allow_services() {
        assert!(!allows_services(None));
        assert!(!allows_services(Some(0)));
        assert!(allows_services(Some(1)));
        assert!(!allows_services(Some(2)));
        assert!(allows_services(Some(3)));
        assert!(!allows_services(Some(4)));
        assert_eq!(allowing_services(None), 1);
        assert_eq!(allowing_services(Some(0)), 1);
        assert_eq!(allowing_services(Some(2)), 3, "ease of access programs keep their right");
        assert_eq!(allowing_services(Some(3)), 3);
    }

    #[cfg(not(windows))]
    #[test]
    fn other_systems_have_no_attention_sequence() {
        assert_eq!(read_policy().err().map(|e| e.kind()), Some(io::ErrorKind::Unsupported));
        assert_eq!(write_policy(None).err().map(|e| e.kind()), Some(io::ErrorKind::Unsupported));
        assert_eq!(send_sas().err().map(|e| e.kind()), Some(io::ErrorKind::Unsupported));
    }
}
