//! The gate before the own transport (plan 7, task 1): `quinn` in our build, with rustls on
//! aws-lc-rs named by hand, does what the plan relies on. No product code is tested here; these
//! tests pin `quinn`'s behaviour on our machines so that a change of version that breaks an
//! assumption fails here first.
#![allow(clippy::unwrap_used)]

mod support;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use quinn::crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Connection, ConnectionError, Endpoint, IdleTimeout, ServerConfig, TransportConfig};
use rmstsc_resilience::{Backoff, Limits, ReconnectController};
use rmstsc_session::{IronRdpEngine, SessionEvent, Supervisor};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::Digest as _;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

/// The application protocol our client and server will agree on.
const ALPN: &[u8] = b"rmstsc/1";
const MB: u64 = 1_000_000;

fn localhost() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

/// Named in every configuration: nothing here may depend on a process default.
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

struct Identity {
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    sha256: [u8; 32],
}

/// An RSA 2048 self-signed certificate made as `rmstsc-server`'s `certificate.rs` makes it. Made
/// once per test process: RSA key generation is slow in a debug build.
fn identity() -> &'static Identity {
    static IDENTITY: OnceLock<Identity> = OnceLock::new();
    IDENTITY.get_or_init(|| {
        let key = rcgen::KeyPair::generate_rsa_for(&rcgen::PKCS_RSA_SHA256, rcgen::RsaKeySize::_2048).unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params.distinguished_name.push(rcgen::DnType::CommonName, "rmstsc-server");
        let cert = params.self_signed(&key).unwrap();
        let der = cert.der().clone();
        let sha256 = sha2::Sha256::digest(der.as_ref()).into();
        Identity { cert: der, key: PrivatePkcs8KeyDer::from(key.serialize_der()).into(), sha256 }
    })
}

/// Accepts the server's certificate only by the SHA-256 of its DER bytes, as our client pins
/// a self-signed server; the handshake's signatures are still checked, with the provider's own
/// algorithms, so a peer that has the certificate but not its key is refused.
#[derive(Debug)]
struct PinnedVerifier {
    sha256: [u8; 32],
    provider: Arc<CryptoProvider>,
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
        let digest: [u8; 32] = sha2::Sha256::digest(end_entity.as_ref()).into();
        if digest == self.sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// The server's TLS 1.3 configuration, built by hand (never `quinn`'s `with_single_cert`, which
/// picks a provider itself and allows 0-RTT). `max_early_data_size` is always set explicitly.
fn server_config(max_early_data_size: u32, transport: TransportConfig) -> ServerConfig {
    let id = identity();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![id.cert.clone()], id.key.clone_key())
        .unwrap();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.max_early_data_size = max_early_data_size;
    let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
    config.transport_config(Arc::new(transport));
    config
}

/// The client's TLS 1.3 configuration with our verifier, built by hand. Early data stays off
/// (rustls' default) unless a test asks for it.
fn client_tls(sha256: [u8; 32]) -> rustls::ClientConfig {
    let provider = provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedVerifier { sha256, provider }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls
}

fn client_config(tls: rustls::ClientConfig, transport: TransportConfig) -> ClientConfig {
    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
    config.transport_config(Arc::new(transport));
    config
}

fn pinned_client(transport: TransportConfig) -> ClientConfig {
    client_config(client_tls(identity().sha256), transport)
}

type Handshake = (Result<Connection, ConnectionError>, Result<Connection, ConnectionError>);

/// Connects `client` to `to` and accepts on `server` at the same time: (client side, server side).
async fn handshake(server: &Endpoint, client: &Endpoint, config: ClientConfig, to: SocketAddr) -> Handshake {
    let connecting = client.connect_with(config, to, "localhost").unwrap();
    tokio::join!(connecting, async { server.accept().await.expect("the server endpoint is open").await })
}

fn alpn_of(connection: &Connection) -> Option<Vec<u8>> {
    connection.handshake_data()?.downcast::<HandshakeData>().ok()?.protocol
}

async fn limit<F: std::future::Future>(f: F) -> F::Output {
    timeout(Duration::from_secs(60), f).await.expect("test timed out")
}

// A small rate-limiting UDP relay between one client and one upstream address. Each direction has
// its own bounded queue (what does not fit is dropped, as a router's queue does) and is paced to
// `RATE`. It can go silent: it then forwards nothing and closes nothing, as a dead link does.
// Private to this file; `rmstsc-chaos`'s UDP relay (plan 7, task 2) will replace it.

/// About 5 Mbit/s, in bytes per second.
const RATE: f64 = 5_000_000.0 / 8.0;
/// About 50 ms of packets at `RATE`.
const QUEUE: usize = 32;
/// How far behind the pacer may fall before it forgets the debt: covers the timer's coarseness
/// (Windows' default timer ticks every 15.6 ms) without letting idle time turn into a long burst.
const BURST: Duration = Duration::from_millis(20);

struct Relay {
    addr: SocketAddr,
    silent: Arc<AtomicBool>,
    _tasks: tokio::task::JoinSet<()>,
}

impl Relay {
    async fn start(upstream: SocketAddr) -> Relay {
        let front = Arc::new(UdpSocket::bind(localhost()).await.unwrap());
        let back = Arc::new(UdpSocket::bind(localhost()).await.unwrap());
        let addr = front.local_addr().unwrap();
        let silent = Arc::new(AtomicBool::new(false));
        let client = Arc::new(Mutex::new(None));
        let upstream = Arc::new(Mutex::new(Some(upstream)));
        let (up_tx, up_rx) = mpsc::channel(QUEUE);
        let (down_tx, down_rx) = mpsc::channel(QUEUE);
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(receive(front.clone(), Some(client.clone()), up_tx, silent.clone()));
        tasks.spawn(receive(back.clone(), None, down_tx, silent.clone()));
        tasks.spawn(paced(up_rx, back, upstream, silent.clone()));
        tasks.spawn(paced(down_rx, front, client, silent.clone()));
        Relay { addr, silent, _tasks: tasks }
    }

    fn go_silent(&self) {
        self.silent.store(true, Ordering::SeqCst);
    }
}

async fn receive(
    socket: Arc<UdpSocket>,
    remember: Option<Arc<Mutex<Option<SocketAddr>>>>,
    queue: mpsc::Sender<Vec<u8>>,
    silent: Arc<AtomicBool>,
) {
    let mut buf = vec![0u8; 65536];
    loop {
        // Windows reports an earlier send's ICMP "port unreachable" as an error of a later
        // receive; that is not a reason to stop relaying.
        let Ok((n, from)) = socket.recv_from(&mut buf).await else { continue };
        if let Some(remember) = &remember {
            *remember.lock().unwrap() = Some(from);
        }
        if !silent.load(Ordering::SeqCst) {
            // A full queue drops the packet.
            drop(queue.try_send(buf[..n].to_vec()));
        }
    }
}

async fn paced(
    mut queue: mpsc::Receiver<Vec<u8>>,
    socket: Arc<UdpSocket>,
    to: Arc<Mutex<Option<SocketAddr>>>,
    silent: Arc<AtomicBool>,
) {
    let mut next = Instant::now();
    while let Some(packet) = queue.recv().await {
        if next > Instant::now() {
            tokio::time::sleep_until(next).await;
        }
        let now = Instant::now();
        let floor = now.checked_sub(BURST).unwrap_or(now);
        next = next.max(floor) + Duration::from_secs_f64(packet.len() as f64 / RATE);
        if silent.load(Ordering::SeqCst) {
            continue;
        }
        let to = *to.lock().unwrap();
        if let Some(to) = to {
            drop(socket.send_to(&packet, to).await);
        }
    }
}

/// A server, a client and a connection between them through a relay.
struct Rig {
    relay: Relay,
    _server: Endpoint,
    _client: Endpoint,
    client: Connection,
    server: Connection,
}

async fn rig(transport: impl Fn() -> TransportConfig) -> Rig {
    let server = Endpoint::server(server_config(0, transport()), localhost()).unwrap();
    let relay = Relay::start(server.local_addr().unwrap()).await;
    let client = Endpoint::client(localhost()).unwrap();
    let (c, s) = handshake(&server, &client, pinned_client(transport()), relay.addr).await;
    Rig { relay, _server: server, _client: client, client: c.unwrap(), server: s.unwrap() }
}

#[tokio::test]
async fn a_handshake_with_the_servers_certificate_and_our_verifier() {
    limit(async {
        let server = Endpoint::server(server_config(0, TransportConfig::default()), localhost()).unwrap();
        let to = server.local_addr().unwrap();
        let client = Endpoint::client(localhost()).unwrap();

        let (c, s) = handshake(&server, &client, pinned_client(TransportConfig::default()), to).await;
        let (c, s) = (c.expect("the pinned certificate is accepted"), s.expect("the server side completes"));
        assert_eq!(alpn_of(&c).as_deref(), Some(ALPN));
        assert_eq!(alpn_of(&s).as_deref(), Some(ALPN));
        c.close(0u32.into(), b"done");

        // Any other pin refuses the same server.
        let mut wrong = identity().sha256;
        wrong[0] ^= 0xFF;
        let (c, s) = handshake(&server, &client, client_config(client_tls(wrong), TransportConfig::default()), to).await;
        let err = c.expect_err("a wrong pin must fail the handshake");
        assert!(matches!(err, ConnectionError::TransportError(_)), "{err:?}");
        assert!(s.is_err(), "the server side must not complete either");
    })
    .await;
}

#[tokio::test]
async fn no_default_crypto_provider_is_needed() {
    limit(async {
        // No configuration in this file installs a process default, and IronRDP's client (below)
        // is the only code in this test process that would.
        assert!(CryptoProvider::get_default().is_none(), "nothing installed a default yet");
        let server = Endpoint::server(server_config(0, TransportConfig::default()), localhost()).unwrap();
        let to = server.local_addr().unwrap();
        let client = Endpoint::client(localhost()).unwrap();
        let (c, s) = handshake(&server, &client, pinned_client(TransportConfig::default()), to).await;
        c.expect("QUIC handshake without a process default");
        s.expect("server side");
        assert!(CryptoProvider::get_default().is_none(), "quinn installed no default");

        // Our RDP client's TLS connection in the same process: IronRDP builds its rustls
        // configuration from the process default (installing it from the crate features), which
        // panics if two providers are compiled in.
        let rdp = support::spawn_test_server().await.unwrap();
        let engine = IronRdpEngine::new(&support::target(rdp.addr, "pass")).unwrap();
        let (tx, mut rx) = mpsc::channel(256);
        let close = CancellationToken::new();
        let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()));
        let task = tokio::spawn(supervisor.run(tx, close.clone()));
        loop {
            match rx.recv().await.expect("the session ended before it connected") {
                SessionEvent::Connected => break,
                SessionEvent::Stopped(reason) => panic!("the RDP session stopped: {reason:?}"),
                _ => {}
            }
        }
        close.cancel();
        drop(task.await);

        // And QUIC again, now that a default may exist.
        let (c, s) = handshake(&server, &client, pinned_client(TransportConfig::default()), to).await;
        c.expect("QUIC handshake after IronRDP's TLS connection");
        s.expect("server side");
    })
    .await;
}

/// What the second connection of a client did with 0-RTT.
#[derive(Debug, PartialEq)]
enum EarlyData {
    /// `Connecting::into_0rtt` refused: the client has no keys for early data.
    NotOffered,
    /// 0-RTT was offered; whether the server accepted what was sent in it.
    Offered { accepted: bool },
}

/// One client connects twice to a server with `max_early_data_size`, the second time trying
/// 0-RTT with the session it resumed.
async fn second_connection(max_early_data_size: u32) -> EarlyData {
    let server = Endpoint::server(server_config(max_early_data_size, TransportConfig::default()), localhost()).unwrap();
    let to = server.local_addr().unwrap();
    let client = Endpoint::client(localhost()).unwrap();
    // The client would send early data if it could: only the server's setting must stop it.
    let mut tls = client_tls(identity().sha256);
    tls.enable_early_data = true;
    let config = client_config(tls, TransportConfig::default());

    let (c, s) = handshake(&server, &client, config.clone(), to).await;
    let (c, s) = (c.unwrap(), s.unwrap());
    // A round trip after the handshake, so the server's session tickets have reached the client.
    let echo = tokio::spawn(async move {
        let (mut send, mut recv) = s.accept_bi().await.unwrap();
        let ping = recv.read_to_end(64).await.unwrap();
        send.write_all(&ping).await.unwrap();
        send.finish().unwrap();
        s.closed().await
    });
    let (mut send, mut recv) = c.open_bi().await.unwrap();
    send.write_all(b"ping").await.unwrap();
    send.finish().unwrap();
    assert_eq!(recv.read_to_end(64).await.unwrap(), b"ping");
    c.close(0u32.into(), b"done");
    drop(echo.await);

    let connecting = client.connect_with(config, to, "localhost").unwrap();
    let accept = tokio::spawn(async move {
        let s = server.accept().await.unwrap().await.unwrap();
        let mut recv = s.accept_uni().await.unwrap();
        recv.read_to_end(64).await.unwrap()
    });
    let (outcome, c) = match connecting.into_0rtt() {
        Ok((c, accepted)) => {
            let mut send = c.open_uni().await.unwrap();
            send.write_all(b"early").await.unwrap();
            send.finish().unwrap();
            (EarlyData::Offered { accepted: accepted.await }, c)
        }
        Err(connecting) => {
            let c = connecting.await.expect("the second connection completes without 0-RTT");
            let mut send = c.open_uni().await.unwrap();
            send.write_all(b"early").await.unwrap();
            send.finish().unwrap();
            (EarlyData::NotOffered, c)
        }
    };
    // Whatever happened to 0-RTT, the data arrives (sent again in 1-RTT if refused).
    assert_eq!(accept.await.unwrap(), b"early");
    c.close(0u32.into(), b"done");
    outcome
}

#[tokio::test]
async fn early_data_is_refused() {
    limit(async {
        // The same client against a server that allows early data does get 0-RTT: the session
        // is resumed, so the refusal below is the server's setting and not a missing ticket.
        assert_eq!(second_connection(u32::MAX).await, EarlyData::Offered { accepted: true });
        // quinn 0.11.12: with `max_early_data_size = 0` the ticket carries no early-data
        // allowance, so the client has no 0-RTT keys and `into_0rtt` refuses; nothing is sent
        // before the handshake is complete.
        assert_eq!(second_connection(0).await, EarlyData::NotOffered);
    })
    .await;
}

/// Counts what a server receives on unidirectional streams, by the tag in each stream's first byte.
fn count_streams(server: Connection, counts: Arc<[AtomicU64; 4]>, finished: mpsc::UnboundedSender<(u8, [u64; 4])>) {
    tokio::spawn(async move {
        while let Ok(mut recv) = server.accept_uni().await {
            let counts = counts.clone();
            let finished = finished.clone();
            tokio::spawn(async move {
                let mut tag = [0u8; 1];
                recv.read_exact(&mut tag).await.unwrap();
                let i = usize::from(tag[0]);
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(Some(n)) = recv.read(&mut buf).await {
                    counts[i].fetch_add(n as u64, Ordering::SeqCst);
                }
                let now = std::array::from_fn(|j| counts[j].load(Ordering::SeqCst));
                // Nobody listening any more is fine: the test has its answer.
                finished.send((tag[0], now)).ok();
            });
        }
    });
}

/// Opens a unidirectional stream tagged `tag` and writes `len` bytes after the tag, in a task.
async fn send_stream(client: &Connection, tag: u8, len: u64, priority: i32) {
    let mut send = client.open_uni().await.unwrap();
    send.set_priority(priority).unwrap();
    tokio::spawn(async move {
        send.write_all(&[tag]).await.unwrap();
        let chunk = vec![tag; 64 * 1024];
        let mut left = len;
        while left > 0 {
            let n = left.min(chunk.len() as u64);
            if send.write_all(&chunk[..n as usize]).await.is_err() {
                return;
            }
            left -= n;
        }
        drop(send.finish());
    });
}

/// Three busy streams, then 1 MB on a fourth with `priority`: what the busy ones had delivered
/// when the fourth was complete.
async fn priority_race(priority: i32) -> [u64; 3] {
    let r = rig(TransportConfig::default).await;
    let counts = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
    let (finished_tx, mut finished) = mpsc::unbounded_channel();
    count_streams(r.server.clone(), counts.clone(), finished_tx);
    for tag in 0..3 {
        send_stream(&r.client, tag, 5 * MB, 0).await;
    }
    // Streams of equal priority share fairly, so a newcomer of equal priority would finish its
    // 1 MB when each busy one had delivered 1 MB more. The busy ones are given a head start of
    // 1.3 MB each, so with equal priorities they pass 2 MB before the newcomer is done (about
    // 6 s at 5 Mbit/s), while one that overtakes them leaves them well under 2 MB.
    while (0..3).any(|i| counts[i].load(Ordering::SeqCst) < 1_300_000) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    send_stream(&r.client, 3, MB, priority).await;
    loop {
        let (tag, at) = finished.recv().await.unwrap();
        if tag == 3 {
            assert_eq!(at[3], MB, "the high stream arrived whole");
            return [at[0], at[1], at[2]];
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_with_higher_priority_overtakes_busy_ones() {
    limit(async {
        let busy = priority_race(1).await;
        assert!(busy.iter().all(|&n| n < 2 * MB), "the busy streams had delivered {busy:?} bytes");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streams_of_equal_priority_share() {
    limit(async {
        let r = rig(TransportConfig::default).await;
        let counts = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
        let (finished_tx, _finished) = mpsc::unbounded_channel();
        count_streams(r.server.clone(), counts.clone(), finished_tx);
        send_stream(&r.client, 0, 50 * MB, 0).await;
        send_stream(&r.client, 1, 50 * MB, 0).await;
        tokio::time::sleep(Duration::from_secs(4)).await;
        let (a, b) = (counts[0].load(Ordering::SeqCst), counts[1].load(Ordering::SeqCst));
        // The relay passes about 2.5 MB in 4 s; a sanity floor so that two stalled streams
        // (equal at zero) do not pass.
        assert!(a + b > MB, "only {a} + {b} bytes went through the relay");
        assert!(a.abs_diff(b) <= a.max(b) / 4, "the streams delivered {a} and {b} bytes");
    })
    .await;
}

#[tokio::test]
async fn a_rebind_to_another_local_address_keeps_the_connection() {
    limit(async {
        let server = Endpoint::server(server_config(0, TransportConfig::default()), localhost()).unwrap();
        let to = server.local_addr().unwrap();
        let client = Endpoint::client(localhost()).unwrap();
        let (c, s) = handshake(&server, &client, pinned_client(TransportConfig::default()), to).await;
        let (c, s) = (c.unwrap(), s.unwrap());
        assert_eq!(s.remote_address().ip(), Ipv4Addr::LOCALHOST);

        const HALF: usize = 256 * 1024;
        let content: Vec<u8> = (0..2 * HALF).map(|i| (i % 251) as u8).collect();
        let (first_half_tx, first_half) = tokio::sync::oneshot::channel();
        let reader = tokio::spawn({
            let s = s.clone();
            async move {
                let mut recv = s.accept_uni().await.unwrap();
                let mut got = vec![0u8; HALF];
                recv.read_exact(&mut got).await.unwrap();
                first_half_tx.send(()).unwrap();
                got.extend(recv.read_to_end(4 * HALF).await.unwrap());
                got
            }
        });
        let mut send = c.open_uni().await.unwrap();
        send.write_all(&content[..HALF]).await.unwrap();
        // The first half has crossed from the old address before the client moves.
        first_half.await.unwrap();

        let socket = std::net::UdpSocket::bind((Ipv4Addr::new(127, 0, 0, 2), 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let new_addr = socket.local_addr().unwrap();
        client.rebind(socket).unwrap();
        send.write_all(&content[HALF..]).await.unwrap();
        send.finish().unwrap();

        assert!(reader.await.unwrap() == content, "the server read the whole content");
        // The server takes the new address as the peer's once a packet from it arrives.
        let deadline = Instant::now() + Duration::from_secs(5);
        while s.remote_address() != new_addr && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(s.remote_address(), new_addr);
        assert!(c.close_reason().is_none() && s.close_reason().is_none());
    })
    .await;
}

fn idle_transport(keep_alive: Option<Duration>) -> TransportConfig {
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(IdleTimeout::try_from(Duration::from_secs(3)).unwrap()));
    transport.keep_alive_interval(keep_alive);
    transport
}

/// No keep-alive, and the relay goes silent: both sides keep the connection for the idle time
/// (3 s) and then report it timed out.
async fn silent_peer() {
    let r = rig(|| idle_transport(None)).await;
    // Let the packets that follow a handshake settle, so neither side has data in flight.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let start = Instant::now();
    r.relay.go_silent();
    // Each side sends once into the silence: its idle timer restarts now (the first
    // ack-eliciting packet since the last one received), not at the last packet before.
    for connection in [&r.client, &r.server] {
        let mut send = connection.open_uni().await.unwrap();
        send.write_all(b"x").await.unwrap();
        drop(send.finish());
    }
    tokio::time::sleep_until(start + Duration::from_secs(2)).await;
    assert!(r.client.close_reason().is_none(), "the client gave up before the idle time");
    assert!(r.server.close_reason().is_none(), "the server gave up before the idle time");
    for (side, connection) in [("client", &r.client), ("server", &r.server)] {
        let reason = timeout(Duration::from_secs(5).saturating_sub(start.elapsed()), connection.closed())
            .await
            .unwrap_or_else(|_| panic!("the {side} still holds the connection 5 s into the silence"));
        let after = start.elapsed();
        assert_eq!(reason, ConnectionError::TimedOut, "{side}");
        assert!(after >= Duration::from_secs(3), "the {side} timed out after {after:?}");
    }
}

/// Keep-alive every 500 ms and the relay forwarding: an idle connection outlives the idle time.
async fn kept_alive_peer() {
    let r = rig(|| idle_transport(Some(Duration::from_millis(500)))).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(r.client.close_reason().is_none(), "{:?}", r.client.close_reason());
    assert!(r.server.close_reason().is_none(), "{:?}", r.server.close_reason());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_peer_is_kept_for_the_idle_time_and_no_longer() {
    limit(async {
        tokio::join!(silent_peer(), kept_alive_peer());
    })
    .await;
}
