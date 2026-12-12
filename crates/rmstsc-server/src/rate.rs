//! How coarse the motion frames are, from what the network and the client report (plan 5 task 4,
//! "rate control").
//!
//! An encoder whose quantiser is chosen per frame (the GPU's) has no rate control of its own here:
//! each frame is coded at its step's quantiser. When the link cannot carry that, frames back up:
//! the client's acknowledgements come later, the acknowledgement window fills and the measured
//! round trip grows over its baseline. [`RateControl`] then raises the motion quantiser in steps,
//! and lowers it again slowly once the link has been calm for a while. The sharp pass is not made
//! coarser: it is one frame after motion stops, and the window keeps it from piling up.
//!
//! Signals, each optional (a client may not answer auto-detect, a link may be too short to
//! measure):
//!
//! - the acknowledgement window was full since the last frame (the pipeline's back-pressure);
//! - auto-detect's round trip over its baseline (queueing in the network), more than
//!   [`QUEUE_DELAY`] and more than the baseline itself;
//! - the frames' round trip from send to acknowledgement over its minimum, more than
//!   [`ACK_DELAY`] (it also includes the client's decoding);
//! - the bytes sent in the last second over [`BANDWIDTH_SHARE`] of auto-detect's bandwidth.
//!
//! Pure: told what happened, and when.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The quantiser is raised by at most this much over the motion step's.
pub const MAX_OFFSET: u8 = 12;
/// Raised by this much per congested look.
pub const RAISE: u8 = 2;
/// At most one raise per this interval, so one burst is not counted many times.
pub const RAISE_EVERY: Duration = Duration::from_millis(150);
/// Lowered by one after the link has been calm this long (and again after as long again).
pub const LOWER_AFTER: Duration = Duration::from_millis(1000);
/// Queueing in the network that counts as congestion (with the baseline exceeded as well).
pub const QUEUE_DELAY: Duration = Duration::from_millis(25);
/// Delay of acknowledgements over their minimum that counts as congestion.
pub const ACK_DELAY: Duration = Duration::from_millis(60);
/// The share of the measured bandwidth (in percent) the frames may use.
pub const BANDWIDTH_SHARE: u64 = 80;

/// What the connection reports, read before each frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Network {
    /// The acknowledgement window was full since the last frame.
    pub window_was_full: bool,
    /// Auto-detect's round trip and its lowest, in milliseconds.
    pub rtt_ms: Option<u32>,
    pub baseline_rtt_ms: Option<u32>,
    /// Auto-detect's bandwidth in kilobits per second.
    pub bandwidth_kbps: Option<u32>,
    /// Average and lowest round trip from a frame's sending to its acknowledgement, in
    /// milliseconds.
    pub ack_rtt_ms: Option<f32>,
    pub ack_rtt_min_ms: Option<f32>,
}

impl Network {
    /// Why the link counts as congested, if it does, given `sent_bits` in the last second.
    pub fn congestion(&self, sent_bits_per_second: u64) -> Option<&'static str> {
        if self.window_was_full {
            return Some("acknowledgement window full");
        }
        if let (Some(rtt), Some(base)) = (self.rtt_ms, self.baseline_rtt_ms) {
            let queue = rtt.saturating_sub(base);
            if u128::from(queue) > QUEUE_DELAY.as_millis() && queue > base {
                return Some("round trip over its baseline");
            }
        }
        if let (Some(rtt), Some(min)) = (self.ack_rtt_ms, self.ack_rtt_min_ms)
            && f64::from(rtt - min) > ACK_DELAY.as_secs_f64() * 1000.0
        {
            return Some("acknowledgements late");
        }
        if let Some(kbps) = self.bandwidth_kbps
            && sent_bits_per_second.saturating_mul(100) > u64::from(kbps) * 1000 * BANDWIDTH_SHARE
        {
            return Some("over the measured bandwidth");
        }
        None
    }
}

/// The motion quantiser's offset, from the frames sent and what the network reports.
#[derive(Debug, Default)]
pub struct RateControl {
    offset: u8,
    /// When the offset last went up or down.
    changed: Option<Instant>,
    /// When the link was last congested.
    congested: Option<Instant>,
    /// Frames sent in the last second: when, and bytes.
    sent: VecDeque<(Instant, u64)>,
}

impl RateControl {
    /// The offset to add to the motion step's quantiser now.
    pub fn offset(&self) -> u8 {
        self.offset
    }

    /// A frame of `bytes` was sent at `now`.
    pub fn sent(&mut self, now: Instant, bytes: u64) {
        self.sent.push_back((now, bytes));
        self.forget(now);
    }

    /// Bits sent in the second before `now`.
    pub fn bits_per_second(&self, now: Instant) -> u64 {
        self.sent
            .iter()
            .filter(|(at, _)| now.saturating_duration_since(*at) < Duration::from_secs(1))
            .map(|(_, bytes)| bytes * 8)
            .sum()
    }

    /// Looks at the network before a frame at `now`; returns the offset to use and why it was
    /// raised, if it was.
    pub fn update(&mut self, now: Instant, network: &Network) -> (u8, Option<&'static str>) {
        self.forget(now);
        let since = |at: Option<Instant>| at.map_or(Duration::MAX, |at| now.saturating_duration_since(at));
        match network.congestion(self.bits_per_second(now)) {
            Some(why) => {
                self.congested = Some(now);
                if self.offset < MAX_OFFSET && since(self.changed) >= RAISE_EVERY {
                    self.offset = (self.offset + RAISE).min(MAX_OFFSET);
                    self.changed = Some(now);
                    return (self.offset, Some(why));
                }
            }
            None => {
                if self.offset > 0 && since(self.congested) >= LOWER_AFTER && since(self.changed) >= LOWER_AFTER {
                    self.offset -= 1;
                    self.changed = Some(now);
                }
            }
        }
        (self.offset, None)
    }

    fn forget(&mut self, now: Instant) {
        while self.sent.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) >= Duration::from_secs(1)) {
            self.sent.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_millis(16);

    #[test]
    fn a_calm_link_keeps_the_quantiser() {
        let mut rate = RateControl::default();
        let start = Instant::now();
        let calm = Network {
            rtt_ms: Some(4),
            baseline_rtt_ms: Some(3),
            bandwidth_kbps: Some(500_000),
            ack_rtt_ms: Some(9.0),
            ack_rtt_min_ms: Some(6.0),
            ..Network::default()
        };
        for i in 0..600u32 {
            let now = start + FRAME * i;
            rate.sent(now, 30_000);
            assert_eq!(rate.update(now, &calm), (0, None));
        }
        // 60 frames a second of 30 KB: 14.4 Mbit/s, well within 500 Mbit/s.
        assert_eq!(rate.bits_per_second(start + FRAME * 599), 30_000 * 8 * 63);
    }

    #[test]
    fn a_full_window_raises_the_quantiser_in_steps_up_to_the_limit() {
        let mut rate = RateControl::default();
        let start = Instant::now();
        let full = Network { window_was_full: true, ..Network::default() };
        assert_eq!(rate.update(start, &full), (RAISE, Some("acknowledgement window full")));
        // Not again within the interval: one burst is one raise.
        assert_eq!(rate.update(start + RAISE_EVERY / 2, &full), (RAISE, None));
        let mut now = start;
        for _ in 0..20 {
            now += RAISE_EVERY;
            rate.update(now, &full);
        }
        assert_eq!(rate.offset(), MAX_OFFSET);
    }

    #[test]
    fn once_calm_the_quantiser_comes_down_slowly() {
        let mut rate = RateControl::default();
        let start = Instant::now();
        let full = Network { window_was_full: true, ..Network::default() };
        let mut now = start;
        for _ in 0..3 {
            rate.update(now, &full);
            now += RAISE_EVERY;
        }
        assert_eq!(rate.offset(), 3 * RAISE);
        let calm = Network::default();
        let last_congested = now - RAISE_EVERY;
        // Within a second of the last congestion: unchanged.
        assert_eq!(rate.update(last_congested + LOWER_AFTER - FRAME, &calm).0, 3 * RAISE);
        assert_eq!(rate.update(last_congested + LOWER_AFTER, &calm).0, 3 * RAISE - 1);
        // One step per interval, not per frame.
        assert_eq!(rate.update(last_congested + LOWER_AFTER + FRAME, &calm).0, 3 * RAISE - 1);
        assert_eq!(rate.update(last_congested + LOWER_AFTER * 2, &calm).0, 3 * RAISE - 2);
        let mut later = last_congested + LOWER_AFTER * 2;
        for _ in 0..10 {
            later += LOWER_AFTER;
            rate.update(later, &calm);
        }
        assert_eq!(rate.offset(), 0);
    }

    #[test]
    fn each_signal_counts_as_congestion_only_past_its_threshold() {
        let quiet = 0;
        // Round trip: 3 ms baseline, 20 ms now is queueing but under the threshold; 40 ms is over.
        let rtt = |rtt| Network { rtt_ms: Some(rtt), baseline_rtt_ms: Some(3), ..Network::default() };
        assert_eq!(rtt(20).congestion(quiet), None);
        assert!(rtt(40).congestion(quiet).is_some());
        // A long link: 80 ms baseline and 120 ms now is not more than the baseline again.
        let far = Network { rtt_ms: Some(120), baseline_rtt_ms: Some(80), ..Network::default() };
        assert_eq!(far.congestion(quiet), None);
        // Acknowledgements.
        let acks = |avg| Network { ack_rtt_ms: Some(avg), ack_rtt_min_ms: Some(10.0), ..Network::default() };
        assert_eq!(acks(50.0).congestion(quiet), None);
        assert!(acks(90.0).congestion(quiet).is_some());
        // Bandwidth: 10 Mbit/s measured, 7 Mbit/s sent is fine, 9 is over 80 %.
        let link = Network { bandwidth_kbps: Some(10_000), ..Network::default() };
        assert_eq!(link.congestion(7_000_000), None);
        assert!(link.congestion(9_000_000).is_some());
        // Nothing measured: never congested.
        assert_eq!(Network::default().congestion(u64::MAX / 200), None);
    }
}
