//! The own transport's listener (plan 7, task 4): a QUIC endpoint on a thread and runtime of its
//! own, whose connections carry a whole RDP connection on their first bidirectional stream (the
//! session stream).
//!
//! Before its logon a QUIC connection is held to [`QuicLimits`]:
//!
//! - an address that has not proved it receives what is sent to it is asked to with a Retry before
//!   any state is kept or any TLS is run for it;
//! - connections that have not logged on are limited in all and per address (beyond: refused);
//! - the handshake must complete, the session stream be opened, and the logon be accepted, each
//!   within its time; keep-alives do not extend any of them;
//! - exactly one stream: a second one of either kind closes the connection, and datagrams are not
//!   offered at all (a peer that sends one anyway breaks the protocol and `quinn` closes it).
//!
//! A connection reaches the connection source (`listen`), and so the address policy's second look,
//! the logon throttle and IronRDP, only once its session stream is open; a handshake that ends
//! before that counts nothing. Each one gets a tag (unique in the server's run, shared with TCP's
//! numbering); when IronRDP reports the logon of a connection, only the QUIC connection with that
//! tag is let go of the limits ([`crate::liveness::Connections::logged_on`]).
//!
//! After its logon a connection is watched for silence (plan 7, recommendation 8): no packet from
//! the client for [`QuicLimits::stall`] stalls it (encoding stops, every key and button the client
//! held is let go, the session and its agents are kept); the next packet ends the stall (the
//! picture restarts with a whole frame); the idle time ([`QuicLimits::idle`]) ends the connection.
//! A connection that goes on from a new client address is checked against the address policy
//! again, and closed if the policy refuses it.
//!
//! After its logon a connection also carries the protocol beside RDP ([`media`]): the hellos each
//! way, and the client's input stream, whose events reach the same input handler as RDP's.
//!
//! When the RDP session ends, however it ends, the server finishes the session stream, waits at
//! most [`FINISH_WAIT`] for the client to acknowledge all of it, and closes the connection with a
//! [`CloseCode`] naming why. A QUIC connection that closes ends the RDP session (its stream fails).
//! A session another client's logon replaced ends with [`CloseCode::Replaced`], also when IronRDP
//! dropped it before RDP's own reason could go out (it waits 750 ms for that).
//!
//! Nothing here names an OS type.

mod limits;
mod media;

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Context as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

pub use limits::QuicLimits;
pub(crate) use limits::{Pending, PendingSlot};

use crate::address::AddressPolicy;
use crate::liveness::{Connections, Ended, KillSwitch};
use rmstsc_resilience::{Silence, SilenceChange};
use crate::stats::ServerStats;

/// The application protocol our client and server agree on in QUIC's TLS handshake.
pub const ALPN: &[u8] = b"rmstsc/1";
/// Each side sends a keep-alive after this long without sending anything (decision 3).
pub const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// A connection from which nothing arrived for this long is gone (decision 3: the 15 s in which a
/// dead TCP client is noticed plus the 60 s of grace a Windows session is kept for it); the default
/// of [`QuicLimits::idle`].
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(75);
/// How long the server waits for the client to acknowledge the end of the session stream before
/// it closes the connection.
pub const FINISH_WAIT: Duration = Duration::from_secs(1);

/// The QUIC port for an RDP port when none is given: the RDP port plus 1000 (decision 4), so
/// 4390 for plan 5's server and 4391 for the service. `None` above 64535.
pub fn default_port(rdp_port: u16) -> Option<u16> {
    rdp_port.checked_add(1000)
}

/// The QUIC port: `given`, or [`default_port`] of `rdp_port`.
pub fn port(rdp_port: u16, given: Option<u16>) -> anyhow::Result<u16> {
    given.or_else(|| default_port(rdp_port)).with_context(|| format!("no QUIC port follows from RDP port {rdp_port}: pass --quic-port"))
}

/// Why the server closed a QUIC connection: its application close code (and a short reason text,
/// which carries nothing more). The one place these numbers are defined; the client (task 5) reads
/// them where RDP's own last messages did not arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseCode {
    /// The RDP session ended in order (either side ended it), or for a reason not listed here.
    SessionEnded,
    /// The user logged off ([`crate::EndReason::LoggedOff`]).
    LoggedOff,
    /// Windows refused the logon after CredSSP ([`crate::EndReason::LogonRefused`]).
    LogonRefused,
    /// Windows disconnected the session; its user stays logged on
    /// ([`crate::EndReason::DisconnectedByWindows`]).
    DisconnectedByWindows,
    /// Windows' Remote Desktop service went away ([`crate::EndReason::WindowsGone`]).
    WindowsGone,
    /// The server ended the session on purpose (the service: its account no longer owns the
    /// served session).
    EndedByServer,
    /// The client stopped acknowledging graphics frames or reading.
    ClientStalled,
    /// Another client logged on and took the session over (see
    /// [`crate::liveness::Connections::replaced_by_a_logon`]). A client from before this code
    /// does not know it and reconnects, as it did when it got [`CloseCode::SessionEnded`] here.
    Replaced,
    /// Refused before the logon: too many connections waiting (the limits, or the logon
    /// throttle's queue).
    Refused,
    /// No session stream within its time after the handshake.
    NoSessionStream,
    /// The logon did not finish within its time.
    LogonTimedOut,
    /// More than the session stream before the logon.
    UnexpectedStream,
    /// A malformed, oversized or unexpected message or stream beside RDP after the logon
    /// (`rmstsc-wire`).
    BrokenProtocol,
    /// The server is stopping.
    ServerStopping,
}

impl CloseCode {
    const ALL: [Self; 14] = [
        Self::SessionEnded,
        Self::LoggedOff,
        Self::LogonRefused,
        Self::DisconnectedByWindows,
        Self::WindowsGone,
        Self::EndedByServer,
        Self::ClientStalled,
        Self::Replaced,
        Self::Refused,
        Self::NoSessionStream,
        Self::LogonTimedOut,
        Self::UnexpectedStream,
        Self::BrokenProtocol,
        Self::ServerStopping,
    ];

    /// The number on the wire.
    pub fn code(self) -> u32 {
        match self {
            Self::SessionEnded => 0,
            Self::LoggedOff => 1,
            Self::LogonRefused => 2,
            Self::DisconnectedByWindows => 3,
            Self::WindowsGone => 4,
            Self::EndedByServer => 5,
            Self::ClientStalled => 6,
            Self::Replaced => 7,
            Self::Refused => 16,
            Self::NoSessionStream => 17,
            Self::LogonTimedOut => 18,
            Self::UnexpectedStream => 19,
            Self::BrokenProtocol => 20,
            Self::ServerStopping => 32,
        }
    }

    /// The code a number on the wire stands for, if any.
    pub fn from_code(code: u64) -> Option<Self> {
        Self::ALL.into_iter().find(|c| u64::from(c.code()) == code)
    }

    /// The reason text sent with the code.
    pub fn reason(self) -> &'static str {
        match self {
            Self::SessionEnded => "session ended",
            Self::LoggedOff => "logged off",
            Self::LogonRefused => "logon refused",
            Self::DisconnectedByWindows => "disconnected by Windows",
            Self::WindowsGone => "Remote Desktop service gone",
            Self::EndedByServer => "ended by the server",
            Self::ClientStalled => "client stalled",
            Self::Replaced => "replaced by another logon",
            Self::Refused => "refused",
            Self::NoSessionStream => "no session stream in time",
            Self::LogonTimedOut => "logon not finished in time",
            Self::UnexpectedStream => "unexpected stream before the logon",
            Self::BrokenProtocol => "broken protocol beside RDP",
            Self::ServerStopping => "server stopping",
        }
    }

    fn varint(self) -> quinn::VarInt {
        quinn::VarInt::from_u32(self.code())
    }

    /// The code for the reason a client was told its session ends.
    fn told(reason: crate::EndReason) -> Self {
        match reason {
            crate::EndReason::LoggedOff => Self::LoggedOff,
            crate::EndReason::LogonRefused => Self::LogonRefused,
            crate::EndReason::DisconnectedByWindows => Self::DisconnectedByWindows,
            crate::EndReason::WindowsGone => Self::WindowsGone,
        }
    }

    /// The code for the reason the server cut a connection.
    fn ended(why: Ended) -> Self {
        match why {
            Ended::WriteStalled | Ended::FramesUnacknowledged => Self::ClientStalled,
            Ended::ByService => Self::EndedByServer,
        }
    }

    /// The code for the end of a session: what was `decided` before it ended, else what its
    /// connection's kill switch knows, in this order: the reason its client was told, why the
    /// server cut it, that another logon replaced it. Otherwise the session simply ended.
    fn of_end(decided: Option<Self>, kill: Option<&KillSwitch>) -> Self {
        let known = |kill: &KillSwitch| {
            let told = kill.told_reason().map(Self::told);
            told.or_else(|| kill.ended().map(Self::ended)).or_else(|| kill.replaced().then_some(Self::Replaced))
        };
        decided.or_else(|| kill.and_then(known)).unwrap_or(Self::SessionEnded)
    }
}

/// Where a QUIC connection is on its way to a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Its session stream is open; it waits in the connection source (the logon throttle may
    /// hold it).
    Waiting,
    /// Handed to IronRDP: its logon's time runs.
    Handed,
    /// Its logon was accepted: it is no longer held to the limits.
    LoggedOn,
}

/// What the listener and the server share about one QUIC connection.
pub(crate) struct LinkState {
    tag: u64,
    phase: watch::Sender<Phase>,
    /// Why the server closes it, when decided before the session ends (the first counts).
    code: Mutex<Option<CloseCode>>,
    /// Its kill switch, once it is handed to the server.
    kill: Mutex<std::sync::Weak<KillSwitch>>,
    /// Its frames' epoch and numbers, and its frames on streams once agreed.
    frames: Arc<crate::carrier::FrameLink>,
    #[cfg(test)]
    pub fault: test_fault::Fault,
}

impl LinkState {
    pub fn new(tag: u64) -> Self {
        Self {
            tag,
            phase: watch::Sender::new(Phase::Waiting),
            code: Mutex::new(None),
            kill: Mutex::default(),
            frames: Arc::default(),
            #[cfg(test)]
            fault: test_fault::Fault::default(),
        }
    }

    /// What its frame carriers share.
    pub fn frames(&self) -> Arc<crate::carrier::FrameLink> {
        self.frames.clone()
    }

    /// Whether `kill` is its kill switch.
    pub fn killed_by(&self, kill: &Arc<KillSwitch>) -> bool {
        self.kill.lock().is_ok_and(|k| std::sync::Weak::ptr_eq(&k, &Arc::downgrade(kill)))
    }

    pub fn tag(&self) -> u64 {
        self.tag
    }

    /// Handed to IronRDP.
    pub fn handed(&self) {
        self.phase.send_if_modified(|phase| {
            let waiting = *phase == Phase::Waiting;
            if waiting {
                *phase = Phase::Handed;
            }
            waiting
        });
    }

    /// Its logon was accepted.
    pub fn logged_on(&self) {
        self.phase.send_replace(Phase::LoggedOn);
    }

    #[cfg(test)]
    pub fn phase(&self) -> Phase {
        *self.phase.borrow()
    }

    fn subscribe(&self) -> watch::Receiver<Phase> {
        self.phase.subscribe()
    }

    /// Decides the close code now (the first decision counts).
    pub fn close_with(&self, code: CloseCode) {
        if let Ok(mut slot) = self.code.lock() {
            slot.get_or_insert(code);
        }
    }

    fn code(&self) -> Option<CloseCode> {
        self.code.lock().ok().and_then(|c| *c)
    }

    pub fn set_kill(&self, kill: &Arc<KillSwitch>) {
        if let Ok(mut slot) = self.kill.lock() {
            *slot = Arc::downgrade(kill);
        }
    }

    fn kill(&self) -> Option<Arc<KillSwitch>> {
        self.kill.lock().ok().and_then(|k| k.upgrade())
    }
}

/// The session stream of a QUIC connection, as the RDP server reads and writes it. Dropping it
/// ends the connection as the module's documentation says.
pub struct QuicStream {
    send: Option<quinn::SendStream>,
    recv: Option<quinn::RecvStream>,
    connection: quinn::Connection,
    link: Arc<LinkState>,
    /// The connection's kill switch, once it is handed to the server: why it was ended.
    kill: Option<Arc<KillSwitch>>,
    /// The QUIC endpoint's runtime, where the ending runs.
    runtime: tokio::runtime::Handle,
}

impl QuicStream {
    /// Handed to the server with `kill`.
    pub(crate) fn handed(&mut self, kill: Arc<KillSwitch>) {
        kill.mark_quic();
        self.link.set_kill(&kill);
        self.kill = Some(kill);
        self.link.handed();
    }

    /// Refused before it reached the server.
    pub(crate) fn refuse(&self) {
        self.link.close_with(CloseCode::Refused);
    }

    /// Why the connection is closed.
    fn close_code(&self) -> CloseCode {
        CloseCode::of_end(self.link.code(), self.kill.as_deref())
    }

    /// An error of the stream, with the kind the server's hooks understand: a connection the
    /// client closed reads as an orderly end of stream, one that timed out as a time-out.
    fn map_error(&self, error: io::Error) -> io::Error {
        use quinn::ConnectionError as C;
        let kind = match self.connection.close_reason() {
            Some(C::ApplicationClosed(_) | C::ConnectionClosed(_)) => io::ErrorKind::UnexpectedEof,
            Some(C::TimedOut) => io::ErrorKind::TimedOut,
            Some(C::Reset) => io::ErrorKind::ConnectionReset,
            _ => return error,
        };
        io::Error::new(kind, error)
    }

    fn gone() -> io::Error {
        io::Error::new(io::ErrorKind::NotConnected, "the session stream is closed")
    }
}

impl AsyncRead for QuicStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        #[cfg(test)]
        if let Some(faulty) = this.link.fault.read(cx) {
            return faulty;
        }
        let Some(recv) = this.recv.as_mut() else { return Poll::Ready(Err(Self::gone())) };
        match AsyncRead::poll_read(Pin::new(recv), cx, buf) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(this.map_error(error))),
            other => other,
        }
    }
}

impl AsyncWrite for QuicStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        #[cfg(test)]
        if let Some(faulty) = this.link.fault.write(cx) {
            return faulty;
        }
        let Some(send) = this.send.as_mut() else { return Poll::Ready(Err(Self::gone())) };
        match AsyncWrite::poll_write(Pin::new(send), cx, buf) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(this.map_error(error))),
            other => other,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let Some(send) = this.send.as_mut() else { return Poll::Ready(Err(Self::gone())) };
        match AsyncWrite::poll_flush(Pin::new(send), cx) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(this.map_error(error))),
            other => other,
        }
    }

    /// The server is done with the session: IronRDP ends a connection by shutting its stream
    /// down (and may keep the stream a while after), so the connection ends here, not only when
    /// the stream is dropped.
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().end();
        Poll::Ready(Ok(()))
    }
}

impl QuicStream {
    /// Ends the connection once (see the module's documentation): finishes the session stream,
    /// waits at most [`FINISH_WAIT`] for the client to acknowledge all of it, then closes with
    /// the code of why the session ended. Reads go on until the connection is closed.
    fn end(&mut self) {
        let Some(mut send) = self.send.take() else { return };
        let code = self.close_code();
        #[cfg(test)]
        self.link.fault.closing_with(code);
        let connection = self.connection.clone();
        debug!(tag = self.link.tag, code = code.code(), "the session is over; ending its QUIC connection");
        // On the endpoint's runtime: the RDP server's thread does not wait for the client. If that
        // runtime is gone, the task is dropped and the connection with it.
        drop(self.runtime.spawn(async move {
            // An error only says the stream was reset already, and `stopped` then returns at once.
            drop(send.finish());
            drop(tokio::time::timeout(FINISH_WAIT, send.stopped()).await);
            connection.close(code.varint(), code.reason().as_bytes());
        }));
    }
}

impl Drop for QuicStream {
    fn drop(&mut self) {
        self.end();
    }
}

/// A QUIC connection whose session stream is open, for the connection source.
pub(crate) struct Accepted {
    pub stream: QuicStream,
    pub peer: SocketAddr,
    pub local: Option<SocketAddr>,
    pub tag: u64,
}

/// The running endpoints. Dropping this stops them: every connection is closed with
/// [`CloseCode::ServerStopping`].
pub(crate) struct Endpoints {
    addrs: Vec<SocketAddr>,
    accepted: mpsc::UnboundedReceiver<Accepted>,
    tags: Arc<AtomicU64>,
    _stop: oneshot::Sender<()>,
}

impl Endpoints {
    /// The addresses the endpoints are bound to (with the real port when 0 was asked for).
    pub fn addrs(&self) -> &[SocketAddr] {
        &self.addrs
    }

    /// Where every connection of the server, TCP or QUIC, takes its tag from.
    pub fn tags(&self) -> Arc<AtomicU64> {
        self.tags.clone()
    }

    /// The next connection whose session stream is open; `None` once the endpoints stopped.
    /// Cancel safe.
    pub fn poll_accepted(&mut self, cx: &mut Context<'_>) -> Poll<Option<Accepted>> {
        self.accepted.poll_recv(cx)
    }
}

/// What every connection task needs.
struct Shared {
    limits: QuicLimits,
    pending: Arc<Mutex<Pending>>,
    policy: AddressPolicy,
    connections: Arc<Connections>,
    stats: Arc<ServerStats>,
    tags: Arc<AtomicU64>,
    accepted: mpsc::UnboundedSender<Accepted>,
    runtime: tokio::runtime::Handle,
}

/// The endpoint's transport settings: keep-alive and idle time (decision 3), no datagrams, and,
/// until the logon, room for the session stream and one stream more of each kind (which closes
/// the connection; with no room a peer's extra stream would wait unseen).
fn transport_config(limits: &QuicLimits) -> anyhow::Result<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    transport
        .keep_alive_interval(Some(KEEP_ALIVE))
        .max_idle_timeout(Some(quinn::IdleTimeout::try_from(limits.idle).context("idle timeout")?))
        .datagram_receive_buffer_size(None)
        .max_concurrent_bidi_streams(quinn::VarInt::from_u32(2))
        .max_concurrent_uni_streams(quinn::VarInt::from_u32(1));
    Ok(transport)
}

/// The endpoint's configuration over `tls` (built by hand, see `certificate`): migration on (a
/// client that changes address keeps its connection), the transport settings above.
fn server_config(tls: Arc<rustls::ServerConfig>, limits: &QuicLimits) -> anyhow::Result<quinn::ServerConfig> {
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).context("the QUIC TLS configuration")?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(Arc::new(transport_config(limits)?)).migration(true);
    Ok(config)
}

/// Binds a UDP socket on `addr`, IPv6 only for an IPv6 address (as the TCP listeners are).
fn bind(addr: SocketAddr) -> anyhow::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))
        .with_context(|| format!("cannot create a UDP socket for {addr}"))?;
    if addr.is_ipv6() {
        socket.set_only_v6(true).context("cannot make the IPv6 socket IPv6-only")?;
    }
    socket.bind(&addr.into()).with_context(|| format!("cannot listen for QUIC on {addr}"))?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// The endpoints on `listen`, each on the thread "rmstsc-quic" with a runtime of its own. With
/// several addresses, an IPv6 wildcard that cannot be bound is skipped with a warning, as for TCP.
pub(crate) fn start(
    listen: &[SocketAddr],
    tls: Arc<rustls::ServerConfig>,
    limits: QuicLimits,
    policy: AddressPolicy,
    connections: Arc<Connections>,
    stats: Arc<ServerStats>,
) -> anyhow::Result<Endpoints> {
    anyhow::ensure!(!listen.is_empty(), "no address to listen on for QUIC");
    let config = server_config(tls, &limits)?;
    let listen = listen.to_vec();
    let tags = Arc::new(AtomicU64::new(1));
    let (accepted_tx, accepted) = mpsc::unbounded_channel();
    let (stop, stop_rx) = oneshot::channel::<()>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<anyhow::Result<Vec<SocketAddr>>>();
    let thread_tags = tags.clone();
    std::thread::Builder::new()
        .name("rmstsc-quic".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => {
                    drop(ready_tx.send(Err(anyhow::Error::new(error).context("no runtime for QUIC"))));
                    return;
                }
            };
            runtime.block_on(async move {
                let mut endpoints = Vec::new();
                let several = listen.len() > 1;
                for addr in &listen {
                    let bound = bind(*addr).and_then(|socket| {
                        quinn::Endpoint::new(quinn::EndpointConfig::default(), Some(config.clone()), socket, Arc::new(quinn::TokioRuntime))
                            .with_context(|| format!("cannot listen for QUIC on {addr}"))
                    });
                    match bound {
                        Ok(endpoint) => endpoints.push(endpoint),
                        Err(error) if several && addr.is_ipv6() && addr.ip().is_unspecified() => {
                            warn!(%addr, error = format_args!("{error:#}"), "not listening for QUIC on IPv6");
                        }
                        Err(error) => {
                            drop(ready_tx.send(Err(error)));
                            return;
                        }
                    }
                }
                let addrs: anyhow::Result<Vec<SocketAddr>> =
                    endpoints.iter().map(|e| e.local_addr().context("QUIC endpoint address")).collect();
                if ready_tx.send(addrs).is_err() {
                    return;
                }
                let shared = Arc::new(Shared {
                    limits,
                    pending: Arc::default(),
                    policy,
                    connections,
                    stats,
                    tags: thread_tags,
                    accepted: accepted_tx,
                    runtime: tokio::runtime::Handle::current(),
                });
                for endpoint in &endpoints {
                    tokio::spawn(accept_loop(endpoint.clone(), shared.clone()));
                }
                // Until the server is gone.
                drop(stop_rx.await);
                for endpoint in &endpoints {
                    endpoint.close(CloseCode::ServerStopping.varint(), CloseCode::ServerStopping.reason().as_bytes());
                }
                for endpoint in &endpoints {
                    drop(tokio::time::timeout(FINISH_WAIT, endpoint.wait_idle()).await);
                }
            });
        })
        .context("cannot start the QUIC thread")?;
    let addrs = ready_rx.recv().context("the QUIC thread ended before it listened")??;
    anyhow::ensure!(!addrs.is_empty(), "no QUIC endpoint could be bound");
    Ok(Endpoints { addrs, accepted, tags, _stop: stop })
}

/// Takes on the endpoint's incoming connections, under the address policy and the limits.
async fn accept_loop(endpoint: quinn::Endpoint, shared: Arc<Shared>) {
    let port = endpoint.local_addr().map(|a| a.port()).ok();
    while let Some(incoming) = endpoint.accept().await {
        let peer = incoming.remote_address();
        if !shared.policy.allows(peer.ip()) {
            ServerStats::bump(&shared.stats.connections_refused_by_address);
            info!(%peer, "refusing a QUIC connection from an address that is not allowed (see --allow-any-address)");
            incoming.refuse();
            continue;
        }
        // Before any state or TLS: the address must prove it receives what is sent to it.
        if !incoming.remote_address_validated() {
            ServerStats::bump(&shared.stats.quic_retries);
            if let Err(error) = incoming.retry() {
                // Cannot happen for an unvalidated address (quinn guarantees a Retry is allowed);
                // nothing is answered.
                error.into_incoming().ignore();
            }
            continue;
        }
        let Some(slot) = PendingSlot::take(&shared.pending, peer.ip(), &shared.limits) else {
            ServerStats::bump(&shared.stats.quic_refused);
            info!(%peer, "refusing a QUIC connection: enough connections are waiting for their logon");
            incoming.refuse();
            continue;
        };
        let tag = shared.tags.fetch_add(1, Ordering::Relaxed);
        let local = incoming.local_ip().zip(port).map(|(ip, port)| SocketAddr::new(ip, port));
        match incoming.accept() {
            Ok(connecting) => drop(tokio::spawn(connection(connecting, peer, local, tag, slot, shared.clone()))),
            Err(error) => debug!(%peer, %error, "a QUIC connection failed at once"),
        }
    }
}

/// One connection, from its handshake until its logon is accepted or it ends.
async fn connection(
    connecting: quinn::Connecting,
    peer: SocketAddr,
    local: Option<SocketAddr>,
    tag: u64,
    slot: PendingSlot,
    shared: Arc<Shared>,
) {
    let limits = shared.limits;
    let connection = match tokio::time::timeout(limits.handshake, connecting).await {
        Ok(Ok(connection)) => connection,
        Ok(Err(error)) => {
            debug!(%peer, %error, "a QUIC handshake failed");
            return;
        }
        Err(_) => {
            // Dropping the handshake closes the connection.
            ServerStats::bump(&shared.stats.quic_handshakes_timed_out);
            info!(%peer, "dropping a QUIC handshake that did not finish in time");
            return;
        }
    };
    ServerStats::bump(&shared.stats.quic_handshakes);
    let close = |code: CloseCode| connection.close(code.varint(), code.reason().as_bytes());

    // The session stream, and nothing else.
    let (send, recv) = tokio::select! {
        stream = connection.accept_bi() => match stream {
            Ok(stream) => stream,
            Err(_) => return,
        },
        stream = connection.accept_uni() => {
            if stream.is_ok() {
                ServerStats::bump(&shared.stats.quic_unexpected_streams);
                info!(%peer, "closing a QUIC connection that opened a unidirectional stream before its logon");
                close(CloseCode::UnexpectedStream);
            }
            return;
        }
        () = tokio::time::sleep(limits.session_stream) => {
            ServerStats::bump(&shared.stats.quic_no_session_stream);
            info!(%peer, "closing a QUIC connection that opened no session stream in time");
            close(CloseCode::NoSessionStream);
            return;
        }
    };

    let link = Arc::new(LinkState::new(tag));
    shared.connections.quic_opened(&link);
    let stream = QuicStream { send: Some(send), recv: Some(recv), connection: connection.clone(), link: link.clone(), kill: None, runtime: shared.runtime.clone() };
    if shared.accepted.send(Accepted { stream, peer, local, tag }).is_err() {
        // The server is gone; dropping the stream closed the connection.
        return;
    }

    // Until the logon: nothing more than the session stream, and the logon in its time.
    let mut phase = link.subscribe();
    let mut deadline: Option<tokio::time::Instant> = None;
    loop {
        match *phase.borrow_and_update() {
            Phase::LoggedOn => break,
            Phase::Handed if deadline.is_none() => deadline = Some(tokio::time::Instant::now() + limits.logon),
            Phase::Waiting | Phase::Handed => {}
        }
        let logon_time = async {
            match deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = phase.changed() => if changed.is_err() { return },
            stream = connection.accept_bi() => {
                if stream.is_ok() {
                    ServerStats::bump(&shared.stats.quic_unexpected_streams);
                    info!(%peer, "closing a QUIC connection that opened a second stream before its logon");
                    link.close_with(CloseCode::UnexpectedStream);
                    close(CloseCode::UnexpectedStream);
                }
                return;
            }
            stream = connection.accept_uni() => {
                if stream.is_ok() {
                    ServerStats::bump(&shared.stats.quic_unexpected_streams);
                    info!(%peer, "closing a QUIC connection that opened a unidirectional stream before its logon");
                    link.close_with(CloseCode::UnexpectedStream);
                    close(CloseCode::UnexpectedStream);
                }
                return;
            }
            () = logon_time => {
                ServerStats::bump(&shared.stats.quic_logons_timed_out);
                info!(%peer, "closing a QUIC connection whose logon did not finish in time");
                link.close_with(CloseCode::LogonTimedOut);
                close(CloseCode::LogonTimedOut);
                return;
            }
        }
    }
    debug!(%peer, tag, "a QUIC connection logged on");
    drop(slot);
    // The protocol beside RDP: the hellos and the input stream (see `media`).
    let beside = tokio::spawn(media::run(connection.clone(), peer, link.clone(), shared.clone()));
    after_logon(&connection, peer, &link, &shared).await;
    beside.abort();
}

/// A logged-on connection until it ends: stalled while its client is silent, and checked against
/// the address policy when it goes on from a new address.
async fn after_logon(connection: &quinn::Connection, peer: SocketAddr, link: &LinkState, shared: &Shared) {
    let limits = shared.limits;
    let mut silence = Silence::new(limits.stall);
    let mut tick = tokio::time::interval(limits.stall_poll);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut address = connection.remote_address();
    loop {
        tokio::select! {
            _ = connection.closed() => break,
            _ = tick.tick() => {}
        }
        let now = std::time::Instant::now();
        let kill = link.kill();
        match silence.observe(now, connection.stats().udp_rx.datagrams) {
            Some(SilenceChange::Silent) => {
                ServerStats::bump(&shared.stats.quic_stalls);
                info!(%peer, tag = link.tag, "no packet from the client; its session is kept, encoding stops and what it held is let go");
                let since = now.checked_sub(limits.stall).unwrap_or(now);
                shared.connections.stall_began(link.tag, kill.as_deref(), since);
            }
            Some(SilenceChange::Heard) => {
                ServerStats::bump(&shared.stats.quic_stalls_ended);
                info!(%peer, tag = link.tag, "the client is heard again; its picture restarts");
                shared.connections.stall_ended(link.tag, kill.as_deref());
            }
            None => {}
        }
        let now_at = connection.remote_address();
        if now_at != address {
            address = now_at;
            ServerStats::bump(&shared.stats.quic_paths_changed);
            if !shared.policy.allows(now_at.ip()) {
                ServerStats::bump(&shared.stats.quic_paths_refused);
                info!(%peer, "closing a QUIC connection that went on from an address that is not allowed (see --allow-any-address)");
                link.close_with(CloseCode::Refused);
                connection.close(CloseCode::Refused.varint(), CloseCode::Refused.reason().as_bytes());
                break;
            }
            debug!(%peer, "the QUIC connection goes on from a new client address");
        }
    }
    // The connection is over: a stall ends with it (its start stays noted for the end's report).
    if silence.silent()
        && let Some(kill) = link.kill()
    {
        kill.set_stalled(None);
    }
}

/// What a test does to one connection's session stream, below TLS, and what it was closed with.
/// The QUIC connection itself stays as it is.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod test_fault {
    use std::io;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};

    use super::CloseCode;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum Mode {
        #[default]
        None,
        /// Writes wait for ever.
        WritesHeld,
        /// Reads and writes wait for ever: the server does not notice that its client went.
        AllHeld,
        /// Reads and writes fail as on a lost link.
        Lost,
    }

    #[derive(Default)]
    struct State {
        mode: Mode,
        read: Option<Waker>,
        write: Option<Waker>,
        closed_with: Option<CloseCode>,
    }

    #[derive(Default)]
    pub(crate) struct Fault(Mutex<State>);

    impl Fault {
        fn set(&self, mode: Mode) {
            let mut state = self.0.lock().unwrap();
            state.mode = mode;
            let wakers = [state.read.take(), state.write.take()];
            drop(state);
            wakers.into_iter().flatten().for_each(Waker::wake);
        }

        pub fn hold_writes(&self) {
            self.set(Mode::WritesHeld);
        }

        pub fn hold_all(&self) {
            self.set(Mode::AllHeld);
        }

        pub fn lose(&self) {
            self.set(Mode::Lost);
        }

        /// The code the server ended the connection with, once it did.
        pub fn closed_with(&self) -> Option<CloseCode> {
            self.0.lock().unwrap().closed_with
        }

        pub(super) fn closing_with(&self, code: CloseCode) {
            self.0.lock().unwrap().closed_with = Some(code);
        }

        pub(super) fn read(&self, cx: &Context<'_>) -> Option<Poll<io::Result<()>>> {
            let mut state = self.0.lock().unwrap();
            state.read = Some(cx.waker().clone());
            match state.mode {
                Mode::None | Mode::WritesHeld => None,
                Mode::AllHeld => Some(Poll::Pending),
                Mode::Lost => Some(Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))),
            }
        }

        pub(super) fn write(&self, cx: &Context<'_>) -> Option<Poll<io::Result<usize>>> {
            let mut state = self.0.lock().unwrap();
            state.write = Some(cx.waker().clone());
            match state.mode {
                Mode::None => None,
                Mode::WritesHeld | Mode::AllHeld => Some(Poll::Pending),
                Mode::Lost => Some(Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_close_code_has_its_own_number_and_reads_back() {
        let mut seen = std::collections::HashSet::new();
        for code in CloseCode::ALL {
            assert!(seen.insert(code.code()), "{code:?} shares its number");
            assert_eq!(CloseCode::from_code(u64::from(code.code())), Some(code));
            assert!(!code.reason().is_empty());
        }
        assert_eq!(CloseCode::from_code(999), None);
        assert_eq!(CloseCode::SessionEnded.code(), 0, "an orderly end is QUIC's usual 0");
    }

    #[test]
    fn a_reason_decided_otherwise_goes_before_the_replacement() {
        let kill = || {
            let kill = KillSwitch::new(Arc::default());
            kill.mark_replaced();
            kill
        };
        assert_eq!(CloseCode::of_end(None, None), CloseCode::SessionEnded);
        assert_eq!(CloseCode::of_end(None, Some(&KillSwitch::new(Arc::default()))), CloseCode::SessionEnded);
        assert_eq!(CloseCode::of_end(None, Some(&kill())), CloseCode::Replaced);
        assert_eq!(CloseCode::of_end(Some(CloseCode::Refused), Some(&kill())), CloseCode::Refused);
        let cut = kill();
        cut.kill(Ended::ByService);
        assert_eq!(CloseCode::of_end(None, Some(&cut)), CloseCode::EndedByServer);
        cut.told(crate::EndReason::LoggedOff);
        assert_eq!(CloseCode::of_end(None, Some(&cut)), CloseCode::LoggedOff);
    }

    #[test]
    fn the_quic_port_is_the_rdp_port_plus_1000() {
        assert_eq!(default_port(3390), Some(4390));
        assert_eq!(default_port(3391), Some(4391));
        assert_eq!(default_port(64535), Some(65535));
        assert_eq!(default_port(64536), None);
        assert_eq!(port(3390, None).unwrap(), 4390);
        assert_eq!(port(3390, Some(5000)).unwrap(), 5000);
        assert!(port(65000, None).is_err());
        assert_eq!(port(65000, Some(4000)).unwrap(), 4000);
    }

    #[test]
    fn a_link_moves_on_once_and_its_first_close_code_counts() {
        let link = LinkState::new(7);
        assert_eq!(link.phase(), Phase::Waiting);
        link.handed();
        assert_eq!(link.phase(), Phase::Handed);
        link.logged_on();
        link.handed();
        assert_eq!(link.phase(), Phase::LoggedOn, "handing over again does not undo the logon");
        link.close_with(CloseCode::Refused);
        link.close_with(CloseCode::LogonTimedOut);
        assert_eq!(link.code(), Some(CloseCode::Refused));
    }
}
