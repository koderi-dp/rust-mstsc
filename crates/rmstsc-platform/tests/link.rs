//! The liveness settings must really be on the socket: read them back from the OS.
#![allow(clippy::unwrap_used)]

use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use rmstsc_platform::{Liveness, apply_liveness, keepalive_idle, unacked_limit};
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
