//! Round-trip probes for rate control (plan 5 task 4, fixed in task 6).
//!
//! IronRDP's server measures the round trip with auto-detect (MS-RDPBCGR 2.2.14) only when it is
//! told to: each [`ServerEvent::AutoDetectRttRequest`] sends one RTT Measure Request on the
//! connection's message channel, and the client's answer becomes the round trip that `rate` reads
//! through `AutoDetectHandles`. The same event also paces IronRDP's bandwidth measurement over
//! ordinary traffic and its Network Characteristics Result to the client; a large graphics write
//! is measured on its own, without probes.
//!
//! The probes go out while a session's display updates are being read, that is from the moment a
//! client's session starts until it ends: never while no client is connected. IronRDP sends
//! nothing for a client that did not ask for the message channel or did not say it supports
//! auto-detect (`RNS_UD_CS_SUPPORT_NETCHAR_AUTODETECT`), so such a client sees no difference.
//! mstsc and our client set both.
//!
//! The probes travel on the TCP connection even while the graphics go over UDP, so the round trip
//! is the TCP connection's.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ironrdp_server::{DisplayUpdate, RdpServerDisplayUpdates, ServerEvent, ServerResult};

use crate::gfx::EventSlot;
use crate::stats::ServerStats;

/// One probe per this interval: about 50 bytes each way, four times a second. IronRDP keeps the
/// last eight answers, so its averages span two seconds.
pub const PROBE_EVERY: Duration = Duration::from_millis(250);

/// When the next probe is due. Pure: told the time.
#[derive(Clone, Copy, Debug)]
pub struct ProbeSchedule {
    every: Duration,
    next: Instant,
}

impl ProbeSchedule {
    /// The first probe is due at `start`, the next ones `every` apart.
    pub fn new(start: Instant, every: Duration) -> Self {
        Self { every, next: start }
    }

    /// When the next probe is due.
    pub fn next_due(&self) -> Instant {
        self.next
    }

    /// Whether a probe is due at `now`. If so, the next one is due `every` after `now`, not after
    /// the slot that was due: a look that comes late (a busy connection) sends one probe, never a
    /// burst to catch up.
    pub fn poll(&mut self, now: Instant) -> bool {
        if now < self.next {
            return false;
        }
        self.next = now + self.every;
        true
    }
}

/// A session's display updates, with a round-trip probe asked of the connection on schedule while
/// they are read. Dropped with the session, which ends the probes.
pub(crate) struct ProbingUpdates {
    inner: Box<dyn RdpServerDisplayUpdates + Send>,
    schedule: ProbeSchedule,
    events: EventSlot,
    stats: Arc<ServerStats>,
}

impl ProbingUpdates {
    pub fn new(inner: Box<dyn RdpServerDisplayUpdates + Send>, events: EventSlot, stats: Arc<ServerStats>) -> Self {
        Self { inner, schedule: ProbeSchedule::new(Instant::now(), PROBE_EVERY), events, stats }
    }

    fn probe(&mut self) {
        if !self.schedule.poll(Instant::now()) {
            return;
        }
        let sent = self
            .events
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|sender| sender.send(ServerEvent::AutoDetectRttRequest).is_ok()));
        if sent == Some(true) {
            ServerStats::bump(&self.stats.autodetect_probes);
        }
    }
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for ProbingUpdates {
    // Cancel safe: the inner `next_update` is, and a probe is sent without an await in between.
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        loop {
            // Looked at on every call too, so a stream of updates that are always ready does not
            // hold the probes back.
            self.probe();
            let due = tokio::time::Instant::from_std(self.schedule.next_due());
            tokio::select! {
                update = self.inner.next_update() => return update,
                () = tokio::time::sleep_until(due) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn the_first_probe_is_due_at_the_start_and_the_next_ones_an_interval_apart() {
        let start = Instant::now();
        let mut schedule = ProbeSchedule::new(start, PROBE_EVERY);
        assert!(schedule.poll(start));
        assert!(!schedule.poll(start), "one probe per slot");
        assert!(!schedule.poll(start + PROBE_EVERY - MS));
        assert!(schedule.poll(start + PROBE_EVERY));
        assert_eq!(schedule.next_due(), start + PROBE_EVERY * 2);
    }

    #[test]
    fn a_late_look_sends_one_probe_and_does_not_catch_up() {
        let start = Instant::now();
        let mut schedule = ProbeSchedule::new(start, PROBE_EVERY);
        assert!(schedule.poll(start));
        // The connection was busy for 5 s: twenty slots missed.
        let late = start + Duration::from_secs(5);
        assert!(schedule.poll(late));
        assert!(!schedule.poll(late));
        assert!(!schedule.poll(late + PROBE_EVERY - MS));
        assert_eq!(schedule.next_due(), late + PROBE_EVERY);
    }

    #[test]
    fn looking_often_never_sends_more_than_one_probe_per_interval() {
        let start = Instant::now();
        let mut schedule = ProbeSchedule::new(start, PROBE_EVERY);
        let probes = (0..10_000).filter(|i| schedule.poll(start + MS * *i)).count();
        // 10 s: one at the start, then one every 250 ms.
        assert_eq!(probes, 40);
    }
}
