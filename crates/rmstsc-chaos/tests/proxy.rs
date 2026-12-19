#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::time::Duration;

use rmstsc_chaos::ChaosProxy;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

/// Starts a local echo server and returns its address.
async fn echo_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if sock.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    addr
}

/// Returns true if the peer closed (or reset) the connection within one second.
async fn closed_within_1s(stream: &mut TcpStream) -> bool {
    let mut buf = [0u8; 16];
    match timeout(Duration::from_secs(1), stream.read(&mut buf)).await {
        Ok(Ok(0)) | Ok(Err(_)) => true,
        Ok(Ok(_)) => false,
        Err(_) => false,
    }
}

#[tokio::test]
async fn forwards_bytes_both_ways() {
    let upstream = echo_server().await;
    let proxy = ChaosProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();

    client.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    timeout(Duration::from_secs(1), client.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"ping");
}

#[tokio::test]
async fn kill_connections_closes_client() {
    let upstream = echo_server().await;
    let proxy = ChaosProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();

    client.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    client.read_exact(&mut buf).await.unwrap();

    proxy.kill_connections();
    assert!(closed_within_1s(&mut client).await);
}

#[tokio::test]
async fn refuse_closes_new_connections() {
    let upstream = echo_server().await;
    let proxy = ChaosProxy::start(upstream).await.unwrap();

    proxy.set_refuse(true);
    let mut refused = TcpStream::connect(proxy.addr()).await.unwrap();
    assert!(closed_within_1s(&mut refused).await);

    proxy.set_refuse(false);
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    timeout(Duration::from_secs(1), client.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"ping");
}

#[tokio::test]
async fn blackhole_stops_forwarding() {
    let upstream = echo_server().await;
    let proxy = ChaosProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();

    proxy.set_blackhole(true);
    client.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    let res = timeout(Duration::from_millis(300), client.read_exact(&mut buf)).await;
    assert!(res.is_err(), "no reply expected while blackholed");

    // The connection must still be open: once the blackhole lifts, new traffic flows.
    proxy.set_blackhole(false);
    client.write_all(b"pong").await.unwrap();
    let mut buf = [0u8; 4];
    timeout(Duration::from_secs(1), client.read_exact(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"pong");
}

#[tokio::test]
async fn holding_upstream_delays_what_clients_send_without_losing_it_and_lets_the_server_speak() {
    // The server's bytes still reach the client while the client's are held.
    let greeter = greeting_server(b"hello").await;
    let proxy = ChaosProxy::start(greeter).await.unwrap();
    proxy.set_hold_upstream(true);
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    let mut buf = [0u8; 5];
    timeout(Duration::from_secs(1), client.read_exact(&mut buf)).await.unwrap().unwrap();
    assert_eq!(&buf, b"hello");

    // What the client sends waits in the proxy, and arrives once the hold is lifted.
    proxy.set_upstream(echo_server().await);
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    let res = timeout(Duration::from_millis(300), client.read_exact(&mut buf)).await;
    assert!(res.is_err(), "nothing reaches the server while held");
    proxy.set_hold_upstream(false);
    timeout(Duration::from_secs(1), client.read_exact(&mut buf)).await.unwrap().unwrap();
    assert_eq!(&buf, b"ping");
}

#[tokio::test]
async fn holding_downstream_stops_reading_the_server_without_losing_anything() {
    // While held, what the server sends is not read: it waits in the sockets and arrives once the
    // hold is lifted. The client's bytes still reach the server.
    let upstream = echo_server().await;
    let proxy = ChaosProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(b"warm").await.unwrap();
    let mut buf = [0u8; 4];
    timeout(Duration::from_secs(1), client.read_exact(&mut buf)).await.unwrap().unwrap();
    proxy.set_hold_downstream(true);
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.write_all(b"ping").await.unwrap();
    let res = timeout(Duration::from_millis(300), client.read_exact(&mut buf)).await;
    assert!(res.is_err(), "nothing comes back while the server is not read");
    proxy.set_hold_downstream(false);
    timeout(Duration::from_secs(1), client.read_exact(&mut buf)).await.unwrap().unwrap();
    assert_eq!(&buf, b"ping");
}

#[tokio::test]
async fn counts_accepted_connections() {
    let upstream = echo_server().await;
    let proxy = ChaosProxy::start(upstream).await.unwrap();

    let _a = TcpStream::connect(proxy.addr()).await.unwrap();
    let _b = TcpStream::connect(proxy.addr()).await.unwrap();
    // Give the accept loop a moment to observe both connections.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(proxy.connections_accepted(), 2);
}

#[tokio::test]
async fn kill_connections_resets_instead_of_closing_cleanly() {
    let upstream = echo_server().await;
    let proxy = ChaosProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(b"x").await.unwrap();
    let mut buf = [0u8; 1];
    timeout(Duration::from_secs(1), client.read_exact(&mut buf)).await.unwrap().unwrap();

    proxy.kill_connections();

    // An abrupt kill is a TCP reset, which the client sees as an error, not as end-of-stream.
    let result = timeout(Duration::from_secs(2), client.read(&mut buf)).await.unwrap();
    assert!(result.is_err(), "expected a connection reset, got {result:?}");
}

/// Starts a server that answers every connection with `greeting` and then echoes nothing.
async fn greeting_server(greeting: &'static [u8]) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let _ = sock.write_all(greeting).await;
                let mut buf = [0u8; 1024];
                while matches!(sock.read(&mut buf).await, Ok(n) if n > 0) {}
            });
        }
    });
    addr
}

#[tokio::test]
async fn new_connections_go_to_the_new_upstream() {
    let first = greeting_server(b"first").await;
    let second = greeting_server(b"second").await;
    let proxy = ChaosProxy::start(first).await.unwrap();
    let mut buf = [0u8; 6];
    let mut a = TcpStream::connect(proxy.addr()).await.unwrap();
    timeout(Duration::from_secs(1), a.read_exact(&mut buf[..5])).await.unwrap().unwrap();
    assert_eq!(&buf[..5], b"first");
    proxy.set_upstream(second);
    let mut b = TcpStream::connect(proxy.addr()).await.unwrap();
    timeout(Duration::from_secs(1), b.read_exact(&mut buf)).await.unwrap().unwrap();
    assert_eq!(&buf, b"second");
}

#[tokio::test]
async fn records_what_each_client_sent() {
    let upstream = echo_server().await;
    let proxy = ChaosProxy::start(upstream).await.unwrap();
    let mut buf = [0u8; 5];
    let mut a = TcpStream::connect(proxy.addr()).await.unwrap();
    a.write_all(b"hello").await.unwrap();
    timeout(Duration::from_secs(1), a.read_exact(&mut buf)).await.unwrap().unwrap();
    let mut b = TcpStream::connect(proxy.addr()).await.unwrap();
    b.write_all(b"world").await.unwrap();
    timeout(Duration::from_secs(1), b.read_exact(&mut buf)).await.unwrap().unwrap();
    // Only the client's side is recorded, per connection in the order they were accepted.
    assert_eq!(proxy.client_bytes(), vec![b"hello".to_vec(), b"world".to_vec()]);
}

/// A fixed delay each way: an echo takes both delays, the bytes keep their order, and a large
/// transfer is not slowed to one buffer per delay.
#[tokio::test]
async fn a_delay_each_way_holds_every_byte_that_long_in_order() {
    let upstream = echo_server().await;
    let proxy = ChaosProxy::start(upstream).await.unwrap();
    proxy.set_delay(Duration::from_millis(30), Duration::from_millis(20));
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();

    let started = tokio::time::Instant::now();
    client.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    timeout(Duration::from_secs(2), client.read_exact(&mut buf)).await.unwrap().unwrap();
    let took = started.elapsed();
    assert_eq!(&buf, b"ping");
    assert!(took >= Duration::from_millis(50), "both delays: {took:?}");
    assert!(took < Duration::from_millis(150), "not much more: {took:?}");

    // 4 MB both ways through the delays: in order, and in far less than 512 delays.
    let data: Vec<u8> = (0..4 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    let (mut read, mut write) = client.into_split();
    let sent = data.clone();
    let writer = tokio::spawn(async move { write.write_all(&sent).await.unwrap() });
    let started = tokio::time::Instant::now();
    let mut back = vec![0u8; data.len()];
    timeout(Duration::from_secs(10), read.read_exact(&mut back)).await.unwrap().unwrap();
    writer.await.unwrap();
    assert!(back == data, "every byte back, in order");
    assert!(started.elapsed() < Duration::from_secs(3), "the delay does not limit the rate: {:?}", started.elapsed());
}

#[tokio::test]
async fn the_delay_applies_to_connections_accepted_after_it_is_set() {
    let upstream = echo_server().await;
    let proxy = ChaosProxy::start(upstream).await.unwrap();
    let mut before = TcpStream::connect(proxy.addr()).await.unwrap();
    before.write_all(b"a").await.unwrap();
    let mut buf = [0u8; 1];
    before.read_exact(&mut buf).await.unwrap();
    proxy.set_delay(Duration::from_millis(100), Duration::from_millis(100));
    let started = tokio::time::Instant::now();
    before.write_all(b"b").await.unwrap();
    before.read_exact(&mut buf).await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(100), "an open connection keeps its delay: {:?}", started.elapsed());
}
