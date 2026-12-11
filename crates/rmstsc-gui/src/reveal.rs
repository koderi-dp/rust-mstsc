//! When the window is shown. On Windows it is created hidden and shown only once a frame has been
//! presented at its final size, so the user never sees the unpainted (white) client area or the
//! jump from the creation size to the dialog's size. Should no such frame come, it is shown after
//! [`REVEAL_TIMEOUT`] anyway. Once shown it is never hidden again (a lost device later does not
//! hide it).

use std::time::{Duration, Instant};

/// How long after creation the window is shown even without a finished first frame.
pub const REVEAL_TIMEOUT: Duration = Duration::from_secs(2);
/// While hidden, how often drawing the first frame is tried again after a failed try.
pub const RETRY: Duration = Duration::from_millis(50);

/// Why the window was shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// A frame was presented at the window's final size.
    FirstFrame,
    /// [`REVEAL_TIMEOUT`] passed without one.
    Timeout,
}

/// What one frame drawn while hidden achieved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    /// The frame reached the screen (it was presented).
    pub presented: bool,
    /// It was drawn at the window's size, and drawing it did not ask for another size.
    pub settled: bool,
}

#[derive(Debug)]
pub struct Reveal {
    created: Instant,
    /// When the first frame was presented, at any size.
    first_present: Option<Instant>,
    shown: Option<(Instant, Why)>,
}

impl Reveal {
    /// A window created hidden at `created`.
    pub fn hidden(created: Instant) -> Self {
        Self { created, first_present: None, shown: None }
    }

    /// A window created visible (no waiting).
    pub fn visible(created: Instant) -> Self {
        Self { created, first_present: None, shown: Some((created, Why::FirstFrame)) }
    }

    pub fn is_shown(&self) -> bool {
        self.shown.is_some()
    }

    /// A frame was drawn at `now`: `Some` when the window is to be shown now.
    pub fn on_frame(&mut self, now: Instant, frame: Frame) -> Option<Why> {
        if frame.presented && self.first_present.is_none() {
            self.first_present = Some(now);
        }
        if self.shown.is_some() {
            return None;
        }
        if frame.presented && frame.settled {
            return self.show(now, Why::FirstFrame);
        }
        self.on_tick(now)
    }

    /// Time passed: `Some` when the window is to be shown now because the timeout has passed.
    pub fn on_tick(&mut self, now: Instant) -> Option<Why> {
        if self.shown.is_none() && now.saturating_duration_since(self.created) >= REVEAL_TIMEOUT {
            return self.show(now, Why::Timeout);
        }
        None
    }

    /// While hidden: when to try drawing again (never past the timeout). `None` once shown.
    pub fn wake(&self, now: Instant) -> Option<Instant> {
        self.shown.is_none().then(|| (now + RETRY).min(self.created + REVEAL_TIMEOUT))
    }

    /// For the log: milliseconds from creation to the first present and to being shown.
    pub fn timings(&self) -> (Option<u128>, Option<u128>) {
        let since = |at: Instant| at.saturating_duration_since(self.created).as_millis();
        (self.first_present.map(since), self.shown.map(|(at, _)| since(at)))
    }

    fn show(&mut self, now: Instant, why: Why) -> Option<Why> {
        self.shown = Some((now, why));
        Some(why)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DONE: Frame = Frame { presented: true, settled: true };

    #[test]
    fn a_hidden_window_is_shown_by_the_first_frame_presented_at_its_final_size() {
        let t0 = Instant::now();
        let mut reveal = Reveal::hidden(t0);
        assert!(!reveal.is_shown());
        // The first pass sizes the dialog: presented, but the window is asked to change size.
        assert_eq!(reveal.on_frame(t0 + Duration::from_millis(300), Frame { presented: true, settled: false }), None);
        assert!(!reveal.is_shown());
        assert_eq!(reveal.on_frame(t0 + Duration::from_millis(310), DONE), Some(Why::FirstFrame));
        assert!(reveal.is_shown());
        assert_eq!(reveal.timings(), (Some(300), Some(310)));
    }

    #[test]
    fn a_frame_that_was_not_presented_does_not_show_the_window() {
        let t0 = Instant::now();
        let mut reveal = Reveal::hidden(t0);
        assert_eq!(reveal.on_frame(t0, Frame { presented: false, settled: true }), None);
        assert!(!reveal.is_shown());
        assert_eq!(reveal.timings(), (None, None));
    }

    #[test]
    fn without_a_finished_frame_the_window_is_shown_after_the_timeout() {
        let t0 = Instant::now();
        let mut reveal = Reveal::hidden(t0);
        assert_eq!(reveal.on_tick(t0 + REVEAL_TIMEOUT - Duration::from_millis(1)), None);
        assert_eq!(reveal.on_frame(t0 + Duration::from_millis(1999), Frame::default()), None);
        assert_eq!(reveal.on_tick(t0 + REVEAL_TIMEOUT), Some(Why::Timeout));
        assert!(reveal.is_shown());
        // Late frames change nothing.
        assert_eq!(reveal.on_frame(t0 + Duration::from_secs(3), DONE), None);
    }

    #[test]
    fn a_frame_after_the_timeout_shows_the_window_as_a_first_frame() {
        // The device took longer than the timeout to build: the frame drawn then shows the window.
        let t0 = Instant::now();
        let mut reveal = Reveal::hidden(t0);
        assert_eq!(reveal.on_frame(t0 + Duration::from_secs(5), DONE), Some(Why::FirstFrame));
    }

    #[test]
    fn a_failed_frame_after_the_timeout_shows_the_window_anyway() {
        let t0 = Instant::now();
        let mut reveal = Reveal::hidden(t0);
        assert_eq!(reveal.on_frame(t0 + Duration::from_secs(5), Frame::default()), Some(Why::Timeout));
    }

    #[test]
    fn once_shown_the_window_is_never_asked_to_change_again() {
        let t0 = Instant::now();
        let mut reveal = Reveal::hidden(t0);
        assert_eq!(reveal.on_frame(t0, DONE), Some(Why::FirstFrame));
        // A lost device later: frames fail, time passes, nothing hides or re-shows it.
        for later in [1, 3, 60] {
            let now = t0 + Duration::from_secs(later);
            assert_eq!(reveal.on_frame(now, Frame::default()), None);
            assert_eq!(reveal.on_tick(now), None);
            assert!(reveal.is_shown());
            assert_eq!(reveal.wake(now), None);
        }
    }

    #[test]
    fn a_window_created_visible_needs_nothing() {
        let t0 = Instant::now();
        let mut reveal = Reveal::visible(t0);
        assert!(reveal.is_shown());
        assert_eq!(reveal.on_frame(t0, DONE), None);
        assert_eq!(reveal.on_tick(t0 + REVEAL_TIMEOUT), None);
        assert_eq!(reveal.wake(t0), None);
    }

    #[test]
    fn while_hidden_drawing_is_retried_soon_but_never_past_the_timeout() {
        let t0 = Instant::now();
        let reveal = Reveal::hidden(t0);
        assert_eq!(reveal.wake(t0), Some(t0 + RETRY));
        let late = t0 + REVEAL_TIMEOUT - Duration::from_millis(10);
        assert_eq!(reveal.wake(late), Some(t0 + REVEAL_TIMEOUT));
    }
}
