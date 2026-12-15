//! The desktop that takes the input, for the screen agent (plan 6, task 7): while the lock
//! screen, a UAC prompt or Ctrl+Alt+Del's screen is in front, capture and input injection must
//! run on the secure desktop. Windows: `OpenInputDesktop` and `SetThreadDesktop`; only SYSTEM may
//! open the secure desktop. Every other OS: `Unsupported` errors.

use std::io;

/// Which desktop takes the input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputDesktop {
    /// The user's desktop (`Default`).
    User,
    /// The secure desktop (`Winlogon`): the logon and lock screens, UAC prompts, Ctrl+Alt+Del.
    Secure,
    /// Another desktop, by name (a screen saver's, `Screen-saver`, or a program's own).
    Other(String),
}

impl InputDesktop {
    /// From the desktop's name; names are compared without regard to case, as Windows does.
    pub fn from_name(name: &str) -> Self {
        if name.eq_ignore_ascii_case("Default") {
            Self::User
        } else if name.eq_ignore_ascii_case("Winlogon") {
            Self::Secure
        } else {
            Self::Other(name.to_owned())
        }
    }
}

/// Attaches the calling thread to the desktop that takes the input now, and says which it is.
/// The thread keeps it until it attaches again or ends. Windows refuses for a thread that owns a
/// window or a hook (so the screen agent's capture and input threads own none), and for a desktop
/// the caller may not open (the secure desktop for any account but SYSTEM): `PermissionDenied`.
pub fn attach_to_input_desktop() -> io::Result<InputDesktop> {
    #[cfg(windows)]
    {
        crate::windows::session::attach_to_input_desktop()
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
    fn desktops_are_told_apart_by_name() {
        assert_eq!(InputDesktop::from_name("Default"), InputDesktop::User);
        assert_eq!(InputDesktop::from_name("winlogon"), InputDesktop::Secure);
        assert_eq!(InputDesktop::from_name("Screen-saver"), InputDesktop::Other("Screen-saver".into()));
    }

    #[cfg(not(windows))]
    #[test]
    fn other_systems_cannot_attach_to_the_input_desktop() {
        assert_eq!(attach_to_input_desktop().err().map(|e| e.kind()), Some(io::ErrorKind::Unsupported));
    }
}
