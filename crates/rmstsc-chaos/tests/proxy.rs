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
