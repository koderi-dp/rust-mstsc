//! Connection statistics from the kernel's `TCP_INFO`.

use std::io;
use std::os::fd::AsRawFd;
use std::time::Duration;

use socket2::SockRef;

use crate::link::LinkStats;

// Offsets in the kernel's `struct tcp_info` (include/uapi/linux/tcp.h). The structure only ever
// grows at its end, so these never move. It starts with eight bytes of small fields, followed by
// 24 `u32`s (the sixteenth is `tcpi_rtt`) and then `u64`s.
const RTT_MICROS: usize = 8 + 15 * 4;
const BYTES_ACKED: usize = 120;
const BYTES_RECEIVED: usize = 128;
/// Up to and including `tcpi_bytes_received`, which Linux 4.1 added.
const NEEDED: usize = BYTES_RECEIVED + 8;
/// `tcpi_min_rtt` (Linux 4.6), after `tcpi_segs_out`, `tcpi_segs_in` and `tcpi_notsent_bytes`.
const MIN_RTT_MICROS: usize = NEEDED + 3 * 4;
/// What is asked for: up to and including `tcpi_min_rtt`.
const WANTED: usize = MIN_RTT_MICROS + 4;

/// `None` on a kernel too old to report the byte counters.
pub fn stats(socket: &SockRef<'_>) -> io::Result<Option<LinkStats>> {
    let mut info = [0u8; WANTED];
    let mut length = WANTED as libc::socklen_t;
    // SAFETY: the descriptor is open for the whole call (`socket` borrows it); `info` is a
    // writable buffer of `length` bytes and both outlive the call. The kernel writes at most
    // `length` bytes and stores the number written in `length`.
    let result = unsafe {
        libc::getsockopt(socket.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_INFO, info.as_mut_ptr().cast(), &raw mut length)
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if (length as usize) < NEEDED {
        return Ok(None);
    }
    // An older kernel leaves it out; zero (and `u32::MAX`, its start value) means no sample yet.
    let min_rtt = if (length as usize) < WANTED { 0 } else { read_u32(&info, MIN_RTT_MICROS) };
    Ok(Some(LinkStats {
        round_trip: Duration::from_micros(u64::from(read_u32(&info, RTT_MICROS))),
        min_round_trip: (min_rtt != 0 && min_rtt != u32::MAX).then(|| Duration::from_micros(u64::from(min_rtt))),
        // Bytes the peer has acknowledged: what has really been sent. The kernel counts the
        // connection's SYN in it (one sequence number), so take that one off.
        bytes_out: read_u64(&info, BYTES_ACKED).saturating_sub(1),
        bytes_in: read_u64(&info, BYTES_RECEIVED),
    }))
}

fn read_u32(info: &[u8; WANTED], at: usize) -> u32 {
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&info[at..at + 4]);
    u32::from_ne_bytes(bytes)
}

fn read_u64(info: &[u8; WANTED], at: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&info[at..at + 8]);
    u64::from_ne_bytes(bytes)
}
