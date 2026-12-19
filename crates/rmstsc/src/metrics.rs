use std::time::Duration;

use rmstsc_resilience::StopReason;
use rmstsc_session::{ChosenTransport, LinkStats, OwnTransportState, QuicStats, SessionEvent, SharedLink};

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
    /// The latest connection's transport: `quic`, or `tcp` (always without `--own-transport`).
    pub transport: Option<String>,
    /// The smallest and the latest round-trip time the connection measured, sampled once a second:
    /// TCP's from the OS, or inside QUIC quinn's (its lowest and its smoothed estimate).
    pub round_trip_ms_min: Option<f64>,
    pub round_trip_ms_last: Option<f64>,
    /// Bytes received and sent, summed over all connections of the run.
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// Packets the QUIC connections declared lost, summed over the run; 0 on TCP (the OS's
    /// retransmissions are not read).
    pub lost_packets: u64,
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
    /// The QUIC connection last sampled and its counters (in, out, lost) then.
    #[serde(skip)]
    quic_seen: Option<(usize, u64, u64, u64)>,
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
        self.quic_seen = None;
        self.round_trip(stats.round_trip, stats.round_trip);
    }

    /// The latest round trip, and a candidate for the lowest; zero is no measurement yet.
    fn round_trip(&mut self, last: Duration, lowest: Duration) {
        self.round_trip_ms_last = Some(last.as_secs_f64() * 1000.0);
        let lowest_ms = lowest.as_secs_f64() * 1000.0;
        if !lowest.is_zero() && self.round_trip_ms_min.is_none_or(|min| lowest_ms < min) {
            self.round_trip_ms_min = Some(lowest_ms);
        }
    }

    /// Takes one sample of the QUIC connection's figures. Counters start at zero with every
    /// connection, so only their increase on the same connection is added.
    pub fn record_quic(&mut self, stats: QuicStats) {
        let (seen_in, seen_out, seen_lost) = match self.quic_seen {
            Some((connection, i, o, l)) if connection == stats.connection => (i, o, l),
            _ => (0, 0, 0),
        };
        self.bytes_in += stats.bytes_in.saturating_sub(seen_in);
        self.bytes_out += stats.bytes_out.saturating_sub(seen_out);
        self.lost_packets += stats.lost_packets.saturating_sub(seen_lost);
        self.quic_seen = Some((stats.connection, stats.bytes_in, stats.bytes_out, stats.lost_packets));
        // A TCP connection after this one counts all its bytes.
        self.link_seen = (0, 0);
        self.round_trip(stats.round_trip, stats.min_round_trip);
    }

    /// One sample of the current connection: inside QUIC its figures, else the TCP socket's.
    pub fn sample(&mut self, link: &SharedLink, own: Option<&OwnTransportState>) {
        if let Some(quic) = own.and_then(OwnTransportState::stats) {
            self.record_quic(quic);
        } else if let Some(stats) = link.stats() {
            self.record_link(stats);
        }
    }

    /// One session event, and on `Connected` the transport the connection took.
    pub fn observe(&mut self, event: &SessionEvent, elapsed_since_start: Duration, own: Option<&OwnTransportState>) {
        self.record(event, elapsed_since_start);
        if let SessionEvent::Connected = event {
            match own {
                Some(own) => self.record_transport(own.current()),
                None => self.transport = Some("tcp".to_owned()),
            }
        }
    }

    /// The transport the connection just made took (with the own transport on).
    pub fn record_transport(&mut self, transport: Option<ChosenTransport>) {
        let name = match transport {
            Some(ChosenTransport::Quic) => "quic",
            Some(ChosenTransport::TcpQuicNotAnswered) | None => "tcp",
        };
        self.transports.push(name.to_owned());
        self.transport = Some(name.to_owned());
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
