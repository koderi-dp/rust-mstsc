//! The window's part of the frame path, summarised once a second under `rmstsc_frames` (shown
//! with `--log-graphics`): redraws, desktop uploads and presentation.

use std::time::{Duration, Instant};

use rmstsc_session::frame_stats::{EverySecond, FRAMES_TARGET, Timing};

/// What one redraw did.
#[derive(Clone, Copy, Debug)]
pub struct Redraw {
    /// Pixels written to the desktop texture, or `None` when nothing in the framebuffer changed.
    pub uploaded_pixels: Option<u64>,
    /// Time taking the changed rectangle from the framebuffer and writing it to the texture.
    pub upload: Duration,
    /// Time from acquiring the surface texture through presenting it, or `None` when the frame
    /// was skipped.
    pub present: Option<Duration>,
}

/// The window side of the frame path, per second.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowFrames {
    pub redraws: u64,
    /// Redraws that found something changed in the framebuffer.
    pub uploads: u64,
    pub upload_pixels: u64,
    /// Upload time of the redraws that uploaded.
    pub upload: Timing,
    /// Presentation time of the redraws that presented.
    pub present: Timing,
}

impl WindowFrames {
    fn add(&mut self, redraw: Redraw) {
        self.redraws += 1;
        if let Some(pixels) = redraw.uploaded_pixels {
            self.uploads += 1;
            self.upload_pixels += pixels;
            self.upload.add(redraw.upload);
        }
        if let Some(present) = redraw.present {
            self.present.add(present);
        }
    }
}

/// Collects redraws and logs their summary once a second, only for seconds with redraws.
#[derive(Debug, Default)]
pub struct FrameLog(EverySecond<WindowFrames>);

impl FrameLog {
    pub fn redraw(&mut self, now: Instant, redraw: Redraw) {
        if let Some((summary, window)) = self.0.take_due(now) {
            tracing::debug!(
                target: FRAMES_TARGET,
                window_ms = window.as_millis(),
                redraws = summary.redraws,
                uploads = summary.uploads,
                upload_pixels = summary.upload_pixels,
                upload_us_total = summary.upload.total_us(),
                upload_us_max = summary.upload.max_us(),
                present_us_total = summary.present.total_us(),
                present_us_max = summary.present.max_us(),
                "Window frames"
            );
        }
        self.0.record(now, |summary| summary.add(redraw));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_redraws_that_uploaded_count_as_uploads() {
        let mut frames = WindowFrames::default();
        frames.add(Redraw {
            uploaded_pixels: Some(100),
            upload: Duration::from_micros(40),
            present: Some(Duration::from_micros(900)),
        });
        // Nothing changed: still a redraw and a present, but no upload.
        frames.add(Redraw { uploaded_pixels: None, upload: Duration::from_micros(2), present: Some(Duration::from_micros(700)) });
        // Skipped frame: an upload without a present.
        frames.add(Redraw { uploaded_pixels: Some(20), upload: Duration::from_micros(60), present: None });

        assert_eq!((frames.redraws, frames.uploads, frames.upload_pixels), (3, 2, 120));
        assert_eq!((frames.upload.count, frames.upload.total_us(), frames.upload.max_us()), (2, 100, 60));
        assert_eq!((frames.present.count, frames.present.total_us(), frames.present.max_us()), (2, 1_600, 900));
    }

    #[test]
    fn the_log_starts_a_new_summary_each_second() {
        let start = Instant::now();
        let mut log = FrameLog::default();
        let redraw = Redraw { uploaded_pixels: Some(1), upload: Duration::ZERO, present: None };
        log.redraw(start, redraw);
        log.redraw(start + Duration::from_millis(500), redraw);
        // This redraw is a second after the first: the first two are summarised, it starts the next.
        log.redraw(start + Duration::from_secs(1), redraw);
        let (summary, _) = log.0.take_due(start + Duration::from_secs(2)).unwrap();
        assert_eq!(summary.redraws, 1);
    }
}
