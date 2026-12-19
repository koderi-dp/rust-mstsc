//! The figures of the QUIC connection the session runs in, for the connection-info panel and the
//! headless client's metrics: round trip, traffic, losses and the path's packet size, as quinn
//! keeps them for the connection.

use std::time::Duration;

/// One reading of the current QUIC connection's figures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuicStats {
    /// Which connection these figures are of: they start at zero with every connection.
    pub connection: usize,
    /// The smoothed round trip (RFC 9002), the peer's acknowledgement delay taken out.
    pub round_trip: Duration,
    /// The lowest round trip measured on this connection's path.
    pub min_round_trip: Duration,
    /// Bytes received and sent in UDP datagrams on this connection, QUIC's headers included.
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// Packets declared lost on the path, and packets sent on it (path MTU probes left out of the
    /// lost ones).
    pub lost_packets: u64,
    pub sent_packets: u64,
    /// The largest UDP payload the path currently carries.
    pub path_mtu: u16,
}

impl QuicStats {
    /// The figures of connection `connection` from quinn's statistics.
    pub(crate) fn from_quinn(connection: usize, stats: &quinn::ConnectionStats) -> Self {
        Self {
            connection,
            round_trip: stats.path.rtt,
            min_round_trip: stats.path.min_rtt,
            bytes_in: stats.udp_rx.bytes,
            bytes_out: stats.udp_tx.bytes,
            lost_packets: stats.path.lost_packets,
            sent_packets: stats.path.sent_packets,
            path_mtu: stats.path.current_mtu,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_figures_are_quinns_for_the_connection() {
        let mut stats = quinn::ConnectionStats::default();
        stats.udp_rx.bytes = 120_000;
        stats.udp_tx.bytes = 8_000;
        stats.path.rtt = Duration::from_micros(5_200);
        stats.path.min_rtt = Duration::from_micros(2_100);
        stats.path.lost_packets = 3;
        stats.path.sent_packets = 2_400;
        stats.path.current_mtu = 1452;
        assert_eq!(
            QuicStats::from_quinn(7, &stats),
            QuicStats {
                connection: 7,
                round_trip: Duration::from_micros(5_200),
                min_round_trip: Duration::from_micros(2_100),
                bytes_in: 120_000,
                bytes_out: 8_000,
                lost_packets: 3,
                sent_packets: 2_400,
                path_mtu: 1452,
            }
        );
    }
}
