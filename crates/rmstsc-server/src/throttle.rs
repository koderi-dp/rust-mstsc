//! Slowing down repeated failed logons, per source address. Pure: the caller passes the time.
//!
//! The server's hooks report a successful logon with the client's address, but not a failed one
//! (IronRDP tells whether CredSSP succeeded without saying for which connection, and several may
//! negotiate at once). So every connection is counted as a failed attempt when it is handed to the
//! server, and a successful logon from the address clears the count. A connection that ends
//! before it logs on, for whatever reason, therefore counts as a failure; the first few
//! (`free_failures`) cost nothing, which covers a client that closes its first connection to ask
//! the user about the certificate.
//!
//! A connection from an address that has to wait is not refused but held until its time comes,
//! so a real user whose attempts failed for another reason (a flaky network) is slowed down, not
//! locked out.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

/// How quickly logons from one address may be repeated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThrottlePolicy {
    /// Attempts that may fail before the first delay.
    pub free_failures: u32,
    /// The delay after the first failure past the free ones; it doubles with each further one.
    pub base_delay: Duration,
    /// The longest delay.
    pub max_delay: Duration,
    /// An address with no attempt for this long starts afresh.
    pub forget_after: Duration,
    /// The most addresses remembered. When full, the address seen longest ago is forgotten.
    pub capacity: usize,
}

impl Default for ThrottlePolicy {
    fn default() -> Self {
        Self {
            free_failures: 3,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(60),
            forget_after: Duration::from_secs(15 * 60),
            capacity: 1024,
        }
    }
}

impl ThrottlePolicy {
    /// The wait before the next attempt from an address with `failures` failed attempts.
    pub fn delay_after(&self, failures: u32) -> Duration {
        let Some(over) = failures.checked_sub(self.free_failures) else {
            return Duration::ZERO;
        };
        let factor = 1u32.checked_shl(over).unwrap_or(u32::MAX);
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }
}

/// Whether an attempt may go ahead now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Go ahead; the attempt is now counted as failed until a logon from the address succeeds.
    Go,
    /// Try again after this long.
    Wait(Duration),
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    failures: u32,
    last_attempt: Instant,
}

/// The failure counts, keyed by address. IPv6 addresses are keyed by their /64 network, since one
/// client can pick any address in it.
#[derive(Debug)]
pub struct LogonThrottle {
    policy: ThrottlePolicy,
    entries: HashMap<IpAddr, Entry>,
}

/// The key an address is counted under.
pub fn key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let mut segments = v6.segments();
            segments[4..].fill(0);
            IpAddr::V6(Ipv6Addr::from(segments))
        }
    }
}

impl LogonThrottle {
    pub fn new(policy: ThrottlePolicy) -> Self {
        Self { policy, entries: HashMap::new() }
    }

    pub fn policy(&self) -> &ThrottlePolicy {
        &self.policy
    }

    /// Asks whether an attempt from `ip` may start at `now`; if so, counts it as failed.
    pub fn begin_attempt(&mut self, ip: IpAddr, now: Instant) -> Verdict {
        let key = key(ip);
        let policy = self.policy;
        let entry = self.entries.get(&key).copied().filter(|e| now.saturating_duration_since(e.last_attempt) < policy.forget_after);
        let failures = match entry {
            Some(entry) => {
                let ready_at = entry.last_attempt + policy.delay_after(entry.failures);
                if now < ready_at {
                    return Verdict::Wait(ready_at - now);
                }
                entry.failures
            }
            None => 0,
        };
        if !self.entries.contains_key(&key) {
            self.make_room(now);
        }
        self.entries.insert(key, Entry { failures: failures.saturating_add(1), last_attempt: now });
        Verdict::Go
    }

    /// A logon from `ip` succeeded: its count starts afresh.
    pub fn succeeded(&mut self, ip: IpAddr) {
        self.entries.remove(&key(ip));
    }

    /// The failed attempts counted for `ip` (tests and logs).
    pub fn failures(&self, ip: IpAddr, now: Instant) -> u32 {
        self.entries
            .get(&key(ip))
            .filter(|e| now.saturating_duration_since(e.last_attempt) < self.policy.forget_after)
            .map_or(0, |e| e.failures)
    }

    /// How many addresses are remembered.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Frees one place for a new address: forgets the stale ones, and if still full, the one
    /// seen longest ago.
    fn make_room(&mut self, now: Instant) {
        if self.entries.len() < self.policy.capacity {
            return;
        }
        let forget_after = self.policy.forget_after;
        self.entries.retain(|_, e| now.saturating_duration_since(e.last_attempt) < forget_after);
        while self.entries.len() >= self.policy.capacity.max(1) {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.last_attempt).map(|(k, _)| *k) else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    fn policy() -> ThrottlePolicy {
        ThrottlePolicy {
            free_failures: 2,
            base_delay: S,
            max_delay: 8 * S,
            forget_after: 100 * S,
            capacity: 4,
        }
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("test address")
    }

    #[test]
    fn the_delay_starts_after_the_free_failures_doubles_and_is_capped() {
        let p = policy();
        assert_eq!(p.delay_after(0), Duration::ZERO);
        assert_eq!(p.delay_after(1), Duration::ZERO);
        assert_eq!(p.delay_after(2), S);
        assert_eq!(p.delay_after(3), 2 * S);
        assert_eq!(p.delay_after(4), 4 * S);
        assert_eq!(p.delay_after(5), 8 * S);
        assert_eq!(p.delay_after(6), 8 * S);
        assert_eq!(p.delay_after(u32::MAX), 8 * S);
    }

    #[test]
    fn repeated_attempts_from_one_address_have_to_wait_longer_and_longer() {
        let mut t = LogonThrottle::new(policy());
        let a = ip("192.168.1.10");
        let t0 = Instant::now();
        assert_eq!(t.begin_attempt(a, t0), Verdict::Go);
        assert_eq!(t.begin_attempt(a, t0), Verdict::Go);
        // Two failures: one second after the last attempt.
        assert_eq!(t.begin_attempt(a, t0), Verdict::Wait(S));
        assert_eq!(t.begin_attempt(a, t0 + S / 2), Verdict::Wait(S / 2));
        assert_eq!(t.begin_attempt(a, t0 + S), Verdict::Go);
        // Three failures: two seconds.
        assert_eq!(t.begin_attempt(a, t0 + S), Verdict::Wait(2 * S));
        assert_eq!(t.begin_attempt(a, t0 + 3 * S), Verdict::Go);
        assert_eq!(t.failures(a, t0 + 3 * S), 4);
        // A refused attempt (one that had to wait) is not counted.
        assert_eq!(t.begin_attempt(a, t0 + 4 * S), Verdict::Wait(3 * S));
        assert_eq!(t.failures(a, t0 + 4 * S), 4);
    }

    #[test]
    fn other_addresses_are_not_slowed_down() {
        let mut t = LogonThrottle::new(policy());
        let t0 = Instant::now();
        for _ in 0..2 {
            assert_eq!(t.begin_attempt(ip("10.0.0.1"), t0), Verdict::Go);
        }
        assert!(matches!(t.begin_attempt(ip("10.0.0.1"), t0), Verdict::Wait(_)));
        assert_eq!(t.begin_attempt(ip("10.0.0.2"), t0), Verdict::Go);
    }

    #[test]
    fn a_success_starts_the_count_afresh() {
        let mut t = LogonThrottle::new(policy());
        let a = ip("10.0.0.1");
        let t0 = Instant::now();
        t.begin_attempt(a, t0);
        t.begin_attempt(a, t0);
        assert!(matches!(t.begin_attempt(a, t0), Verdict::Wait(_)));
        t.succeeded(a);
        assert_eq!(t.failures(a, t0), 0);
        assert_eq!(t.begin_attempt(a, t0), Verdict::Go);
    }

    #[test]
    fn an_address_is_forgotten_after_a_quiet_while() {
        let mut t = LogonThrottle::new(policy());
        let a = ip("10.0.0.1");
        let t0 = Instant::now();
        for i in 0..5u32 {
            assert_eq!(t.begin_attempt(a, t0 + S * 10 * i), Verdict::Go);
        }
        assert!(t.failures(a, t0 + 40 * S) > 2);
        let later = t0 + 40 * S + 100 * S;
        assert_eq!(t.failures(a, later), 0);
        assert_eq!(t.begin_attempt(a, later), Verdict::Go);
        assert_eq!(t.failures(a, later), 1);
    }

    #[test]
    fn ipv6_addresses_in_one_64_share_a_count_and_mapped_ipv4_is_ipv4() {
        let mut t = LogonThrottle::new(policy());
        let t0 = Instant::now();
        assert_eq!(t.begin_attempt(ip("fd00:1:2:3::1"), t0), Verdict::Go);
        assert_eq!(t.begin_attempt(ip("fd00:1:2:3:ffff::9"), t0), Verdict::Go);
        assert!(matches!(t.begin_attempt(ip("fd00:1:2:3::77"), t0), Verdict::Wait(_)));
        assert_eq!(t.begin_attempt(ip("fd00:1:2:4::1"), t0), Verdict::Go);

        assert_eq!(t.begin_attempt(ip("::ffff:10.9.9.9"), t0), Verdict::Go);
        assert_eq!(t.failures(ip("10.9.9.9"), t0), 1);
    }

    #[test]
    fn memory_is_bounded_and_the_oldest_address_goes_first() {
        let mut t = LogonThrottle::new(policy());
        let t0 = Instant::now();
        for i in 0..4u8 {
            t.begin_attempt(IpAddr::from([10, 0, 0, i]), t0 + S * u32::from(i));
        }
        assert_eq!(t.len(), 4);
        t.begin_attempt(ip("10.0.0.200"), t0 + 10 * S);
        assert_eq!(t.len(), 4);
        assert_eq!(t.failures(ip("10.0.0.0"), t0 + 10 * S), 0, "the oldest was forgotten");
        assert_eq!(t.failures(ip("10.0.0.1"), t0 + 10 * S), 1);
        assert_eq!(t.failures(ip("10.0.0.200"), t0 + 10 * S), 1);

        // Many addresses never grow it past the capacity.
        for i in 0..=255u8 {
            t.begin_attempt(IpAddr::from([192, 168, 0, i]), t0 + 20 * S);
        }
        assert_eq!(t.len(), 4);
    }

    #[test]
    fn stale_entries_are_dropped_before_live_ones_when_full() {
        let mut t = LogonThrottle::new(policy());
        let t0 = Instant::now();
        t.begin_attempt(ip("10.0.0.1"), t0);
        t.begin_attempt(ip("10.0.0.1"), t0);
        for i in 2..5u8 {
            t.begin_attempt(IpAddr::from([10, 0, 0, i]), t0 + 150 * S);
        }
        // 10.0.0.1 is stale by now and goes; the others stay.
        t.begin_attempt(ip("10.0.0.9"), t0 + 150 * S);
        assert_eq!(t.len(), 4);
        for i in [2u8, 3, 4, 9] {
            assert_eq!(t.failures(IpAddr::from([10, 0, 0, i]), t0 + 150 * S), 1);
        }
    }
}
