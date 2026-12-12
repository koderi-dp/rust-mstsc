//! TCP options that `socket2` does not cover on Windows.

use std::io;
use std::os::windows::io::AsRawSocket;
use std::time::Duration;

use socket2::SockRef;
use windows::Win32::Networking::WinSock::{
    IPPROTO_TCP, SIO_TCP_INFO, SOCKET, SOCKET_ERROR, TCP_INFO_v0, TCP_MAXRT, WSAIoctl, getsockopt, setsockopt,
};

use crate::link::LinkStats;
use windows::core::PSTR;

/// `TCP_KEEPIDLE` from `ws2ipdef.h`: seconds of idle time before the first keepalive probe.
const TCP_KEEPIDLE: i32 = 3;

/// `TCP_MAXRT`: how long, in whole seconds, TCP keeps retransmitting unacknowledged data before
/// it drops the connection. Rounded up, and at least one second (zero means the system default).
pub fn set_max_retransmit_time(socket: &SockRef<'_>, limit: Duration) -> io::Result<()> {
    let seconds = u32::try_from(limit.as_millis().div_ceil(1000)).unwrap_or(u32::MAX).max(1);
    set_u32(socket, TCP_MAXRT, seconds)
}

/// `None` while the system default applies.
pub fn max_retransmit_time(socket: &SockRef<'_>) -> io::Result<Option<Duration>> {
    let seconds = get_u32(socket, TCP_MAXRT)?;
    Ok((seconds != 0).then(|| Duration::from_secs(u64::from(seconds))))
}

pub fn keepalive_idle(socket: &SockRef<'_>) -> io::Result<Duration> {
    Ok(Duration::from_secs(u64::from(get_u32(socket, TCP_KEEPIDLE)?)))
}

fn handle(socket: &SockRef<'_>) -> SOCKET {
    // A socket handle fits in `usize` on every Windows target.
    SOCKET(socket.as_raw_socket() as usize)
}

fn set_u32(socket: &SockRef<'_>, option: i32, value: u32) -> io::Result<()> {
    let bytes = value.to_ne_bytes();
    // SAFETY: `socket` borrows an open socket for the whole call, and the option value is a
    // four-byte buffer that outlives the call; the options used here take a DWORD.
    let result = unsafe { setsockopt(handle(socket), IPPROTO_TCP.0, option, Some(&bytes)) };
    if result == SOCKET_ERROR { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn get_u32(socket: &SockRef<'_>, option: i32) -> io::Result<u32> {
    let mut bytes = [0u8; 4];
    let mut length = 4i32;
    // SAFETY: `socket` borrows an open socket for the whole call; `bytes` is a writable buffer
    // of `length` bytes and both outlive the call. The options used here return a DWORD.
    let result =
        unsafe { getsockopt(handle(socket), IPPROTO_TCP.0, option, PSTR(bytes.as_mut_ptr()), &raw mut length) };
    if result == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    Ok(u32::from_ne_bytes(bytes))
}

/// The connection's statistics from `SIO_TCP_INFO` (Windows 10 version 1703 and later).
pub fn stats(socket: &SockRef<'_>) -> io::Result<LinkStats> {
    // The request names the version of the structure wanted.
    let version = 0u32;
    let mut info = TCP_INFO_v0::default();
    let mut returned = 0u32;
    // SAFETY: `socket` borrows an open socket for the whole call. The input is a readable DWORD
    // and the output a writable `TCP_INFO_v0`, each passed with its exact size, and both outlive
    // the call. No overlapped structure or completion routine is used, so the call is synchronous.
    let result = unsafe {
        WSAIoctl(
            handle(socket),
            SIO_TCP_INFO,
            Some((&raw const version).cast()),
            size_of::<u32>() as u32,
            Some((&raw mut info).cast()),
            size_of::<TCP_INFO_v0>() as u32,
            &raw mut returned,
            None,
            None,
        )
    };
    if result == SOCKET_ERROR {
        return Err(io::Error::last_os_error());
    }
    Ok(LinkStats {
        round_trip: Duration::from_micros(u64::from(info.RttUs)),
        min_round_trip: min_round_trip(info.MinRttUs),
        bytes_in: info.BytesIn,
        bytes_out: info.BytesOut,
    })
}

/// `MinRttUs`, the lowest round trip of the connection; Windows reports `u32::MAX` (or zero) until
/// it has a sample.
fn min_round_trip(micros: u32) -> Option<Duration> {
    (micros != 0 && micros != u32::MAX).then(|| Duration::from_micros(u64::from(micros)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lowest_round_trip_without_a_sample_is_none() {
        assert_eq!(min_round_trip(u32::MAX), None);
        assert_eq!(min_round_trip(0), None);
        assert_eq!(min_round_trip(3_150), Some(Duration::from_micros(3_150)));
    }
}
