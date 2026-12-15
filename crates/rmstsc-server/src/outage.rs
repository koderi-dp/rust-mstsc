//! A state that is expected for a few seconds and then ends by itself (the screen or the sound not
//! capturable yet right after a logon), as the log shows it: once when it starts, once when it
//! ends (with how long it lasted), and again every [`REPEAT`] while it lasts, so that a failure
//! that persists stays visible without a line every second. Pure: the caller passes the time.

use std::time::{Duration, Instant};

/// How often a state that lasts is logged again.
pub const REPEAT: Duration = Duration::from_secs(30);

/// What to log for a failed attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    /// The state starts.
    Started,
    /// It still lasts, this long so far.
    Still(Duration),
}

/// Whether the state lasts, since when, and when it was last logged.
#[derive(Debug, Default)]
pub struct Outage {
    /// When it started and when it was last logged.
    since: Option<(Instant, Instant)>,
}

impl Outage {
    /// An attempt failed at `now`: what to log, if anything.
    pub fn failed(&mut self, now: Instant) -> Option<Report> {
        match &mut self.since {
            None => {
                self.since = Some((now, now));
                Some(Report::Started)
            }
            Some((started, logged)) if now.saturating_duration_since(*logged) >= REPEAT => {
                *logged = now;
                Some(Report::Still(now.saturating_duration_since(*started)))
            }
            Some(_) => None,
        }
    }

    /// An attempt worked at `now`: how long the state lasted, if it did.
    pub fn ended(&mut self, now: Instant) -> Option<Duration> {
        self.since.take().map(|(started, _)| now.saturating_duration_since(started))
    }
}

/// A duration as seconds with one decimal, for the log.
pub fn seconds(duration: Duration) -> String {
    format!("{:.1}", duration.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_is_logged_when_it_starts_every_thirty_seconds_and_when_it_ends() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut outage = Outage::default();
        assert_eq!(outage.ended(at(0)), None, "nothing to end before it started");
        assert_eq!(outage.failed(at(0)), Some(Report::Started));
        for s in 1..30 {
            assert_eq!(outage.failed(at(s)), None, "not logged again at {s} s");
        }
        assert_eq!(outage.failed(at(30)), Some(Report::Still(Duration::from_secs(30))));
        assert_eq!(outage.failed(at(45)), None);
        assert_eq!(outage.failed(at(61)), Some(Report::Still(Duration::from_secs(61))));
        assert_eq!(outage.ended(at(62)), Some(Duration::from_secs(62)));
        assert_eq!(outage.ended(at(63)), None, "ended once");
        // The next failure starts a new state.
        assert_eq!(outage.failed(at(64)), Some(Report::Started));
        assert_eq!(outage.ended(at(66)), Some(Duration::from_secs(2)));
    }

    #[test]
    fn seconds_have_one_decimal() {
        assert_eq!(seconds(Duration::from_millis(2_512)), "2.5");
        assert_eq!(seconds(Duration::ZERO), "0.0");
    }
}
