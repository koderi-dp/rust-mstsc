//! Turns window resizes into remote desktop resize requests: debounced, so dragging the window edge
//! sends one request when the drag pauses, and clamped to what Display Control accepts.
//!
//! The window does not send resize requests for now (2026-12-10): IronRDP reconnects with the new
//! size when the server has no Display Control channel, and does not report whether the channel is
//! up, so a resize could drop the session. Only `clamp_size` is used, for the initial size. The rest
//! is kept, tested, for when IronRDP reports Display Control readiness (see the roadmap).
#![allow(dead_code)]

use std::time::{Duration, Instant};

/// How long the window size must stay unchanged before a resize is sent.
pub const RESIZE_DELAY: Duration = Duration::from_millis(200);

/// Display Control ([MS-RDPEDISP] 2.2.2.2.1): even width, 200 to 8192 pixels on each side.
const MIN_SIDE: u32 = 200;
const MAX_SIDE: u32 = 8192;

/// Clamps a window size to a desktop size the server accepts.
pub fn clamp_size(width: u32, height: u32) -> (u16, u16) {
    let side = |v: u32| v.clamp(MIN_SIDE, MAX_SIDE);
    let width = side(width) & !1;
    // In range after the clamp.
    (u16::try_from(width).unwrap_or(u16::MAX), u16::try_from(side(height)).unwrap_or(u16::MAX))
}

/// The window's scale factor as the percentage Display Control expects (100 to 500).
pub fn scale_percent(scale_factor: f64) -> u32 {
    let percent = (scale_factor * 100.0).round().clamp(100.0, 500.0);
    // In range after the clamp.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let percent = percent as u32;
    percent
}

/// Collects window sizes and says when to send the last one.
#[derive(Debug)]
pub struct ResizeDebouncer {
    pending: Option<((u16, u16), Instant)>,
    current: (u16, u16),
}

impl ResizeDebouncer {
    /// `current` is the desktop size the session started with.
    pub fn new(current: (u16, u16)) -> Self {
        Self { pending: None, current }
    }

    /// The window now has this inner size (physical pixels). A zero size (minimised) is ignored.
    pub fn window_resized(&mut self, width: u32, height: u32, now: Instant) {
        if width == 0 || height == 0 {
            return;
        }
        self.pending = Some((clamp_size(width, height), now + RESIZE_DELAY));
    }

    /// The size to request now, if the window settled on a size different from the current one.
    pub fn poll(&mut self, now: Instant) -> Option<(u16, u16)> {
        let (size, due) = self.pending?;
        if now < due {
            return None;
        }
        self.pending = None;
        if size == self.current {
            return None;
        }
        self.current = size;
        Some(size)
    }

    /// When `poll` should be called next, if a resize is pending.
    pub fn deadline(&self) -> Option<Instant> {
        self.pending.map(|(_, due)| due)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn resize_requests_are_debounced() {
        // Dragging the window edge produces a burst of sizes; only the last one is sent, once the
        // drag has paused for the debounce delay.
        let start = Instant::now();
        let mut d = ResizeDebouncer::new((1280, 720));
        d.window_resized(1300, 730, start);
        d.window_resized(1350, 760, start + ms(50));
        d.window_resized(1400, 800, start + ms(100));
        assert_eq!(d.poll(start + ms(250)), None, "still inside the delay after the last change");
        assert_eq!(d.deadline(), Some(start + ms(100) + RESIZE_DELAY));
        assert_eq!(d.poll(start + ms(100) + RESIZE_DELAY), Some((1400, 800)));
        assert_eq!(d.poll(start + ms(1000)), None, "sent once");
        assert_eq!(d.deadline(), None);
    }

    #[test]
    fn an_unchanged_size_is_not_sent_again() {
        let start = Instant::now();
        let mut d = ResizeDebouncer::new((1280, 720));
        d.window_resized(1500, 720, start);
        d.window_resized(1280, 720, start + ms(10)); // dragged back to where it was
        assert_eq!(d.poll(start + ms(10) + RESIZE_DELAY), None);
    }

    #[test]
    fn resize_is_clamped_to_server_limits() {
        // Display Control needs an even width and sizes from 200 to 8192 pixels.
        assert_eq!(clamp_size(1001, 701), (1000, 701));
        assert_eq!(clamp_size(50, 10), (200, 200));
        assert_eq!(clamp_size(10_000, 9_000), (8192, 8192));
        let start = Instant::now();
        let mut d = ResizeDebouncer::new((1280, 720));
        d.window_resized(1001, 120, start);
        assert_eq!(d.poll(start + RESIZE_DELAY), Some((1000, 200)));
    }

    #[test]
    fn a_minimised_window_sends_nothing() {
        let start = Instant::now();
        let mut d = ResizeDebouncer::new((1280, 720));
        d.window_resized(0, 0, start);
        assert_eq!(d.poll(start + RESIZE_DELAY), None);
        assert_eq!(d.deadline(), None);
    }

    #[test]
    fn scale_factor_is_sent_as_percent() {
        assert_eq!(scale_percent(1.0), 100);
        assert_eq!(scale_percent(1.5), 150);
        assert_eq!(scale_percent(1.25), 125);
        // Display Control accepts 100 to 500.
        assert_eq!(scale_percent(0.5), 100);
        assert_eq!(scale_percent(6.0), 500);
    }
}
