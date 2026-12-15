//! Sessions of the OS for the server's service (plan 6): which session is on the console, who is
//! logged on in a session and whether it is locked, the changes of sessions, whether this process
//! is a service in session 0, and locking a session. Starting a program in a session is in
//! [`launch`], the desktop that takes the input in [`desktop`], Ctrl+Alt+Del in [`sas`]. Windows: Remote Desktop Services
//! (`WTS*`). Every other OS: `Unsupported` errors.
//!
//! A session is named by its number, as Windows numbers them: 0 is the services' session, which
//! has no user and no visible desktop.

pub mod desktop;
pub mod launch;
pub mod sas;

use std::fmt;
use std::io;
use std::time::Duration;

/// A security identifier (an account or a group), as the bytes of its binary form (MS-DTYP
/// 2.4.2.2). Two SIDs name the same account exactly when their bytes are equal.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Sid(Vec<u8>);

impl Sid {
    /// The `LocalSystem` account (`S-1-5-18`), which services and the screen agent run as.
    pub fn local_system() -> Self {
        Self(vec![1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0])
    }

    /// The `NetworkService` account (`S-1-5-20`), which Windows' Remote Desktop service
    /// (`TermService`) runs as, and with it the protocol provider it loads (plan 6).
    pub fn network_service() -> Self {
        Self(vec![1, 1, 0, 0, 0, 0, 0, 5, 20, 0, 0, 0])
    }

    /// A SID from its binary form. Fails unless the bytes are one well-formed SID: revision 1, at
    /// most 15 sub-authorities, and exactly as long as they say.
    pub fn from_bytes(bytes: Vec<u8>) -> io::Result<Self> {
        let well_formed = bytes.len() >= 8
            && bytes[0] == 1
            && bytes[1] <= 15
            && bytes.len() == 8 + 4 * usize::from(bytes[1]);
        if well_formed {
            Ok(Self(bytes))
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidData, "not a well-formed security identifier"))
        }
    }

    /// The account this process runs as. Windows only; elsewhere an `Unsupported` error.
    pub fn current_user() -> io::Result<Self> {
        #[cfg(windows)]
        {
            Self::from_bytes(crate::windows::logon::current_user_sid()?)
        }
        #[cfg(not(windows))]
        {
            Err(unsupported())
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// The string form, `S-1-5-21-...`.
impl fmt::Display for Sid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        let authority = b[2..8].iter().fold(0u64, |a, byte| (a << 8) | u64::from(*byte));
        write!(f, "S-{}-{authority}", b[0])?;
        for sub in b[8..].as_chunks::<4>().0 {
            write!(f, "-{}", u32::from_le_bytes(*sub))?;
        }
        Ok(())
    }
}

impl fmt::Debug for Sid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The connection state of a session (Windows: `WTS_CONNECTSTATE_CLASS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    /// A user is logged on and the session is connected to the console or to a client.
    Active,
    /// Connected to a client, nobody logged on yet.
    Connected,
    /// Being connected.
    ConnectQuery,
    /// Shadowing another session.
    Shadow,
    /// A user is logged on, but no console or client shows the session.
    Disconnected,
    /// Waiting for a client to connect.
    Idle,
    /// A listener, not a session.
    Listen,
    /// Being reset.
    Reset,
    /// Down because of an error.
    Down,
    /// Being initialised.
    Init,
}

impl SessionState {
    /// From the OS value, in the order Windows numbers them (0 active ... 9 initialising).
    pub fn from_raw(value: i32) -> Option<Self> {
        Some(match value {
            0 => Self::Active,
            1 => Self::Connected,
            2 => Self::ConnectQuery,
            3 => Self::Shadow,
            4 => Self::Disconnected,
            5 => Self::Idle,
            6 => Self::Listen,
            7 => Self::Reset,
            8 => Self::Down,
            9 => Self::Init,
            _ => return None,
        })
    }
}

/// The user logged on in a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionUser {
    /// Compare accounts by this, never by name.
    pub sid: Sid,
    /// `DOMAIN\user`, for messages only.
    pub name: String,
}

/// What the OS says about one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: u32,
    pub state: SessionState,
    /// `None` while nobody is logged on.
    pub user: Option<SessionUser>,
    /// Whether the session's workstation is locked; `None` when the OS does not say.
    pub locked: Option<bool>,
}

/// The session this process runs in.
pub fn current_session_id() -> io::Result<u32> {
    #[cfg(windows)]
    {
        crate::windows::session::current_session_id()
    }
    #[cfg(not(windows))]
    {
        Err(unsupported())
    }
}

/// The session attached to the machine's own display, keyboard and mouse; `None` while none is
/// (for example during a switch between sessions).
pub fn console_session_id() -> io::Result<Option<u32>> {
    #[cfg(windows)]
    {
        Ok(crate::windows::session::console_session_id())
    }
    #[cfg(not(windows))]
    {
        Err(unsupported())
    }
}

/// The state, user and lock state of session `id`. Windows: the user's SID comes from the
/// session's token where the caller may read it (SYSTEM), otherwise from the account's name.
pub fn session_info(id: u32) -> io::Result<SessionInfo> {
    #[cfg(windows)]
    {
        crate::windows::session::session_info(id)
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        Err(unsupported())
    }
}

/// Whether this process is a service (Windows: its token holds the `SERVICE` group, which the
/// service manager gives every service it starts) running in session 0. A program started by
/// the task scheduler as SYSTEM runs in session 0 but is not a service.
pub fn is_service_in_session_zero() -> io::Result<bool> {
    #[cfg(windows)]
    {
        crate::windows::session::is_service_in_session_zero()
    }
    #[cfg(not(windows))]
    {
        Err(unsupported())
    }
}

/// Locks the workstation of session `id`, as Win+L does. Windows allows this only from a process
/// inside that session, on its desktop (`LockWorkStation`), so `id` must be this process's own
/// session (an agent's); for another session this returns an `Unsupported` error without asking
/// the OS, and the service asks the session's agent instead.
pub fn lock_workstation(id: u32) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::session::lock_workstation(id)
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        Err(unsupported())
    }
}

/// What happened to a session (Windows: the `WTS_*` codes of `WM_WTSSESSION_CHANGE` and of a
/// service's `SERVICE_CONTROL_SESSIONCHANGE`, which are the same).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    ConsoleConnect,
    ConsoleDisconnect,
    RemoteConnect,
    RemoteDisconnect,
    Logon,
    Logoff,
    Lock,
    Unlock,
    RemoteControl,
    Create,
    Terminate,
}

/// One change of one session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionChange {
    pub event: SessionEvent,
    pub session: u32,
}

impl SessionChange {
    /// From the OS values: the event code (1 console connect ... 11 terminate) and the session.
    /// A service's control handler gets these two numbers with `SERVICE_CONTROL_SESSIONCHANGE`.
    pub fn from_raw(event: u32, session: u32) -> Option<Self> {
        let event = match event {
            1 => SessionEvent::ConsoleConnect,
            2 => SessionEvent::ConsoleDisconnect,
            3 => SessionEvent::RemoteConnect,
            4 => SessionEvent::RemoteDisconnect,
            5 => SessionEvent::Logon,
            6 => SessionEvent::Logoff,
            7 => SessionEvent::Lock,
            8 => SessionEvent::Unlock,
            9 => SessionEvent::RemoteControl,
            10 => SessionEvent::Create,
            11 => SessionEvent::Terminate,
            _ => return None,
        };
        Some(Self { event, session })
    }
}

/// The changes of every session, from the moment [`session_changes`] returned until it is dropped.
pub struct SessionChanges {
    #[cfg(windows)]
    inner: crate::windows::session::ChangeWatcher,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl SessionChanges {
    /// The next change, waiting at most `timeout`; `Ok(None)` when none came. An error means the
    /// watch ended and no further change will come.
    pub fn recv_timeout(&self, timeout: Duration) -> io::Result<Option<SessionChange>> {
        #[cfg(windows)]
        {
            self.inner.recv_timeout(timeout)
        }
        #[cfg(not(windows))]
        {
            let _ = timeout;
            match self._never {}
        }
    }
}

/// Starts watching the changes of every session (logon, logoff, console connect and disconnect,
/// lock, unlock, ...). Windows: a hidden message-only window on its own thread, registered with
/// `WTSRegisterSessionNotification` for all sessions; it works in a service too, which may
/// instead translate its own control handler's codes with [`SessionChange::from_raw`].
pub fn session_changes() -> io::Result<SessionChanges> {
    #[cfg(windows)]
    {
        Ok(SessionChanges { inner: crate::windows::session::ChangeWatcher::start()? })
    }
    #[cfg(not(windows))]
    {
        Err(unsupported())
    }
}

#[cfg(not(windows))]
pub(crate) fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "sessions are supported on Windows only")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sid_is_checked_and_written_in_its_string_form() {
        assert_eq!(Sid::local_system().to_string(), "S-1-5-18");
        assert_eq!(Sid::network_service().to_string(), "S-1-5-20");
        let bytes = vec![1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 0x02, 0, 0];
        assert_eq!(Sid::from_bytes(bytes).expect("well formed").to_string(), "S-1-5-32-544");
        assert!(Sid::from_bytes(vec![1, 1, 0, 0, 0, 0, 0, 5]).is_err(), "too short for its count");
        assert!(Sid::from_bytes(vec![2, 0, 0, 0, 0, 0, 0, 5]).is_err(), "revision 2");
        assert!(Sid::from_bytes(vec![]).is_err());
    }

    #[test]
    fn session_states_and_changes_come_from_the_os_values() {
        assert_eq!(SessionState::from_raw(0), Some(SessionState::Active));
        assert_eq!(SessionState::from_raw(4), Some(SessionState::Disconnected));
        assert_eq!(SessionState::from_raw(9), Some(SessionState::Init));
        assert_eq!(SessionState::from_raw(10), None);
        assert_eq!(SessionState::from_raw(-1), None);
        assert_eq!(SessionChange::from_raw(5, 3), Some(SessionChange { event: SessionEvent::Logon, session: 3 }));
        assert_eq!(SessionChange::from_raw(7, 1).map(|c| c.event), Some(SessionEvent::Lock));
        assert_eq!(SessionChange::from_raw(11, 2).map(|c| c.event), Some(SessionEvent::Terminate));
        assert_eq!(SessionChange::from_raw(0, 1), None);
        assert_eq!(SessionChange::from_raw(12, 1), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn other_systems_say_sessions_are_not_supported() {
        let unsupported = Some(io::ErrorKind::Unsupported);
        assert_eq!(Sid::current_user().err().map(|e| e.kind()), unsupported);
        assert_eq!(current_session_id().err().map(|e| e.kind()), unsupported);
        assert_eq!(console_session_id().err().map(|e| e.kind()), unsupported);
        assert_eq!(session_info(1).err().map(|e| e.kind()), unsupported);
        assert_eq!(is_service_in_session_zero().err().map(|e| e.kind()), unsupported);
        assert_eq!(lock_workstation(1).err().map(|e| e.kind()), unsupported);
        assert_eq!(session_changes().err().map(|e| e.kind()), unsupported);
    }
}
