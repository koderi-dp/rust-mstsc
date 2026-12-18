//! Silence on a connection: the rule of plan 7's pause (client) and stall (server).

use std::time::{Duration, Instant};

/// A change of a connection's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SilenceChange {
    Silent,
    Heard,
}

/// Whether a connection has gone silent, from its count of received packets read now and then:
/// silent after a set time without a new packet, heard again at the next one. Pure: the caller
/// passes the time. The client's pause and the server's stall (plan 7) are this rule.
#[derive(Debug)]
pub struct Silence {
    after: Duration,
    seen: Option<u64>,
    last_packet: Option<Instant>,
    silent: bool,
}

impl Silence {
    pub fn new(after: Duration) -> Self {
        Self { after, seen: None, last_packet: None, silent: false }
    }

    pub fn silent(&self) -> bool {
        self.silent
    }

    /// The count of datagrams received is `received` at `now`; the change it makes, if any. The
    /// first reading only sets the starting point.
    pub fn observe(&mut self, now: Instant, received: u64) -> Option<SilenceChange> {
        if self.seen != Some(received) {
            self.seen = Some(received);
            self.last_packet = Some(now);
            return std::mem::take(&mut self.silent).then_some(SilenceChange::Heard);
        }
        let silent = self.last_packet.is_some_and(|at| now.saturating_duration_since(at) >= self.after);
        (silent && !self.silent).then(|| {
            self.silent = true;
            SilenceChange::Silent
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn three_seconds_without_a_packet_are_silence_and_the_next_packet_ends_it() {
        let start = Instant::now();
        let mut rule = Silence::new(Duration::from_secs(3));
        assert_eq!(rule.observe(start, 10), None, "the starting point");
        assert_eq!(rule.observe(start + ms(2500), 10), None);
        assert_eq!(rule.observe(start + ms(3000), 10), Some(SilenceChange::Silent));
        assert!(rule.silent());
        assert_eq!(rule.observe(start + ms(3500), 10), None, "said once");
        assert_eq!(rule.observe(start + ms(40_000), 10), None);
        assert_eq!(rule.observe(start + ms(40_500), 11), Some(SilenceChange::Heard));
        assert!(!rule.silent());
        assert_eq!(rule.observe(start + ms(41_000), 12), None);
    }

    #[test]
    fn one_missed_keep_alive_shows_nothing() {
        // Keep-alives a second apart, one of them lost: two seconds without a packet.
        let start = Instant::now();
        let mut rule = Silence::new(Duration::from_secs(3));
        let mut count = 0;
        for half in 0..40u64 {
            if half % 2 == 0 && half != 10 {
                count += 1;
            }
            assert_eq!(rule.observe(start + ms(500 * half), count), None, "at {} ms", 500 * half);
        }
    }

    #[test]
    fn before_any_reading_nothing_is_silent() {
        let mut rule = Silence::new(Duration::from_secs(3));
        assert!(!rule.silent());
        assert_eq!(rule.observe(Instant::now(), 0), None);
    }
}
