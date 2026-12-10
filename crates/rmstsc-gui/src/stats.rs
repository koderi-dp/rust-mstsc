//! What the connection-info panel shows: rates counted in the window, data rates from the session
//! socket's byte counters, the session's uptime and its outages. Pure and clock-driven (`now` is
//! passed in), so every number is unit-tested.

use std::time::{Duration, Instant};

/// Events per second over whole one-second windows: the panel shows the last complete window, so
/// the number does not jitter with every frame.
#[derive(Clone, Debug)]
pub struct Rate {
    window_start: Instant,
    count: u32,
    last: Option<f32>,
}

const RATE_WINDOW: Duration = Duration::from_secs(1);

impl Rate {
    pub fn new(now: Instant) -> Self {
        Self { window_start: now, count: 0, last: None }
    }

    pub fn add(&mut self, now: Instant) {
        self.roll(now);
        self.count += 1;
    }

    /// The rate of the last complete window; `None` until one second has passed.
    pub fn per_second(&mut self, now: Instant) -> Option<f32> {
        self.roll(now);
        self.last
    }

    fn roll(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed >= RATE_WINDOW {
            // A long gap (nothing happened) closes as one window, so an idle desktop reads 0.
            self.last = Some(self.count as f32 / elapsed.as_secs_f32());
            self.count = 0;
            self.window_start = now;
        }
    }
}

/// Bytes per second from a growing byte counter, over windows of at least one second, holding the
/// last complete window like `Rate`.
#[derive(Clone, Debug, Default)]
pub struct ByteRate {
    /// When the current window started and the total then.
    window: Option<(Instant, u64)>,
    previous_total: u64,
    last: Option<f64>,
}

impl ByteRate {
    /// Takes the connection's byte total at `now`; returns the rate of the last complete window,
    /// `None` until one has passed.
    pub fn sample(&mut self, now: Instant, total: u64) -> Option<f64> {
        let fell = total < self.previous_total;
        self.previous_total = total;
        let Some((start, start_total)) = self.window.filter(|_| !fell) else {
            // The first sample, or a new connection whose counter started again at zero.
            self.window = Some((now, total));
            self.last = None;
            return None;
        };
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= RATE_WINDOW {
            self.last = Some((total - start_total) as f64 / elapsed.as_secs_f64());
            self.window = Some((now, total));
        }
        self.last
    }
}

/// "12 ms", or "< 1 ms" on a fast local network.
pub fn format_round_trip(d: Duration) -> String {
    if d < Duration::from_millis(1) { "< 1 ms".to_owned() } else { format!("{} ms", d.as_millis()) }
}

/// "850 kbit/s", "12.4 Mbit/s" (decimal units), or "…" while the first second is measured.
pub fn format_bit_rate(bytes_per_second: Option<f64>) -> String {
    let Some(bytes_per_second) = bytes_per_second else { return "…".to_owned() };
    let bits = (bytes_per_second * 8.0).max(0.0);
    let kbits = (bits / 1e3).round();
    // Megabits from where kilobits would round to 1000.
    if kbits < 1000.0 { format!("{kbits} kbit/s") } else { format!("{:.1} Mbit/s", bits / 1e6) }
}

/// "512 B", "34 kB", "34.5 MB", "1.2 GB" (decimal units).
pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let b = bytes as f64;
    let kb = (b / 1e3).round();
    if kb < 1000.0 {
        format!("{kb} kB")
    } else if (b / 1e5).round() < 10_000.0 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.1} GB", b / 1e9)
    }
}

/// Session statistics kept by the window.
#[derive(Clone, Debug)]
pub struct SessionStats {
    connected_since: Option<Instant>,
    down_since: Option<Instant>,
    reconnects: u32,
    last_outage: Option<Duration>,
    /// Changed regions announced by the session (`FrameReady`, one per desktop update).
    pub updates: Rate,
    /// Frames drawn that carried new remote content.
    pub frames: Rate,
    /// Bytes received and sent on the session socket.
    pub received: ByteRate,
    pub sent: ByteRate,
}

impl SessionStats {
    pub fn new(now: Instant) -> Self {
        Self {
            connected_since: None,
            down_since: None,
            reconnects: 0,
            last_outage: None,
            updates: Rate::new(now),
            frames: Rate::new(now),
            received: ByteRate::default(),
            sent: ByteRate::default(),
        }
    }

    pub fn connected(&mut self, now: Instant) {
        if let Some(down) = self.down_since.take() {
            self.reconnects += 1;
            self.last_outage = Some(now.saturating_duration_since(down));
        }
        self.connected_since = Some(now);
    }

    /// The link was lost; repeated calls during one outage keep its start.
    pub fn link_lost(&mut self, now: Instant) {
        if self.connected_since.take().is_some() {
            self.down_since = Some(now);
        }
    }

    /// How long the current connection has been up.
    pub fn connected_for(&self, now: Instant) -> Option<Duration> {
        self.connected_since.map(|since| now.saturating_duration_since(since))
    }

    pub fn reconnects(&self) -> u32 {
        self.reconnects
    }

    pub fn last_outage(&self) -> Option<Duration> {
        self.last_outage
    }
}

/// "45 s", "12 min 05 s", "2 h 03 min".
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min {:02} s", s / 60, s % 60),
        _ => format!("{} h {:02} min", s / 3600, (s % 3600) / 60),
    }
}

/// "None", or "2 (last outage 5.8 s)".
pub fn format_reconnects(count: u32, last_outage: Option<Duration>) -> String {
    match (count, last_outage) {
        (0, _) => "None".to_owned(),
        (n, Some(outage)) => format!("{n} (last outage {:.1} s)", outage.as_secs_f32()),
        (n, None) => n.to_string(),
    }
}

/// "24 /s", or "…" while the first second is measured.
pub fn format_rate(rate: Option<f32>) -> String {
    rate.map_or("…".to_owned(), |r| format!("{} /s", r.round() as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn a_rate_is_unknown_until_a_whole_second_has_passed() {
        let t = Instant::now();
        let mut rate = Rate::new(t);
        rate.add(at(t, 100));
        assert_eq!(rate.per_second(at(t, 900)), None);
    }

    #[test]
    fn a_rate_counts_events_per_second_of_the_last_window() {
        let t = Instant::now();
        let mut rate = Rate::new(t);
        for i in 0..30 {
            rate.add(at(t, i * 33));
        }
        assert_eq!(rate.per_second(at(t, 1000)), Some(30.0));
        // Holds the last complete window while the next one fills.
        rate.add(at(t, 1100));
        assert_eq!(rate.per_second(at(t, 1500)), Some(30.0));
    }

    #[test]
    fn an_idle_desktop_reads_zero() {
        let t = Instant::now();
        let mut rate = Rate::new(t);
        rate.add(at(t, 10));
        assert_eq!(rate.per_second(at(t, 1000)), Some(1.0));
        assert_eq!(rate.per_second(at(t, 5000)), Some(0.0));
    }

    #[test]
    fn a_reconnect_records_the_outage() {
        let t = Instant::now();
        let mut stats = SessionStats::new(t);
        stats.connected(t);
        assert_eq!(stats.connected_for(at(t, 4000)), Some(Duration::from_secs(4)));
        stats.link_lost(at(t, 10_000));
        stats.link_lost(at(t, 12_000)); // the next attempt in the same outage
        assert_eq!(stats.connected_for(at(t, 13_000)), None);
        stats.connected(at(t, 15_800));
        assert_eq!(stats.reconnects(), 1);
        assert_eq!(stats.last_outage(), Some(Duration::from_millis(5800)));
        assert_eq!(stats.connected_for(at(t, 16_800)), Some(Duration::from_secs(1)));
    }

    #[test]
    fn the_first_connection_is_not_a_reconnect() {
        let t = Instant::now();
        let mut stats = SessionStats::new(t);
        stats.link_lost(t); // failed first attempts: nothing was up yet
        stats.connected(at(t, 3000));
        assert_eq!(stats.reconnects(), 0);
        assert_eq!(stats.last_outage(), None);
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(format_duration(Duration::from_secs(45)), "45 s");
        assert_eq!(format_duration(Duration::from_secs(725)), "12 min 05 s");
        assert_eq!(format_duration(Duration::from_secs(7380)), "2 h 03 min");
    }

    #[test]
    fn a_byte_rate_is_unknown_until_a_whole_second_has_passed() {
        let t = Instant::now();
        let mut rate = ByteRate::default();
        assert_eq!(rate.sample(t, 0), None);
        assert_eq!(rate.sample(at(t, 500), 1_000), None);
        assert_eq!(rate.sample(at(t, 999), 2_000), None);
    }

    #[test]
    fn a_byte_rate_counts_bytes_per_second_of_the_last_window() {
        let t = Instant::now();
        let mut rate = ByteRate::default();
        rate.sample(t, 10_000);
        rate.sample(at(t, 300), 11_000);
        assert_eq!(rate.sample(at(t, 1000), 13_000), Some(3_000.0));
        // Samples closer together than a second hold the last complete window.
        assert_eq!(rate.sample(at(t, 1200), 20_000), Some(3_000.0));
        assert_eq!(rate.sample(at(t, 1900), 21_000), Some(3_000.0));
        assert_eq!(rate.sample(at(t, 2000), 23_000), Some(10_000.0));
        // A long gap is one window.
        assert_eq!(rate.sample(at(t, 6000), 31_000), Some(2_000.0));
    }

    #[test]
    fn a_byte_rate_starts_over_on_a_new_connection() {
        let t = Instant::now();
        let mut rate = ByteRate::default();
        rate.sample(t, 50_000);
        assert_eq!(rate.sample(at(t, 1000), 60_000), Some(10_000.0));
        // The new connection counts from zero: no negative rate, and a fresh first window.
        assert_eq!(rate.sample(at(t, 1500), 400), None);
        assert_eq!(rate.sample(at(t, 2500), 2_400), Some(2_000.0));
    }

    #[test]
    fn round_trip_times_read_naturally() {
        assert_eq!(format_round_trip(Duration::from_micros(300)), "< 1 ms");
        assert_eq!(format_round_trip(Duration::ZERO), "< 1 ms");
        assert_eq!(format_round_trip(Duration::from_millis(1)), "1 ms");
        assert_eq!(format_round_trip(Duration::from_micros(12_400)), "12 ms");
        assert_eq!(format_round_trip(Duration::from_millis(1250)), "1250 ms");
    }

    #[test]
    fn bit_rates_read_naturally() {
        assert_eq!(format_bit_rate(None), "…");
        assert_eq!(format_bit_rate(Some(0.0)), "0 kbit/s");
        assert_eq!(format_bit_rate(Some(10.0)), "0 kbit/s");
        assert_eq!(format_bit_rate(Some(106_250.0)), "850 kbit/s");
        assert_eq!(format_bit_rate(Some(124_900.0)), "999 kbit/s");
        // What would round to "1000 kbit/s" reads as megabits.
        assert_eq!(format_bit_rate(Some(124_999.0)), "1.0 Mbit/s");
        assert_eq!(format_bit_rate(Some(125_000.0)), "1.0 Mbit/s");
        assert_eq!(format_bit_rate(Some(1_550_000.0)), "12.4 Mbit/s");
        assert_eq!(format_bit_rate(Some(125_000_000.0)), "1000.0 Mbit/s");
    }

    #[test]
    fn byte_counts_read_naturally() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(34_000), "34 kB");
        assert_eq!(format_bytes(34_499), "34 kB");
        assert_eq!(format_bytes(999_700), "1.0 MB");
        assert_eq!(format_bytes(34_500_000), "34.5 MB");
        assert_eq!(format_bytes(1_200_000_000), "1.2 GB");
    }

    #[test]
    fn reconnects_and_rates_read_naturally() {
        assert_eq!(format_reconnects(0, None), "None");
        assert_eq!(format_reconnects(2, Some(Duration::from_millis(5800))), "2 (last outage 5.8 s)");
        assert_eq!(format_rate(None), "…");
        assert_eq!(format_rate(Some(23.6)), "24 /s");
    }
}
