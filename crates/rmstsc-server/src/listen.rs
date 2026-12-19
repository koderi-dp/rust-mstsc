//! The accept loop the server owns: one listener per address, the QUIC endpoints' connections
//! whose session stream is open (plan 7, see `quic`), the address filter, holding back
//! connections from addresses whose failed logons have to wait, a tag for each connection, and
//! what every connection gets: a kill switch; on TCP also keepalive with a bound on unacknowledged
//! data and a bound on stuck writes (see `liveness`).

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Context as _;
use ironrdp_server::{ConnectionSource, IncomingConnection, TransportTls};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::address::AddressPolicy;
use crate::liveness::{Connections, GuardedStream, KillSwitch, LIVENESS, STALL_LIMIT};
use crate::quic::{self, QuicStream};
use crate::stats::ServerStats;
use crate::throttle::{LogonThrottle, Verdict};

/// Connections held back per address while it has to wait; more are closed at once.
const MAX_HELD_PER_ADDRESS: usize = 2;
/// Connections held back in all.
const MAX_HELD: usize = 32;
/// How long to pause after a failed accept, so a lasting failure (no file descriptors left) is
/// not retried in a tight loop.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);
const BACKLOG: i32 = 128;

/// Binds a listener on `addr`. An IPv6 listener takes IPv6 clients only on every OS (Windows'
/// default; Linux would otherwise also take IPv4 and clash with an IPv4 listener on the port).
/// No address reuse: on Windows it would let another program take over the port.
pub(crate) fn bind(addr: SocketAddr) -> anyhow::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))
        .with_context(|| format!("cannot create a socket for {addr}"))?;
    if addr.is_ipv6() {
        socket.set_only_v6(true).context("cannot make the IPv6 socket IPv6-only")?;
    }
    #[cfg(unix)]
    socket.set_reuse_address(true).context("SO_REUSEADDR")?;
    socket.bind(&addr.into()).with_context(|| format!("cannot listen on {addr}"))?;
    socket.listen(BACKLOG).with_context(|| format!("cannot listen on {addr}"))?;
    socket.set_nonblocking(true)?;
    let listener = TcpListener::from_std(socket.into()).context("tokio listener")?;
    Ok(listener)
}

/// A connection's transport: a TCP connection, or a QUIC connection's session stream.
pub enum Transport {
    Tcp(TcpStream),
    Quic(QuicStream),
}

impl Transport {
    /// The TCP connection, if it is one.
    #[cfg(test)]
    pub fn as_tcp(&self) -> Option<&TcpStream> {
        match self {
            Self::Tcp(stream) => Some(stream),
            Self::Quic(_) => None,
        }
    }
}

impl AsyncRead for Transport {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Quic(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Transport {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Quic(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            Self::Quic(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Quic(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

struct Held {
    stream: Transport,
    peer: SocketAddr,
    local: Option<SocketAddr>,
    tag: u64,
    ready_at: Instant,
}

/// What the accept loop got next.
enum Next {
    Tcp(io::Result<(TcpStream, SocketAddr)>),
    Quic(Option<quic::Accepted>),
}

pub(crate) struct Listeners {
    listeners: Vec<TcpListener>,
    /// The QUIC endpoints, when the own transport is on.
    quic: Option<quic::Endpoints>,
    policy: AddressPolicy,
    throttle: Arc<Mutex<LogonThrottle>>,
    stats: Arc<ServerStats>,
    connections: Arc<Connections>,
    held: Vec<Held>,
    /// Every connection's tag, TCP or QUIC, from one count (0 is IronRDP's "none").
    tags: Arc<AtomicU64>,
}

impl Listeners {
    pub(crate) fn new(
        listeners: Vec<TcpListener>,
        policy: AddressPolicy,
        throttle: Arc<Mutex<LogonThrottle>>,
        stats: Arc<ServerStats>,
        connections: Arc<Connections>,
    ) -> Self {
        Self { listeners, quic: None, policy, throttle, stats, connections, held: Vec::new(), tags: Arc::new(AtomicU64::new(1)) }
    }

    /// Also the connections of `endpoints`, tagged from the same count.
    pub(crate) fn with_quic(mut self, endpoints: quic::Endpoints) -> Self {
        self.tags = endpoints.tags();
        self.quic = Some(endpoints);
        self
    }

    fn begin_attempt(&self, peer: SocketAddr, now: Instant) -> Verdict {
        match self.throttle.lock() {
            Ok(mut throttle) => throttle.begin_attempt(peer.ip(), now.into_std()),
            // A poisoned lock means a panic elsewhere; refuse to vouch for anyone.
            Err(_) => Verdict::Wait(Duration::from_secs(60)),
        }
    }

    /// The connection, ready for the server, with the options every connection gets: a kill
    /// switch and the tag; on TCP keepalive, no Nagle and a bound on stuck writes. A QUIC
    /// connection's own rules notice a silent client (plan 7, section 8), its logon's time
    /// starts now, and it is not offered RDP's UDP side channel, which has no purpose inside QUIC.
    fn incoming(&self, mut stream: Transport, peer: SocketAddr, local: Option<SocketAddr>, tag: u64) -> IncomingConnection<GuardedStream<Transport>> {
        let kill = Arc::new(KillSwitch::new(self.stats.clone()));
        self.connections.opened_tagged(peer, tag, &kill);
        let quic = matches!(stream, Transport::Quic(_));
        let stream = match &mut stream {
            Transport::Tcp(tcp) => {
                // RDP output is small writes the client waits for (as IronRDP's own listener does).
                if let Err(error) = tcp.set_nodelay(true) {
                    warn!(%peer, %error, "cannot turn off Nagle's algorithm on the connection");
                }
                // The OS ends a connection whose client stopped answering (see `liveness`). A
                // failure is logged and the connection goes on: a dead client is then noticed
                // late, not never.
                if let Err(error) = rmstsc_platform::apply_liveness(&socket2::SockRef::from(&*tcp), &LIVENESS) {
                    warn!(%peer, kind = ?error.kind(), "cannot set keepalive on the connection; a dead client will be noticed late");
                }
                GuardedStream::new(stream, kill, STALL_LIMIT)
            }
            Transport::Quic(quic) => {
                quic.handed(kill.clone());
                GuardedStream::without_write_limit(stream, kill)
            }
        };
        let incoming = IncomingConnection::new(stream, TransportTls::Managed, Some(peer)).with_tag(tag);
        let incoming = if quic { incoming.without_udp() } else { incoming };
        match local {
            Some(local) => incoming.with_local_addr(local),
            None => incoming,
        }
    }

    /// Either hands `stream` over now or holds it until its address may try again.
    fn admit(&mut self, stream: Transport, peer: SocketAddr, local: Option<SocketAddr>, tag: u64, now: Instant) -> Option<IncomingConnection<GuardedStream<Transport>>> {
        match self.begin_attempt(peer, now) {
            Verdict::Go => Some(self.incoming(stream, peer, local, tag)),
            Verdict::Wait(wait) => {
                let key = crate::throttle::key(peer.ip());
                let same = self.held.iter().filter(|h| crate::throttle::key(h.peer.ip()) == key).count();
                if same >= MAX_HELD_PER_ADDRESS || self.held.len() >= MAX_HELD {
                    ServerStats::bump(&self.stats.connections_dropped_while_throttled);
                    info!(%peer, "closing a connection: too many failed logons from this address, and enough of its connections are already waiting");
                    if let Transport::Quic(quic) = &stream {
                        quic.refuse();
                    }
                    return None;
                }
                ServerStats::bump(&self.stats.logons_delayed);
                info!(%peer, wait_ms = wait.as_millis(), "holding a connection back: too many failed logons from this address");
                self.held.push(Held { stream, peer, local, tag, ready_at: now + wait });
                None
            }
        }
    }

    fn next_tag(&self) -> u64 {
        self.tags.fetch_add(1, Ordering::Relaxed)
    }
}

#[async_trait::async_trait]
impl ConnectionSource for Listeners {
    type Stream = GuardedStream<Transport>;

    // Cancel safe: every await is a cancel-safe accept or receive or a sleep, and a connection
    // taken from a listener or the QUIC endpoints is handed over or stored in `self.held` with no
    // await in between.
    async fn accept(&mut self) -> std::io::Result<Option<IncomingConnection<GuardedStream<Transport>>>> {
        loop {
            let now = Instant::now();
            if let Some(index) = self.held.iter().position(|h| h.ready_at <= now) {
                let held = self.held.remove(index);
                if let Some(incoming) = self.admit(held.stream, held.peer, held.local, held.tag, now) {
                    debug!(peer = %held.peer, "a held connection may go ahead");
                    return Ok(Some(incoming));
                }
                continue;
            }
            let next_ready = self.held.iter().map(|h| h.ready_at).min();
            let listeners = &self.listeners;
            let mut quic = self.quic.as_mut();
            let accepted = std::future::poll_fn(|cx| {
                for listener in listeners {
                    if let Poll::Ready(result) = listener.poll_accept(cx) {
                        return Poll::Ready(Some(Next::Tcp(result)));
                    }
                }
                if let Some(quic) = quic.as_mut()
                    && let Poll::Ready(accepted) = quic.poll_accepted(cx)
                {
                    return Poll::Ready(Some(Next::Quic(accepted)));
                }
                Poll::Pending
            });
            let accepted = match next_ready {
                Some(at) => tokio::select! {
                    accepted = accepted => accepted,
                    () = tokio::time::sleep_until(at) => None,
                },
                None => accepted.await,
            };
            let (stream, peer, local, tag) = match accepted {
                None => continue,
                Some(Next::Tcp(Ok((stream, peer)))) => {
                    let local = stream.local_addr().ok();
                    (Transport::Tcp(stream), peer, local, self.next_tag())
                }
                Some(Next::Tcp(Err(error))) => {
                    tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                    return Err(error);
                }
                Some(Next::Quic(Some(accepted))) => (Transport::Quic(accepted.stream), accepted.peer, accepted.local, accepted.tag),
                Some(Next::Quic(None)) => {
                    warn!("the QUIC endpoints stopped; only TCP is served from now on");
                    self.quic = None;
                    continue;
                }
            };
            if !self.policy.allows(peer.ip()) {
                ServerStats::bump(&self.stats.connections_refused_by_address);
                info!(%peer, "closing a connection from an address that is not allowed (see --allow-any-address)");
                continue;
            }
            if let Some(incoming) = self.admit(stream, peer, local, tag, Instant::now()) {
                return Ok(Some(incoming));
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::throttle::ThrottlePolicy;

    #[tokio::test]
    async fn every_connection_gets_keepalive_a_bound_on_unacknowledged_data_and_a_kill_switch() {
        let listener = bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let stats = Arc::new(ServerStats::default());
        let connections = Arc::new(Connections::default());
        let throttle = Arc::new(Mutex::new(LogonThrottle::new(ThrottlePolicy::default())));
        let mut source = Listeners::new(vec![listener], AddressPolicy::PrivateNetworks, throttle, stats, connections.clone());
        let client = TcpStream::connect(addr).await.unwrap();
        let incoming = source.accept().await.unwrap().unwrap();
        assert_eq!(incoming.peer, Some(client.local_addr().unwrap()));

        let socket = socket2::SockRef::from(incoming.stream.get_ref().as_tcp().unwrap());
        assert!(socket.keepalive().unwrap());
        assert_eq!(rmstsc_platform::keepalive_idle(&socket).unwrap(), LIVENESS.idle);
        assert!(socket.tcp_nodelay().unwrap());
        #[cfg(any(windows, target_os = "linux"))]
        assert_eq!(rmstsc_platform::unacked_limit(&socket).unwrap(), Some(LIVENESS.unacked_limit));

        // Its session's start makes it the one the server can end.
        assert!(connections.current().is_none());
        connections.session_started(incoming.peer);
        assert!(connections.current().is_some());
    }
}
