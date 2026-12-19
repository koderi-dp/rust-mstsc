//! What a QUIC connection may do before its logon (plan 7, recommendation 9): how long each step
//! may take, and how many connections that have not logged on may exist at once, in all and per
//! address; and after its logon, when a silent client counts as stalled and when it is gone
//! (recommendation 8). Pure: no I/O, no clock.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The limits on connections that have not logged on yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuicLimits {
    /// The QUIC handshake must complete within this long of the server taking it on.
    pub handshake: Duration,
    /// The session stream must be opened within this long of the handshake.
    pub session_stream: Duration,
    /// The logon must be accepted within this long of the connection being handed to IronRDP.
    /// The default is what a TCP connection gets: IronRDP's bound on negotiation and
    /// authentication (60 s) plus its bound on the rest of the connection sequence (30 s); both
    /// are private constants of `ironrdp-server`, so the sum is written out here.
    pub logon: Duration,
    /// Connections that have not logged on, in all (from the handshake on).
    pub pending: usize,
    /// Of those, from one address (IPv6: one /64 network, as the logon throttle counts).
    pub pending_per_address: usize,
    /// A logged-on client from which no packet arrived for this long is stalled: encoding stops
    /// and every key and button it held is let go; the session is kept.
    pub stall: Duration,
    /// How often a logged-on connection's receive counters are read.
    pub stall_poll: Duration,
    /// A connection from which nothing arrived for this long is gone (decision 3: the 15 s in
    /// which a dead TCP client is noticed plus the 60 s of grace a Windows session is kept for it).
    pub idle: Duration,
}

impl Default for QuicLimits {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(5),
            session_stream: Duration::from_secs(5),
            logon: Duration::from_secs(60 + 30),
            pending: 16,
            pending_per_address: 2,
            stall: Duration::from_secs(3),
            stall_poll: Duration::from_millis(500),
            idle: super::IDLE_TIMEOUT,
        }
    }
}

/// How many connections have not logged on, in all and per address.
#[derive(Debug, Default)]
pub(crate) struct Pending {
    total: usize,
    per_address: HashMap<IpAddr, usize>,
}

impl Pending {
    /// Counts one more from `ip` if the limits allow it; whether they did.
    pub fn take(&mut self, ip: IpAddr, limits: &QuicLimits) -> bool {
        let key = crate::throttle::key(ip);
        let from_here = self.per_address.get(&key).copied().unwrap_or(0);
        if self.total >= limits.pending || from_here >= limits.pending_per_address {
            return false;
        }
        self.total += 1;
        self.per_address.insert(key, from_here + 1);
        true
    }

    /// One from `ip` logged on or went.
    pub fn release(&mut self, ip: IpAddr) {
        let key = crate::throttle::key(ip);
        if let Some(count) = self.per_address.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                self.per_address.remove(&key);
            }
            self.total = self.total.saturating_sub(1);
        }
    }

    #[cfg(test)]
    pub fn total(&self) -> usize {
        self.total
    }
}

/// One counted connection: released when dropped (its logon accepted, or the connection gone).
pub(crate) struct PendingSlot {
    pending: Arc<Mutex<Pending>>,
    ip: IpAddr,
}

impl PendingSlot {
    /// A slot for `ip`, or `None` when the limits are reached.
    pub fn take(pending: &Arc<Mutex<Pending>>, ip: IpAddr, limits: &QuicLimits) -> Option<Self> {
        let Ok(mut counts) = pending.lock() else { return None };
        counts.take(ip, limits).then(|| Self { pending: pending.clone(), ip })
    }
}

impl Drop for PendingSlot {
    fn drop(&mut self) {
        if let Ok(mut counts) = self.pending.lock() {
            counts.release(self.ip);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn the_limits_are_the_plans() {
        let limits = QuicLimits::default();
        assert_eq!(limits.handshake, Duration::from_secs(5));
        assert_eq!(limits.session_stream, Duration::from_secs(5));
        assert_eq!(limits.logon, Duration::from_secs(90), "what a TCP connection gets: 60 s to authenticate, 30 s for the rest");
        assert_eq!((limits.pending, limits.pending_per_address), (16, 2));
    }

    #[test]
    fn a_silent_client_stalls_after_three_seconds_and_is_gone_after_seventy_five() {
        let limits = QuicLimits::default();
        assert_eq!(limits.stall, Duration::from_secs(3), "three keep-alives missed");
        assert_eq!(limits.stall_poll, Duration::from_millis(500), "twice a second");
        assert_eq!(limits.idle, Duration::from_secs(75), "decision 3");
    }

    #[test]
    fn sixteen_at_once_in_all_and_two_per_address() {
        let limits = QuicLimits::default();
        let mut pending = Pending::default();
        assert!(pending.take(ip("10.0.0.1"), &limits));
        assert!(pending.take(ip("10.0.0.1"), &limits));
        assert!(!pending.take(ip("10.0.0.1"), &limits), "a third from one address");
        // IPv6 addresses count by their /64, as the logon throttle does.
        assert!(pending.take(ip("fd00::1"), &limits));
        assert!(pending.take(ip("fd00::2"), &limits));
        assert!(!pending.take(ip("fd00::3"), &limits), "a third from one /64");
        for i in 2..=13 {
            assert!(pending.take(ip(&format!("10.0.0.{i}")), &limits), "number {}", pending.total() + 1);
        }
        assert_eq!(pending.total(), 16);
        assert!(!pending.take(ip("10.0.0.99"), &limits), "the seventeenth");
        // One goes: room for one more.
        pending.release(ip("10.0.0.1"));
        assert!(pending.take(ip("10.0.0.99"), &limits));
        assert!(!pending.take(ip("10.0.0.98"), &limits));
        // Releasing an address that holds nothing changes nothing.
        pending.release(ip("192.0.2.1"));
        assert_eq!(pending.total(), 16);
    }

    #[test]
    fn a_slot_counts_until_it_is_dropped() {
        let limits = QuicLimits { pending: 1, ..QuicLimits::default() };
        let pending = Arc::new(Mutex::new(Pending::default()));
        let slot = PendingSlot::take(&pending, ip("10.0.0.1"), &limits).unwrap();
        assert!(PendingSlot::take(&pending, ip("10.0.0.2"), &limits).is_none());
        drop(slot);
        assert_eq!(pending.lock().unwrap().total(), 0);
        assert!(PendingSlot::take(&pending, ip("10.0.0.2"), &limits).is_some());
    }
}
