//! End to end, the client's choice of transport (plan 7): our client's engine with the own
//! transport on, against `rmstsc-server` with QUIC on. The session runs inside QUIC when the
//! server answers; when QUIC is silent it runs over TCP after the wait, with one logon per attempt
//! whichever transport carries it. TCP goes through `rmstsc-chaos`'s proxy where a test must see
//! that no TCP connection was made, and QUIC through its UDP relay where a test silences or delays it.
#![allow(clippy::unwrap_used)]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rmstsc_chaos::{ChaosProxy, UdpChaos};
use rmstsc_resilience::{Backoff, Limits, ReconnectController, StopReason};
use rmstsc_server::{Authentication, Credentials, DisplaySource, OwnTransport, Server, ServerConfig, ServerStats};
use rmstsc_session::{
    ChosenTransport, DisplayReset, IronRdpEngine, NetworkChanges, OwnTransportState, QuicOffer, Secret, SessionEvent, Supervisor, Target,
};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const WIDTH: u16 = 800;
const HEIGHT: u16 = 600;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestServer {
    tcp: SocketAddr,
    quic: SocketAddr,
    sha256: [u8; 32],
    stats: Arc<ServerStats>,
    dir: std::path::PathBuf,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        drop(self.shutdown.take());
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

fn localhost(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// The server on 127.0.0.1 with TCP and QUIC, the test pattern, and "user"/"pass".
async fn spawn_server() -> TestServer {
    let dir = std::env::temp_dir().join(format!("rmstsc-server-e2e-own-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let mut config = ServerConfig::new(0, dir.clone());
    config.listen = vec![localhost(0)];
    config.authentication = Authentication::FixedForTests {
        accounts: vec![Credentials { username: "user".to_owned(), password: "pass".to_owned(), domain: None }],
        allowed_user: Some("user".to_owned()),
    };
    config.display = DisplaySource::TestPattern { width: WIDTH, height: HEIGHT };
    config.own_transport = Some(OwnTransport::new(vec![localhost(0)]));
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("rmstsc-server-under-test".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let server = Server::bind(config).await.unwrap();
                let _ = ready_tx.send((server.local_addrs()[0], server.quic_addrs()[0], server.certificate_sha256(), server.stats()));
                tokio::select! {
                    r = server.run() => r.unwrap(),
                    _ = shutdown_rx => {}
                }
            });
        })
        .unwrap();
    let (tcp, quic, sha256, stats) = ready_rx.await.unwrap();
    TestServer { tcp, quic, sha256, stats, dir, shutdown: Some(shutdown) }
}

/// A target to `tcp` with the own transport to `quic`'s port (both on 127.0.0.1), pinned to the
/// server's certificate.
fn target(server: &TestServer, tcp: SocketAddr, quic: SocketAddr, password: &str) -> Target {
    Target {
        host: tcp.ip().to_string(),
        port: tcp.port(),
        username: "user".to_owned(),
        domain: None,
        password: Secret::new(password.to_owned()),
        width: WIDTH,
        height: HEIGHT,
        accept_invalid_certificate: false,
        allow_tls_only: false,
        pinned_cert_sha256: Some(server.sha256),
        ask_about_certificate: false,
        silence_timeout: None,
        scale_factor: None,
        sound: false,
        clipboard: None,
        udp: None,
        h264: false,
        decode: rmstsc_session::H264Decode::Cpu,
        graphics: None,
        own_transport: Some(QuicOffer { port: quic.port() }),
    }
}

struct Client {
    rx: mpsc::Receiver<SessionEvent>,
    close: CancellationToken,
    task: tokio::task::JoinHandle<StopReason>,
    own: OwnTransportState,
    network: NetworkChanges,
    display_reset: DisplayReset,
    started: Instant,
}

fn start_client(target: &Target) -> Client {
    let network = NetworkChanges::default();
    let engine = IronRdpEngine::new(target).unwrap().with_network_changes(network.clone());
    let own = engine.own_transport().expect("the own transport was asked for");
    let (tx, rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_network_changes(network.clone());
    let display_reset = supervisor.display_reset();
    let started = Instant::now();
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    Client { rx, close, task, own, network, display_reset, started }
}

async fn wait_for(rx: &mut mpsc::Receiver<SessionEvent>, pred: impl Fn(&SessionEvent) -> bool) -> SessionEvent {
    while let Some(ev) = rx.recv().await {
        if pred(&ev) {
            return ev;
        }
    }
    panic!("event stream ended before the expected event");
}

async fn connected(c: &mut Client) {
    let ev = wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected | SessionEvent::Stopped(_))).await;
    assert!(matches!(ev, SessionEvent::Connected), "got {ev:?}");
    wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
}

/// Has the supervisor replace the connection (the cookie resume after a display reset, as after a
/// drop), until it says it reconnects: a request while the supervisor is not listening is not
/// remembered.
async fn replace_connection(c: &mut Client) {
    loop {
        c.display_reset.request();
        if timeout(Duration::from_millis(500), wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Reconnecting { .. }))).await.is_ok() {
            return;
        }
    }
}

async fn limit<F: std::future::Future>(f: F) -> F::Output {
    timeout(Duration::from_secs(90), f).await.expect("test timed out")
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    let started = Instant::now();
    while !check() {
        assert!(started.elapsed() < Duration::from_secs(20), "{what}: not within 20 s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn get(counter: &AtomicU64) -> u64 {
    ServerStats::get(counter)
}

/// Nothing on the server says the choice was made: no failed or delayed logon, no refused or
/// dropped connection, no session ended (preempted) while one is live.
fn no_trace(server: &TestServer) {
    let s = &server.stats;
    assert_eq!(get(&s.logons_failed), 0, "no failed logon");
    assert_eq!(get(&s.logons_delayed), 0, "no logon held back");
    assert_eq!(get(&s.connections_dropped_while_throttled), 0);
    assert_eq!(get(&s.connections_refused_by_address), 0);
    assert_eq!(get(&s.sessions_started), 1, "one logon");
    assert_eq!(get(&s.connections_ended), 0, "no connection was preempted");
}

async fn stop(c: Client) {
    c.close.cancel();
    assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_quic_answering_the_session_runs_inside_it() {
    limit(async {
        let server = spawn_server().await;
        let tcp = ChaosProxy::start(server.tcp).await.unwrap();
        let mut c = start_client(&target(&server, tcp.addr(), server.quic, "pass"));
        connected(&mut c).await;
        assert_eq!(c.own.current(), Some(ChosenTransport::Quic));
        assert_eq!(c.own.counts().inside_quic, 1);
        assert_eq!(tcp.connections_accepted(), 0, "no TCP connection at all");
        assert_eq!(get(&server.stats.quic_handshakes), 1);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_udp_silent_the_session_runs_over_tcp_within_the_wait() {
    limit(async {
        let server = spawn_server().await;
        let relay = UdpChaos::start(server.quic).await.unwrap();
        relay.set_silence(true);
        let mut c = start_client(&target(&server, server.tcp, relay.addr(), "pass"));
        connected(&mut c).await;
        let took = c.started.elapsed();
        assert_eq!(c.own.current(), Some(ChosenTransport::TcpQuicNotAnswered));
        let counts = c.own.counts();
        assert_eq!((counts.handshakes_started, counts.inside_quic, counts.over_tcp), (1, 0, 1));
        assert_eq!(get(&server.stats.quic_handshakes), 0);
        // The 400 ms wait and a connection on loopback.
        assert!(took >= Duration::from_millis(400) && took < Duration::from_secs(3), "connected after {took:?}");
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_logon_per_attempt_whichever_transport_wins() {
    limit(async {
        let server = spawn_server().await;
        // A Retry and the handshake take two round trips: about 480 ms, just after the wait.
        let relay = UdpChaos::start(server.quic).await.unwrap();
        relay.set_delay(Duration::from_millis(120), Duration::from_millis(120));
        let mut c = start_client(&target(&server, server.tcp, relay.addr(), "pass"));
        connected(&mut c).await;
        assert_eq!(c.own.current(), Some(ChosenTransport::TcpQuicNotAnswered));
        // The late handshake completed and was closed without a stream.
        eventually("the late handshake closed", || c.own.counts().late_handshakes_closed == 1).await;
        // One CredSSP exchange in all.
        assert_eq!(get(&server.stats.sessions_started) + get(&server.stats.logons_failed), 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        no_trace(&server);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_choice_leaves_no_trace_on_the_server() {
    limit(async {
        // Inside QUIC.
        let server = spawn_server().await;
        let mut c = start_client(&target(&server, server.tcp, server.quic, "pass"));
        connected(&mut c).await;
        assert_eq!(c.own.current(), Some(ChosenTransport::Quic));
        no_trace(&server);
        stop(c).await;
        // After a fallback.
        let server = spawn_server().await;
        let relay = UdpChaos::start(server.quic).await.unwrap();
        relay.set_silence(true);
        let mut c = start_client(&target(&server, server.tcp, relay.addr(), "pass"));
        connected(&mut c).await;
        assert_eq!(c.own.current(), Some(ChosenTransport::TcpQuicNotAnswered));
        no_trace(&server);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_certificate_over_quic_does_not_fall_back_and_is_not_sticky() {
    limit(async {
        let server = spawn_server().await;
        let tcp = ChaosProxy::start(server.tcp).await.unwrap();
        // The window asks about a certificate it does not trust.
        let asking = Target { pinned_cert_sha256: None, ask_about_certificate: true, ..target(&server, tcp.addr(), server.quic, "pass") };
        let mut c = start_client(&asking);
        let ev = wait_for(&mut c.rx, |e| matches!(e, SessionEvent::CertificateRejected(_) | SessionEvent::Connected | SessionEvent::Stopped(_))).await;
        let SessionEvent::CertificateRejected(certificate) = ev else { panic!("got {ev:?}") };
        assert_eq!(certificate.sha256, server.sha256, "the same details as on TCP");
        assert_eq!(c.task.await.unwrap(), StopReason::CertificateRejected);
        assert_eq!(c.own.counts().certificates_rejected, 1);
        assert_eq!(tcp.connections_accepted(), 0, "no fallback to TCP");
        // The user said yes: the next attempt pins the certificate and runs inside QUIC.
        let mut c = start_client(&Target { pinned_cert_sha256: Some(certificate.sha256), ..asking });
        connected(&mut c).await;
        assert_eq!(c.own.current(), Some(ChosenTransport::Quic));
        assert_eq!(c.own.counts().skipped_while_sticky, 0, "not sticky");
        assert_eq!(tcp.connections_accepted(), 0);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_certificate_is_reported_before_any_credential_over_quic() {
    limit(async {
        let server = spawn_server().await;
        let tcp = ChaosProxy::start(server.tcp).await.unwrap();
        // The headless client: nobody to ask, a TLS failure (exit code 3).
        let mut c = start_client(&Target { pinned_cert_sha256: None, ..target(&server, tcp.addr(), server.quic, "pass") });
        let ev = wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::NegotiationFailed)), "got {ev:?}");
        assert_eq!(get(&server.stats.logons_failed) + get(&server.stats.sessions_started), 0, "no credential reached the server");
        assert_eq!(get(&server.stats.quic_handshakes), 0, "the handshake did not complete");
        assert_eq!(tcp.connections_accepted(), 0);
        drop(c.task.await);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_password_stops_at_once_over_quic() {
    limit(async {
        let server = spawn_server().await;
        let tcp = ChaosProxy::start(server.tcp).await.unwrap();
        let mut c = start_client(&target(&server, tcp.addr(), server.quic, "wrong"));
        let ev = wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::AuthFailed)), "got {ev:?}");
        assert_eq!(c.task.await.unwrap(), StopReason::AuthFailed);
        assert_eq!(get(&server.stats.logons_failed), 1, "one logon counted");
        assert_eq!(c.own.counts().handshakes_started, 1);
        assert_eq!(c.own.counts().inside_quic, 1);
        assert_eq!(tcp.connections_accepted(), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_failed_handshake_the_next_attempts_do_not_wait() {
    limit(async {
        let server = spawn_server().await;
        let relay = UdpChaos::start(server.quic).await.unwrap();
        relay.set_silence(true);
        let mut c = start_client(&target(&server, server.tcp, relay.addr(), "pass"));
        connected(&mut c).await;
        // The connection is replaced (the cookie resume after a display reset, as after a drop).
        replace_connection(&mut c).await;
        connected(&mut c).await;
        let counts = c.own.counts();
        assert_eq!(counts.handshakes_started, 1, "the reconnect did not try QUIC again");
        assert_eq!(counts.skipped_while_sticky, 1);
        assert_eq!(counts.over_tcp, 2);
        // The server counts the resume a moment after the client hears of it.
        eventually("resumed with the cookie", || get(&server.stats.sessions_resumed_with_cookie) == 1).await;
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_route_change_tries_quic_again() {
    limit(async {
        let server = spawn_server().await;
        let relay = UdpChaos::start(server.quic).await.unwrap();
        relay.set_silence(true);
        let mut c = start_client(&target(&server, server.tcp, relay.addr(), "pass"));
        connected(&mut c).await;
        assert_eq!(c.own.current(), Some(ChosenTransport::TcpQuicNotAnswered));
        // The network changed and UDP passes now.
        relay.set_silence(false);
        c.network.signal();
        replace_connection(&mut c).await;
        connected(&mut c).await;
        assert_eq!(c.own.counts().handshakes_started, 2);
        assert_eq!(c.own.current(), Some(ChosenTransport::Quic));
        // The server counts the resume a moment after the client hears of it.
        eventually("resumed with the cookie", || get(&server.stats.sessions_resumed_with_cookie) == 1).await;
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quic_connection_lost_in_a_session_reconnects_over_tcp_with_the_cookie() {
    limit(async {
        let server = spawn_server().await;
        let relay = UdpChaos::start(server.quic).await.unwrap();
        let mut c = start_client(&target(&server, server.tcp, relay.addr(), "pass"));
        connected(&mut c).await;
        assert_eq!(c.own.current(), Some(ChosenTransport::Quic));
        // The QUIC connection goes and both sides know it (closed here; the idle time would end
        // it on both after 75 s), and then UDP is blocked. (While the server still holds the
        // old session, a resume preempts it and the server takes no cookie, over TCP as well.)
        replace_connection(&mut c).await;
        eventually("the server saw the QUIC connection end", || get(&server.stats.connections_ended) == 1).await;
        relay.set_silence(true);
        let reconnecting = Instant::now();
        connected(&mut c).await;
        assert_eq!(c.own.current(), Some(ChosenTransport::TcpQuicNotAnswered));
        let counts = c.own.counts();
        assert_eq!((counts.handshakes_started, counts.inside_quic, counts.over_tcp), (2, 1, 1));
        // A server that answered QUIC before gets the longer wait.
        assert!(reconnecting.elapsed() >= Duration::from_millis(1500), "back after {:?}", reconnecting.elapsed());
        // The server counts the resume a moment after the client hears of it.
        eventually("resumed with the cookie", || get(&server.stats.sessions_resumed_with_cookie) == 1).await;
        assert_eq!(get(&server.stats.logons_failed), 0);
        stop(c).await;
    })
    .await;
}

/// The client reads the server's close codes by a table of its own: both must agree.
#[test]
fn the_client_and_the_server_agree_on_the_close_codes() {
    use rmstsc_server::quic::CloseCode;
    use rmstsc_session::OwnTransportClose;
    for code in 0..=1024u64 {
        let server = CloseCode::from_code(code).map(|c| format!("{c:?}"));
        let client = OwnTransportClose::from_code(code).map(|c| format!("{c:?}"));
        assert_eq!(server, client, "code {code}");
    }
}
