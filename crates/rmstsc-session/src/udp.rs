//! The UDP side channel as IronRDP reports it (`RdpOutputEvent::UdpTransport`, and its round trip
//! and traffic through `RdpOutputEvent::UdpTransportStats`), shared with the window's
//! connection-info panel.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ironrdp_client::rdp::{RttStats, UdpTrafficStats, UdpTransportState, UdpTransportStats};

/// Where the UDP side channel of the current connection stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UdpState {
    /// No connection, or it has not said yet.
    #[default]
    Unknown,
    /// This client did not ask for UDP.
    NotAsked,
    /// The server offered none.
    NotOffered,
    /// Being set up alongside the session.
    SettingUp,
    /// The tunnel is up; nothing has moved onto it yet.
    Established,
    /// The server moved channels (the graphics) onto the tunnel.
    InUse,
    /// Setting it up failed, for this reason ("handshake-timeout", "tls", ...); the session is on
    /// TCP.
    Failed(&'static str),
    /// The tunnel closed before anything moved onto it; the session is on TCP.
    Closed,
}

impl From<UdpTransportState> for UdpState {
    fn from(state: UdpTransportState) -> Self {
        match state {
            UdpTransportState::Disabled => Self::NotAsked,
            UdpTransportState::NotOffered => Self::NotOffered,
            UdpTransportState::SettingUp => Self::SettingUp,
            UdpTransportState::Established => Self::Established,
            UdpTransportState::InUse => Self::InUse,
            UdpTransportState::Failed(failure) => Self::Failed(failure.as_str()),
            UdpTransportState::Closed => Self::Closed,
            // A state added to IronRDP after this was written.
            _ => Self::Unknown,
        }
    }
}

/// The round trip the UDP transport (MS-RDPEUDP) measures itself: from its handshake and from the
/// acknowledgements of what this side sends over it, delayed acknowledgements left out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UdpRoundTrip {
    /// The smoothed round trip (RFC 6298); `None` before the first sample.
    pub smoothed: Option<Duration>,
    /// The lowest sample of the connection.
    pub lowest: Option<Duration>,
    /// Samples taken; few means the smoothed value is old.
    pub samples: u64,
}

impl From<RttStats> for UdpRoundTrip {
    fn from(stats: RttStats) -> Self {
        Self { smoothed: stats.smoothed, lowest: stats.min, samples: stats.samples }
    }
}

/// The UDP transport's traffic since its handshake: the bytes of the datagrams its socket received
/// and sent (the UDP payload, RDP-UDP's own headers, acknowledgements and handshake included) and
/// the data packets it sent again. Counts only grow for one tunnel; a new tunnel starts at zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UdpTraffic {
    pub bytes_received: u64,
    pub bytes_sent: u64,
    pub retransmits: u64,
}

impl From<UdpTrafficStats> for UdpTraffic {
    fn from(stats: UdpTrafficStats) -> Self {
        Self { bytes_received: stats.bytes_received, bytes_sent: stats.bytes_sent, retransmits: stats.retransmits }
    }
}

#[derive(Default)]
struct Udp {
    state: UdpState,
    /// The current tunnel's statistics, from IronRDP.
    stats: Option<UdpTransportStats>,
}

/// The current connection's [`UdpState`] and UDP round trip, kept by the engine and read by the
/// window.
#[derive(Clone, Default)]
pub struct SharedUdp(Arc<Mutex<Udp>>);

impl fmt::Debug for SharedUdp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SharedUdp").field(&self.get()).finish()
    }
}

impl SharedUdp {
    pub fn get(&self) -> UdpState {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).state
    }

    /// The UDP transport's round trip while one is up; `None` without a tunnel, once it closed, or
    /// between connections.
    pub fn round_trip(&self) -> Option<UdpRoundTrip> {
        let udp = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        udp.stats.as_ref()?.round_trip().map(UdpRoundTrip::from)
    }

    /// The UDP transport's traffic while one is up; `None` without a tunnel, once it closed, or
    /// between connections.
    pub fn traffic(&self) -> Option<UdpTraffic> {
        let udp = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        udp.stats.as_ref()?.traffic().map(UdpTraffic::from)
    }

    /// The state; [`UdpState::Unknown`] (between connections) also forgets the tunnel.
    pub(crate) fn set(&self, state: UdpState) {
        let mut udp = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        udp.state = state;
        if state == UdpState::Unknown {
            udp.stats = None;
        }
    }

    /// The statistics of the tunnel that just came up.
    pub(crate) fn set_stats(&self, stats: UdpTransportStats) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).stats = Some(stats);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_client::rdp::UdpTransportFailure;

    #[test]
    fn every_state_of_ironrdp_has_ours() {
        assert_eq!(UdpState::from(UdpTransportState::Disabled), UdpState::NotAsked);
        assert_eq!(UdpState::from(UdpTransportState::NotOffered), UdpState::NotOffered);
        assert_eq!(UdpState::from(UdpTransportState::SettingUp), UdpState::SettingUp);
        assert_eq!(UdpState::from(UdpTransportState::Established), UdpState::Established);
        assert_eq!(UdpState::from(UdpTransportState::InUse), UdpState::InUse);
        assert_eq!(
            UdpState::from(UdpTransportState::Failed(UdpTransportFailure::HandshakeTimeout)),
            UdpState::Failed("handshake-timeout")
        );
        assert_eq!(UdpState::from(UdpTransportState::Closed), UdpState::Closed);
    }

    #[test]
    fn the_shared_state_starts_unknown_and_keeps_the_last_set() {
        let shared = SharedUdp::default();
        assert_eq!(shared.get(), UdpState::Unknown);
        let window = shared.clone();
        shared.set(UdpState::InUse);
        assert_eq!(window.get(), UdpState::InUse);
        assert_eq!(window.round_trip(), None, "no tunnel's statistics were given");
    }

    #[test]
    fn traffic_keeps_what_the_window_shows() {
        let stats = UdpTrafficStats { bytes_received: 1_000_000, bytes_sent: 20_000, retransmits: 7 };
        assert_eq!(UdpTraffic::from(stats), UdpTraffic { bytes_received: 1_000_000, bytes_sent: 20_000, retransmits: 7 });
        assert_eq!(SharedUdp::default().traffic(), None, "no tunnel's statistics were given");
    }

    #[test]
    fn a_round_trip_keeps_what_the_window_shows() {
        let stats = RttStats {
            smoothed: Some(Duration::from_micros(4_200)),
            latest: Some(Duration::from_micros(5_000)),
            min: Some(Duration::from_micros(3_100)),
            samples: 57,
            rto: Duration::from_millis(300),
        };
        assert_eq!(
            UdpRoundTrip::from(stats),
            UdpRoundTrip { smoothed: Some(Duration::from_micros(4_200)), lowest: Some(Duration::from_micros(3_100)), samples: 57 }
        );
    }
}
