//! The accept loop the server owns: one listener per address, the address filter, and holding
//! back connections from addresses whose failed logons have to wait.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use anyhow::Context as _;
use ironrdp_server::{ConnectionSource, IncomingConnection, TransportTls};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::address::AddressPolicy;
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

struct Held {
    stream: TcpStream,
    peer: SocketAddr,
    local: Option<SocketAddr>,
    ready_at: Instant,
}

pub(crate) struct Listeners {
    listeners: Vec<TcpListener>,
    policy: AddressPolicy,
    throttle: Arc<Mutex<LogonThrottle>>,
    stats: Arc<ServerStats>,
    held: Vec<Held>,
}

impl Listeners {
    pub(crate) fn new(
        listeners: Vec<TcpListener>,
        policy: AddressPolicy,
        throttle: Arc<Mutex<LogonThrottle>>,
        stats: Arc<ServerStats>,
    ) -> Self {
        Self { listeners, policy, throttle, stats, held: Vec::new() }
    }

    fn begin_attempt(&self, peer: SocketAddr, now: Instant) -> Verdict {
        match self.throttle.lock() {
            Ok(mut throttle) => throttle.begin_attempt(peer.ip(), now.into_std()),
            // A poisoned lock means a panic elsewhere; refuse to vouch for anyone.
            Err(_) => Verdict::Wait(Duration::from_secs(60)),
        }
    }

    /// The connection, ready for the server, with the options every connection gets.
    fn incoming(stream: TcpStream, peer: SocketAddr, local: Option<SocketAddr>) -> IncomingConnection<TcpStream> {
        // RDP output is small writes the client waits for (as IronRDP's own listener does).
        if let Err(error) = stream.set_nodelay(true) {
            warn!(%peer, %error, "cannot turn off Nagle's algorithm on the connection");
        }
        let incoming = IncomingConnection::new(stream, TransportTls::Managed, Some(peer));
        match local {
            Some(local) => incoming.with_local_addr(local),
            None => incoming,
        }
    }

    /// Either hands `stream` over now or holds it until its address may try again.
    fn admit(&mut self, stream: TcpStream, peer: SocketAddr, local: Option<SocketAddr>, now: Instant) -> Option<IncomingConnection<TcpStream>> {
        match self.begin_attempt(peer, now) {
            Verdict::Go => Some(Self::incoming(stream, peer, local)),
            Verdict::Wait(wait) => {
                let key = crate::throttle::key(peer.ip());
                let same = self.held.iter().filter(|h| crate::throttle::key(h.peer.ip()) == key).count();
                if same >= MAX_HELD_PER_ADDRESS || self.held.len() >= MAX_HELD {
                    ServerStats::bump(&self.stats.connections_dropped_while_throttled);
                    info!(%peer, "closing a connection: too many failed logons from this address, and enough of its connections are already waiting");
                    return None;
                }
                ServerStats::bump(&self.stats.logons_delayed);
                info!(%peer, wait_ms = wait.as_millis(), "holding a connection back: too many failed logons from this address");
                self.held.push(Held { stream, peer, local, ready_at: now + wait });
                None
            }
        }
    }
}

#[async_trait::async_trait]
impl ConnectionSource for Listeners {
    type Stream = TcpStream;

    // Cancel safe: every await is a cancel-safe accept or a sleep, and a connection taken from a
    // listener is handed over or stored in `self.held` with no await in between.
    async fn accept(&mut self) -> std::io::Result<Option<IncomingConnection<TcpStream>>> {
        loop {
            let now = Instant::now();
            if let Some(index) = self.held.iter().position(|h| h.ready_at <= now) {
                let held = self.held.remove(index);
                if let Some(incoming) = self.admit(held.stream, held.peer, held.local, now) {
                    debug!(peer = %held.peer, "a held connection may go ahead");
                    return Ok(Some(incoming));
                }
                continue;
            }
            let next_ready = self.held.iter().map(|h| h.ready_at).min();
            let listeners = &self.listeners;
            let accepted = std::future::poll_fn(|cx| {
                for listener in listeners {
                    if let Poll::Ready(result) = listener.poll_accept(cx) {
                        return Poll::Ready(Some(result));
                    }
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
            let (stream, peer) = match accepted {
                None => continue,
                Some(Ok(accepted)) => accepted,
                Some(Err(error)) => {
                    tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                    return Err(error);
                }
            };
            if !self.policy.allows(peer.ip()) {
                ServerStats::bump(&self.stats.connections_refused_by_address);
                info!(%peer, "closing a connection from an address that is not allowed (see --allow-any-address)");
                continue;
            }
            let local = stream.local_addr().ok();
            if let Some(incoming) = self.admit(stream, peer, local, Instant::now()) {
                return Ok(Some(incoming));
            }
        }
    }
}
