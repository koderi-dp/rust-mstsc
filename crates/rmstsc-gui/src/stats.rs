//! What the connection-info panel shows: rates counted in the window, the session's uptime and its
//! outages. Pure and clock-driven (`now` is passed in), so every number is unit-tested. Round-trip
//! time and data rates need our own socket (plan 4) and are not here yet.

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
    fn reconnects_and_rates_read_naturally() {
        assert_eq!(format_reconnects(0, None), "None");
        assert_eq!(format_reconnects(2, Some(Duration::from_millis(5800))), "2 (last outage 5.8 s)");
        assert_eq!(format_rate(None), "…");
        assert_eq!(format_rate(Some(23.6)), "24 /s");
    }
}
