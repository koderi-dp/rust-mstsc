//! The liveness settings must really be on the socket: read them back from the OS.
#![allow(clippy::unwrap_used)]

use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use rmstsc_platform::{Liveness, apply_liveness, keepalive_idle, link_stats, unacked_limit};
use socket2::SockRef;

fn connected_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    (client, server)
}

const SETTINGS: Liveness = Liveness {
    idle: Duration::from_secs(7),
    probe_interval: Duration::from_secs(2),
    probes: 4,
    unacked_limit: Duration::from_secs(13),
};

#[test]
fn a_fresh_socket_has_no_keepalive() {
    let (client, _server) = connected_pair();
    assert!(!SockRef::from(&client).keepalive().unwrap());
}

#[test]
fn keepalive_is_set_with_the_given_timing() {
    let (client, _server) = connected_pair();
    let socket = SockRef::from(&client);
    apply_liveness(&socket, &SETTINGS).unwrap();
    assert!(socket.keepalive().unwrap());
    assert_eq!(keepalive_idle(&socket).unwrap(), Duration::from_secs(7));
    assert_eq!(socket.tcp_keepalive_retries().unwrap(), 4);
    // socket2 cannot read the interval back on Windows.
    #[cfg(not(windows))]
    assert_eq!(socket.tcp_keepalive_interval().unwrap(), Duration::from_secs(2));
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn unacknowledged_data_is_bounded() {
    let (client, _server) = connected_pair();
    let socket = SockRef::from(&client);
    assert_ne!(unacked_limit(&socket).unwrap(), Some(Duration::from_secs(13)), "not set before");
    apply_liveness(&socket, &SETTINGS).unwrap();
    assert_eq!(unacked_limit(&socket).unwrap(), Some(Duration::from_secs(13)));
}

#[test]
fn the_time_to_notice_a_dead_idle_link_follows_from_the_settings() {
    assert_eq!(SETTINGS.dead_idle_link_noticed_after(), Duration::from_secs(7 + 4 * 2));
}

#[test]
fn the_socket_still_carries_data_after_the_settings() {
    use std::io::{Read, Write};
    let (mut client, mut server) = connected_pair();
    apply_liveness(&SockRef::from(&client), &SETTINGS).unwrap();
    client.write_all(b"ping").unwrap();
    let mut buffer = [0u8; 4];
    server.read_exact(&mut buffer).unwrap();
    assert_eq!(&buffer, b"ping");
}

/// Sends 10 000 bytes one way and 5 000 back, so both counters and a round trip exist.
fn exchange(client: &mut TcpStream, server: &mut TcpStream) {
    use std::io::{Read, Write};
    client.write_all(&[7u8; 10_000]).unwrap();
    let mut buffer = vec![0u8; 10_000];
    server.read_exact(&mut buffer).unwrap();
    server.write_all(&[9u8; 5_000]).unwrap();
    client.read_exact(&mut buffer[..5_000]).unwrap();
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn link_statistics_count_the_traffic_and_give_a_round_trip_time() {
    let (mut client, mut server) = connected_pair();
    let before = link_stats(&SockRef::from(&client)).unwrap().expect("this OS reports statistics");
    assert_eq!((before.bytes_out, before.bytes_in), (0, 0));
    exchange(&mut client, &mut server);
    // The acknowledgement of the last bytes may still be on its way.
    std::thread::sleep(Duration::from_millis(100));
    let after = link_stats(&SockRef::from(&client)).unwrap().expect("this OS reports statistics");
    assert_eq!(after.bytes_out, 10_000);
    assert_eq!(after.bytes_in, 5_000);
    assert!(after.round_trip < Duration::from_secs(1), "loopback round trip was {:?}", after.round_trip);
}

/// The OS also keeps the lowest round trip it measured on the connection (Windows `MinRttUs`,
/// Linux `tcpi_min_rtt`), which delayed acknowledgements on an idle link do not inflate the way
/// they do the smoothed value.
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn link_statistics_give_the_lowest_round_trip_measured() {
    let (mut client, mut server) = connected_pair();
    exchange(&mut client, &mut server);
    std::thread::sleep(Duration::from_millis(100));
    let stats = link_stats(&SockRef::from(&client)).unwrap().expect("this OS reports statistics");
    let lowest = stats.min_round_trip.expect("a connection that exchanged data has a lowest round trip");
    assert!(lowest < Duration::from_secs(1), "loopback lowest round trip was {lowest:?}");
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn a_duplicate_of_the_socket_reports_the_same_statistics() {
    // The session keeps a duplicate, because IronRDP owns the stream itself.
    let (mut client, mut server) = connected_pair();
    let duplicate = SockRef::from(&client).try_clone().unwrap();
    exchange(&mut client, &mut server);
    std::thread::sleep(Duration::from_millis(100));
    let stats = link_stats(&SockRef::from(&duplicate)).unwrap().unwrap();
    assert_eq!((stats.bytes_out, stats.bytes_in), (10_000, 5_000));
}

#[cfg(not(any(windows, target_os = "linux")))]
#[test]
fn link_statistics_are_absent_where_the_os_has_none() {
    let (client, _server) = connected_pair();
    assert_eq!(link_stats(&SockRef::from(&client)).unwrap(), None);
}
