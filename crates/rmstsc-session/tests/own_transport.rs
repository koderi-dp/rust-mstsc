//! The client's own transport against a stand-in server: a QUIC endpoint that carries each session
//! stream to the in-process RDP test server over TCP, and can close a QUIC connection with one of
//! the server's close codes without passing on anything more. So the close code is the only word
//! the client gets of how the session ended, as when RDP's own last messages are lost.
#![allow(clippy::unwrap_used)]

mod support;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use quinn::crypto::rustls::QuicServerConfig;
use quinn::{Connection, Endpoint, VarInt};
use rmstsc_resilience::{Backoff, Limits, ReconnectController, ServerEndReason, StopReason};
use rmstsc_session::{IronRdpEngine, QuicOffer, SessionEvent, Supervisor};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::sync::{Mutex, mpsc};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

/// The stand-in: QUIC on 127.0.0.1, each session stream relayed to `rdp`.
struct StandIn {
    endpoint: Endpoint,
    accepted: Arc<AtomicU64>,
    connections: Arc<Mutex<Vec<Connection>>>,
}

fn server_config() -> quinn::ServerConfig {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap().self_signed(&key).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der())))
        .unwrap();
    tls.alpn_protocols = vec![b"rmstsc/1".to_vec()];
    tls.max_early_data_size = 0;
    quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()))
}

fn stand_in(rdp: SocketAddr) -> StandIn {
    let endpoint = Endpoint::server(server_config(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
    let accepted = Arc::new(AtomicU64::new(0));
    let connections = Arc::new(Mutex::new(Vec::new()));
    let (e, a, c) = (endpoint.clone(), accepted.clone(), connections.clone());
    tokio::spawn(async move {
        while let Some(incoming) = e.accept().await {
            let Ok(connection) = incoming.await else { continue };
            a.fetch_add(1, Ordering::SeqCst);
            c.lock().await.push(connection.clone());
            tokio::spawn(async move {
                let Ok((mut send, mut recv)) = connection.accept_bi().await else { return };
                let tcp = tokio::net::TcpStream::connect(rdp).await.unwrap();
                let (mut tcp_read, mut tcp_write) = tcp.into_split();
                tokio::join!(
                    async { drop(tokio::io::copy(&mut recv, &mut tcp_write).await) },
                    async { drop(tokio::io::copy(&mut tcp_read, &mut send).await) },
                );
            });
        }
    });
    StandIn { endpoint, accepted, connections }
}

async fn wait_for(rx: &mut mpsc::Receiver<SessionEvent>, pred: impl Fn(&SessionEvent) -> bool) -> SessionEvent {
    while let Some(ev) = rx.recv().await {
        if pred(&ev) {
            return ev;
        }
    }
    panic!("event stream ended before the expected event");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_logoff_told_only_by_the_quic_close_code_is_shown_and_not_retried() {
    timeout(Duration::from_secs(60), async {
        // The RDP server issues a reconnect cookie, so a lost transport would be resumed.
        let rdp = support::spawn_cookie_test_server().await.unwrap();
        let quic = stand_in(rdp.addr);
        let port = quic.endpoint.local_addr().unwrap().port();
        let target = rmstsc_session::Target { own_transport: Some(QuicOffer { port }), ..support::target(rdp.addr, "pass") };
        let engine = IronRdpEngine::new(&target).unwrap();
        let (tx, mut rx) = mpsc::channel(256);
        let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()));
        let task = tokio::spawn(supervisor.run(tx, CancellationToken::new()));
        wait_for(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(quic.accepted.load(Ordering::SeqCst), 1, "the session runs inside QUIC");
        // Logged off: the server's QUIC close (code 1) is all the client hears.
        quic.connections.lock().await[0].close(VarInt::from_u32(1), b"logged off");
        let ev = wait_for(&mut rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Reconnecting { .. })).await;
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::LoggedOff))), "got {ev:?}");
        assert_eq!(task.await.unwrap(), StopReason::ServerClosed(ServerEndReason::LoggedOff));
        assert_eq!(quic.accepted.load(Ordering::SeqCst), 1, "no second connect");
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_code_that_names_no_final_ending_is_resumed_as_a_lost_link() {
    timeout(Duration::from_secs(60), async {
        let rdp = support::spawn_cookie_test_server().await.unwrap();
        let quic = stand_in(rdp.addr);
        let port = quic.endpoint.local_addr().unwrap().port();
        let target = rmstsc_session::Target { own_transport: Some(QuicOffer { port }), ..support::target(rdp.addr, "pass") };
        let engine = IronRdpEngine::new(&target).unwrap();
        let (tx, mut rx) = mpsc::channel(256);
        let close = CancellationToken::new();
        let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()));
        let task = tokio::spawn(supervisor.run(tx, close.clone()));
        wait_for(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        // "The client stalled" (code 6): the session is resumed with the cookie, inside QUIC again.
        quic.connections.lock().await[0].close(VarInt::from_u32(6), b"client stalled");
        wait_for(&mut rx, |e| matches!(e, SessionEvent::Reconnecting { .. })).await;
        wait_for(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        assert_eq!(quic.accepted.load(Ordering::SeqCst), 2);
        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
    })
    .await
    .expect("test timed out");
}
