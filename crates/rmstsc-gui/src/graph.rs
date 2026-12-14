//! The connection-info panel's small time graphs: plain data (`Graph`, built by `crate::history`),
//! the arithmetic that places it in a rectangle, and the drawing with egui's painter. The panel
//! (`crate::ui`) draws a graph under the row it belongs to; nothing here knows the session.
//!
//! Every graph covers the same window, `SAMPLES` seconds with the newest at the right edge. The y
//! axis starts at zero and reaches the window's highest value, or the graph's minimum range when
//! that is higher, so a flat 2 ms line stays a flat line low in the graph instead of noise
//! stretched over its whole height.

use egui::{Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, Vec2};

use crate::style;

/// Samples a graph holds: one per second, two minutes.
pub const SAMPLES: usize = 120;

/// What a graph's numbers are, for its label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Millis,
    BitsPerSecond,
    PerSecond,
}

impl Unit {
    /// The smallest range the y axis covers: 10 ms, 100 kbit/s, 10 /s.
    pub fn min_range(self) -> f32 {
        match self {
            Unit::Millis => 10.0,
            Unit::BitsPerSecond => 100_000.0,
            Unit::PerSecond => 10.0,
        }
    }
}

/// How a trace is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// A line through the samples, broken where a sample is missing.
    Line,
    /// Filled from the baseline up to each sample, faint, behind the lines.
    Area,
    /// A bar per sample.
    Bars,
}

/// Which palette colour a trace takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Accent,
    Secondary,
}

/// One series of a graph, oldest sample first (`None`: no value that second).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Trace {
    /// Its name in the legend; empty for a graph's only trace.
    pub legend: &'static str,
    pub tone: Tone,
    pub mark: Mark,
    pub samples: [Option<f32>; SAMPLES],
}

/// A graph: up to three traces over the same seconds, and where the session was down.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Graph {
    pub unit: Unit,
    pub traces: [Option<Trace>; 3],
    /// The seconds the session was down (reconnecting, or restoring the picture after a device
    /// reset); a mark is drawn where each such stretch begins.
    pub down: [bool; SAMPLES],
}

impl Graph {
    pub fn traces(&self) -> impl Iterator<Item = &Trace> {
        self.traces.iter().flatten()
    }

    /// The highest value of the window, over every trace.
    pub fn peak(&self) -> Option<f32> {
        self.traces().flat_map(|t| t.samples.iter().flatten().copied()).reduce(f32::max)
    }

    /// The top of the y axis.
    pub fn ceiling(&self) -> f32 {
        ceiling(self.peak(), self.unit.min_range())
    }

    /// "max 12 ms", or `None` while the window holds no value.
    pub fn peak_label(&self) -> Option<String> {
        self.peak().map(|peak| format!("max {}", format_value(self.unit, peak)))
    }
}

/// The top of the y axis: the window's highest value, or `min_range` when that is higher (or
/// there is no value).
pub fn ceiling(peak: Option<f32>, min_range: f32) -> f32 {
    peak.map_or(min_range, |peak| peak.max(min_range))
}

/// A value with its unit, written the way the panel's rows write it: "3.2 ms", "12 ms",
/// "850 kbit/s", "12.4 Mbit/s", "3 /s".
pub fn format_value(unit: Unit, value: f32) -> String {
    match unit {
        Unit::Millis => crate::stats::format_round_trip(std::time::Duration::from_secs_f64(f64::from(value.max(0.0)) / 1000.0)),
        Unit::BitsPerSecond => crate::stats::format_bit_rate(Some(f64::from(value) / 8.0)),
        Unit::PerSecond => crate::stats::format_rate(Some(value)),
    }
}

/// The x of sample `index` in `rect`: the oldest at the left edge, the newest at the right.
pub fn x_of(index: usize, rect: Rect) -> f32 {
    rect.left() + rect.width() * index as f32 / (SAMPLES - 1) as f32
}

/// The y of `value` in `rect` with the axis from zero (the bottom) to `ceiling` (the top); values
/// outside are held at the edges.
pub fn y_of(value: f32, rect: Rect, ceiling: f32) -> f32 {
    let share = if ceiling > 0.0 { (value / ceiling).clamp(0.0, 1.0) } else { 0.0 };
    rect.bottom() - share * rect.height()
}

/// The pieces of a line through `samples` in `rect`: a segment between each two neighbouring
/// samples that both have a value, never across a missing one, and a sample whose neighbours both
/// lack one as a segment from the point to itself (drawn as a dot).
pub fn segments(samples: &[Option<f32>; SAMPLES], rect: Rect, ceiling: f32) -> impl Iterator<Item = (Pos2, Pos2)> + '_ {
    let point = move |i: usize| samples[i].map(|v| Pos2::new(x_of(i, rect), y_of(v, rect, ceiling)));
    (0..SAMPLES).filter_map(move |i| {
        let here = point(i)?;
        match i.checked_add(1).filter(|&n| n < SAMPLES).and_then(point) {
            Some(next) => Some((here, next)),
            // The end of a run: a dot only when the run is this one sample.
            None => i.checked_sub(1).and_then(point).is_none().then_some((here, here)),
        }
    })
}

/// The samples where a stretch of downtime begins (the first down second after one that was not).
pub fn gap_starts(down: &[bool; SAMPLES]) -> impl Iterator<Item = usize> + '_ {
    (1..SAMPLES).filter(|&i| down[i] && !down[i - 1])
}

/// Height of a full-width graph's plot, and of the smaller ones the overview shows two abreast.
pub const PLOT: f32 = 52.0;
pub const SMALL_PLOT: f32 = 40.0;
/// The strip above the plot that holds the highest value and the legend, so no label covers a
/// line: a trace at the window's highest value runs along the plot's top edge.
const LABELS: f32 = 12.0;
/// Height of the time axis under a graph.
pub const AXIS: f32 = 12.0;

/// Size of a graph with a plot `plot` points high: the strip for its labels, then the plot.
pub fn height(plot: f32) -> f32 {
    LABELS + plot
}
/// How much of its colour an area keeps, mixed with the panel's.
const AREA_SHARE: f32 = 0.3;

fn colour(tone: Tone, p: &style::Palette) -> Color32 {
    match tone {
        Tone::Accent => p.accent,
        Tone::Secondary => p.text_secondary,
    }
}

/// Where the traces are drawn in a graph's rectangle: everything below the labels' strip, less a
/// point at the top and the bottom.
pub fn plot_rect(rect: Rect) -> Rect {
    Rect::from_min_max(Pos2::new(rect.left(), rect.top() + LABELS + 1.0), Pos2::new(rect.right(), rect.bottom() - 1.0))
}

/// Draws `graph` in a new rectangle of `ui`, `width` wide, with a plot `plot` points high.
pub fn draw(ui: &mut egui::Ui, graph: &Graph, width: f32, plot: f32) {
    let p = style::current(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height(plot)), Sense::hover());
    let painter = ui.painter_at(rect.expand(1.0));
    // Below the labels' strip, with one point of air at the top and the bottom, so the line's
    // stroke is not cut.
    let plot = plot_rect(rect);
    let ceiling = graph.ceiling();
    // Faint colours are mixed with the panel's own, opaque, so they look the same on every
    // target and in both palettes.
    let faint = |colour: Color32, share: f32| p.card.lerp_to_gamma(colour, share);
    painter.line_segment([plot.left_bottom(), plot.right_bottom()], Stroke::new(1.0, faint(p.text_secondary, 0.35)));
    let step = plot.width() / (SAMPLES - 1) as f32;
    for trace in graph.traces() {
        let tone = colour(trace.tone, &p);
        match trace.mark {
            Mark::Area => {
                for (i, v) in trace.samples.iter().enumerate() {
                    let Some(v) = *v else { continue };
                    let x = x_of(i, plot);
                    let column = Rect::from_min_max(Pos2::new(x - step / 2.0, y_of(v, plot, ceiling)), Pos2::new(x + step / 2.0, plot.bottom()));
                    painter.rect_filled(column.intersect(plot), CornerRadius::ZERO, faint(tone, AREA_SHARE));
                }
            }
            Mark::Bars => {
                for (i, v) in trace.samples.iter().enumerate() {
                    let Some(v) = (*v).filter(|v| *v > 0.0) else { continue };
                    let x = x_of(i, plot);
                    // At least a point tall, so one retransmit in a busy window still shows.
                    let top = y_of(v, plot, ceiling).min(plot.bottom() - 1.0);
                    let bar = Rect::from_min_max(Pos2::new(x - (step * 0.4).max(0.5), top), Pos2::new(x + (step * 0.4).max(0.5), plot.bottom()));
                    painter.rect_filled(bar, CornerRadius::ZERO, tone);
                }
            }
            Mark::Line => {}
        }
    }
    // Lines over areas and bars; the first trace (accent) on top.
    for trace in graph.traces.iter().rev().flatten().filter(|t| t.mark == Mark::Line) {
        let stroke = Stroke::new(1.5, colour(trace.tone, &p));
        for (a, b) in segments(&trace.samples, plot, ceiling) {
            if a == b {
                painter.circle_filled(a, 1.0, stroke.color);
            } else {
                painter.line_segment([a, b], stroke);
            }
        }
    }
    for i in gap_starts(&graph.down) {
        let x = x_of(i, plot);
        painter.line_segment([Pos2::new(x, plot.top()), Pos2::new(x, rect.bottom())], Stroke::new(1.0, p.danger));
    }
    // The labels, in their strip above the plot.
    let small = FontId::proportional(10.0);
    if let Some(label) = graph.peak_label() {
        let galley = painter.layout_no_wrap(label, small.clone(), p.text_secondary);
        let at = rect.left_top() + Vec2::new(1.0, 0.0);
        painter.galley(at, galley, p.text_secondary);
    }
    // The legend, right-aligned: a swatch in the trace's colour, then its name.
    let named = || graph.traces.iter().rev().flatten().filter(|t| !t.legend.is_empty());
    if named().count() > 1 {
        let mut right = rect.right() - 1.0;
        for trace in named() {
            let galley = painter.layout_no_wrap(trace.legend.to_owned(), small.clone(), p.text_secondary);
            let text_at = Pos2::new(right - galley.size().x, rect.top());
            let swatch_width = 8.0;
            let swatch_left = text_at.x - 2.0 - swatch_width;
            let row = Rect::from_min_max(Pos2::new(swatch_left, rect.top()), Pos2::new(right, rect.top() + galley.size().y));
            let mid = row.center().y;
            let tone = colour(trace.tone, &p);
            match trace.mark {
                Mark::Line => {
                    painter.line_segment([Pos2::new(swatch_left, mid), Pos2::new(swatch_left + swatch_width, mid)], Stroke::new(1.5, tone));
                }
                Mark::Area | Mark::Bars => {
                    let share = if trace.mark == Mark::Area { AREA_SHARE } else { 1.0 };
                    let block = Rect::from_min_max(Pos2::new(swatch_left, mid - 3.0), Pos2::new(swatch_left + swatch_width, mid + 3.0));
                    painter.rect_filled(block, CornerRadius::ZERO, faint(tone, share));
                }
            }
            painter.galley(text_at, galley, p.text_secondary);
            right = swatch_left - 6.0;
        }
    }
}

/// The time axis under a full-width graph, `width` wide: where two minutes ago, one minute ago
/// and now fall on the plot above it.
pub fn time_axis(ui: &mut egui::Ui, width: f32) {
    let p = style::current(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, AXIS), Sense::hover());
    let painter = ui.painter_at(rect);
    let small = FontId::proportional(10.0);
    for (text, align) in [("2 min ago", egui::Align2::LEFT_TOP), ("1 min", egui::Align2::CENTER_TOP), ("now", egui::Align2::RIGHT_TOP)] {
        let at = Pos2::new(rect.left() + rect.width() * align.x().to_factor(), rect.top());
        painter.text(at, align, text, small.clone(), p.text_secondary);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plot_lies_below_the_strip_of_the_labels() {
        let whole = Rect::from_min_size(Pos2::new(10.0, 100.0), Vec2::new(200.0, height(PLOT)));
        let plot = plot_rect(whole);
        // A trace at the window's highest value is drawn at the plot's top: under the labels.
        assert_eq!(y_of(60.0, plot, 60.0), plot.top());
        assert!(plot.top() >= whole.top() + LABELS, "{plot:?}");
        assert_eq!((plot.left(), plot.right()), (whole.left(), whole.right()));
        assert!(plot.bottom() < whole.bottom());
    }

    fn rect() -> Rect {
        // 119 wide, so sample i sits at x = 10 + i; 50 high from y = 100 to 150.
        Rect::from_min_max(Pos2::new(10.0, 100.0), Pos2::new(129.0, 150.0))
    }

    fn samples(values: &[(usize, f32)]) -> [Option<f32>; SAMPLES] {
        let mut s = [None; SAMPLES];
        for &(i, v) in values {
            s[i] = Some(v);
        }
        s
    }

    fn graph(unit: Unit, values: &[(usize, f32)]) -> Graph {
        let trace = Trace { legend: "", tone: Tone::Accent, mark: Mark::Line, samples: samples(values) };
        Graph { unit, traces: [Some(trace), None, None], down: [false; SAMPLES] }
    }

    #[test]
    fn an_empty_series_draws_nothing_and_has_no_label() {
        let empty = [None; SAMPLES];
        assert_eq!(segments(&empty, rect(), 10.0).count(), 0);
        let g = graph(Unit::Millis, &[]);
        assert_eq!(g.peak(), None);
        assert_eq!(g.peak_label(), None);
        assert_eq!(g.ceiling(), 10.0, "the minimum range");
    }

    #[test]
    fn a_single_sample_is_a_dot() {
        let s = samples(&[(119, 5.0)]);
        let pieces: Vec<_> = segments(&s, rect(), 10.0).collect();
        // The newest sample at the right edge, halfway up a 10 ms axis.
        assert_eq!(pieces, vec![(Pos2::new(129.0, 125.0), Pos2::new(129.0, 125.0))]);
    }

    #[test]
    fn a_constant_series_is_one_flat_line_from_its_first_to_its_last_sample() {
        let s = samples(&(0..SAMPLES).map(|i| (i, 2.0)).collect::<Vec<_>>());
        let pieces: Vec<_> = segments(&s, rect(), ceiling(Some(2.0), 10.0)).collect();
        assert_eq!(pieces.len(), SAMPLES - 1);
        assert!(pieces.iter().all(|(a, b)| a.y == 140.0 && b.y == 140.0), "2 ms on a 10 ms axis: a fifth of the way up");
        assert_eq!(pieces[0].0.x, 10.0);
        assert_eq!(pieces[SAMPLES - 2].1.x, 129.0);
    }

    #[test]
    fn the_axis_reaches_a_spike_and_keeps_the_rest_low() {
        let g = graph(Unit::Millis, &[(10, 3.0), (11, 80.0), (12, 3.0)]);
        assert_eq!(g.peak(), Some(80.0));
        assert_eq!(g.ceiling(), 80.0);
        assert_eq!(y_of(80.0, rect(), g.ceiling()), 100.0, "the spike touches the top");
        assert_eq!(y_of(0.0, rect(), g.ceiling()), 150.0, "zero is the bottom");
        assert!((y_of(3.0, rect(), g.ceiling()) - (150.0 - 50.0 * 3.0 / 80.0)).abs() < 1e-4);
    }

    #[test]
    fn small_values_keep_the_minimum_range() {
        assert_eq!(ceiling(Some(2.0), Unit::Millis.min_range()), 10.0);
        assert_eq!(ceiling(Some(30_000.0), Unit::BitsPerSecond.min_range()), 100_000.0);
        assert_eq!(ceiling(Some(1.0), Unit::PerSecond.min_range()), 10.0);
        assert_eq!(ceiling(Some(60.0), Unit::PerSecond.min_range()), 60.0);
        assert_eq!(ceiling(None, 10.0), 10.0);
        // Values below zero or over the top are held at the edges.
        assert_eq!(y_of(-1.0, rect(), 10.0), 150.0);
        assert_eq!(y_of(11.0, rect(), 10.0), 100.0);
    }

    #[test]
    fn gaps_split_the_line_and_it_never_joins_across_one() {
        // 0-2 a run, 3 missing, 4 alone, 5-6 missing, 7-8 a run.
        let s = samples(&[(0, 1.0), (1, 1.0), (2, 1.0), (4, 1.0), (7, 1.0), (8, 1.0)]);
        let pieces: Vec<_> = segments(&s, rect(), 10.0).collect();
        let xs: Vec<(f32, f32)> = pieces.iter().map(|(a, b)| (a.x - 10.0, b.x - 10.0)).collect();
        assert_eq!(xs, vec![(0.0, 1.0), (1.0, 2.0), (4.0, 4.0), (7.0, 8.0)]);
        // No piece spans a missing sample.
        assert!(xs.iter().all(|(a, b)| b - a <= 1.0));
    }

    #[test]
    fn a_mark_shows_where_each_stretch_of_downtime_begins() {
        let mut down = [false; SAMPLES];
        for i in [5, 6, 7, 50, 119] {
            down[i] = true;
        }
        assert_eq!(gap_starts(&down).collect::<Vec<_>>(), vec![5, 50, 119]);
        // Down since before the window: its start is not in the window.
        let mut since_before = [false; SAMPLES];
        since_before[0] = true;
        since_before[1] = true;
        assert_eq!(gap_starts(&since_before).count(), 0);
    }

    #[test]
    fn labels_name_the_windows_highest_value_with_its_unit() {
        assert_eq!(graph(Unit::Millis, &[(0, 3.16), (1, 2.0)]).peak_label().as_deref(), Some("max 3.2 ms"));
        assert_eq!(graph(Unit::Millis, &[(0, 43.0)]).peak_label().as_deref(), Some("max 43 ms"));
        assert_eq!(graph(Unit::BitsPerSecond, &[(0, 850_000.0)]).peak_label().as_deref(), Some("max 850 kbit/s"));
        assert_eq!(graph(Unit::BitsPerSecond, &[(0, 12_400_000.0)]).peak_label().as_deref(), Some("max 12.4 Mbit/s"));
        assert_eq!(graph(Unit::PerSecond, &[(0, 59.6)]).peak_label().as_deref(), Some("max 60 /s"));
        // The peak over every trace of the graph.
        let mut two = graph(Unit::Millis, &[(0, 4.0)]);
        two.traces[1] = Some(Trace { legend: "TCP", tone: Tone::Secondary, mark: Mark::Line, samples: samples(&[(3, 9.0)]) });
        assert_eq!(two.peak_label().as_deref(), Some("max 9.0 ms"));
    }
}
