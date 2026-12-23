//! The client's own transport (plan 7): the session inside one QUIC connection to our server, its
//! RDP connection unchanged on the connection's first bidirectional stream.
//!
//! [`OwnTransport`] is the stream connector IronRDP asks at every connection it makes inside a run
//! (the first, the cookie reconnect, a redirection). Per attempt it tries the QUIC handshake alone,
//! which carries no credential, and waits for it as [`choose`] says: when it completes, the
//! connection runs inside it; when not, the connector declines and IronRDP connects by TCP exactly
//! as without it, and a handshake that completes late is closed. No TCP connection is made here,
//! so there is one logon per attempt whichever transport carries it. A certificate the client does
//! not accept ends the attempt as a certificate failure, as on TCP ([`verify`]).
//!
//! The endpoint and its connections run on a thread and runtime of their own, so their
//! acknowledgements never wait for IronRDP's busy thread.
//!
//! When a connection ends without RDP's own last messages, the server's close code says why
//! ([`OwnTransportClose`]); a logoff is then shown as a logoff and not retried, and
//! a client another one replaced does not come back to take the session again.
//!
//! A connection that goes silent is paused, not reconnected ([`pause`]): the engine hears of it
//! through [`OwnTransport::pauses`]. A route change gives the endpoint a new socket, so the
//! connection goes on from the new address. While paused, probes look for a server that was
//! restarted; when one answers and the paused connection stays silent, the paused connection is
//! closed and the probe's connection is the one IronRDP's next request gets.

pub(crate) mod choose;
pub(crate) mod frames;
pub(crate) mod media;
pub(crate) mod pause;
pub(crate) mod stats;
pub(crate) mod verify;

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use ironrdp_client::config::{Destination, StreamConnector, SuppliedStream};
use quinn::{Connection, ConnectionError, Endpoint, VarInt};
use rmstsc_resilience::{ServerEndReason, SessionEnd};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;

use crate::network::NetworkChanges;
use choose::{Memory, Route};
pub use pause::PauseTiming;
pub use stats::QuicStats;
use pause::{ProbePacing, Silence, SilenceChange};

/// Each side sends a keep-alive after this long without sending anything (decision 3).
pub(crate) const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// A connection from which nothing arrived for this long is gone (decision 3).
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(75);
/// How long a session stream may take to open on a connection that has just completed its
/// handshake (it needs no round trip; this only bounds a broken peer).
const OPEN_STREAM_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a handshake that missed its wait may still take before it is given up; one that
/// completes in that time is closed at once.
const LATE_HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
/// After RDP's stream failed, how long to wait for the server's close of the QUIC connection
/// (it follows the end of the stream within the server's 1 s for the acknowledgement).
const CLOSE_WAIT: Duration = Duration::from_millis(1500);
/// The close code the client sends: it ended the connection itself.
const CLIENT_CLOSED: VarInt = VarInt::from_u32(0);

/// The UDP socket's receive buffer. Windows' default is 64 KB: a picture of some hundred kilobytes
/// that arrives in bursts overflows it, the server takes the packets for lost in the network, and
/// its congestion window stays small on a link with plenty of room (measured on 2026-12-19). Two
/// megabytes are 70 ms at 230 Mbit/s.
const RECEIVE_BUFFER: usize = 2 << 20;
/// How old a probe's connection may be when IronRDP asks for a stream: the server closes a
/// connection that opens no session stream within 5 s of its handshake.
const PREPARED_LIMIT: Duration = Duration::from_secs(4);
/// From a probe's start, how long the endpoint keeps its socket for the handshake, which the
/// server completes only from the address it began at; three of the paused connection's round
/// trips when that is more (the handshake takes two with the server's address check). No longer,
/// answered or not: a new socket is how the paused connection finds its new route.
const HANDSHAKE_HOLD: Duration = Duration::from_millis(500);
/// How long a handshake complete on the client may wait for the server's confirmation; four round
/// trips when that is more.
const CONFIRM_LIMIT: Duration = Duration::from_secs(1);

/// The own transport asked for, to the server's QUIC port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuicOffer {
    pub port: u16,
}

impl QuicOffer {
    /// To `given`, else to the RDP port plus 1000 (decision 4, as the server's default); `None`
    /// when no port follows (an RDP port above 64535 and none given).
    pub fn for_rdp_port(rdp_port: u16, given: Option<u16>) -> Option<Self> {
        given.or_else(|| rdp_port.checked_add(1000)).map(|port| Self { port })
    }
}

/// Why the server closed a QUIC connection: its application close code. The same table as the
/// server's `rmstsc_server::quic::CloseCode` (a test there checks that both agree; the shared
/// crate of the protocol beside RDP comes with stage 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnTransportClose {
    SessionEnded,
    LoggedOff,
    LogonRefused,
    DisconnectedByWindows,
    WindowsGone,
    EndedByServer,
    ClientStalled,
    Replaced,
    Refused,
    NoSessionStream,
    LogonTimedOut,
    UnexpectedStream,
    BrokenProtocol,
    ServerStopping,
}

impl OwnTransportClose {
    /// The code a number on the wire stands for, if any.
    pub fn from_code(code: u64) -> Option<Self> {
        Some(match code {
            0 => Self::SessionEnded,
            1 => Self::LoggedOff,
            2 => Self::LogonRefused,
            3 => Self::DisconnectedByWindows,
            4 => Self::WindowsGone,
            5 => Self::EndedByServer,
            6 => Self::ClientStalled,
            7 => Self::Replaced,
            16 => Self::Refused,
            17 => Self::NoSessionStream,
            18 => Self::LogonTimedOut,
            19 => Self::UnexpectedStream,
            20 => Self::BrokenProtocol,
            32 => Self::ServerStopping,
            _ => return None,
        })
    }

    /// How the session ended, where this code decides it: the endings a TCP connection learns from
    /// the server's Set Error Info (a logoff, a refused logon, a disconnect by Windows, another client's logon) are final;
    /// the others leave the engine's own classification (a lost transport, reconnected).
    pub fn session_end(self) -> Option<SessionEnd> {
        match self {
            Self::LoggedOff => Some(SessionEnd::ServerClosed(ServerEndReason::LoggedOff)),
            Self::LogonRefused => Some(SessionEnd::ServerClosed(ServerEndReason::LogonRefused)),
            // The server tells a TCP client both as an RPC-initiated disconnect.
            Self::DisconnectedByWindows | Self::WindowsGone => Some(SessionEnd::ServerClosed(ServerEndReason::Disconnected)),
            Self::Replaced => Some(SessionEnd::ServerClosed(ServerEndReason::Replaced)),
            Self::SessionEnded
            | Self::EndedByServer
            | Self::ClientStalled
            | Self::Refused
            | Self::NoSessionStream
            | Self::LogonTimedOut
            | Self::UnexpectedStream
            | Self::BrokenProtocol
            | Self::ServerStopping => None,
        }
    }
}

/// The ending a closed QUIC connection decides, if any: only an application close by the server
/// with a code that names a final ending.
pub(crate) fn end_from_close(error: &ConnectionError) -> Option<SessionEnd> {
    match error {
        ConnectionError::ApplicationClosed(close) => OwnTransportClose::from_code(close.error_code.into_inner())?.session_end(),
        _ => None,
    }
}

/// Which transport a connection took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChosenTransport {
    /// Inside QUIC.
    Quic,
    /// By TCP, because the QUIC handshake went unanswered (now or within the sticky time) or
    /// could not be tried.
    TcpQuicNotAnswered,
}

/// What the own transport did in this engine's life, for tests and the metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnTransportCounts {
    /// QUIC handshakes started.
    pub handshakes_started: u64,
    /// Connections that ran inside QUIC.
    pub inside_quic: u64,
    /// Connections left to TCP.
    pub over_tcp: u64,
    /// Of those, attempts that did not try QUIC because it went unanswered recently.
    pub skipped_while_sticky: u64,
    /// Handshakes that completed after their wait, closed again.
    pub late_handshakes_closed: u64,
    /// Handshakes that ended because the server's certificate was not accepted.
    pub certificates_rejected: u64,
    /// Connections that went silent and were paused.
    pub pauses: u64,
    /// Handshakes a pause tried, to find a restarted server.
    pub probes_started: u64,
    /// Paused connections closed because a probe found the server answering on a new connection.
    pub paused_connections_given_up: u64,
    /// Probes' connections IronRDP's next request got.
    pub probe_connections_used: u64,
    /// New sockets after a route change.
    pub rebinds: u64,
    /// New sockets while paused (see `PauseTiming::rebind_every`).
    pub paused_rebinds: u64,
    /// Keyboard and mouse events sent on the input stream.
    pub input_events_on_stream: u64,
    /// Keyboard and mouse events sent by RDP (on TCP, or inside QUIC before the switch).
    pub input_events_on_rdp: u64,
}

#[derive(Default)]
struct Counters {
    handshakes_started: AtomicU64,
    inside_quic: AtomicU64,
    over_tcp: AtomicU64,
    skipped_while_sticky: AtomicU64,
    late_handshakes_closed: AtomicU64,
    certificates_rejected: AtomicU64,
    pauses: AtomicU64,
    probes_started: AtomicU64,
    paused_connections_given_up: AtomicU64,
    probe_connections_used: AtomicU64,
    rebinds: AtomicU64,
    paused_rebinds: AtomicU64,
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::SeqCst);
}

/// The window's and the headless client's view of the own transport. Cloneable.
#[derive(Clone)]
pub struct OwnTransportState(Arc<Inner>);

impl std::fmt::Debug for OwnTransportState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnTransportState")
    }
}

impl OwnTransportState {
    /// The transport of the latest connection; `None` before the first.
    pub fn current(&self) -> Option<ChosenTransport> {
        *lock(&self.0.chosen)
    }

    pub fn counts(&self) -> OwnTransportCounts {
        let c = &self.0.counters;
        let get = |a: &AtomicU64| a.load(Ordering::SeqCst);
        OwnTransportCounts {
            handshakes_started: get(&c.handshakes_started),
            inside_quic: get(&c.inside_quic),
            over_tcp: get(&c.over_tcp),
            skipped_while_sticky: get(&c.skipped_while_sticky),
            late_handshakes_closed: get(&c.late_handshakes_closed),
            certificates_rejected: get(&c.certificates_rejected),
            pauses: get(&c.pauses),
            probes_started: get(&c.probes_started),
            paused_connections_given_up: get(&c.paused_connections_given_up),
            probe_connections_used: get(&c.probe_connections_used),
            rebinds: get(&c.rebinds),
            paused_rebinds: get(&c.paused_rebinds),
            input_events_on_stream: self.0.media.counts().0,
            input_events_on_rdp: self.0.media.counts().1,
        }
    }

    /// Whether the hellos of the current connection agreed on the input stream and it is open.
    pub fn input_on_stream(&self) -> bool {
        self.0.media.input_on_stream()
    }

    /// Whether the current connection is paused.
    pub fn paused(&self) -> bool {
        *self.0.paused.borrow()
    }

    /// The figures of the QUIC connection the session runs in; `None` on TCP or between
    /// connections.
    pub fn stats(&self) -> Option<QuicStats> {
        let current = lock(&self.0.current);
        let connection = current.as_ref()?;
        Some(QuicStats::from_quinn(connection.stable_id(), &connection.stats()))
    }
}

/// A QUIC handshake ended because the server's certificate was not accepted. Returned by the
/// connector as the cause of its error, so the engine classifies the attempt as a TLS failure (and,
/// when the user is asked, a certificate failure), exactly as a rejection in RDP's TLS.
#[derive(Debug)]
pub(crate) struct CertificateRejected;

impl std::fmt::Display for CertificateRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server's certificate was not accepted in the QUIC handshake")
    }
}

impl std::error::Error for CertificateRejected {}

/// The client's own transport: the stream connector, the endpoint, the current connection.
pub(crate) struct OwnTransport(Arc<Inner>);

struct Inner {
    port: u16,
    config: quinn::ClientConfig,
    rejection: verify::Rejection,
    runtime: RuntimeThread,
    /// One client endpoint per address family, made on first use.
    endpoints: Mutex<(Option<Endpoint>, Option<Endpoint>)>,
    /// The QUIC connection the current RDP connection runs in.
    current: Mutex<Option<Connection>>,
    network: Mutex<NetworkChanges>,
    chosen: Mutex<Option<ChosenTransport>>,
    counters: Counters,
    timing: Mutex<PauseTiming>,
    /// Whether the current QUIC connection is paused.
    paused: watch::Sender<bool>,
    /// A probe's connection to a server that answered while the paused connection did not, for
    /// IronRDP's next request.
    prepared: Mutex<Option<Prepared>>,
    /// Until when the endpoint keeps its socket, for a probe's handshake. A time rather than a
    /// flag, so a probe that is aborted holds nothing for long.
    socket_held: Mutex<Option<std::time::Instant>>,
    /// The protocol beside RDP: the hellos and the input stream.
    media: Arc<media::Media>,
}

/// A probe's connection waiting for IronRDP's next request.
struct Prepared {
    key: (String, u16),
    server: SocketAddr,
    connection: Connection,
    at: std::time::Instant,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the client remembers about servers' QUIC, for the whole run of the program (a new
/// session of the window included).
fn memory() -> &'static Mutex<Memory> {
    static MEMORY: OnceLock<Mutex<Memory>> = OnceLock::new();
    MEMORY.get_or_init(Mutex::default)
}

/// A thread with a current-thread runtime that runs until this is dropped.
struct RuntimeThread {
    handle: tokio::runtime::Handle,
    _stop: tokio::sync::oneshot::Sender<()>,
}

impl RuntimeThread {
    fn start() -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let handle = runtime.handle().clone();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        std::thread::Builder::new().name("rmstsc-quic".into()).spawn(move || {
            drop(runtime.block_on(stopped));
        })?;
        Ok(Self { handle, _stop: stop })
    }
}

impl OwnTransport {
    pub(crate) fn new(offer: QuicOffer, tls: quinn::rustls::ClientConfig, rejection: verify::Rejection) -> io::Result<Self> {
        let mut transport = quinn::TransportConfig::default();
        transport
            .keep_alive_interval(Some(KEEP_ALIVE))
            .max_idle_timeout(Some(quinn::IdleTimeout::try_from(IDLE_TIMEOUT).map_err(io::Error::other)?))
            .datagram_receive_buffer_size(None);
        Ok(Self(Arc::new(Inner {
            port: offer.port,
            config: verify::client_config(tls, transport)?,
            rejection,
            runtime: RuntimeThread::start()?,
            endpoints: Mutex::default(),
            current: Mutex::default(),
            network: Mutex::default(),
            chosen: Mutex::default(),
            counters: Counters::default(),
            timing: Mutex::default(),
            paused: watch::Sender::new(false),
            prepared: Mutex::default(),
            socket_held: Mutex::default(),
            media: Arc::default(),
        })))
    }

    /// The times of the pause rule (tests shorten them).
    pub(crate) fn set_pause_timing(&self, timing: PauseTiming) {
        *lock(&self.0.timing) = timing;
    }

    /// Whether the current QUIC connection is paused, as it changes.
    pub(crate) fn pauses(&self) -> watch::Receiver<bool> {
        self.0.paused.subscribe()
    }

    /// Whether the current connection runs inside QUIC.
    pub(crate) fn on_quic(&self) -> bool {
        lock(&self.0.current).is_some()
    }

    /// The hellos and the input stream, for the engine.
    pub(crate) fn media(&self) -> &media::Media {
        &self.0.media
    }

    pub(crate) fn media_shared(&self) -> Arc<media::Media> {
        self.0.media.clone()
    }

    pub(crate) fn state(&self) -> OwnTransportState {
        OwnTransportState(self.0.clone())
    }

    /// Takes the signal of route changes, which ends a sticky fallback.
    pub(crate) fn set_network_changes(&self, network: NetworkChanges) {
        *lock(&self.0.network) = network;
    }

    /// The connector IronRDP asks at every connection.
    pub(crate) fn connector(&self) -> StreamConnector {
        let inner = self.0.clone();
        Arc::new(move |destination: &Destination| {
            let inner = inner.clone();
            let host = destination.name().to_owned();
            Box::pin(async move {
                let runtime = inner.runtime.handle.clone();
                runtime.spawn(async move { inner.choose(host).await }).await.map_err(io::Error::other)?
            })
        })
    }

    /// Closes the current QUIC connection, as a dropped link would end it for IronRDP. Whether
    /// there was one.
    pub(crate) fn break_current(&self) -> bool {
        match lock(&self.0.current).take() {
            Some(connection) => {
                connection.close(CLIENT_CLOSED, b"connection broken by the client");
                true
            }
            None => false,
        }
    }

    /// How the current connection's end is to be classified when RDP's own last messages did not
    /// arrive: from the server's close code, waiting briefly for it when the connection is still
    /// open. `None` without a QUIC connection or a code that decides. The connection is closed
    /// either way.
    pub(crate) async fn ending(&self) -> Option<SessionEnd> {
        let connection = lock(&self.0.current).take()?;
        let reason = match connection.close_reason() {
            Some(reason) => Some(reason),
            None => tokio::time::timeout(CLOSE_WAIT, connection.closed()).await.ok(),
        };
        connection.close(CLIENT_CLOSED, b"session ended");
        let end = reason.as_ref().and_then(end_from_close);
        if let Some(end) = &end {
            tracing::info!(?end, "the server's QUIC close says how the session ended");
        }
        end
    }

    /// The run is over: its connection goes, and a probe's connection nobody asked for.
    pub(crate) fn end_run(&self) {
        self.break_current();
        if let Some(prepared) = lock(&self.0.prepared).take() {
            prepared.connection.close(CLIENT_CLOSED, b"not needed");
        }
    }
}

impl Inner {
    fn route(&self) -> Route {
        let network = lock(&self.network);
        Route { signal: network.id(), count: network.count() }
    }

    fn chose(&self, chosen: ChosenTransport, connection: Option<Connection>) {
        *lock(&self.chosen) = Some(chosen);
        // A new connection is not paused (the engine forwards this only after it forwarded a pause
        // and no reconnect prompt came in between).
        self.paused.send_replace(false);
        let earlier = std::mem::replace(&mut *lock(&self.current), connection);
        if let Some(earlier) = earlier {
            earlier.close(CLIENT_CLOSED, b"replaced");
        }
        bump(match chosen {
            ChosenTransport::Quic => &self.counters.inside_quic,
            ChosenTransport::TcpQuicNotAnswered => &self.counters.over_tcp,
        });
    }

    /// TCP for this attempt: the connector declines.
    fn tcp(&self) -> io::Result<Option<SuppliedStream>> {
        self.chose(ChosenTransport::TcpQuicNotAnswered, None);
        Ok(None)
    }

    fn endpoint_for(&self, server: SocketAddr) -> io::Result<Endpoint> {
        let mut endpoints = lock(&self.endpoints);
        let slot = if server.is_ipv4() { &mut endpoints.0 } else { &mut endpoints.1 };
        if let Some(endpoint) = slot {
            return Ok(endpoint.clone());
        }
        let socket = socket_towards(server)?;
        let endpoint = Endpoint::new(quinn::EndpointConfig::default(), None, socket, Arc::new(quinn::TokioRuntime))?;
        *slot = Some(endpoint.clone());
        Ok(endpoint)
    }

    /// One attempt's choice (runs on the QUIC thread).
    async fn choose(self: Arc<Self>, host: String) -> io::Result<Option<SuppliedStream>> {
        let key = (host.clone(), self.port);
        if let Some(stream) = self.clone().take_prepared(&key).await {
            return Ok(Some(stream));
        }
        let route = self.route();
        let Some(wait) = lock(memory()).wait(&key, std::time::Instant::now(), route) else {
            tracing::info!("QUIC went unanswered recently; connecting by TCP");
            bump(&self.counters.skipped_while_sticky);
            return self.tcp();
        };
        let server = match tokio::time::timeout(wait, tokio::net::lookup_host((host.as_str(), self.port))).await {
            Ok(Ok(mut addresses)) => addresses.next(),
            _ => None,
        };
        let Some(server) = server else {
            tracing::info!("the server's name did not resolve for QUIC; connecting by TCP");
            return self.tcp();
        };
        let connecting = match self.endpoint_for(server).and_then(|e| e.connect_with(self.config.clone(), server, &host).map_err(io::Error::other)) {
            Ok(connecting) => connecting,
            Err(error) => {
                tracing::warn!(kind = ?error.kind(), "cannot start a QUIC handshake; connecting by TCP");
                return self.tcp();
            }
        };
        self.rejection.clear();
        bump(&self.counters.handshakes_started);
        let started = std::time::Instant::now();
        let mut connecting = Box::pin(connecting);
        match tokio::time::timeout(wait, &mut connecting).await {
            Ok(Ok(connection)) => {
                lock(memory()).answered(&key);
                tracing::info!(handshake_ms = started.elapsed().as_millis(), "connecting inside QUIC");
                match self.clone().use_connection(connection, server, host).await {
                    Some(stream) => Ok(Some(stream)),
                    None => self.tcp(),
                }
            }
            Ok(Err(error)) if self.rejection.happened() => {
                tracing::warn!(?error, "the server's certificate was not accepted in the QUIC handshake");
                bump(&self.counters.certificates_rejected);
                *lock(&self.chosen) = None;
                Err(io::Error::new(io::ErrorKind::InvalidData, CertificateRejected))
            }
            Ok(Err(error)) => {
                // An answer that is no connection (refused, another version) leaves this attempt to
                // TCP but says the server is there; anything else is no answer.
                let answered = matches!(
                    error,
                    ConnectionError::ApplicationClosed(_) | ConnectionError::ConnectionClosed(_) | ConnectionError::VersionMismatch
                );
                if !answered {
                    lock(memory()).unanswered(&key, std::time::Instant::now(), route);
                }
                tracing::info!(?error, answered, "the QUIC handshake failed; connecting by TCP");
                self.tcp()
            }
            Err(_) => {
                lock(memory()).unanswered(&key, std::time::Instant::now(), route);
                tracing::info!(wait_ms = wait.as_millis(), "QUIC did not answer within the wait; connecting by TCP");
                let inner = self.clone();
                tokio::spawn(async move {
                    if let Ok(Ok(late)) = tokio::time::timeout(LATE_HANDSHAKE_LIMIT, connecting).await {
                        late.close(CLIENT_CLOSED, b"too late");
                        bump(&inner.counters.late_handshakes_closed);
                    }
                });
                self.tcp()
            }
        }
    }
}

impl Inner {
    /// Opens the session stream on `connection` and makes it the current one, watched for pauses.
    /// `None` (the connection closed) when no stream opened.
    async fn use_connection(self: Arc<Self>, connection: Connection, server: SocketAddr, host: String) -> Option<SuppliedStream> {
        let stream = match tokio::time::timeout(OPEN_STREAM_TIMEOUT, connection.open_bi()).await {
            Ok(Ok(stream)) => stream,
            _ => {
                tracing::warn!("QUIC connection without a session stream; connecting by TCP");
                connection.close(CLIENT_CLOSED, b"no session stream");
                return None;
            }
        };
        let local = SocketAddr::new(
            crate::network::local_address_towards(server).unwrap_or_else(|| connection.local_ip().unwrap_or(server.ip())),
            self.endpoint_for(server).and_then(|e| e.local_addr()).map(|a| a.port()).unwrap_or(0),
        );
        // Read before IronRDP has the stream: the connection's sink adapter comes after.
        let sinks_made = self.media.sinks_made();
        self.chose(ChosenTransport::Quic, Some(connection.clone()));
        tokio::spawn(media::run(self.media.clone(), connection.clone(), sinks_made));
        tokio::spawn(self.clone().watch(connection, server, host));
        Some(SuppliedStream::new(SessionStream { send: stream.0, recv: stream.1 }, local))
    }

    /// A probe's connection to this server, if one waits and is still fresh.
    async fn take_prepared(self: Arc<Self>, key: &(String, u16)) -> Option<SuppliedStream> {
        let prepared = lock(&self.prepared).take()?;
        let fresh = prepared.at.elapsed() < PREPARED_LIMIT && prepared.connection.close_reason().is_none();
        if prepared.key != *key || !fresh {
            prepared.connection.close(CLIENT_CLOSED, b"not needed");
            return None;
        }
        tracing::info!("connecting inside the QUIC connection a probe made");
        bump(&self.counters.probe_connections_used);
        self.clone().use_connection(prepared.connection, prepared.server, key.0.clone()).await
    }

    /// Keeps the endpoint's socket for `time` from now; `None` lets it go.
    fn hold_socket(&self, time: Option<Duration>) {
        *lock(&self.socket_held) = time.map(|time| std::time::Instant::now() + time);
    }

    fn socket_held(&self) -> bool {
        lock(&self.socket_held).is_some_and(|until| std::time::Instant::now() < until)
    }

    fn is_current(&self, connection: &Connection) -> bool {
        lock(&self.current).as_ref().is_some_and(|c| c.stable_id() == connection.stable_id())
    }

    /// Watches the current connection until it ends or is replaced: pauses it after silence and
    /// resumes it at the next packet, probes for a restarted server while paused, and gives the
    /// endpoint a new socket after a route change.
    async fn watch(self: Arc<Self>, connection: Connection, server: SocketAddr, host: String) {
        let timing = *lock(&self.timing);
        let network = lock(&self.network).clone();
        let mut changes = network.count();
        let mut silence = Silence::new(timing.after);
        let mut tick = tokio::time::interval(timing.poll);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut probe: Option<tokio::task::JoinHandle<()>> = None;
        let mut last_rebind = std::time::Instant::now();
        let mut route_changed = false;
        loop {
            tokio::select! {
                _ = connection.closed() => break,
                _ = tick.tick() => {
                    if !self.is_current(&connection) {
                        break;
                    }
                    let now = std::time::Instant::now();
                    if silence.silent() && !self.socket_held() && now.saturating_duration_since(last_rebind) >= timing.rebind_every {
                        last_rebind = now;
                        if self.rebind_socket(server).is_ok() {
                            bump(&self.counters.paused_rebinds);
                        }
                    }
                    match silence.observe(now, connection.stats().udp_rx.datagrams) {
                        Some(SilenceChange::Silent) => {
                            tracing::info!(after_ms = timing.after.as_millis(), "no packet from the server; the connection is paused");
                            bump(&self.counters.pauses);
                            self.paused.send_replace(true);
                            probe = Some(tokio::spawn(self.clone().probe(connection.clone(), server, host.clone(), timing)));
                            last_rebind = now;
                        }
                        Some(SilenceChange::Heard) => {
                            tracing::info!("packets from the server again; the connection resumes");
                            self.paused.send_replace(false);
                            if let Some(probe) = probe.take() {
                                probe.abort();
                            }
                        }
                        None => {}
                    }
                }
                () = network.changed_since(changes) => {
                    changes = network.count();
                    route_changed = true;
                }
            }
            // At once, or at a later tick when a handshake still needs the socket it began on.
            if route_changed && !self.socket_held() && confirmed(&connection) {
                route_changed = false;
                if self.is_current(&connection) {
                    self.rebind(server);
                }
            }
        }
        if let Some(probe) = probe {
            probe.abort();
        }
    }

    /// A new socket for the endpoint towards `server`: the connection goes on from the address the
    /// route now gives, and the server validates the new path.
    fn rebind(&self, server: SocketAddr) {
        match self.rebind_socket(server) {
            Ok(()) => {
                bump(&self.counters.rebinds);
                tracing::info!("the route changed; the QUIC connection goes on from a new socket");
            }
            Err(error) => tracing::warn!(kind = ?error.kind(), "cannot give the QUIC endpoint a new socket"),
        }
    }

    fn rebind_socket(&self, server: SocketAddr) -> io::Result<()> {
        self.endpoint_for(server)?.rebind(socket_towards(server)?)
    }

    /// While `old` is paused: fresh handshakes to the server, paced by the backoff rule, each with
    /// no credential. When one completes and `old` is still paused after the confirmation time,
    /// `old` is closed (IronRDP then reconnects as after any lost transport) and the probe's
    /// connection waits for IronRDP's request.
    async fn probe(self: Arc<Self>, old: Connection, server: SocketAddr, host: String, timing: PauseTiming) {
        let mut pacing = ProbePacing::new(timing.probe_backoff);
        loop {
            tokio::time::sleep(pacing.next_wait(fastrand::f64())).await;
            if old.close_reason().is_some() || !*self.paused.borrow() {
                return;
            }
            if crate::network::local_address_towards(server).is_none() {
                continue;
            }
            let connecting = match self.endpoint_for(server).and_then(|e| e.connect_with(self.config.clone(), server, &host).map_err(io::Error::other)) {
                Ok(connecting) => connecting,
                Err(_) => continue,
            };
            bump(&self.counters.probes_started);
            self.hold_socket(Some(HANDSHAKE_HOLD.max(old.rtt() * 3)));
            let handshake = tokio::time::timeout(timing.probe_handshake, connecting).await;
            let Ok(Ok(fresh)) = handshake else {
                self.hold_socket(None);
                continue;
            };
            let wait = CONFIRM_LIMIT.max(fresh.rtt() * 4);
            self.hold_socket(Some(wait));
            let usable = confirmed_within(&fresh, wait).await;
            self.hold_socket(None);
            if !usable {
                tracing::info!("the server did not confirm a probe's handshake; trying again");
                fresh.close(CLIENT_CLOSED, b"not confirmed");
                continue;
            }
            tracing::info!("a probe reached the server while the connection is paused");
            tokio::time::sleep(timing.probe_confirm).await;
            if !*self.paused.borrow() || old.close_reason().is_some() {
                fresh.close(CLIENT_CLOSED, b"not needed");
                return;
            }
            tracing::info!("the server answers a new connection but not the paused one; giving the paused one up");
            *lock(&self.prepared) = Some(Prepared { key: (host, self.port), server, connection: fresh, at: std::time::Instant::now() });
            bump(&self.counters.paused_connections_given_up);
            old.close(CLIENT_CLOSED, b"the server answers a new connection");
            return;
        }
    }
}

/// Whether the server confirmed the handshake. Complete on the client is not enough: a server that
/// gets the client's last part from another address than the handshake began at ignores it, and
/// the connection is dead from the start.
fn confirmed(connection: &Connection) -> bool {
    connection.stats().frame_rx.handshake_done > 0
}

/// Waits for [`confirmed`], at most `limit` (`quinn` has no event for it).
async fn confirmed_within(connection: &Connection, limit: Duration) -> bool {
    let wait = async {
        while !confirmed(connection) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(limit, wait).await.is_ok()
}

/// The session stream as IronRDP reads and writes it.
struct SessionStream {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

impl AsyncRead for SessionStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.get_mut().recv), cx, buf)
    }
}

impl AsyncWrite for SessionStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.get_mut().send), cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().send), cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().send), cx)
    }
}

/// A UDP socket for an endpoint towards `server`, with a receive buffer of [`RECEIVE_BUFFER`].
fn socket_towards(server: SocketAddr) -> io::Result<std::net::UdpSocket> {
    let any: SocketAddr = if server.is_ipv4() { (Ipv4Addr::UNSPECIFIED, 0).into() } else { (Ipv6Addr::UNSPECIFIED, 0).into() };
    let socket = std::net::UdpSocket::bind(any)?;
    // Best effort: the system may grant less.
    if let Err(error) = socket2::SockRef::from(&socket).set_recv_buffer_size(RECEIVE_BUFFER) {
        tracing::debug!(kind = ?error.kind(), "the QUIC socket keeps the system's receive buffer");
    }
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_holds_more_than_the_systems_default_buffer() -> io::Result<()> {
        let size = |socket: &std::net::UdpSocket| socket2::SockRef::from(socket).recv_buffer_size();
        let default = size(&std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?)?;
        for server in ["127.0.0.1:4390", "[::1]:4390"] {
            let Ok(server) = server.parse::<SocketAddr>() else { continue };
            // No IPv6 on this machine: nothing to check.
            let Ok(socket) = socket_towards(server) else { continue };
            let size = size(&socket)?;
            assert!(size > default, "towards {server}: {size} bytes, the default is {default}");
        }
        Ok(())
    }

    #[test]
    fn the_quic_port_is_the_given_one_or_the_rdp_port_plus_a_thousand() {
        assert_eq!(QuicOffer::for_rdp_port(3390, None), Some(QuicOffer { port: 4390 }));
        assert_eq!(QuicOffer::for_rdp_port(3390, Some(5000)), Some(QuicOffer { port: 5000 }));
        assert_eq!(QuicOffer::for_rdp_port(65000, None), None);
    }

    #[test]
    fn only_final_close_codes_decide_the_ending() {
        let end = |code| OwnTransportClose::from_code(code).and_then(OwnTransportClose::session_end);
        assert_eq!(end(1), Some(SessionEnd::ServerClosed(ServerEndReason::LoggedOff)));
        assert_eq!(end(2), Some(SessionEnd::ServerClosed(ServerEndReason::LogonRefused)));
        assert_eq!(end(3), Some(SessionEnd::ServerClosed(ServerEndReason::Disconnected)));
        assert_eq!(end(4), Some(SessionEnd::ServerClosed(ServerEndReason::Disconnected)));
        assert_eq!(end(7), Some(SessionEnd::ServerClosed(ServerEndReason::Replaced)));
        // A code this client does not know decides nothing.
        for code in [0, 5, 6, 16, 17, 18, 19, 20, 32, 8, 1000] {
            assert_eq!(end(code), None, "code {code}");
        }
    }

    #[test]
    fn a_close_by_the_server_with_a_logoff_decides_and_a_timeout_does_not() {
        let closed = ConnectionError::ApplicationClosed(quinn::ApplicationClose { error_code: VarInt::from_u32(1), reason: Vec::new().into() });
        assert_eq!(end_from_close(&closed), Some(SessionEnd::ServerClosed(ServerEndReason::LoggedOff)));
        assert_eq!(end_from_close(&ConnectionError::TimedOut), None);
        assert_eq!(end_from_close(&ConnectionError::LocallyClosed), None);
    }
}
