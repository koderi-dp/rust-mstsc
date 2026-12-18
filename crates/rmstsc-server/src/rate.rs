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
//! On the own transport (plan 7, recommendation 7) the frame carrier's [`PathReport`] takes the
//! place of the window, auto-detect and the acknowledgements: the bytes the client reported in the
//! last second are the bandwidth figure only while the congestion window held the sender back (a
//! sender that stays under the window never sees it grow, so the figure is no ceiling otherwise),
//! and the connection's round trip over its lowest takes the place of auto-detect's. Once the
//! window has held nothing back for [`HELD_BACK_CALM`] the offset steps down by [`RAISE`] every
//! [`PATH_LOWER_EVERY`], which lets the sender push against the window again. A restart after a
//! pause starts the offset from zero ([`RateControl::restart`]).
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

/// On the own transport: the offset steps down only once the window has not held the sender back
/// for this long.
pub const HELD_BACK_CALM: Duration = Duration::from_secs(2);
/// How far back [`PathReport::held_back`] looks.
pub const HELD_BACK_SPAN: Duration = Duration::from_secs(1);
/// On the own transport: once calm, the offset steps down by [`RAISE`] this often.
pub const PATH_LOWER_EVERY: Duration = Duration::from_millis(150);

/// What the own transport's frame carrier reports before each frame (plan 7, recommendation 7).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathReport {
    /// A capture was refused for lack of window in the last second ([`HELD_BACK_SPAN`]): the
    /// unacknowledged bytes filled the congestion window. (Captures stop at three quarters of
    /// it; between that and the whole window the sender waits for the client's reports, not for
    /// the network, and that does not count.)
    pub held_back: bool,
    /// Such a refusal came since the last report.
    pub refused_now: bool,
    /// The bytes of frames the client reported in the last second.
    pub delivered_bytes: u64,
    /// The bytes of frames the client has not reported yet.
    pub unacknowledged_bytes: u64,
    /// The connection's smoothed round trip, and its lowest.
    pub rtt: Duration,
    pub min_rtt: Duration,
    /// Packets the connection lost since the last report.
    pub lost_packets: u64,
}

/// What the connection reports, read before each frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Network {
    /// On the own transport: the frame carrier's figures. The window, auto-detect and the frame
    /// acknowledgements of RDP's graphics channel are then not looked at.
    pub path: Option<PathReport>,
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
    /// On the own transport: the carrier's figures, its round trip in place of auto-detect's.
    pub fn on_path(path: PathReport) -> Self {
        let ms = |d: Duration| (!d.is_zero()).then(|| u32::try_from(d.as_millis()).unwrap_or(u32::MAX));
        Self { path: Some(path), rtt_ms: ms(path.rtt), baseline_rtt_ms: ms(path.min_rtt), ..Self::default() }
    }

    /// Why the link counts as congested, if it does, given `sent_bits` in the last second.
    pub fn congestion(&self, sent_bits_per_second: u64) -> Option<&'static str> {
        if self.window_was_full {
            return Some("acknowledgement window full");
        }
        // The delivered bytes are a bandwidth figure only while the window holds the sender back: a
        // sender that stays under the window never sees it grow. A refusal is a reason once; the
        // second after it only keeps the offset from coming down.
        if let Some(path) = self.path
            && path.held_back
            && path.refused_now
            && sent_bits_per_second.saturating_mul(100) > path.delivered_bytes.saturating_mul(8 * BANDWIDTH_SHARE)
        {
            return Some("held back by the congestion window");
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
        if network.path.is_some_and(|p| p.held_back) {
            self.congested = Some(now);
        }
        match network.congestion(self.bits_per_second(now)) {
            Some(why) => {
                self.congested = Some(now);
                if self.offset < MAX_OFFSET && since(self.changed) >= RAISE_EVERY {
                    self.offset = (self.offset + RAISE).min(MAX_OFFSET);
                    self.changed = Some(now);
                    return (self.offset, Some(why));
                }
            }
            // A look that is not held back is one without a refusal for a second already: the
            // rest of the calm is counted here.
            None if network.path.is_some() => {
                let calm = HELD_BACK_CALM.saturating_sub(HELD_BACK_SPAN);
                if self.offset > 0 && since(self.congested) >= calm && since(self.changed) >= PATH_LOWER_EVERY {
                    self.offset = self.offset.saturating_sub(RAISE);
                    self.changed = Some(now);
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

    /// The picture restarts after a pause: the window is at its minimum and says nothing yet about
    /// the link, so the offset starts from zero.
    pub fn restart(&mut self) {
        *self = Self::default();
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

    /// A frame carrier on the own transport, scripted: frames of `bytes` at 30 a second, the link
    /// delivering `delivered` bytes a second, the window holding the sender back or not.
    struct Scripted {
        rate: RateControl,
        now: Instant,
        bytes: u64,
        delivered: u64,
        /// The window refuses a capture before each frame.
        held_back: bool,
        refused: Option<Instant>,
    }

    impl Scripted {
        fn new(bytes: u64, delivered: u64, held_back: bool) -> Self {
            Self { rate: RateControl::default(), now: Instant::now(), bytes, delivered, held_back, refused: None }
        }

        fn path(&mut self) -> PathReport {
            if self.held_back {
                self.refused = Some(self.now);
            }
            PathReport {
                held_back: self.refused.is_some_and(|at| self.now - at < HELD_BACK_SPAN),
                refused_now: self.held_back,
                delivered_bytes: self.delivered,
                unacknowledged_bytes: self.bytes * 2,
                rtt: Duration::from_millis(20),
                min_rtt: Duration::from_millis(20),
                lost_packets: 0,
            }
        }

        /// Frames for `time`; the offset after them.
        fn run(&mut self, time: Duration) -> u8 {
            let end = self.now + time;
            while self.now < end {
                self.now += Duration::from_millis(33);
                let path = self.path();
                self.rate.update(self.now, &Network::on_path(path));
                self.rate.sent(self.now, self.bytes);
            }
            self.rate.offset()
        }
    }

    #[test]
    fn a_window_that_holds_back_raises_the_offset() {
        // 30 KB frames at 30 a second (7.2 Mbit/s) on a link that delivers 5 Mbit/s.
        let mut link = Scripted::new(30_000, 625_000, true);
        // Raised once the bytes sent in the last second pass four fifths of those delivered: 17
        // frames.
        assert_eq!(link.run(Duration::from_millis(33 * 17)), 0);
        assert_eq!(link.run(Duration::from_millis(33)), RAISE, "the first look past the figure raises it");
        assert_eq!(link.run(RAISE_EVERY / 2), RAISE, "one raise per interval");
        assert_eq!(link.run(Duration::from_secs(2)), MAX_OFFSET, "up to the limit while held back");
        // Held back, but sending well under what the link delivered: not a reason.
        let mut light = Scripted::new(1_000, 625_000, true);
        assert_eq!(light.run(Duration::from_secs(2)), 0);
    }

    #[test]
    fn two_seconds_without_holding_back_lower_it_again() {
        let mut link = Scripted::new(30_000, 625_000, true);
        assert_eq!(link.run(Duration::from_secs(2)), MAX_OFFSET);
        link.held_back = false;
        let calm_from = link.now;
        assert_eq!(link.run(HELD_BACK_CALM - Duration::from_millis(100)), MAX_OFFSET, "not before 2 s without holding back");
        let lowered = link.run(Duration::from_millis(200));
        assert!(lowered < MAX_OFFSET, "it steps down after 2 s");
        assert!(lowered > 0, "in steps");
        assert_eq!(link.run(Duration::from_secs(2)), 0, "and is back at zero");
        assert!(link.now - calm_from <= Duration::from_secs(5));
    }

    #[test]
    fn an_idle_connection_does_not_drift() {
        let mut link = Scripted::new(30_000, 625_000, true);
        assert!(link.run(Duration::from_secs(1)) > 0, "raised while held back");
        // Idle: nothing sent, nothing delivered, nothing held back; a look now and then.
        link.held_back = false;
        link.delivered = 0;
        for _ in 0..30 {
            link.now += Duration::from_secs(1);
            let path = link.path();
            link.rate.update(link.now, &Network::on_path(path));
        }
        assert_eq!(link.rate.offset(), 0, "back at zero");
        // A blinking cursor: a small frame every 400 ms, nothing delivered in between to compare
        // with.
        for _ in 0..100 {
            link.now += Duration::from_millis(400);
            let path = link.path();
            assert_eq!(link.rate.update(link.now, &Network::on_path(path)), (0, None));
            link.rate.sent(link.now, 300);
        }
    }

    #[test]
    fn a_sender_under_the_window_is_not_capped_by_it() {
        // 7.2 Mbit/s sent while the reports so far say 1 KB a second came through (they lag), but
        // the window never refused a frame: the figure is no ceiling.
        let mut free = Scripted::new(30_000, 1_000, false);
        assert_eq!(free.run(Duration::from_secs(5)), 0);
        // The same with the window holding the sender back is.
        let mut held = Scripted::new(30_000, 1_000, true);
        assert!(held.run(Duration::from_secs(1)) > 0);
    }

    #[test]
    fn one_refusal_raises_the_offset_once() {
        let mut link = Scripted::new(30_000, 625_000, false);
        assert_eq!(link.run(Duration::from_secs(1)), 0);
        link.held_back = true;
        assert_eq!(link.run(Duration::from_millis(33)), RAISE);
        link.held_back = false;
        assert_eq!(link.run(Duration::from_millis(900)), RAISE, "the second after it is no new reason");
        assert_eq!(link.run(Duration::from_millis(900)), RAISE, "nor is it calm yet");
        assert!(link.run(Duration::from_millis(400)) < RAISE, "2 s after it the offset steps down");
    }

    #[test]
    fn a_restart_starts_the_offset_from_zero() {
        let mut link = Scripted::new(30_000, 625_000, true);
        assert_eq!(link.run(Duration::from_secs(2)), MAX_OFFSET);
        link.rate.restart();
        assert_eq!(link.rate.offset(), 0);
        assert_eq!(link.rate.bits_per_second(link.now), 0, "what was sent before the pause is forgotten");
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
