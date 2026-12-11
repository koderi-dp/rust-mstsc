//! Once-a-second summaries of the frame path, logged under the `rmstsc_frames` target when
//! `--log-graphics` is given.
//!
//! Plain accounting only: callers add samples as they happen and log what [`EverySecond::take_due`]
//! hands back. Nothing here changes how frames are delivered.

use std::time::{Duration, Instant};

/// The tracing target of the frame-path summaries.
pub const FRAMES_TARGET: &str = "rmstsc_frames";

/// Durations of one step: how many, their sum and the longest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timing {
    pub count: u64,
    pub total: Duration,
    pub max: Duration,
}

impl Timing {
    pub fn add(&mut self, spent: Duration) {
        self.count += 1;
        self.total = self.total.saturating_add(spent);
        self.max = self.max.max(spent);
    }

    pub fn total_us(&self) -> u64 {
        micros(self.total)
    }

    pub fn max_us(&self) -> u64 {
        micros(self.max)
    }
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Collects samples into a summary `S` and hands it out at most once a second.
///
/// The second starts with the first sample after the last summary, so a quiet second produces
/// nothing. A summary is handed out by the first [`EverySecond::take_due`] call at least a second
/// after its first sample; `window` says how long it covered, which is longer than a second when
/// no call came sooner.
#[derive(Debug)]
pub struct EverySecond<S> {
    started: Option<Instant>,
    summary: S,
}

impl<S: Default> Default for EverySecond<S> {
    fn default() -> Self {
        Self { started: None, summary: S::default() }
    }
}

impl<S: Default> EverySecond<S> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a sample taken at `now` to the current second.
    pub fn record(&mut self, now: Instant, add: impl FnOnce(&mut S)) {
        self.started.get_or_insert(now);
        add(&mut self.summary);
    }

    /// The summary and the time it covered, once a second has passed since its first sample;
    /// `None` before that and when nothing was recorded. Starts a new, empty summary.
    pub fn take_due(&mut self, now: Instant) -> Option<(S, Duration)> {
        let window = now.saturating_duration_since(self.started?);
        if window < Duration::from_secs(1) {
            return None;
        }
        self.started = None;
        Some((std::mem::take(&mut self.summary), window))
    }
}

/// The session side of the frame path, per second: desktop updates applied to the framebuffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionFrames {
    /// `DesktopUpdate` events received.
    pub updates: u64,
    /// Sum of the updates' region areas.
    pub pixels: u64,
    /// Time in `SharedFramebuffer::apply`, waiting for its lock included.
    pub apply: Timing,
    /// Graphics frames a graphics sink completed (`Target::graphics`); their pixels are not in
    /// `updates`.
    pub graphics_frames: u64,
    /// Of those, frames with H.264 pictures the sink got on the GPU, and frames with pictures it
    /// got as planes in memory (a frame can have both).
    pub gpu_picture_frames: u64,
    pub plane_picture_frames: u64,
    /// Time spent in the graphics sink per completed frame, on the session thread.
    pub compose: Timing,
    /// `FrameReady` notifications the engine could not deliver to the supervisor.
    pub frame_ready_dropped: u64,
}

/// The supervisor's part of the frame path, per second: `FrameReady` passed on to the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForwardedFrames {
    /// `FrameReady` notifications received from the engine.
    pub frame_ready: u64,
    /// Of those, the ones that could not be passed on to the window.
    pub frame_ready_dropped: u64,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn timing_keeps_count_sum_and_longest() {
        let mut timing = Timing::default();
        timing.add(Duration::from_micros(300));
        timing.add(Duration::from_micros(1_200));
        timing.add(Duration::from_micros(500));
        assert_eq!(timing.count, 3);
        assert_eq!(timing.total_us(), 2_000);
        assert_eq!(timing.max_us(), 1_200);
    }

    #[test]
    fn nothing_is_due_for_a_quiet_second() {
        let start = Instant::now();
        let mut every: EverySecond<SessionFrames> = EverySecond::new();
        assert_eq!(every.take_due(start), None);
        assert_eq!(every.take_due(start + Duration::from_secs(5)), None);
    }

    #[test]
    fn the_summary_is_due_a_second_after_its_first_sample() {
        let start = Instant::now();
        let mut every: EverySecond<SessionFrames> = EverySecond::new();
        every.record(start, |s| {
            s.updates += 1;
            s.pixels += 100;
        });
        every.record(start + Duration::from_millis(400), |s| {
            s.updates += 1;
            s.pixels += 50;
            s.frame_ready_dropped += 1;
        });
        assert_eq!(every.take_due(start + Duration::from_millis(999)), None);

        let (summary, window) = every.take_due(start + Duration::from_millis(1_000)).unwrap();
        assert_eq!(window, Duration::from_millis(1_000));
        assert_eq!((summary.updates, summary.pixels, summary.frame_ready_dropped), (2, 150, 1));

        // The next summary starts empty, with the next sample.
        assert_eq!(every.take_due(start + Duration::from_secs(3)), None);
        let later = start + Duration::from_secs(4);
        every.record(later, |s| s.updates += 1);
        assert_eq!(every.take_due(later + Duration::from_millis(500)), None);
        let (summary, window) = every.take_due(later + Duration::from_millis(1_500)).unwrap();
        assert_eq!(window, Duration::from_millis(1_500));
        assert_eq!(summary, SessionFrames { updates: 1, ..SessionFrames::default() });
    }
}
