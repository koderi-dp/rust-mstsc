//! Pause and resume instead of reconnect (plan 7, recommendation 8): the rules, pure, and their
//! times.
//!
//! A QUIC connection from which no packet arrived for [`PauseTiming::after`] (three keep-alives
//! missed, so one lost packet on Wi-Fi shows nothing) is **paused**: the session is kept, nothing
//! logs on, nothing is counted against the reconnect limits. The next packet resumes it. The
//! connection's own idle time (75 s) still ends it, as a lost transport.
//!
//! While paused, a fresh handshake to the server is tried now and then ([`ProbePacing`]), paced by
//! the backoff rule of `rmstsc-resilience`: it finds a server that was restarted, which would
//! otherwise leave the client waiting the whole idle time. A handshake carries no credential.
//! And every [`PauseTiming::rebind_every`] the endpoint gets a new socket, so the returning link is
//! a new path for the server (see there why).

use std::time::Duration;

use rmstsc_resilience::Backoff;
pub(crate) use rmstsc_resilience::{Silence, SilenceChange};

/// The times of the pause rule. The defaults are the plan's; tests shorten them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PauseTiming {
    /// How often the connection's receive counters are read.
    pub poll: Duration,
    /// Paused after this long without a packet.
    pub after: Duration,
    /// A probe's handshake that has not completed after this long is given up.
    pub probe_handshake: Duration,
    /// After a probe's handshake completed, how long the paused connection may stay silent before
    /// it is closed and the probe's connection used instead.
    pub probe_confirm: Duration,
    /// The pace of the probes.
    pub probe_backoff: Backoff,
    /// While paused, the endpoint gets a new socket this often. The server sees the connection
    /// on a new path, for which `quinn` starts counting bytes in flight afresh: after a long
    /// silence the old path's unacknowledged bytes fill the server's congestion window, and its
    /// answers (acknowledgements included) would otherwise wait for its next loss probe, whose
    /// interval doubles with every one sent (15 s and more after a silence of 10 s).
    pub rebind_every: Duration,
}

impl Default for PauseTiming {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(500),
            after: Duration::from_secs(3),
            probe_handshake: Duration::from_secs(3),
            probe_confirm: Duration::from_secs(2),
            probe_backoff: Backoff { base: Duration::from_millis(500), cap: Duration::from_secs(5) },
            rebind_every: Duration::from_secs(1),
        }
    }
}

/// When the next probe of a pause may start: the first at once, then by the backoff rule.
#[derive(Debug)]
pub(crate) struct ProbePacing {
    backoff: Backoff,
    tried: u32,
}

impl ProbePacing {
    pub(crate) fn new(backoff: Backoff) -> Self {
        Self { backoff, tried: 0 }
    }

    /// How long to wait before the next probe; counts it.
    pub(crate) fn next_wait(&mut self, jitter: f64) -> Duration {
        self.tried = self.tried.saturating_add(1);
        self.backoff.delay(self.tried, jitter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn the_first_probe_starts_at_once_and_the_next_by_the_backoff() {
        let backoff = PauseTiming::default().probe_backoff;
        let mut pacing = ProbePacing::new(backoff);
        assert_eq!(pacing.next_wait(1.0), Duration::ZERO);
        assert_eq!(pacing.next_wait(1.0), backoff.delay(2, 1.0));
        assert_eq!(pacing.next_wait(1.0), backoff.delay(3, 1.0));
        for _ in 0..40 {
            assert!(pacing.next_wait(1.0) <= backoff.cap);
        }
    }

    #[test]
    fn the_default_times_are_the_plans() {
        let timing = PauseTiming::default();
        assert_eq!(timing.poll, ms(500), "twice a second");
        assert_eq!(timing.after, Duration::from_secs(3), "three keep-alives missed");
        assert_eq!(timing.probe_confirm, Duration::from_secs(2));
    }
}
