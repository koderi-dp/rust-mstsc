//! End to end, the own transport (plan 7, task 4): `rmstsc-server` taking RDP inside QUIC. Our
//! client's engine is given a stream connector of the test's own that opens a QUIC connection and
//! its session stream (the client's real connector is task 5); the limits a connection is held to
//! before its logon are tried with `quinn` clients and, for the Retry, a raw UDP socket.
#![allow(clippy::unwrap_used)]

use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use quinn::crypto::rustls::QuicClientConfig;
use quinn::{ClientConfig, Connection, ConnectionError, Endpoint, TransportConfig};
use rmstsc_resilience::{Backoff, Limits, ReconnectController, ServerEndReason, StopReason};
use rmstsc_server::quic::CloseCode;
use rmstsc_server::{
    Authentication, Credentials, DisplaySource, EndReason, InjectedScreen, OwnTransport, QuicLimits, Server, ServerConfig, ServerStats, ThrottlePolicy,
    pattern,
};
use rmstsc_session::{IronRdpEngine, Secret, SessionEvent, SharedFramebuffer, SharedUdp, StreamConnector, SuppliedStream, Supervisor, Target, UdpOffer, UdpState};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::Digest as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const WIDTH: u16 = 800;
const HEIGHT: u16 = 600;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestServer {
    /// The TCP listener.
    tcp: SocketAddr,
    /// The QUIC endpoint.
    quic: SocketAddr,
    sha256: [u8; 32],
    stats: Arc<ServerStats>,
    ender: rmstsc_server::SessionEnder,
    dir: std::path::PathBuf,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        drop(self.shutdown.take());
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

fn account(user: &str, password: &str) -> Credentials {
    Credentials { username: user.to_owned(), password: password.to_owned(), domain: None }
}

fn localhost(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// The server on 127.0.0.1 with the own transport on (TCP and QUIC on ports of their own), the
/// test pattern, and "user"/"pass", which may log on.
async fn spawn_server(tweak: impl FnOnce(&mut ServerConfig) + Send + 'static) -> TestServer {
    let dir = std::env::temp_dir().join(format!("rmstsc-server-e2e-quic-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let mut config = ServerConfig::new(0, dir.clone());
    config.listen = vec![localhost(0)];
    config.authentication = Authentication::FixedForTests { accounts: vec![account("user", "pass")], allowed_user: Some("user".to_owned()) };
    config.display = DisplaySource::TestPattern { width: WIDTH, height: HEIGHT };
    config.own_transport = Some(OwnTransport::new(vec![localhost(0)]));
    tweak(&mut config);

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("rmstsc-server-under-test".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let server = Server::bind(config).await.unwrap();
                let _ = ready_tx.send((server.local_addrs()[0], server.quic_addrs()[0], server.certificate_sha256(), server.stats(), server.session_ender()));
                tokio::select! {
                    r = server.run() => r.unwrap(),
                    _ = shutdown_rx => {}
                }
            });
        })
        .unwrap();
    let (tcp, quic, sha256, stats, ender) = ready_rx.await.unwrap();
    TestServer { tcp, quic, sha256, stats, ender, dir, shutdown: Some(shutdown) }
}

/// Accepts the server's certificate by the SHA-256 of its DER bytes only (as our client pins a
/// self-signed server), checking the handshake's signatures; `delay` stalls the check, as a
/// client that never finishes its handshake.
#[derive(Debug)]
struct PinnedVerifier {
    sha256: [u8; 32],
    provider: Arc<CryptoProvider>,
    delay: Duration,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        std::thread::sleep(self.delay);
        let digest: [u8; 32] = sha2::Sha256::digest(end_entity.as_ref()).into();
        if digest == self.sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// The client's TLS, built by hand with aws-lc-rs named, application protocol `rmstsc/1`.
fn client_tls(sha256: [u8; 32], delay: Duration) -> rustls::ClientConfig {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedVerifier { sha256, provider, delay }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![rmstsc_server::quic::ALPN.to_vec()];
    tls
}

fn client_config(tls: rustls::ClientConfig, transport: TransportConfig) -> ClientConfig {
    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
    config.transport_config(Arc::new(transport));
    config
}

fn pinned(server: &TestServer) -> ClientConfig {
    client_config(client_tls(server.sha256, Duration::ZERO), TransportConfig::default())
}

/// A QUIC client endpoint on `ip` (any port), on the caller's runtime.
fn client_endpoint(ip: Ipv4Addr) -> Endpoint {
    Endpoint::client(SocketAddr::from((ip, 0))).unwrap()
}

async fn handshake(endpoint: &Endpoint, config: ClientConfig, to: SocketAddr) -> Result<Connection, ConnectionError> {
    endpoint.connect_with(config, to, "localhost").unwrap().await
}

/// The application close code a connection ended with, if it ended that way.
async fn close_code(connection: &Connection) -> Option<CloseCode> {
    match connection.closed().await {
        ConnectionError::ApplicationClosed(close) => CloseCode::from_code(close.error_code.into_inner()),
        other => panic!("not closed by the server's application: {other:?}"),
    }
}

/// The session stream as IronRDP's client reads and writes it.
struct Pipe {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

impl AsyncRead for Pipe {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.get_mut().recv), cx, buf)
    }
}

impl AsyncWrite for Pipe {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.get_mut().send), cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().send), cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().send), cx)
    }
}

/// What the test's connector did.
#[derive(Default)]
struct Record {
    calls: AtomicU64,
    connections: Mutex<Vec<Connection>>,
    /// Calls after this many fail (a network without UDP), so a lost connection is not replaced.
    fail_after: AtomicU64,
}

impl Record {
    fn new() -> Arc<Self> {
        Arc::new(Self { fail_after: AtomicU64::new(u64::MAX), ..Self::default() })
    }

    fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }

    fn connection(&self, index: usize) -> Connection {
        self.connections.lock().unwrap()[index].clone()
    }
}

/// A connector that opens a QUIC connection to `to` and its session stream, for every
/// connection IronRDP makes.
fn connector(endpoint: Endpoint, config: ClientConfig, to: SocketAddr, record: Arc<Record>) -> StreamConnector {
    Arc::new(move |_destination| {
        let (endpoint, config, record) = (endpoint.clone(), config.clone(), record.clone());
        Box::pin(async move {
            let call = record.calls.fetch_add(1, Ordering::SeqCst);
            if call >= record.fail_after.load(Ordering::SeqCst) {
                return Err(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "no QUIC in this test any more"));
            }
            let connecting = endpoint.connect_with(config, to, "localhost").map_err(std::io::Error::other)?;
            let connection = connecting.await.map_err(std::io::Error::other)?;
            let (send, recv) = connection.open_bi().await.map_err(std::io::Error::other)?;
            record.connections.lock().unwrap().push(connection);
            Ok(Some(SuppliedStream::new(Pipe { send, recv }, endpoint.local_addr()?)))
        })
    })
}

fn target(server: &TestServer, password: &str) -> Target {
    Target {
        host: server.tcp.ip().to_string(),
        port: server.tcp.port(),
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
        // Asked for: a session inside QUIC must not set RDP's UDP side channel up anyway.
        udp: Some(UdpOffer::Default),
        h264: false,
        decode: rmstsc_session::H264Decode::Cpu,
        graphics: None,
        own_transport: None,
    }
}

struct Client {
    framebuffer: SharedFramebuffer,
    udp: SharedUdp,
    rx: mpsc::Receiver<SessionEvent>,
    close: CancellationToken,
    task: tokio::task::JoinHandle<StopReason>,
    record: Arc<Record>,
    _endpoint: Endpoint,
}

/// Our client over QUIC to `server`, from its own endpoint on 127.0.0.1.
fn start_client(server: &TestServer, target: &Target) -> Client {
    let endpoint = client_endpoint(Ipv4Addr::LOCALHOST);
    let record = Record::new();
    let engine = IronRdpEngine::new_with_stream_connector(target, connector(endpoint.clone(), pinned(server), server.quic, record.clone())).unwrap();
    let framebuffer = engine.framebuffer();
    let udp = engine.udp();
    let (tx, rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()));
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    Client { framebuffer, udp, rx, close, task, record, _endpoint: endpoint }
}

async fn wait_for(rx: &mut mpsc::Receiver<SessionEvent>, pred: impl Fn(&SessionEvent) -> bool) -> SessionEvent {
    while let Some(ev) = rx.recv().await {
        if pred(&ev) {
            return ev;
        }
    }
    panic!("event stream ended before the expected event");
}

async fn limit<F: std::future::Future>(f: F) -> F::Output {
    timeout(Duration::from_secs(90), f).await.expect("test timed out")
}

/// Waits until `check` holds, for at most 20 s; how long it took.
async fn eventually(what: &str, check: impl Fn() -> bool) -> Duration {
    let started = Instant::now();
    while !check() {
        assert!(started.elapsed() < Duration::from_secs(20), "{what}: not within 20 s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    started.elapsed()
}

fn distance(a: u32, b: u32) -> u32 {
    (0..3).map(|i| ((a >> (8 * i)) & 0xFF).abs_diff((b >> (8 * i)) & 0xFF)).max().unwrap_or(0)
}

/// The bar's left edge on the middle row, if the picture is the pattern (as in `e2e_server`).
fn bar_position(framebuffer: &SharedFramebuffer) -> Option<u16> {
    framebuffer.take_dirty(|s| {
        assert_eq!((s.width, s.height), (WIDTH, HEIGHT));
        let background = s.pixels.iter().filter(|p| distance(**p, pattern::BACKGROUND) <= 8).count();
        assert!(background * 100 >= s.pixels.len() * 90, "the picture is mostly the pattern's background");
        let row = &s.pixels[usize::from(HEIGHT / 2) * usize::from(WIDTH)..][..usize::from(WIDTH)];
        let bar: Vec<usize> = (0..row.len()).filter(|x| distance(row[*x], pattern::BAR) <= 24).collect();
        let (first, last) = (*bar.first()?, *bar.last()?);
        assert!((last - first + 1).abs_diff(usize::from(pattern::BAR_WIDTH)) <= 4, "one bar, got pixels {first}..={last}");
        u16::try_from(first).ok()
    })?
}

/// Waits until the bar has been seen at two places.
async fn the_bar_moves(c: &mut Client) {
    let mut positions = Vec::new();
    while positions.len() < 2 || positions.iter().all(|p| *p == positions[0]) {
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        if let Some(x) = bar_position(&c.framebuffer) {
            positions.push(x);
        }
        assert!(positions.len() < 300, "the bar never moved: {positions:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pattern_reaches_a_client_through_quic() {
    limit(async {
        // Bitmaps: a client that does not ask for H.264.
        let server = spawn_server(|_| {}).await;
        let mut c = start_client(&server, &target(&server, "pass"));
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        the_bar_moves(&mut c).await;
        assert_eq!(c.record.calls(), 1, "one connection, inside QUIC");
        assert_eq!(ServerStats::get(&server.stats.quic_handshakes), 1);
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 1);
        assert_eq!(ServerStats::get(&server.stats.h264_frames), 0, "bitmaps");
        // RDP's UDP side channel is not set up for a session that came by QUIC.
        assert!(matches!(c.udp.get(), UdpState::NotAsked | UdpState::NotOffered | UdpState::Unknown), "UDP side channel: {:?}", c.udp.get());
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);

        // H.264, where our client decodes it (Windows); elsewhere it asks for none.
        if cfg!(windows) {
            let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
            let injected = InjectedScreen(screen);
            let server = spawn_server(move |c| {
                c.display = DisplaySource::Injected(injected);
                c.inject_input = false;
            })
            .await;
            let mut c = start_client(&server, &Target { h264: true, ..target(&server, "pass") });
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
            the_bar_moves(&mut c).await;
            assert!(ServerStats::get(&server.stats.h264_frames) >= 2, "the pattern came as H.264");
            assert_eq!(c.record.calls(), 1);
            c.close.cancel();
            assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
        }
    })
    .await;
}

/// Whether the server offers RDP's UDP side channel (an Initiate Multitransport Request) to an
/// IronRDP client that asks for it, driven step by step over `stream` up to its logon; the offer is
/// declined. Our own client never asks over a stream it was given, so this one is driven by hand.
async fn udp_offered_to_a_client_that_asks<S>(stream: S, client_addr: SocketAddr) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync,
{
    use ironrdp_client::config::{ClipboardType, ConfigBuilder, Destination};
    use ironrdp_pdu::gcc::MultiTransportFlags;
    use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
    use ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu;

    let config = ConfigBuilder::new()
        .with_destination(Destination::from_parts("localhost", 3389))
        .with_username("user")
        .with_password("pass")
        .with_desktop_width(WIDTH)
        .with_desktop_height(HEIGHT)
        .with_client_build(1)
        .with_client_dir("C:\\")
        .with_platform(MajorPlatformType::WINDOWS)
        .with_client_name("client")
        .with_clipboard(ClipboardType::Disable)
        .build()
        .unwrap();
    let mut connector_config = config.connector().clone();
    connector_config.multitransport_flags = Some(MultiTransportFlags::TRANSPORT_TYPE_UDP_FECR | MultiTransportFlags::SOFT_SYNC_TCP_TO_UDP);
    let mut connector = ironrdp_connector::ClientConnector::new(connector_config, client_addr);
    let mut framed = ironrdp_tokio::TokioFramed::new(stream);
    let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector).await.unwrap();
    let (tls, certificate) =
        ironrdp_tls::upgrade_with_certificate_validation(framed.into_inner_no_leftover(), "localhost", ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate)
            .await
            .unwrap();
    let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = ironrdp_tokio::TokioFramed::new(tls);
    let public_key = ironrdp_tls::extract_tls_server_public_key(&certificate).unwrap().to_owned();
    let mut offered = false;
    ironrdp_tokio::connect_finalize_with_multitransport(
        upgraded,
        connector,
        &mut framed,
        &mut ironrdp_tokio::reqwest::ReqwestNetworkClient::new(),
        "localhost".into(),
        public_key,
        None,
        async |_request, _soft_sync| {
            offered = true;
            Ok(ironrdp_connector::MultitransportResult::Failure(MultitransportResponsePdu::E_ABORT))
        },
    )
    .await
    .and_then(ironrdp_connector::ConnectionOutcome::into_connected)
    .expect("the client logs on");
    offered
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_udp_side_channel_is_offered_over_quic() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        // Over TCP the same client is offered it: it asks, and the server has UDP on.
        let tcp = tokio::net::TcpStream::connect(server.tcp).await.unwrap();
        let client_addr = tcp.local_addr().unwrap();
        assert!(udp_offered_to_a_client_that_asks(tcp, client_addr).await, "a client over TCP is offered the UDP side channel");

        // Inside QUIC it is not.
        let endpoint = client_endpoint(Ipv4Addr::LOCALHOST);
        let connection = handshake(&endpoint, pinned(&server), server.quic).await.unwrap();
        let (send, recv) = connection.open_bi().await.unwrap();
        let offered = udp_offered_to_a_client_that_asks(Pipe { send, recv }, endpoint.local_addr().unwrap()).await;
        assert!(!offered, "a client inside QUIC was offered RDP's UDP side channel");
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 2);
        connection.close(0u32.into(), b"done");
    })
    .await;
}

/// Runs one client over QUIC to its end (a refused logon); how long it took.
async fn failed_logon(server: &TestServer) -> Duration {
    let started = Instant::now();
    let mut c = start_client(server, &target(server, "wrong"));
    let ev = wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
    assert!(matches!(ev, SessionEvent::Stopped(StopReason::AuthFailed)), "got {ev:?}");
    assert_eq!(c.task.await.unwrap(), StopReason::AuthFailed);
    assert_eq!(c.record.calls(), 1, "the wrong password must not be tried again");
    started.elapsed()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_password_over_quic_is_refused_once_and_throttled_like_tcp() {
    limit(async {
        let delay = Duration::from_millis(1500);
        let server = spawn_server(move |c| c.throttle = ThrottlePolicy { free_failures: 1, base_delay: delay, ..ThrottlePolicy::default() }).await;
        let first = failed_logon(&server).await;
        assert!(first < delay, "the first attempt waited {first:?}");
        assert_eq!(ServerStats::get(&server.stats.logons_failed), 1);
        assert_eq!(ServerStats::get(&server.stats.logons_delayed), 0);
        // As over TCP: the next attempt from the address is held until its time.
        let second = failed_logon(&server).await;
        assert!(second + first >= delay, "the second attempt was not held back: {first:?} then {second:?}");
        assert_eq!(ServerStats::get(&server.stats.logons_delayed), 1);
        assert_eq!(ServerStats::get(&server.stats.logons_failed), 2);
        // The right password still gets in, after its own wait.
        let mut c = start_client(&server, &target(&server, "pass"));
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        assert_eq!(ServerStats::get(&server.stats.logons_delayed), 2);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// Opens the session stream and starts an RDP connection in it that never goes on (half a TPKT
/// header), so the stream is handed to the server and waits there.
async fn half_a_logon(connection: &Connection) -> (quinn::SendStream, quinn::RecvStream) {
    let (mut send, recv) = connection.open_bi().await.unwrap();
    send.write_all(&[3, 0]).await.unwrap();
    (send, recv)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_stream_before_the_logon_closes_the_connection() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let endpoint = client_endpoint(Ipv4Addr::LOCALHOST);

        // A second bidirectional stream.
        let connection = handshake(&endpoint, pinned(&server), server.quic).await.unwrap();
        let _session = half_a_logon(&connection).await;
        let (mut second, _) = connection.open_bi().await.unwrap();
        second.write_all(b"more").await.unwrap();
        assert_eq!(timeout(Duration::from_secs(5), close_code(&connection)).await.unwrap(), Some(CloseCode::UnexpectedStream));

        // A unidirectional stream.
        let connection = handshake(&endpoint, pinned(&server), server.quic).await.unwrap();
        let _session = half_a_logon(&connection).await;
        let mut uni = connection.open_uni().await.unwrap();
        uni.write_all(b"more").await.unwrap();
        assert_eq!(timeout(Duration::from_secs(5), close_code(&connection)).await.unwrap(), Some(CloseCode::UnexpectedStream));
        assert_eq!(ServerStats::get(&server.stats.quic_unexpected_streams), 2);

        // Datagrams are not offered at all.
        let connection = handshake(&endpoint, pinned(&server), server.quic).await.unwrap();
        // (`None`: the peer did not offer them; a datagram sent anyway breaks the protocol, and
        // quinn closes the connection.)
        assert_eq!(connection.max_datagram_size(), None, "the server takes no datagrams");
        connection.close(0u32.into(), b"done");
        assert_eq!(ServerStats::get(&server.stats.logons_failed), 0);
    })
    .await;
}

/// A client whose certificate check takes 7 s: its handshake does not finish within 5 s. On a
/// thread and runtime of its own, since the check blocks.
fn stalled_handshake(server: &TestServer) {
    let config = client_config(client_tls(server.sha256, Duration::from_secs(7)), TransportConfig::default());
    let to = server.quic;
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let endpoint = client_endpoint(Ipv4Addr::LOCALHOST);
            drop(handshake(&endpoint, config, to).await);
        });
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handshake_that_never_finishes_is_dropped_after_five_seconds() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let started = Instant::now();
        stalled_handshake(&server);
        eventually("the server dropped the handshake", || ServerStats::get(&server.stats.quic_handshakes_timed_out) == 1).await;
        let after = started.elapsed();
        assert!((Duration::from_millis(4900)..Duration::from_millis(6500)).contains(&after), "dropped after {after:?}");
        assert_eq!(ServerStats::get(&server.stats.quic_handshakes), 0);
        // It held no place: 16 others may still wait at once (the limit is tried below).
        assert_eq!(ServerStats::get(&server.stats.logons_failed), 0);
    })
    .await;
}

/// The first datagram a QUIC client sends (its Initial), caught on a plain UDP socket.
async fn a_clients_initial() -> Vec<u8> {
    let trap = tokio::net::UdpSocket::bind(localhost(0)).await.unwrap();
    let endpoint = client_endpoint(Ipv4Addr::LOCALHOST);
    let config = client_config(client_tls([0; 32], Duration::ZERO), TransportConfig::default());
    let _connecting = endpoint.connect_with(config, trap.local_addr().unwrap(), "localhost").unwrap();
    let mut buf = vec![0u8; 2048];
    let (len, _) = timeout(Duration::from_secs(5), trap.recv_from(&mut buf)).await.unwrap().unwrap();
    buf.truncate(len);
    buf
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_is_asked_to_prove_itself_before_any_handshake() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        // A sender that never answers what comes back (as a forged source address cannot): it
        // gets a Retry, every time, and nothing else; no handshake is started for it.
        let initial = a_clients_initial().await;
        let raw = tokio::net::UdpSocket::bind(localhost(0)).await.unwrap();
        for round in 1..=3 {
            raw.send_to(&initial, server.quic).await.unwrap();
            let mut buf = vec![0u8; 2048];
            let (len, _) = timeout(Duration::from_secs(5), raw.recv_from(&mut buf)).await.unwrap().unwrap();
            // A long header of type Retry (QUIC version 1: 0b1111_xxxx), small: no TLS in it.
            assert_eq!(buf[0] & 0xF0, 0xF0, "round {round}: a Retry, not a handshake packet (first byte {:#04x})", buf[0]);
            assert!(len < 400, "round {round}: a Retry is small, got {len} bytes");
            assert_eq!(ServerStats::get(&server.stats.quic_retries), round);
        }
        // Nothing more arrives: no handshake packets, no retransmissions.
        let mut buf = vec![0u8; 2048];
        assert!(timeout(Duration::from_millis(1500), raw.recv_from(&mut buf)).await.is_err(), "the server sent more than Retries");
        assert_eq!(ServerStats::get(&server.stats.quic_handshakes), 0);

        // A real client answers the Retry and connects. (A Retry goes to each datagram of its
        // first flight, which can be two: the post-quantum key share makes the ClientHello long.)
        let endpoint = client_endpoint(Ipv4Addr::LOCALHOST);
        let connection = handshake(&endpoint, pinned(&server), server.quic).await.unwrap();
        assert!(ServerStats::get(&server.stats.quic_retries) > 3);
        eventually("the server counts the handshake", || ServerStats::get(&server.stats.quic_handshakes) == 1).await;
        connection.close(0u32.into(), b"done");
    })
    .await;
}

fn refused(result: &Result<Connection, ConnectionError>) -> bool {
    matches!(result, Err(ConnectionError::ConnectionClosed(close)) if close.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_seventeenth_handshake_at_once_is_refused() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        // Sixteen, two from each of eight addresses, none of which opens its session stream.
        let mut waiting = Vec::new();
        let mut endpoints = Vec::new();
        for host in 10..18 {
            let endpoint = client_endpoint(Ipv4Addr::new(127, 0, 0, host));
            for _ in 0..2 {
                waiting.push(handshake(&endpoint, pinned(&server), server.quic).await.unwrap());
            }
            endpoints.push(endpoint);
        }
        // The seventeenth, from an address with none waiting.
        let seventeenth = client_endpoint(Ipv4Addr::new(127, 0, 0, 30));
        let result = handshake(&seventeenth, pinned(&server), server.quic).await;
        assert!(refused(&result), "the seventeenth: {result:?}");
        // (A refusal goes to each datagram of the client's first flight, which can be two.)
        let refusals = ServerStats::get(&server.stats.quic_refused);
        assert!(refusals >= 1);
        eventually("sixteen handshakes", || ServerStats::get(&server.stats.quic_handshakes) == 16).await;

        // Once they are gone (no session stream within 5 s), there is room again; but never for a
        // third from one address.
        eventually("the sixteen were closed", || ServerStats::get(&server.stats.quic_no_session_stream) == 16).await;
        let first = handshake(&seventeenth, pinned(&server), server.quic).await;
        let second = handshake(&seventeenth, pinned(&server), server.quic).await;
        assert!(first.is_ok() && second.is_ok(), "{first:?} {second:?}");
        let third = handshake(&seventeenth, pinned(&server), server.quic).await;
        assert!(refused(&third), "a third from one address: {third:?}");
        assert!(ServerStats::get(&server.stats.quic_refused) > refusals);
        drop((waiting, endpoints));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handshake_without_a_session_stream_counts_no_failed_logon_and_is_closed_after_five_seconds() {
    limit(async {
        // No free failures and a long delay: a single counted failure would hold the next logon.
        let server = spawn_server(|c| c.throttle = ThrottlePolicy { free_failures: 0, base_delay: Duration::from_secs(60), ..ThrottlePolicy::default() }).await;
        let endpoint = client_endpoint(Ipv4Addr::LOCALHOST);
        let connection = handshake(&endpoint, pinned(&server), server.quic).await.unwrap();
        let started = Instant::now();
        // Keep-alives flow (the server sends them, and the client answers), but do not help.
        assert_eq!(close_code(&connection).await, Some(CloseCode::NoSessionStream));
        let after = started.elapsed();
        assert!((Duration::from_millis(4800)..Duration::from_millis(6500)).contains(&after), "closed after {after:?}");
        assert_eq!(ServerStats::get(&server.stats.quic_no_session_stream), 1);

        // It counted nothing: the next logon from the address is not held back.
        let mut c = start_client(&server, &target(&server, "pass"));
        timeout(Duration::from_secs(20), wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected))).await.expect("not held back");
        assert_eq!(ServerStats::get(&server.stats.logons_delayed), 0);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_never_finishes_its_logon_is_closed_although_it_sends_keep_alives() {
    limit(async {
        let logon = Duration::from_secs(3);
        let server = spawn_server(move |c| {
            if let Some(own) = &mut c.own_transport {
                own.limits = QuicLimits { logon, ..QuicLimits::default() };
            }
        })
        .await;
        let endpoint = client_endpoint(Ipv4Addr::LOCALHOST);
        let mut transport = TransportConfig::default();
        transport.keep_alive_interval(Some(Duration::from_millis(300)));
        let connection = handshake(&endpoint, client_config(client_tls(server.sha256, Duration::ZERO), transport), server.quic).await.unwrap();
        let started = Instant::now();
        let _session = half_a_logon(&connection).await;
        assert_eq!(close_code(&connection).await, Some(CloseCode::LogonTimedOut));
        let after = started.elapsed();
        assert!((logon..logon + Duration::from_millis(1500)).contains(&after), "closed after {after:?}");
        assert_eq!(ServerStats::get(&server.stats.quic_logons_timed_out), 1);
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_data_is_refused_by_the_server() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let endpoint = client_endpoint(Ipv4Addr::LOCALHOST);
        // The client would send early data if it could: only the server's setting stops it.
        let mut tls = client_tls(server.sha256, Duration::ZERO);
        tls.enable_early_data = true;
        let config = client_config(tls, TransportConfig::default());
        let first = handshake(&endpoint, config.clone(), server.quic).await.unwrap();
        // Time for the server's session tickets to reach the client.
        tokio::time::sleep(Duration::from_millis(500)).await;
        first.close(0u32.into(), b"done");

        let connecting = endpoint.connect_with(config, server.quic, "localhost").unwrap();
        match connecting.into_0rtt() {
            Ok(_) => panic!("the client got keys for early data: the server allowed 0-RTT"),
            Err(connecting) => {
                let second = connecting.await.expect("the second connection completes without 0-RTT");
                second.close(0u32.into(), b"done");
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_ending_closes_the_quic_connection_with_its_reason() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let mut c = start_client(&server, &target(&server, "pass"));
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        // The server cuts the session (as the service does when the account no longer owns it).
        let first = c.record.connection(0);
        assert!(server.ender.end_current());
        assert_eq!(timeout(Duration::from_secs(5), close_code(&first)).await.unwrap(), Some(CloseCode::EndedByServer));

        // The client comes back (a lost transport, with the cookie) over a new QUIC connection;
        // this time it closes that connection itself, and the session on the server ends with it.
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        assert_eq!(c.record.calls(), 2);
        c.record.fail_after.store(2, Ordering::SeqCst);
        let ended = ServerStats::get(&server.stats.connections_ended);
        c.record.connection(1).close(0u32.into(), b"gone");
        eventually("the server's session ended with its connection", || ServerStats::get(&server.stats.connections_ended) > ended).await;
        // (The kill switch goes once IronRDP lets go of the connection, a moment after its hook.)
        eventually("no session left on the server", || !server.ender.end_current()).await;
        c.close.cancel();
        drop(c.task.await);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_logoff_over_quic_is_shown_and_not_retried() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let mut c = start_client(&server, &target(&server, "pass"));
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let connection = c.record.connection(0);
        assert!(server.ender.end_current_with(EndReason::LoggedOff));
        let ev = wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Stopped(_))).await;
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::LoggedOff))), "logged off, not a dropped link: {ev:?}");
        assert_eq!(c.task.await.unwrap(), StopReason::ServerClosed(ServerEndReason::LoggedOff));
        assert_eq!(c.record.calls(), 1, "no second connect");
        // The QUIC connection says so too, for a client whose last RDP messages were lost.
        assert_eq!(timeout(Duration::from_secs(5), close_code(&connection)).await.unwrap(), Some(CloseCode::LoggedOff));
    })
    .await;
}
