//! The last two minutes of the connection's numbers, one sample a second, for the info panel's
//! graphs. Taken for the whole session whether or not the panel is open (`App` calls `record` once
//! a second while a session exists), so the panel shows the past the moment it opens.
//!
//! A sample is `None` when there is no value that second: the session is down (a reconnect, or the
//! picture being restored after a device reset), the number is unknown (no UDP tunnel, no OS
//! statistics), or nothing happened that it could be measured on (no picture decoded). Seconds
//! the session was down are also remembered on their own, so a graph can mark where an outage
//! began; a value that is merely missing only breaks the line.
//!
//! Pure and clock-driven (`now` is passed in). Fixed-size rings: nothing is allocated per sample,
//! and a graph is built by copying them.

use std::time::{Duration, Instant};

use rmstsc_session::UdpTraffic;

use crate::graph::{Graph, Mark, SAMPLES, Tone, Trace, Unit};

/// The last `SAMPLES` values pushed, oldest first.
#[derive(Clone, Copy, Debug)]
pub struct Ring<T: Copy> {
    values: [T; SAMPLES],
    /// Where the next value goes.
    next: usize,
    len: usize,
    /// What the slots before the first value read as.
    empty: T,
}

impl<T: Copy> Ring<T> {
    pub fn new(empty: T) -> Self {
        Self { values: [empty; SAMPLES], next: 0, len: 0, empty }
    }

    pub fn push(&mut self, value: T) {
        self.values[self.next] = value;
        self.next = (self.next + 1) % SAMPLES;
        self.len = (self.len + 1).min(SAMPLES);
    }

    /// The values pushed, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = T> + '_ {
        let start = (self.next + SAMPLES - self.len) % SAMPLES;
        (0..self.len).map(move |i| self.values[(start + i) % SAMPLES])
    }

    /// The newest value.
    pub fn latest(&self) -> Option<T> {
        (self.len > 0).then(|| self.values[(self.next + SAMPLES - 1) % SAMPLES])
    }

    /// All `SAMPLES` slots, oldest first, the newest last; slots before the first value read as
    /// `empty`. Graphs draw slot `i` at the same place whatever the ring holds.
    pub fn window(&self) -> [T; SAMPLES] {
        let mut out = [self.empty; SAMPLES];
        for (slot, value) in out[SAMPLES - self.len..].iter_mut().zip(self.iter()) {
            *slot = value;
        }
        out
    }
}

/// A ring of samples that remembers whether it ever had a value (a graph is shown only then).
#[derive(Clone, Copy, Debug)]
pub struct Series {
    ring: Ring<Option<f32>>,
    ever: bool,
}

impl Default for Series {
    fn default() -> Self {
        Self { ring: Ring::new(None), ever: false }
    }
}

impl Series {
    pub fn push(&mut self, value: Option<f32>) {
        self.ever |= value.is_some();
        self.ring.push(value);
    }

    pub fn ever(&self) -> bool {
        self.ever
    }

    /// The newest sample's value.
    pub fn latest(&self) -> Option<f32> {
        self.ring.latest().flatten()
    }

    pub fn window(&self) -> [Option<f32>; SAMPLES] {
        self.ring.window()
    }
}

/// The rate of a growing counter between two readings, per second. A counter that is unknown
/// gives no rate and forgets the last reading; one that fell belongs to a new connection or
/// tunnel (counted from zero again): no rate that time, neither negative nor huge, and the next
/// reading measures from it.
#[derive(Clone, Copy, Debug, Default)]
pub struct CounterRate {
    last: Option<(Instant, u64)>,
}

impl CounterRate {
    pub fn rate(&mut self, now: Instant, value: Option<u64>) -> Option<f64> {
        let Some(value) = value else {
            self.last = None;
            return None;
        };
        let last = self.last.replace((now, value));
        let (then, before) = last?;
        let elapsed = now.saturating_duration_since(then).as_secs_f64();
        if value < before || elapsed <= 0.0 {
            return None;
        }
        Some((value - before) as f64 / elapsed)
    }
}

/// The average of a running total over a running count between two readings (decoder time per
/// picture): none when nothing was counted in between, or when the totals fell (a new session).
#[derive(Clone, Copy, Debug, Default)]
pub struct AverageRate {
    last: Option<(Duration, u64)>,
}

impl AverageRate {
    pub fn average(&mut self, totals: Option<(Duration, u64)>) -> Option<Duration> {
        let Some((total, count)) = totals else {
            self.last = None;
            return None;
        };
        let (before, before_count) = self.last.replace((total, count))?;
        if count <= before_count || total < before {
            return None;
        }
        let n = u32::try_from(count - before_count).unwrap_or(u32::MAX);
        Some((total - before) / n)
    }
}

/// The numbers read for one second while connected; `None` where not known.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reading {
    /// The session socket's smoothed round trip and its byte counters (in, out), from the OS.
    pub tcp: Option<(Duration, u64, u64)>,
    /// The QUIC connection's smoothed round trip and its byte counters (in, out), while the
    /// session runs inside QUIC (then there is no TCP socket).
    pub quic: Option<(Duration, u64, u64)>,
    /// The UDP transport's smoothed round trip, while a tunnel is up.
    pub udp_round_trip: Option<Duration>,
    /// The UDP transport's traffic, while a tunnel is up.
    pub udp: Option<UdpTraffic>,
    /// Frames drawn per second (the last complete second).
    pub frame_rate: Option<f32>,
    /// The decoder's running time and the running count it is averaged over.
    pub decode: Option<(Duration, u64)>,
}

/// What the session was doing in the second being recorded.
#[derive(Clone, Copy, Debug)]
pub enum Moment {
    /// Not connected yet (the first connection), or the window missed the second.
    Waiting,
    /// Reconnecting, or restoring the picture after a device reset: an outage.
    Down,
    Connected(Reading),
}

fn millis(d: Duration) -> f32 {
    d.as_secs_f32() * 1000.0
}

/// Two minutes of the session's numbers.
#[derive(Clone, Debug, Default)]
pub struct History {
    pub round_trip_udp: Series,
    pub round_trip_tcp: Series,
    pub round_trip_quic: Series,
    /// Bits per second over TCP and UDP together, and over UDP alone.
    pub receiving: Series,
    pub sending: Series,
    pub receiving_udp: Series,
    pub sending_udp: Series,
    /// UDP data packets sent again, per second.
    pub retransmits: Series,
    pub frame_rate: Series,
    /// Milliseconds per decoded picture, averaged over the second.
    pub decode_time: Series,
    down: Option<Ring<bool>>,
    tcp_in: CounterRate,
    tcp_out: CounterRate,
    udp_in: CounterRate,
    udp_out: CounterRate,
    udp_retransmits: CounterRate,
    decode: AverageRate,
}

impl History {
    /// Records one second.
    pub fn record(&mut self, now: Instant, moment: Moment) {
        let reading = match moment {
            Moment::Connected(reading) => Some(reading),
            Moment::Waiting | Moment::Down => None,
        };
        let r = reading.unwrap_or_default();
        // The session's own connection: the TCP socket, or the QUIC connection in its place.
        let connection = r.tcp.or(r.quic);
        let tcp_in = self.tcp_in.rate(now, connection.map(|t| t.1));
        let tcp_out = self.tcp_out.rate(now, connection.map(|t| t.2));
        let udp_in = self.udp_in.rate(now, r.udp.map(|u| u.bytes_received));
        let udp_out = self.udp_out.rate(now, r.udp.map(|u| u.bytes_sent));
        let retransmits = self.udp_retransmits.rate(now, r.udp.map(|u| u.retransmits));
        let decode = self.decode.average(r.decode);
        let bits = |bytes_per_second: f64| (bytes_per_second * 8.0) as f32;
        // The totals need the TCP side; UDP adds to it while a tunnel is up.
        let total = |tcp: Option<f64>, udp: Option<f64>| tcp.map(|t| bits(t + udp.unwrap_or(0.0)));
        self.round_trip_tcp.push(r.tcp.map(|t| millis(t.0)));
        self.round_trip_udp.push(r.udp_round_trip.map(millis));
        self.round_trip_quic.push(r.quic.map(|q| millis(q.0)));
        self.receiving.push(total(tcp_in, udp_in));
        self.sending.push(total(tcp_out, udp_out));
        self.receiving_udp.push(udp_in.map(bits));
        self.sending_udp.push(udp_out.map(bits));
        self.retransmits.push(retransmits.map(|r| r as f32));
        self.frame_rate.push(r.frame_rate);
        self.decode_time.push(decode.map(millis));
        self.down.get_or_insert_with(|| Ring::new(false)).push(matches!(moment, Moment::Down));
    }

    fn down(&self) -> [bool; SAMPLES] {
        self.down.as_ref().map_or([false; SAMPLES], Ring::window)
    }

    fn graph(&self, unit: Unit, traces: [Option<Trace>; 3]) -> Graph {
        Graph { unit, traces, down: self.down() }
    }

    /// Round trip: UDP's and TCP's smoothed values, each line only once it had a value; `None`
    /// while neither had one.
    pub fn round_trip_graph(&self) -> Option<Graph> {
        let udp = self.round_trip_udp.ever().then(|| line("UDP", Tone::Accent, &self.round_trip_udp));
        let tcp = self.round_trip_tcp.ever().then(|| line("TCP", Tone::Secondary, &self.round_trip_tcp));
        let quic = self.round_trip_quic.ever().then(|| line("QUIC", Tone::Accent, &self.round_trip_quic));
        (udp.is_some() || tcp.is_some() || quic.is_some()).then(|| self.graph(Unit::Millis, [udp, tcp, quic]))
    }

    /// Traffic: receiving and sending in total as lines, and what UDP receives as a faint area
    /// under them (always part of the receiving total, so it reads as its share).
    pub fn traffic_graph(&self) -> Option<Graph> {
        if !self.receiving.ever() && !self.sending.ever() {
            return None;
        }
        let udp = self.receiving_udp.ever().then(|| Trace { legend: "UDP in", tone: Tone::Accent, mark: Mark::Area, samples: self.receiving_udp.window() });
        Some(self.graph(Unit::BitsPerSecond, [Some(line("in", Tone::Accent, &self.receiving)), Some(line("out", Tone::Secondary, &self.sending)), udp]))
    }

    pub fn retransmit_graph(&self) -> Option<Graph> {
        self.retransmits.ever().then(|| {
            let bars = Trace { legend: "", tone: Tone::Accent, mark: Mark::Bars, samples: self.retransmits.window() };
            self.graph(Unit::PerSecond, [Some(bars), None, None])
        })
    }

    pub fn frame_rate_graph(&self) -> Option<Graph> {
        self.frame_rate.ever().then(|| self.graph(Unit::PerSecond, [Some(line("", Tone::Accent, &self.frame_rate)), None, None]))
    }

    pub fn decode_time_graph(&self) -> Option<Graph> {
        self.decode_time.ever().then(|| self.graph(Unit::Millis, [Some(line("", Tone::Accent, &self.decode_time)), None, None]))
    }
}

fn line(legend: &'static str, tone: Tone, series: &Series) -> Trace {
    Trace { legend, tone, mark: Mark::Line, samples: series.window() }
}

/// "3 /s (1204 in total)", or "… (1204 in total)" while the first second is measured.
pub fn format_retransmits(per_second: Option<f32>, total: u64) -> String {
    format!("{} ({total} in total)", crate::stats::format_rate(per_second))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn a_ring_fills_in_order() {
        let mut ring = Ring::new(None);
        assert_eq!(ring.iter().count(), 0);
        assert_eq!(ring.latest(), None);
        for v in 1..=3 {
            ring.push(Some(v));
        }
        assert_eq!(ring.iter().collect::<Vec<_>>(), vec![Some(1), Some(2), Some(3)]);
        assert_eq!(ring.latest(), Some(Some(3)));
        // The window puts the newest last and leaves the older slots empty.
        let window = ring.window();
        assert_eq!(&window[SAMPLES - 3..], &[Some(1), Some(2), Some(3)]);
        assert!(window[..SAMPLES - 3].iter().all(Option::is_none));
    }

    #[test]
    fn a_full_ring_keeps_the_newest_120_in_order() {
        let mut ring = Ring::new(0);
        for v in 1..=(SAMPLES as i32 + 50) {
            ring.push(v);
        }
        assert_eq!(ring.iter().count(), SAMPLES);
        let kept: Vec<i32> = ring.iter().collect();
        assert_eq!(kept.first(), Some(&51));
        assert_eq!(kept.last(), Some(&(SAMPLES as i32 + 50)));
        assert!(kept.windows(2).all(|w| w[1] == w[0] + 1), "oldest first, nothing out of order");
        assert_eq!(ring.window().to_vec(), kept);
    }

    #[test]
    fn missing_samples_stay_as_gaps() {
        let mut series = Series::default();
        assert!(!series.ever());
        series.push(None);
        assert!(!series.ever(), "only a value counts");
        series.push(Some(4.0));
        series.push(None);
        series.push(Some(5.0));
        assert!(series.ever());
        assert_eq!(&series.window()[SAMPLES - 4..], &[None, Some(4.0), None, Some(5.0)]);
        series.push(None);
        assert_eq!(series.latest(), None);
    }

    #[test]
    fn a_counter_gives_its_rate_per_second() {
        let t = Instant::now();
        let mut rate = CounterRate::default();
        assert_eq!(rate.rate(t, Some(1_000)), None, "one reading is no rate");
        assert_eq!(rate.rate(at(t, 1000), Some(4_000)), Some(3_000.0));
        assert_eq!(rate.rate(at(t, 1500), Some(5_000)), Some(2_000.0), "over the time that passed");
        assert_eq!(rate.rate(at(t, 2500), Some(5_000)), Some(0.0));
    }

    #[test]
    fn a_counter_that_falls_is_a_new_transport_and_gives_a_gap_not_a_wild_rate() {
        let t = Instant::now();
        let mut rate = CounterRate::default();
        rate.rate(t, Some(50_000_000));
        assert_eq!(rate.rate(at(t, 1000), Some(300)), None);
        // The new counter is measured from its own start.
        assert_eq!(rate.rate(at(t, 2000), Some(1_300)), Some(1_000.0));
    }

    #[test]
    fn an_unknown_counter_gives_no_rate_and_starts_over() {
        let t = Instant::now();
        let mut rate = CounterRate::default();
        rate.rate(t, Some(100));
        assert_eq!(rate.rate(at(t, 1000), None), None);
        assert_eq!(rate.rate(at(t, 2000), Some(10_000)), None, "no reading to measure from");
        assert_eq!(rate.rate(at(t, 3000), Some(12_000)), Some(2_000.0));
        // The same instant twice: no division by zero.
        assert_eq!(rate.rate(at(t, 3000), Some(13_000)), None);
    }

    #[test]
    fn decode_time_is_averaged_over_what_was_decoded_that_second() {
        let ms = Duration::from_millis;
        let mut average = AverageRate::default();
        assert_eq!(average.average(Some((ms(100), 50))), None);
        assert_eq!(average.average(Some((ms(130), 60))), Some(ms(3)));
        assert_eq!(average.average(Some((ms(130), 60))), None, "nothing decoded: no value");
        assert_eq!(average.average(Some((ms(1), 1))), None, "a new session's totals");
        assert_eq!(average.average(Some((ms(5), 3))), Some(ms(2)));
        assert_eq!(average.average(None), None);
    }

    fn reading(tcp_in: u64, udp: Option<UdpTraffic>) -> Moment {
        Moment::Connected(Reading {
            tcp: Some((Duration::from_millis(3), tcp_in, tcp_in / 10)),
            quic: None,
            udp_round_trip: udp.map(|_| Duration::from_micros(2_500)),
            udp,
            frame_rate: Some(60.0),
            decode: None,
        })
    }

    #[test]
    fn traffic_adds_tcp_and_udp_and_keeps_udp_on_its_own() {
        let t = Instant::now();
        let mut h = History::default();
        let udp = |received, retransmits| Some(UdpTraffic { bytes_received: received, bytes_sent: received / 100, retransmits });
        h.record(t, reading(1_000, udp(10_000, 0)));
        h.record(at(t, 1000), reading(2_000, udp(1_010_000, 3)));
        // 1000 B/s over TCP and 1 000 000 B/s over UDP: 8.008 Mbit/s in total.
        assert_eq!(h.receiving.latest(), Some(8_008_000.0));
        assert_eq!(h.receiving_udp.latest(), Some(8_000_000.0));
        assert_eq!(h.retransmits.latest(), Some(3.0));
        assert_eq!(h.round_trip_udp.latest(), Some(2.5));
        assert_eq!(h.round_trip_tcp.latest(), Some(3.0));
        // The tunnel closes: the totals go on from TCP alone, the UDP series has no value.
        h.record(at(t, 2000), reading(3_000, None));
        assert_eq!(h.receiving.latest(), Some(8_000.0));
        assert_eq!(h.receiving_udp.latest(), None);
        assert_eq!(h.round_trip_udp.latest(), None);
    }

    #[test]
    fn an_outage_records_gaps_and_marks_where_it_began() {
        let t = Instant::now();
        let mut h = History::default();
        h.record(t, reading(1_000, None));
        h.record(at(t, 1000), reading(2_000, None));
        h.record(at(t, 2000), Moment::Down);
        h.record(at(t, 3000), Moment::Down);
        // The new connection's counter started from zero; its first second has no rate.
        h.record(at(t, 4000), reading(100, None));
        h.record(at(t, 5000), reading(1_100, None));
        let receiving = h.receiving.window();
        assert_eq!(&receiving[SAMPLES - 6..], &[None, Some(8_000.0), None, None, None, Some(8_000.0)]);
        let graph = h.traffic_graph().unwrap();
        assert_eq!(&graph.down[SAMPLES - 6..], &[false, false, true, true, false, false]);
        assert_eq!(crate::graph::gap_starts(&graph.down).collect::<Vec<_>>(), vec![SAMPLES - 4]);
        // Waiting is not an outage: no mark.
        h.record(at(t, 6000), Moment::Waiting);
        assert!(!h.traffic_graph().unwrap().down[SAMPLES - 1]);
    }

    #[test]
    fn inside_quic_the_round_trip_and_traffic_are_the_quic_connections() {
        let t = Instant::now();
        let mut h = History::default();
        for s in 0..3 {
            let quic = Some((Duration::from_millis(4), s * 1000, s * 100));
            h.record(at(t, s * 1000), Moment::Connected(Reading { quic, frame_rate: Some(60.0), ..Reading::default() }));
        }
        assert_eq!(h.round_trip_quic.latest(), Some(4.0));
        assert_eq!(h.round_trip_tcp.latest(), None);
        assert_eq!(h.receiving.latest(), Some(8_000.0), "1000 B/s inside QUIC");
        let round_trip = h.round_trip_graph().unwrap();
        assert_eq!(round_trip.traces().map(|t| t.legend).collect::<Vec<_>>(), vec!["QUIC"]);
    }

    #[test]
    fn a_graph_is_left_out_for_a_series_that_never_had_a_value() {
        let t = Instant::now();
        let mut h = History::default();
        assert!(h.round_trip_graph().is_none() && h.traffic_graph().is_none() && h.frame_rate_graph().is_none());
        // Connected over TCP only, with nothing decoded.
        for s in 0..3 {
            h.record(at(t, s * 1000), reading(s * 1000, None));
        }
        assert!(h.retransmit_graph().is_none(), "no UDP tunnel");
        assert!(h.decode_time_graph().is_none(), "no picture decoded");
        let round_trip = h.round_trip_graph().unwrap();
        assert_eq!(round_trip.traces().map(|t| t.legend).collect::<Vec<_>>(), vec!["TCP"], "no UDP line without a tunnel");
        let traffic = h.traffic_graph().unwrap();
        assert_eq!(traffic.traces().map(|t| t.mark).collect::<Vec<_>>(), vec![Mark::Line, Mark::Line], "no UDP area");
        assert!(h.frame_rate_graph().is_some());
    }

    #[test]
    fn graphs_carry_their_units_and_legends() {
        let t = Instant::now();
        let mut h = History::default();
        let udp = Some(UdpTraffic { bytes_received: 0, bytes_sent: 0, retransmits: 0 });
        h.record(t, reading(0, udp));
        h.record(at(t, 1000), reading(1_000, udp));
        let round_trip = h.round_trip_graph().unwrap();
        assert_eq!(round_trip.unit, Unit::Millis);
        assert_eq!(round_trip.traces().map(|t| (t.legend, t.tone)).collect::<Vec<_>>(), vec![("UDP", Tone::Accent), ("TCP", Tone::Secondary)]);
        let traffic = h.traffic_graph().unwrap();
        assert_eq!(traffic.unit, Unit::BitsPerSecond);
        assert_eq!(traffic.traces().map(|t| (t.legend, t.mark)).collect::<Vec<_>>(), vec![("in", Mark::Line), ("out", Mark::Line), ("UDP in", Mark::Area)]);
        let retransmits = h.retransmit_graph().unwrap();
        assert_eq!((retransmits.unit, retransmits.traces().next().unwrap().mark), (Unit::PerSecond, Mark::Bars));
        assert_eq!(h.frame_rate_graph().unwrap().unit, Unit::PerSecond);
    }

    #[test]
    fn the_retransmit_row_reads_like_the_other_rates() {
        assert_eq!(format_retransmits(Some(3.0), 1204), "3 /s (1204 in total)");
        assert_eq!(format_retransmits(None, 0), "… (0 in total)");
    }
}
