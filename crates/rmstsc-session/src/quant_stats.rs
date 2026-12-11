//! Once-a-second statistics of the per-rectangle quantization and quality values
//! (`quantQualityVals`, [MS-RDPEGFX] 2.2.4.4.1) of the H.264 pictures the server sends, logged as
//! `Quant quality` under the `rmstsc_frames` target when `--log-graphics` is given.
//!
//! A diagnostic for mstsc's client-side deblock filter, which filters an AVC444 frame only when a
//! region rectangle of the main (luma) stream has `quality & 1 == 1` and a QP of at least 30 (the
//! "trigger"). Plain accounting of numbers; nothing here changes how pictures are composed.
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::frame_stats::{EverySecond, FRAMES_TARGET};

/// The lowest QP of a trigger rectangle.
pub(crate) const TRIGGER_QP: u8 = 30;

/// At most this many distinct quality values are logged, the most frequent first.
const HISTOGRAM_LEN: usize = 8;

/// One region rectangle's size and its quantization and quality values, as received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RectQuant {
    pub width: u16,
    pub height: u16,
    /// The QP as IronRDP decodes it: bits 0..6 of `qpVal`.
    pub qp: u8,
    pub progressive: bool,
    pub quality: u8,
}

impl RectQuant {
    /// mstsc's deblock condition for a rectangle of the main stream.
    pub(crate) fn triggers(&self) -> bool {
        self.quality & 1 == 1 && self.qp >= TRIGGER_QP
    }

    fn area(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// The values of one stream (main or auxiliary) over a second.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StreamQuant {
    /// Pictures of this stream.
    pub pictures: u64,
    /// Of those, pictures with at least one trigger rectangle.
    pub trigger_pictures: u64,
    /// Region rectangles.
    pub rects: u64,
    pub qp_min: Option<u8>,
    pub qp_max: Option<u8>,
    pub qp_sum: u64,
    /// Rectangles with a QP of at least [`TRIGGER_QP`].
    pub qp_high_rects: u64,
    /// Rectangles with `quality & 1 == 1`.
    pub quality_odd_rects: u64,
    /// Rectangles meeting both conditions.
    pub trigger_rects: u64,
    pub progressive_rects: u64,
    pub quality_min: Option<u8>,
    pub quality_max: Option<u8>,
    /// Rectangles per quality value.
    pub quality_counts: BTreeMap<u8, u64>,
    /// Sum of the trigger rectangles' areas, in pixels.
    pub trigger_area: u64,
    /// Width and height of the largest trigger rectangle (by area).
    pub trigger_largest: (u16, u16),
}

impl StreamQuant {
    /// Adds one picture with its rectangles; returns how many of them meet the trigger.
    pub(crate) fn add_picture(&mut self, rects: impl IntoIterator<Item = RectQuant>) -> u64 {
        self.pictures += 1;
        let mut triggered = 0;
        for r in rects {
            self.rects += 1;
            self.qp_min = Some(self.qp_min.map_or(r.qp, |m| m.min(r.qp)));
            self.qp_max = Some(self.qp_max.map_or(r.qp, |m| m.max(r.qp)));
            self.qp_sum += u64::from(r.qp);
            self.qp_high_rects += u64::from(r.qp >= TRIGGER_QP);
            self.quality_odd_rects += u64::from(r.quality & 1 == 1);
            self.progressive_rects += u64::from(r.progressive);
            self.quality_min = Some(self.quality_min.map_or(r.quality, |m| m.min(r.quality)));
            self.quality_max = Some(self.quality_max.map_or(r.quality, |m| m.max(r.quality)));
            *self.quality_counts.entry(r.quality).or_default() += 1;
            if r.triggers() {
                triggered += 1;
                self.trigger_rects += 1;
                self.trigger_area += r.area();
                let (w, h) = self.trigger_largest;
                if r.area() > u64::from(w) * u64::from(h) {
                    self.trigger_largest = (r.width, r.height);
                }
            }
        }
        self.trigger_pictures += u64::from(triggered > 0);
        triggered
    }

    /// The most frequent quality values as `value:count`, comma-separated, at most
    /// [`HISTOGRAM_LEN`] of them; ties go to the lower value.
    pub(crate) fn quality_histogram(&self) -> String {
        let mut counts: Vec<(u8, u64)> = self.quality_counts.iter().map(|(&v, &c)| (v, c)).collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        counts.iter().take(HISTOGRAM_LEN).map(|(v, c)| format!("{v}:{c}")).collect::<Vec<_>>().join(",")
    }
}

/// The values of a second: AVC420 pictures count as main stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct QuantSummary {
    pub avc420_pictures: u64,
    pub avc444_pictures: u64,
    pub main: StreamQuant,
    pub aux: StreamQuant,
    /// Graphics frames in which more than one main-stream rectangle met the trigger.
    pub multi_trigger_frames: u64,
}

/// The adapter's side: collects pictures and frames, and logs a summary at most once a second.
#[derive(Debug, Default)]
pub(crate) struct QuantStats {
    every: EverySecond<QuantSummary>,
    /// Main-stream trigger rectangles in the current graphics frame.
    frame_triggers: u64,
    /// An H.264 picture arrived in the current graphics frame.
    frame_pictures: bool,
}

impl QuantStats {
    /// Whether the summaries are logged at all; when not, nothing need be collected.
    pub(crate) fn enabled() -> bool {
        tracing::enabled!(target: FRAMES_TARGET, tracing::Level::DEBUG)
    }

    pub(crate) fn avc420(&mut self, now: Instant, rects: impl IntoIterator<Item = RectQuant>) {
        self.frame_pictures = true;
        let triggers = &mut self.frame_triggers;
        self.every.record(now, |s| {
            s.avc420_pictures += 1;
            *triggers += s.main.add_picture(rects);
        });
    }

    /// One AVC444 update; `None` for a stream the update does not carry.
    pub(crate) fn avc444(
        &mut self,
        now: Instant,
        main: Option<impl IntoIterator<Item = RectQuant>>,
        aux: Option<impl IntoIterator<Item = RectQuant>>,
    ) {
        self.frame_pictures = true;
        let triggers = &mut self.frame_triggers;
        self.every.record(now, |s| {
            s.avc444_pictures += 1;
            if let Some(main) = main {
                *triggers += s.main.add_picture(main);
            }
            if let Some(aux) = aux {
                s.aux.add_picture(aux);
            }
        });
    }

    /// Closes the current graphics frame; returns the second's summary and the time it covered
    /// when it is due.
    pub(crate) fn end_frame(&mut self, now: Instant) -> Option<(QuantSummary, Duration)> {
        let pictures = std::mem::take(&mut self.frame_pictures);
        if pictures && std::mem::take(&mut self.frame_triggers) > 1 {
            self.every.record(now, |s| s.multi_trigger_frames += 1);
        }
        self.frame_triggers = 0;
        self.every.take_due(now)
    }

    /// [`QuantStats::end_frame`], logging the summary when it is due.
    pub(crate) fn end_frame_and_log(&mut self, now: Instant) {
        if let Some((summary, window)) = self.end_frame(now) {
            log(&summary, window);
        }
    }
}

fn log(s: &QuantSummary, window: Duration) {
    let (m, a) = (&s.main, &s.aux);
    tracing::debug!(
        target: FRAMES_TARGET,
        window_ms = window.as_millis(),
        avc420_pictures = s.avc420_pictures,
        avc444_pictures = s.avc444_pictures,
        multi_trigger_frames = s.multi_trigger_frames,
        main_pictures = m.pictures,
        main_trigger_pictures = m.trigger_pictures,
        main_rects = m.rects,
        main_qp_min = m.qp_min.unwrap_or(0),
        main_qp_max = m.qp_max.unwrap_or(0),
        main_qp_sum = m.qp_sum,
        main_qp_ge30_rects = m.qp_high_rects,
        main_quality_odd_rects = m.quality_odd_rects,
        main_trigger_rects = m.trigger_rects,
        main_progressive_rects = m.progressive_rects,
        main_quality_min = m.quality_min.unwrap_or(0),
        main_quality_max = m.quality_max.unwrap_or(0),
        main_quality_hist = %m.quality_histogram(),
        main_trigger_area = m.trigger_area,
        main_trigger_largest_w = m.trigger_largest.0,
        main_trigger_largest_h = m.trigger_largest.1,
        aux_pictures = a.pictures,
        aux_trigger_pictures = a.trigger_pictures,
        aux_rects = a.rects,
        aux_qp_min = a.qp_min.unwrap_or(0),
        aux_qp_max = a.qp_max.unwrap_or(0),
        aux_qp_sum = a.qp_sum,
        aux_qp_ge30_rects = a.qp_high_rects,
        aux_quality_odd_rects = a.quality_odd_rects,
        aux_trigger_rects = a.trigger_rects,
        aux_progressive_rects = a.progressive_rects,
        aux_quality_min = a.quality_min.unwrap_or(0),
        aux_quality_max = a.quality_max.unwrap_or(0),
        aux_quality_hist = %a.quality_histogram(),
        aux_trigger_area = a.trigger_area,
        aux_trigger_largest_w = a.trigger_largest.0,
        aux_trigger_largest_h = a.trigger_largest.1,
        "Quant quality"
    );
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn rq(width: u16, height: u16, qp: u8, progressive: bool, quality: u8) -> RectQuant {
        RectQuant { width, height, qp, progressive, quality }
    }

    #[test]
    fn the_trigger_needs_an_odd_quality_and_a_qp_of_at_least_30() {
        assert!(rq(1, 1, 30, false, 1).triggers());
        assert!(rq(1, 1, 63, false, 255).triggers());
        assert!(!rq(1, 1, 29, false, 1).triggers());
        assert!(!rq(1, 1, 30, false, 100).triggers());
        assert!(!rq(1, 1, 51, true, 0).triggers());
        assert!(!rq(1, 1, 0, false, 99).triggers());
    }

    #[test]
    fn a_stream_keeps_counts_extremes_and_the_trigger_area() {
        let mut s = StreamQuant::default();
        let triggered = s.add_picture([
            rq(64, 64, 22, false, 100),
            rq(10, 20, 30, true, 99),  // trigger, 200 px
            rq(32, 8, 31, false, 100), // high QP, even quality
            rq(16, 16, 40, false, 1),  // trigger, 256 px, the largest
            rq(4, 4, 12, false, 99),   // odd quality, low QP
        ]);
        assert_eq!(triggered, 2);
        s.add_picture([]);

        assert_eq!((s.pictures, s.trigger_pictures, s.rects), (2, 1, 5));
        assert_eq!((s.qp_min, s.qp_max, s.qp_sum), (Some(12), Some(40), 22 + 30 + 31 + 40 + 12));
        assert_eq!((s.qp_high_rects, s.quality_odd_rects, s.trigger_rects), (3, 3, 2));
        assert_eq!(s.progressive_rects, 1);
        assert_eq!((s.quality_min, s.quality_max), (Some(1), Some(100)));
        assert_eq!(s.trigger_area, 200 + 256);
        assert_eq!(s.trigger_largest, (16, 16));
        assert_eq!(s.quality_histogram(), "99:2,100:2,1:1");
    }

    #[test]
    fn the_histogram_keeps_the_eight_most_frequent_values() {
        let mut s = StreamQuant::default();
        let rects: Vec<RectQuant> = (0..10u8).flat_map(|q| std::iter::repeat_n(rq(1, 1, 22, false, q), usize::from(q) + 1)).collect();
        s.add_picture(rects);
        assert_eq!(s.quality_histogram(), "9:10,8:9,7:8,6:7,5:6,4:5,3:4,2:3");
        assert_eq!(StreamQuant::default().quality_histogram(), "");
    }

    #[test]
    fn avc420_counts_as_main_and_avc444_streams_apart() {
        let start = Instant::now();
        let mut stats = QuantStats::default();
        stats.avc420(start, [rq(8, 8, 35, false, 1)]);
        stats.end_frame(start);
        stats.avc444(start, Some([rq(8, 8, 22, false, 100)]), Some([rq(8, 8, 40, true, 3), rq(2, 2, 40, false, 3)]));
        stats.end_frame(start);
        stats.avc444(start, None::<[RectQuant; 0]>, Some([rq(8, 8, 22, false, 100)]));

        let (s, _) = stats.end_frame(start + Duration::from_secs(1)).unwrap();
        assert_eq!((s.avc420_pictures, s.avc444_pictures), (1, 2));
        assert_eq!((s.main.pictures, s.main.rects, s.main.trigger_rects), (2, 2, 1));
        assert_eq!((s.aux.pictures, s.aux.rects, s.aux.trigger_rects, s.aux.trigger_pictures), (2, 3, 2, 1));
        // Aux trigger rectangles do not make a frame a multi-trigger frame.
        assert_eq!(s.multi_trigger_frames, 0);
    }

    #[test]
    fn a_frame_with_more_than_one_main_trigger_rectangle_is_counted() {
        let start = Instant::now();
        let mut stats = QuantStats::default();
        // Two triggers in one picture.
        stats.avc444(start, Some([rq(4, 4, 30, false, 1), rq(4, 4, 30, false, 1)]), None::<[RectQuant; 0]>);
        assert!(stats.end_frame(start).is_none());
        // Two pictures in one frame with one trigger each.
        stats.avc420(start, [rq(4, 4, 30, false, 1)]);
        stats.avc420(start, [rq(4, 4, 22, false, 1), rq(4, 4, 30, false, 3)]);
        stats.end_frame(start);
        // One trigger only.
        stats.avc420(start, [rq(4, 4, 30, false, 1), rq(4, 4, 29, false, 1)]);
        stats.end_frame(start);
        // A frame without pictures.
        stats.end_frame(start);

        let (s, _) = stats.end_frame(start + Duration::from_secs(1)).unwrap();
        assert_eq!(s.multi_trigger_frames, 2);
        assert_eq!(s.main.trigger_rects, 5);
    }

    #[test]
    fn the_summary_starts_over_each_second_and_skips_a_second_without_pictures() {
        let start = Instant::now();
        let mut stats = QuantStats::default();
        // Frames without pictures start no second.
        assert!(stats.end_frame(start).is_none());
        assert!(stats.end_frame(start + Duration::from_secs(2)).is_none());

        stats.avc420(start, [rq(4, 4, 30, false, 1), rq(4, 4, 30, false, 1)]);
        assert!(stats.end_frame(start + Duration::from_millis(999)).is_none());
        let (first, window) = stats.end_frame(start + Duration::from_secs(1)).unwrap();
        assert_eq!(window, Duration::from_secs(1));
        assert_eq!((first.main.rects, first.multi_trigger_frames), (2, 1));

        // Nothing is due for the quiet seconds that follow.
        assert!(stats.end_frame(start + Duration::from_secs(3)).is_none());

        let later = start + Duration::from_secs(4);
        stats.avc420(later, [rq(2, 2, 10, false, 100)]);
        let (second, _) = stats.end_frame(later + Duration::from_secs(1)).unwrap();
        assert_eq!(second.avc420_pictures, 1);
        assert_eq!((second.main.rects, second.main.trigger_rects, second.main.qp_min), (1, 0, Some(10)));
        assert_eq!(second.multi_trigger_frames, 0);
        assert_eq!(second.main.trigger_largest, (0, 0));
    }
}
