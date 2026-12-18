use std::time::Duration;

use rmstsc_resilience::StopReason;
use rmstsc_session::{ChosenTransport, LinkStats, SessionEvent};

#[derive(Default, serde::Serialize, Debug, PartialEq)]
pub struct Metrics {
    pub connects: u32,
    pub reconnect_attempts: u32,
    pub frames: u64,
    pub first_connect_ms: Option<u64>,
    /// Time from `Reconnecting` to the next `Connected` (or to `Stopped` if none came). Only outages of an established session count.
    pub outages_ms: Vec<u64>,
    /// Why the run stopped: `StopReason`'s name (`ServerClosed` for every ending by the server).
    pub stop_reason: Option<String>,
    /// For `ServerClosed`: which of the server's reasons (`LoggedOff`, `Disconnected`, `Replaced`,
    /// `LogonRefused`, `TimedOut`, `Other`).
    pub server_end_reason: Option<String>,
    /// For `ServerClosed`: the reason in one sentence, with the server's code for `Other`.
    pub server_end_message: Option<String>,
    /// The smallest and the latest round-trip time TCP measured, sampled once a second.
    pub round_trip_ms_min: Option<f64>,
    pub round_trip_ms_last: Option<f64>,
    /// Bytes received and sent, summed over all connections of the run.
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// With `--own-transport`: each connection's transport in order, `quic` or `tcp`.
    pub transports: Vec<String>,
    /// With `--own-transport`: each pause of a connection inside QUIC (no packet for 3 s), from
    /// `Paused` to `Resumed`, or to the reconnect or the stop that ended it. Not outages: nothing
    /// was reconnected.
    pub pauses_ms: Vec<u64>,
    #[serde(skip)]
    outage_started: Option<Duration>,
    #[serde(skip)]
    pause_started: Option<Duration>,
    /// The current connection's byte counters at the last sample.
    #[serde(skip)]
    link_seen: (u64, u64),
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl Metrics {
    /// Takes one sample of the current connection's statistics. Its byte counters start at zero
    /// with every connection, so only their increase is added; a counter that went down belongs to
    /// a new connection, whose bytes all count.
    pub fn record_link(&mut self, stats: LinkStats) {
        let (last_in, last_out) = self.link_seen;
        let (new_in, new_out) = if stats.bytes_in < last_in || stats.bytes_out < last_out {
            (stats.bytes_in, stats.bytes_out)
        } else {
            (stats.bytes_in - last_in, stats.bytes_out - last_out)
        };
        self.bytes_in += new_in;
        self.bytes_out += new_out;
        self.link_seen = (stats.bytes_in, stats.bytes_out);
        let round_trip = stats.round_trip.as_secs_f64() * 1000.0;
        self.round_trip_ms_last = Some(round_trip);
        // Zero means TCP has not measured a round trip yet.
        if !stats.round_trip.is_zero() && self.round_trip_ms_min.is_none_or(|min| round_trip < min) {
            self.round_trip_ms_min = Some(round_trip);
        }
    }

    /// The transport the connection just made took (with the own transport on).
    pub fn record_transport(&mut self, transport: Option<ChosenTransport>) {
        let name = match transport {
            Some(ChosenTransport::Quic) => "quic",
            Some(ChosenTransport::TcpQuicNotAnswered) | None => "tcp",
        };
        self.transports.push(name.to_owned());
    }

    fn pause_over(&mut self, now: Duration) {
        if let Some(start) = self.pause_started.take() {
            self.pauses_ms.push(millis(now.saturating_sub(start)));
        }
    }

    pub fn record(&mut self, event: &SessionEvent, elapsed_since_start: Duration) {
        match event {
            SessionEvent::Paused => {
                self.pause_started.get_or_insert(elapsed_since_start);
            }
            SessionEvent::Resumed => self.pause_over(elapsed_since_start),
            // The headless client does not ask about certificates, so none is reported.
            SessionEvent::Connecting { .. } | SessionEvent::InputReset | SessionEvent::Pointer(_) | SessionEvent::CertificateRejected(_) => {}
            SessionEvent::Connected => {
                self.connects += 1;
                if self.first_connect_ms.is_none() {
                    self.first_connect_ms = Some(millis(elapsed_since_start));
                }
                if let Some(start) = self.outage_started.take() {
                    self.outages_ms.push(millis(elapsed_since_start.saturating_sub(start)));
                }
            }
            SessionEvent::Reconnecting { .. } => {
                // A pause the connection did not come back from ends here.
                self.pause_over(elapsed_since_start);
                self.reconnect_attempts += 1;
                // An outage spans all retries until the next Connected. Failed initial connects
                // are not an outage: there was no session to lose.
                if self.first_connect_ms.is_some() {
                    self.outage_started.get_or_insert(elapsed_since_start);
                }
            }
            SessionEvent::FrameReady => self.frames += 1,
            SessionEvent::Stopped(reason) => {
                self.pause_over(elapsed_since_start);
                if let StopReason::ServerClosed(why) = reason {
                    self.stop_reason = Some("ServerClosed".to_owned());
                    self.server_end_reason = Some(why.name().to_owned());
                    self.server_end_message = Some(why.to_string());
                } else {
                    self.stop_reason = Some(format!("{reason:?}"));
                }
                // An outage still open at the end counts up to the stop.
                if let Some(start) = self.outage_started.take() {
                    self.outages_ms.push(millis(elapsed_since_start.saturating_sub(start)));
                }
            }
        }
    }
}
