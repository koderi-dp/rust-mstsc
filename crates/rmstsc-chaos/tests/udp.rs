//! `UdpChaos`: a UDP relay between one client and one upstream address, with faults. Plain UDP
//! sockets stand in for both ends.
#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::time::Duration;

use rmstsc_chaos::{UdpChaos, UdpCounters};
use tokio::net::UdpSocket;
use tokio::time::{Instant, timeout};

async fn socket() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").await.unwrap()
}

/// The next datagram on `socket` within `within`, or `None`. An error on the socket fails the test:
/// a relay that closed one of its sockets shows as one on Windows (the ICMP "port unreachable"
/// for an earlier send comes back as a receive error).
async fn recv(socket: &UdpSocket, within: Duration) -> Option<(Vec<u8>, SocketAddr)> {
    let mut buf = vec![0u8; 65536];
    match timeout(within, socket.recv_from(&mut buf)).await {
        Ok(Ok((n, from))) => Some((buf[..n].to_vec(), from)),
        Ok(Err(e)) => panic!("the socket reported an error: {e}"),
        Err(_) => None,
    }
}

/// Everything that arrives on `socket` until it has been quiet for `quiet`.
async fn drain(socket: &UdpSocket, quiet: Duration) -> Vec<Vec<u8>> {
    let mut got = Vec::new();
    while let Some((data, _)) = recv(socket, quiet).await {
        got.push(data);
    }
    got
}

/// A relay with a client and an upstream socket around it.
struct Ends {
    relay: UdpChaos,
    client: UdpSocket,
    upstream: UdpSocket,
}

async fn ends() -> Ends {
    let upstream = socket().await;
    let relay = UdpChaos::start(upstream.local_addr().unwrap()).await.unwrap();
    Ends { relay, client: socket().await, upstream }
}

impl Ends {
    /// The client says hello, so the relay knows where answers go; where the upstream sees it.
    async fn introduce(&self) -> SocketAddr {
        self.client.send_to(b"hello", self.relay.addr()).await.unwrap();
        let (data, from) = recv(&self.upstream, Duration::from_secs(2)).await.expect("the hello reaches the upstream");
        assert_eq!(data, b"hello");
        from
    }

    async fn up(&self, data: &[u8]) {
        self.client.send_to(data, self.relay.addr()).await.unwrap();
    }

    async fn down(&self, to: SocketAddr, data: &[u8]) {
        self.upstream.send_to(data, to).await.unwrap();
    }
}

fn index(data: &[u8]) -> u32 {
    u32::from_be_bytes(data[..4].try_into().unwrap())
}

#[tokio::test]
async fn forwards_both_ways_and_answers_come_from_the_relay() {
    let e = ends().await;
    let seen = e.introduce().await;
    assert_eq!(seen, e.relay.upstream_facing_addr());
    e.down(seen, b"answer").await;
    let (data, from) = recv(&e.client, Duration::from_secs(2)).await.expect("the answer reaches the client");
    assert_eq!(data, b"answer");
    assert_eq!(from, e.relay.addr());
}

/// 2,000 datagrams at 10 % loss: about 200 lost, and the same seed loses the same ones.
async fn received_with_loss(seed: u64) -> (Vec<u32>, UdpCounters) {
    let e = ends().await;
    e.relay.set_seed(seed);
    e.relay.set_loss(10.0);
    let send = async {
        for i in 0..2000u32 {
            e.up(&i.to_be_bytes()).await;
            if i % 50 == 49 {
                // Small batches, read while they arrive, so no socket buffer overflows: only the
                // relay may lose datagrams.
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    };
    let (_, got) = tokio::join!(send, drain(&e.upstream, Duration::from_millis(500)));
    let got: Vec<u32> = got.iter().map(|d| index(d)).collect();
    (got, e.relay.counters())
}

#[tokio::test]
async fn loss_drops_the_share_asked_for() {
    let (first, counters) = received_with_loss(7).await;
    let lost = 2000 - first.len();
    assert!((150..=250).contains(&lost), "{lost} of 2000 lost at 10 %");
    assert!(first.windows(2).all(|w| w[0] < w[1]), "what arrives keeps its order");
    assert_eq!(counters.dropped.loss, lost as u64, "{counters:?}");
    assert_eq!(counters.to_upstream.datagrams, first.len() as u64, "{counters:?}");

    let (again, _) = received_with_loss(7).await;
    assert_eq!(first, again, "the same seed loses the same datagrams");
    let (other, _) = received_with_loss(8).await;
    assert_ne!(first, other, "another seed loses others");
}

#[tokio::test]
async fn delay_is_added_each_way() {
    let e = ends().await;
    let seen = e.introduce().await;
    let (up, down) = (Duration::from_millis(100), Duration::from_millis(200));
    // Timers on a loaded machine fire late, never early: a generous upper bound.
    let slack = Duration::from_millis(250);
    e.relay.set_delay(up, down);

    let sent = Instant::now();
    for i in 0..20u32 {
        e.up(&i.to_be_bytes()).await;
    }
    let mut order = Vec::new();
    for _ in 0..20 {
        let (data, _) = recv(&e.upstream, Duration::from_secs(2)).await.expect("delayed, not lost");
        let after = sent.elapsed();
        assert!(after >= up && after < up + slack, "client to upstream after {after:?}");
        order.push(index(&data));
    }
    assert_eq!(order, (0..20).collect::<Vec<_>>(), "the order is kept");

    let sent = Instant::now();
    for i in 0..20u32 {
        e.down(seen, &i.to_be_bytes()).await;
    }
    let mut order = Vec::new();
    for _ in 0..20 {
        let (data, _) = recv(&e.client, Duration::from_secs(2)).await.expect("delayed, not lost");
        let after = sent.elapsed();
        assert!(after >= down && after < down + slack, "upstream to client after {after:?}");
        order.push(index(&data));
    }
    assert_eq!(order, (0..20).collect::<Vec<_>>(), "the order is kept");

    // A delay made shorter while datagrams wait for it lets no later datagram overtake them.
    e.relay.set_delay(Duration::from_millis(300), down);
    for i in 0..10u32 {
        e.up(&i.to_be_bytes()).await;
    }
    // The relay takes them in (and gives them their time) before the delay changes.
    tokio::time::sleep(Duration::from_millis(100)).await;
    e.relay.set_delay(Duration::ZERO, down);
    for i in 10..20u32 {
        e.up(&i.to_be_bytes()).await;
    }
    let order: Vec<u32> = drain(&e.upstream, Duration::from_millis(600)).await.iter().map(|d| index(d)).collect();
    assert_eq!(order, (0..20).collect::<Vec<_>>(), "a shorter delay lets nothing overtake");
}

/// Sends 1,000-byte datagrams from `from` to `to` at `bits_per_second` for `length`.
async fn flood(from: &UdpSocket, to: SocketAddr, bits_per_second: f64, length: Duration) {
    let start = Instant::now();
    let packet = [0u8; 1000];
    let mut sent = 0.0;
    while start.elapsed() < length {
        // Catches up after a late timer, so the rate holds on average.
        while sent * 8.0 < bits_per_second * start.elapsed().as_secs_f64() {
            from.send_to(&packet, to).await.unwrap();
            sent += packet.len() as f64;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Bytes arriving on `socket` between `from` and `until` after `start`.
async fn bytes_between(socket: &UdpSocket, start: Instant, from: Duration, until: Duration) -> u64 {
    let mut bytes = 0;
    let mut buf = vec![0u8; 65536];
    while let Ok(got) = tokio::time::timeout_at(start + until, socket.recv_from(&mut buf)).await {
        let (n, _) = got.unwrap();
        if start.elapsed() >= from {
            bytes += n as u64;
        }
    }
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_rate_limit_holds_within_a_tenth() {
    let e = ends().await;
    let seen = e.introduce().await;
    let rate = 2_000_000u64;
    e.relay.set_rate_limit(Some(rate), Duration::from_millis(200));
    // Twice the limit offered each way at once, for 3 s; counted from 0.5 s on, when the queue
    // has filled, to 3 s.
    let start = Instant::now();
    let (window_start, window_end) = (Duration::from_millis(500), Duration::from_secs(3));
    let (_, _, up, down) = tokio::join!(
        flood(&e.client, e.relay.addr(), 2.0 * rate as f64, window_end),
        flood(&e.upstream, seen, 2.0 * rate as f64, window_end),
        bytes_between(&e.upstream, start, window_start, window_end),
        bytes_between(&e.client, start, window_start, window_end),
    );
    let expected = rate as f64 / 8.0 * (window_end - window_start).as_secs_f64();
    for (way, bytes) in [("client to upstream", up), ("upstream to client", down)] {
        let ratio = bytes as f64 / expected;
        println!("{way}: {bytes} bytes, {ratio:.3} of the limit");
        assert!((0.9..=1.1).contains(&ratio), "{way}: {bytes} bytes, {ratio:.3} of the limit");
    }
    assert!(e.relay.counters().dropped.queue > 0, "the excess was dropped from the queue");
}

#[tokio::test]
async fn a_datagram_that_would_wait_longer_than_the_queue_is_dropped() {
    let e = ends().await;
    e.introduce().await;
    // 100 kbit/s: a 1,000-byte datagram takes 80 ms. With 500 ms of queue, the 8th of a burst
    // would wait 560 ms: datagrams 0 to 6 go, the rest is dropped. (Only if sending the burst
    // took over 60 ms would an 8th go.)
    e.relay.set_rate_limit(Some(100_000), Duration::from_millis(500));
    let mut packet = [0u8; 1000];
    for i in 0..30u32 {
        packet[..4].copy_from_slice(&i.to_be_bytes());
        e.up(&packet).await;
    }
    let got: Vec<u32> = drain(&e.upstream, Duration::from_millis(300)).await.iter().map(|d| index(d)).collect();
    assert!((6..=8).contains(&got.len()), "{} of 30 went through: {got:?}", got.len());
    assert_eq!(got, (0..got.len() as u32).collect::<Vec<_>>(), "the first ones go, in order");
    let counters = e.relay.counters();
    assert_eq!(counters.dropped.queue, 30 - got.len() as u64, "{counters:?}");

    // The queue has drained: the next one goes.
    e.up(b"later").await;
    let (data, _) = recv(&e.upstream, Duration::from_secs(1)).await.expect("the queue drained");
    assert_eq!(data, b"later");
}

#[tokio::test]
async fn silence_forwards_nothing_and_closes_nothing() {
    let e = ends().await;
    let seen = e.introduce().await;
    e.relay.set_silence(true);
    for _ in 0..5 {
        e.up(b"into the silence").await;
        e.down(seen, b"into the silence").await;
    }
    // Nothing arrives, and neither end sees an error (a closed socket would show as one).
    assert_eq!(recv(&e.upstream, Duration::from_millis(300)).await, None);
    assert_eq!(recv(&e.client, Duration::from_millis(300)).await, None);
    assert_eq!(e.relay.counters().dropped.silence, 10);

    e.relay.set_silence(false);
    e.up(b"up again").await;
    assert_eq!(recv(&e.upstream, Duration::from_secs(1)).await.map(|(d, _)| d).as_deref(), Some(&b"up again"[..]));
    e.down(seen, b"down again").await;
    assert_eq!(recv(&e.client, Duration::from_secs(1)).await.map(|(d, _)| d).as_deref(), Some(&b"down again"[..]));
}

#[tokio::test]
async fn a_burst_drops_everything_for_its_time_only() {
    let e = ends().await;
    let seen = e.introduce().await;
    let start = Instant::now();
    let length = Duration::from_secs(1);
    e.relay.burst(length);
    e.up(b"lost").await;
    e.down(seen, b"lost").await;
    assert_eq!(recv(&e.upstream, Duration::from_millis(300)).await, None);
    assert_eq!(recv(&e.client, Duration::from_millis(100)).await, None);
    assert!(start.elapsed() < length, "the checks above ran inside the burst");

    tokio::time::sleep_until(start + length + Duration::from_millis(50)).await;
    e.up(b"after").await;
    assert_eq!(recv(&e.upstream, Duration::from_secs(1)).await.map(|(d, _)| d).as_deref(), Some(&b"after"[..]));
    e.down(seen, b"after").await;
    assert_eq!(recv(&e.client, Duration::from_secs(1)).await.map(|(d, _)| d).as_deref(), Some(&b"after"[..]));
    assert_eq!(e.relay.counters().dropped.burst, 2);
}

#[tokio::test]
async fn after_a_change_of_address_the_upstream_sees_a_new_source() {
    let e = ends().await;
    let old = e.introduce().await;
    let new = e.relay.change_address().unwrap();
    assert_ne!(new, old);
    assert_eq!(e.relay.upstream_facing_addr(), new);

    e.up(b"from the new address").await;
    let (data, from) = recv(&e.upstream, Duration::from_secs(1)).await.expect("forwarded after the change");
    assert_eq!((data.as_slice(), from), (&b"from the new address"[..], new));
    e.down(new, b"to the new address").await;
    let (data, _) = recv(&e.client, Duration::from_secs(1)).await.expect("answers to the new address reach the client");
    assert_eq!(data, b"to the new address");

    // The old address is gone for the upstream: what it still sends there is dropped.
    e.down(old, b"to the old address").await;
    assert_eq!(recv(&e.client, Duration::from_millis(300)).await, None);
    assert_eq!(e.relay.counters().dropped.old_address, 1);
}

#[tokio::test]
async fn a_change_to_another_ip_address_shows_the_upstream_that_address() {
    let e = ends().await;
    e.introduce().await;
    let local: std::net::SocketAddr = "127.0.0.2:0".parse().unwrap();
    let new = e.relay.change_address_to(local).unwrap();
    assert_eq!(new.ip(), local.ip());
    e.up(b"from another address").await;
    let (_, from) = recv(&e.upstream, Duration::from_secs(1)).await.expect("forwarded after the change");
    assert_eq!(from, new);
    e.down(new, b"back").await;
    assert!(recv(&e.client, Duration::from_secs(1)).await.is_some(), "answers to it reach the client");
}

#[tokio::test]
async fn following_client_moves_the_upstream_sees_a_moved_client_move_too() {
    let e = ends().await;
    e.relay.set_follow_client_moves(true);
    let old = e.introduce().await;
    let moved = socket().await;
    moved.send_to(b"from a new socket", e.relay.addr()).await.unwrap();
    let (data, from) = recv(&e.upstream, Duration::from_secs(1)).await.expect("forwarded");
    assert_eq!(data, b"from a new socket");
    assert_ne!(from, old, "a new upstream-facing socket");
    assert_eq!(e.relay.upstream_facing_addr(), from);
    e.down(from, b"back").await;
    let (data, _) = recv(&moved, Duration::from_secs(1)).await.expect("answers reach the moved client");
    assert_eq!(data, b"back");
}

#[tokio::test]
async fn a_client_that_changes_its_own_address_is_followed() {
    let e = ends().await;
    let seen = e.introduce().await;
    e.down(seen, b"to the first").await;
    assert!(recv(&e.client, Duration::from_secs(1)).await.is_some());

    let moved = socket().await;
    moved.send_to(b"moved", e.relay.addr()).await.unwrap();
    let (data, from) = recv(&e.upstream, Duration::from_secs(1)).await.expect("the moved client is forwarded");
    assert_eq!((data.as_slice(), from), (&b"moved"[..], seen), "the upstream sees the same source");
    e.down(seen, b"to the moved one").await;
    let (data, _) = recv(&moved, Duration::from_secs(1)).await.expect("answers follow the client");
    assert_eq!(data, b"to the moved one");
    assert_eq!(recv(&e.client, Duration::from_millis(200)).await, None, "nothing to the old address");
}

/// A datagram the relay sends to a port nobody listens on comes back as an ICMP "port
/// unreachable"; Windows reports it as an error (`WSAECONNRESET`) of the socket's next receive.
/// The relay goes past it on both of its sockets.
#[tokio::test]
async fn a_port_nobody_listens_on_does_not_stop_the_relay() {
    let upstream = socket().await;
    let upstream_addr = upstream.local_addr().unwrap();
    let relay = UdpChaos::start(upstream_addr).await.unwrap();
    let client = socket().await;
    client.send_to(b"hello", relay.addr()).await.unwrap();
    let (_, seen) = recv(&upstream, Duration::from_secs(2)).await.expect("the hello reaches the upstream");

    // The client goes away; the relay sends it an answer, on its client-facing socket.
    drop(client);
    upstream.send_to(b"to nobody", seen).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let client = socket().await;
    client.send_to(b"a new client", relay.addr()).await.unwrap();
    let (data, _) = recv(&upstream, Duration::from_secs(2)).await.expect("the client-facing socket still receives");
    assert_eq!(data, b"a new client");

    // The upstream goes away; the relay sends it a datagram, on its upstream-facing socket.
    drop(upstream);
    client.send_to(b"to nobody", relay.addr()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let upstream = UdpSocket::bind(upstream_addr).await.unwrap();
    client.send_to(b"back again", relay.addr()).await.unwrap();
    let (data, _) = recv(&upstream, Duration::from_secs(2)).await.expect("forwarded to the upstream that came back");
    assert_eq!(data, b"back again");
    upstream.send_to(b"answer", seen).await.unwrap();
    let (data, _) = recv(&client, Duration::from_secs(2)).await.expect("the upstream-facing socket still receives");
    assert_eq!(data, b"answer");

    let c = relay.counters();
    println!("{c:?}");
    // Only Windows reports the ICMP to an unconnected socket; there both sockets saw it.
    #[cfg(windows)]
    assert_eq!(c.receive_errors, 2, "{c:?}");
}

#[tokio::test]
async fn counters_count_each_way_and_what_was_dropped() {
    let e = ends().await;
    // Before any client spoke, the relay has nowhere to send an answer.
    e.down(e.relay.upstream_facing_addr(), b"nobody").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let seen = e.introduce().await;
    for _ in 0..10 {
        e.up(&[1u8; 100]).await;
    }
    for _ in 0..7 {
        e.down(seen, &[2u8; 50]).await;
    }
    assert_eq!(drain(&e.upstream, Duration::from_millis(200)).await.len(), 10);
    assert_eq!(drain(&e.client, Duration::from_millis(200)).await.len(), 7);
    e.relay.set_silence(true);
    for _ in 0..3 {
        e.up(b"x").await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let c = e.relay.counters();
    assert_eq!((c.to_upstream.datagrams, c.to_upstream.bytes), (11, 1005), "{c:?}");
    assert_eq!((c.to_client.datagrams, c.to_client.bytes), (7, 350), "{c:?}");
    assert_eq!((c.dropped.no_client, c.dropped.silence), (1, 3), "{c:?}");
    assert_eq!(c.dropped.total(), 4, "{c:?}");
}

#[tokio::test]
async fn dropping_the_relay_stops_it() {
    let e = ends().await;
    e.introduce().await;
    let addr = e.relay.addr();
    drop(e.relay);
    // Its tasks end and close its sockets: the port is free again.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match UdpSocket::bind(addr).await {
            Ok(_) => break,
            Err(err) => assert!(Instant::now() < deadline, "the relay still holds {addr}: {err}"),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
