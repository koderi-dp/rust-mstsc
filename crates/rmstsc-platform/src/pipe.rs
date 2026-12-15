//! Local pipes between the server's service and its agents (plan 6): a server end with an
//! explicit list of the accounts that may connect, clients on other machines refused, and each
//! end able to name the process at the other end. Both ends are blocking byte streams
//! (`Read + Write`); a reader and a writer may run on two threads at once through
//! [`PipeServerEnd::try_clone`] and [`PipeClientEnd::try_clone`]. Windows: named pipes
//! (`\\.\pipe\<name>`) with overlapped I/O. Every other OS: `Unsupported` errors.
//!
//! Access: the account that creates the pipe gets full access (it must, to create further
//! instances); each listed account may read and write but not create instances of the name, so
//! a listed client cannot pose as the server of the next connection. The first instance of a
//! name is always created with "first instance" set, so a pipe that someone else made first
//! under that name is refused, never joined.

use std::io;
use std::time::Duration;

use crate::session::Sid;

/// How many clients may be connected under the name at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instances {
    /// One (an agent link). While it is connected, a second client finds the pipe busy.
    Single,
    /// As many as connect (a control pipe); a new instance waits as soon as one is taken.
    Many,
}

/// What an entry of the pipe's access list allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeAccess {
    /// Everything, including creating instances (the account that created the pipe).
    Full,
    /// Connecting, reading and writing.
    ReadWrite,
    /// A mask this module does not write (OS-specific bits).
    Other(u32),
}

/// One entry of a pipe's access list, as read back from the OS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessEntry {
    pub sid: Sid,
    pub access: PipeAccess,
}

/// The server's side of a pipe name: hands out one connected [`PipeServerEnd`] per client.
pub struct PipeListener {
    #[cfg(windows)]
    inner: crate::windows::pipe::Listener,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl PipeListener {
    /// Creates the pipe `name` (Windows: `\\.\pipe\<name>`; no backslash in `name`), open to the
    /// creating account and to `clients`. Fails with `AlreadyExists` if the name is already in
    /// use, by this process or another.
    pub fn create(name: &str, clients: &[Sid], instances: Instances) -> io::Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self { inner: crate::windows::pipe::Listener::create(name, clients, instances)? })
        }
        #[cfg(not(windows))]
        {
            let _ = (name, clients, instances);
            Err(unsupported())
        }
    }

    /// Waits for the next client, without a time limit.
    pub fn accept(&mut self) -> io::Result<PipeServerEnd> {
        self.accept_within(None)
    }

    /// Waits at most `timeout` for the next client; `TimedOut` if none came.
    pub fn accept_timeout(&mut self, timeout: Duration) -> io::Result<PipeServerEnd> {
        self.accept_within(Some(timeout))
    }

    fn accept_within(&mut self, timeout: Option<Duration>) -> io::Result<PipeServerEnd> {
        #[cfg(windows)]
        {
            Ok(PipeServerEnd { inner: self.inner.accept(timeout)? })
        }
        #[cfg(not(windows))]
        {
            let _ = timeout;
            match self._never {}
        }
    }

    /// The access list of the instance waiting for a client, as the OS holds it. `NotConnected`
    /// when none waits (a single-instance pipe whose client is connected).
    pub fn access_list(&self) -> io::Result<Vec<AccessEntry>> {
        #[cfg(windows)]
        {
            self.inner.access_list()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// The owner of the instance waiting for a client, as the OS holds it: the creating token's
    /// default owner (for SYSTEM, the administrators group; for an ordinary user, the user).
    /// IronRDP's protocol provider talks to a control pipe only if it is owned by SYSTEM or the
    /// administrators group. `NotConnected` when no instance waits.
    pub fn owner(&self) -> io::Result<Sid> {
        #[cfg(windows)]
        {
            self.inner.owner()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }
}

/// The server's end of one connection.
pub struct PipeServerEnd {
    #[cfg(windows)]
    inner: crate::windows::pipe::ServerEnd,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl PipeServerEnd {
    /// The process id of the client, as the OS recorded it when the client connected.
    pub fn client_process_id(&self) -> io::Result<u32> {
        #[cfg(windows)]
        {
            self.inner.client_process_id()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// The session of the client's process.
    pub fn client_session_id(&self) -> io::Result<u32> {
        #[cfg(windows)]
        {
            self.inner.client_session_id()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// Another handle on the same connection, for a second thread (one reads, one writes).
    pub fn try_clone(&self) -> io::Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self { inner: self.inner.try_clone()? })
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }
}

/// A client's end of a connection.
pub struct PipeClientEnd {
    #[cfg(windows)]
    inner: crate::windows::pipe::ClientEnd,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl PipeClientEnd {
    /// Connects to the pipe `name` on this machine, waiting at most `timeout` for it to exist
    /// and to have a free instance. `PermissionDenied` when the pipe's access list does not
    /// admit this process's account; `TimedOut` when no instance came free in time.
    pub fn connect(name: &str, timeout: Duration) -> io::Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self { inner: crate::windows::pipe::ClientEnd::connect(name, timeout)? })
        }
        #[cfg(not(windows))]
        {
            let _ = (name, timeout);
            Err(unsupported())
        }
    }

    /// The process id of the pipe's server.
    pub fn server_process_id(&self) -> io::Result<u32> {
        #[cfg(windows)]
        {
            self.inner.server_process_id()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// Another handle on the same connection, for a second thread (one reads, one writes).
    pub fn try_clone(&self) -> io::Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self { inner: self.inner.try_clone()? })
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }
}

macro_rules! byte_stream {
    ($end:ty) => {
        /// Blocking reads; `Ok(0)` once the other end has closed.
        impl io::Read for $end {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                #[cfg(windows)]
                {
                    self.inner.read(buf)
                }
                #[cfg(not(windows))]
                {
                    let _ = buf;
                    match self._never {}
                }
            }
        }

        /// Blocking writes; `BrokenPipe` once the other end has closed.
        impl io::Write for $end {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                #[cfg(windows)]
                {
                    self.inner.write(buf)
                }
                #[cfg(not(windows))]
                {
                    let _ = buf;
                    match self._never {}
                }
            }

            /// Nothing to do: a write returns once the OS holds the bytes.
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
    };
}

byte_stream!(PipeServerEnd);
byte_stream!(PipeClientEnd);

#[cfg(not(windows))]
fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "named pipes are supported on Windows only")
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn other_systems_have_no_pipes() {
        let unsupported = Some(io::ErrorKind::Unsupported);
        for instances in [Instances::Single, Instances::Many] {
            let error = PipeListener::create("rmstsc-test", &[Sid::local_system()], instances).err().map(|e| e.kind());
            assert_eq!(error, unsupported);
        }
        let error = PipeClientEnd::connect("rmstsc-test", Duration::from_millis(10)).err().map(|e| e.kind());
        assert_eq!(error, unsupported);
    }
}
