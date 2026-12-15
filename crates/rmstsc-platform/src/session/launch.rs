//! Starting a program in a given session, for the service that starts its agents (plan 6): as
//! SYSTEM (the screen agent) or as the user logged on in that session (the user agent). Windows:
//! `CreateProcessAsUserW` with the service's own token duplicated and moved to the session, or
//! with the session's user token (`WTSQueryUserToken`); both need the privileges only SYSTEM has.
//! No password is involved anywhere. Every other OS: `Unsupported` errors.
//!
//! The program inherits nothing from the caller: no handles, and an environment built for the
//! token it runs with, not a copy of the caller's.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// Whose account the program runs as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunAs {
    /// `LocalSystem`, in the given session: the caller's token, duplicated, with the session set.
    System,
    /// The user logged on in the given session, with that user's token as Windows made it at
    /// logon (for an administrator, the filtered one UAC gives the desktop).
    SessionUser,
}

/// What to start, where and as whom.
#[derive(Clone, Debug)]
#[cfg_attr(not(windows), allow(dead_code))] // only the Windows implementation reads the fields
pub struct Launch {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<OsString>,
    pub(crate) session: u32,
    pub(crate) run_as: RunAs,
    pub(crate) desktop: String,
    pub(crate) current_dir: Option<PathBuf>,
}

impl Launch {
    /// `program` (a full path) in session `session` as `run_as`, on the user's desktop
    /// (`winsta0\default`), without arguments, in the system's default working directory.
    pub fn new(program: impl Into<PathBuf>, session: u32, run_as: RunAs) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            session,
            run_as,
            desktop: r"winsta0\default".to_owned(),
            current_dir: None,
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I: IntoIterator<Item = A>, A: Into<OsString>>(mut self, args: I) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// The window station and desktop, `winsta0\default` or `winsta0\winlogon` (the secure
    /// desktop, for SYSTEM only).
    pub fn desktop(mut self, desktop: impl Into<String>) -> Self {
        self.desktop = desktop.into();
        self
    }

    pub fn current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.current_dir = Some(dir.into());
        self
    }

    /// Starts the program. Windows: needs `SeTcbPrivilege` and `SeAssignPrimaryTokenPrivilege`,
    /// which SYSTEM has and other accounts do not (`PermissionDenied` there).
    pub fn start(&self) -> io::Result<Launched> {
        #[cfg(windows)]
        {
            Ok(Launched { inner: crate::windows::launch::start(self)? })
        }
        #[cfg(not(windows))]
        {
            Err(super::unsupported())
        }
    }
}

/// A started program. Says when it has ended; ends it (exit code 1) when dropped while it runs.
pub struct Launched {
    #[cfg(windows)]
    pub(crate) inner: crate::windows::launch::Process,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl Launched {
    /// The program's process id.
    pub fn id(&self) -> u32 {
        #[cfg(windows)]
        {
            self.inner.id()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// The exit code once the program has ended; `None` while it runs.
    pub fn try_wait(&self) -> io::Result<Option<u32>> {
        self.wait_timeout(Duration::ZERO)
    }

    /// Waits at most `timeout` for the program to end; its exit code, or `None` if it still runs.
    pub fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<u32>> {
        #[cfg(windows)]
        {
            self.inner.wait_timeout(timeout)
        }
        #[cfg(not(windows))]
        {
            let _ = timeout;
            match self._never {}
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn other_systems_cannot_start_a_program_in_a_session() {
        for run_as in [RunAs::System, RunAs::SessionUser] {
            let error = Launch::new("/bin/true", 1, run_as).start().err().map(|e| e.kind());
            assert_eq!(error, Some(io::ErrorKind::Unsupported));
        }
    }
}
