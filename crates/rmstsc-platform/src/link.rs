//! Socket settings that make the OS notice a dead link in seconds instead of minutes.

use std::io;
use std::time::Duration;

use socket2::SockRef;

/// When to give up on a link that has gone silent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Liveness {
    /// A connection with nothing to send is probed after this long.
    pub idle: Duration,
    /// Time between probes that got no answer.
    pub probe_interval: Duration,
    /// Unanswered probes before the connection is dropped.
    pub probes: u32,
    /// Sent data that stays unacknowledged this long drops the connection.
    pub unacked_limit: Duration,
}

impl Liveness {
    /// How long a dead link with nothing in flight goes unnoticed.
    pub fn dead_idle_link_noticed_after(&self) -> Duration {
        self.idle + self.probe_interval * self.probes
    }
}

/// Turns on TCP keepalive with the given timing and, where the OS has such an option, bounds how
/// long sent data may stay unacknowledged. Keepalive is set first, so it is in place even when
/// the bound fails.
pub fn apply_liveness(socket: &SockRef<'_>, liveness: &Liveness) -> io::Result<()> {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(liveness.idle)
        .with_interval(liveness.probe_interval)
        .with_retries(liveness.probes);
    socket.set_tcp_keepalive(&keepalive)?;
    set_unacked_limit(socket, liveness.unacked_limit)
}

#[cfg(windows)]
fn set_unacked_limit(socket: &SockRef<'_>, limit: Duration) -> io::Result<()> {
    crate::windows::link::set_max_retransmit_time(socket, limit)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn set_unacked_limit(socket: &SockRef<'_>, limit: Duration) -> io::Result<()> {
    socket.set_tcp_user_timeout(Some(limit))
}

/// No such option here: only keepalive protects the connection.
#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
fn set_unacked_limit(_socket: &SockRef<'_>, _limit: Duration) -> io::Result<()> {
    Ok(())
}

/// The bound on unacknowledged data set on this socket; `None` when none is set or the OS has no
/// such option.
pub fn unacked_limit(socket: &SockRef<'_>) -> io::Result<Option<Duration>> {
    #[cfg(windows)]
    {
        crate::windows::link::max_retransmit_time(socket)
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        socket.tcp_user_timeout()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    {
        let _ = socket;
        Ok(None)
    }
}

/// The idle time after which this socket sends its first keepalive probe.
pub fn keepalive_idle(socket: &SockRef<'_>) -> io::Result<Duration> {
    #[cfg(windows)]
    {
        crate::windows::link::keepalive_idle(socket)
    }
    #[cfg(not(windows))]
    {
        socket.tcp_keepalive_time()
    }
}

/// What the OS knows about a TCP connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkStats {
    /// The smoothed round-trip time TCP measures from its own acknowledgements. On a link with
    /// little traffic the receiver's delayed acknowledgements inflate it (tens of milliseconds on
    /// a LAN whose real round trip is a few).
    pub round_trip: Duration,
    /// The lowest round trip TCP measured on this connection; `None` where the OS does not say or
    /// has no sample yet.
    pub min_round_trip: Option<Duration>,
    /// Bytes received on this connection since it was opened.
    pub bytes_in: u64,
    /// Bytes sent on this connection since it was opened.
    pub bytes_out: u64,
}

/// The connection's statistics from the OS; `None` where the OS has none to give.
pub fn link_stats(socket: &SockRef<'_>) -> io::Result<Option<LinkStats>> {
    #[cfg(windows)]
    {
        crate::windows::link::stats(socket).map(Some)
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux::link::stats(socket)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = socket;
        Ok(None)
    }
}
