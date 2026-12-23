//! UDP fault-injection relay for tests.
//!
//! `UdpChaos` listens on a UDP port and relays datagrams between one client and one upstream
//! address. The client is whoever sent the last datagram to the listening port, so a client that
//! changes its own address keeps working. Each direction goes through the same steps: silence,
//! a burst, random loss (from a seeded generator), a rate limit with a queue bounded in time, and
//! a fixed delay; datagrams keep their order. Every fault can be changed while the relay runs.
//!
//! On Windows a UDP socket that sent to a port nobody listens on gets the ICMP "port unreachable"
//! back as an error of a later receive (`WSAECONNRESET`). The relay counts such errors
//! (`UdpCounters::receive_errors`) and goes on receiving; its sockets are never connected, so
//! Linux reports nothing of the kind.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::lock;

/// The seed of the loss generator until `set_seed` gives another.
const DEFAULT_SEED: u64 = 0x5eed;

/// The relay's socket buffers, so a burst of a fast sender is not lost in the relay's own kernel
/// before the faults are applied. The OS may grant less (Linux caps it at `rmem_max`).
const SOCKET_BUFFER: usize = 4 << 20;

/// What went one way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flow {
    /// Datagrams sent on.
    pub datagrams: u64,
    /// Their bytes (UDP payload).
    pub bytes: u64,
}

/// Datagrams the relay did not send on, by cause, both directions together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dropped {
    /// Random loss (`set_loss`).
    pub loss: u64,
    /// During a burst (`burst`).
    pub burst: u64,
    /// While silent (`set_silence`).
    pub silence: u64,
    /// They would have waited longer than the rate limit's queue allows.
    pub queue: u64,
    /// The upstream sent them to an upstream-facing socket replaced by `change_address`.
    pub old_address: u64,
    /// The upstream sent them before any client had spoken.
    pub no_client: u64,
    /// The operating system refused to send them.
    pub send_failed: u64,
}

impl Dropped {
    /// All of them.
    pub fn total(&self) -> u64 {
        self.loss + self.burst + self.silence + self.queue + self.old_address + self.no_client + self.send_failed
    }
}

/// What the relay has done so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UdpCounters {
    /// From the client to the upstream.
    pub to_upstream: Flow,
    /// From the upstream to the client.
    pub to_client: Flow,
    /// What was not sent on.
    pub dropped: Dropped,
    /// Errors of a receive the relay went past (on Windows: an ICMP "port unreachable" for an
    /// earlier send, reported as `WSAECONNRESET`).
    pub receive_errors: u64,
}

/// A direction through the relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    ToUpstream = 0,
    ToClient = 1,
}

/// A small seeded generator (xorshift64*), enough to pick which datagrams are lost.
#[derive(Debug)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // SplitMix64 spreads a small seed over the state, which must not be zero.
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        Self(if z == 0 { 1 } else { z })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// One direction's state: its loss generator, its delay and the link the rate limit models.
#[derive(Debug)]
struct Lane {
    rng: Rng,
    delay: Duration,
    /// When the modelled link is free again (the rate limit).
    link_free: Instant,
    /// When the last datagram admitted leaves the relay; none may leave before it.
    last_release: Instant,
}

impl Lane {
    fn new(seed: u64) -> Self {
        let now = Instant::now();
        Self { rng: Rng::new(seed), delay: Duration::ZERO, link_free: now, last_release: now }
    }
}

/// Each direction draws from its own generator, so one direction's traffic does not change which
/// datagrams the other loses.
fn seeds(seed: u64) -> [u64; 2] {
    [seed, seed ^ 0xD1B5_4A32_D192_ED03]
}

#[derive(Debug, Clone, Copy)]
struct RateLimit {
    bits_per_second: u64,
    queue: Duration,
}

/// The current upstream-facing socket.
#[derive(Debug)]
struct Back {
    socket: Arc<UdpSocket>,
    generation: u64,
}

#[derive(Debug, Default)]
struct Counts {
    up_datagrams: AtomicU64,
    up_bytes: AtomicU64,
    down_datagrams: AtomicU64,
    down_bytes: AtomicU64,
    loss: AtomicU64,
    burst: AtomicU64,
    silence: AtomicU64,
    queue: AtomicU64,
    old_address: AtomicU64,
    no_client: AtomicU64,
    send_failed: AtomicU64,
    receive_errors: AtomicU64,
}

fn bump(counter: &AtomicU64, by: u64) {
    counter.fetch_add(by, Ordering::SeqCst);
}

#[derive(Debug)]
struct Shared {
    /// Cancelled when the relay is dropped; ends every task.
    shutdown: CancellationToken,
    front: Arc<UdpSocket>,
    upstream: SocketAddr,
    /// Where datagrams from the upstream go: the source of the last datagram on `front`.
    client: Mutex<Option<SocketAddr>>,
    back: Mutex<Back>,
    silent: AtomicBool,
    /// See `UdpChaos::set_follow_client_moves`.
    follow_moves: AtomicBool,
    burst_until: Mutex<Option<Instant>>,
    /// Loss in percent.
    loss: Mutex<f64>,
    rate: Mutex<Option<RateLimit>>,
    lanes: [Mutex<Lane>; 2],
    /// Admitted datagrams waiting for their time, one queue per direction.
    queues: [mpsc::UnboundedSender<(Instant, Vec<u8>)>; 2],
    counts: Counts,
}

impl Shared {
    /// The cause to drop for now, if silence or a burst is on.
    fn blocked(&self) -> Option<&AtomicU64> {
        if self.silent.load(Ordering::SeqCst) {
            return Some(&self.counts.silence);
        }
        let until = *lock(&self.burst_until);
        if until.is_some_and(|until| Instant::now() < until) {
            return Some(&self.counts.burst);
        }
        None
    }

    /// Applies the faults to a datagram that just arrived; queues it for its time if it survives.
    fn admit(&self, way: Way, data: Vec<u8>) {
        if let Some(cause) = self.blocked() {
            bump(cause, 1);
            return;
        }
        let loss = *lock(&self.loss);
        let rate = *lock(&self.rate);
        let release = {
            let mut lane = lock(&self.lanes[way as usize]);
            if loss > 0.0 && lane.rng.unit() * 100.0 < loss {
                drop(lane);
                bump(&self.counts.loss, 1);
                return;
            }
            let now = Instant::now();
            let leaves = match rate {
                None => now,
                Some(rate) => {
                    let starts = lane.link_free.max(now);
                    if starts - now > rate.queue {
                        drop(lane);
                        bump(&self.counts.queue, 1);
                        return;
                    }
                    let bits = data.len() as f64 * 8.0;
                    lane.link_free = starts + Duration::from_secs_f64(bits / rate.bits_per_second.max(1) as f64);
                    lane.link_free
                }
            };
            // A delay made shorter while datagrams wait must not let later ones overtake them.
            let release = (leaves + lane.delay).max(lane.last_release);
            lane.last_release = release;
            release
        };
        // The receiver ends only with the relay.
        let _ = self.queues[way as usize].send((release, data));
    }
}

/// A UDP relay between one client and one upstream address that can inject faults.
#[derive(Debug)]
pub struct UdpChaos {
    addr: SocketAddr,
    shared: Arc<Shared>,
}

impl UdpChaos {
    /// Listens on a free loopback port (of the upstream's address family) and relays to `upstream`.
    pub async fn start(upstream: SocketAddr) -> io::Result<Self> {
        let listen = match upstream.ip() {
            IpAddr::V4(_) => SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            IpAddr::V6(_) => SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        };
        Self::start_on(std::net::UdpSocket::bind(listen)?, upstream)
    }

    /// [`UdpChaos::start`] on a socket already bound (see `ChaosProxy::start_with_udp`). Needs the
    /// Tokio runtime.
    pub(crate) fn start_on(front: std::net::UdpSocket, upstream: SocketAddr) -> io::Result<Self> {
        let front = Arc::new(ready(front)?);
        let addr = front.local_addr()?;
        let back = Arc::new(bind(upstream_facing(upstream))?);
        let shutdown = CancellationToken::new();
        let (up_tx, up_rx) = mpsc::unbounded_channel();
        let (down_tx, down_rx) = mpsc::unbounded_channel();
        let [up_seed, down_seed] = seeds(DEFAULT_SEED);
        let shared = Arc::new(Shared {
            shutdown,
            front,
            upstream,
            client: Mutex::new(None),
            back: Mutex::new(Back { socket: Arc::clone(&back), generation: 0 }),
            silent: AtomicBool::new(false),
            follow_moves: AtomicBool::new(false),
            burst_until: Mutex::new(None),
            loss: Mutex::new(0.0),
            rate: Mutex::new(None),
            lanes: [Mutex::new(Lane::new(up_seed)), Mutex::new(Lane::new(down_seed))],
            queues: [up_tx, down_tx],
            counts: Counts::default(),
        });
        tokio::spawn(from_client(Arc::clone(&shared)));
        tokio::spawn(from_upstream(Arc::clone(&shared), back, 0));
        tokio::spawn(send_on(Arc::clone(&shared), Way::ToUpstream, up_rx));
        tokio::spawn(send_on(Arc::clone(&shared), Way::ToClient, down_rx));
        Ok(Self { addr, shared })
    }

    /// The address the client should send to.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The address the upstream sees the client at (the current upstream-facing socket).
    pub fn upstream_facing_addr(&self) -> SocketAddr {
        let back = lock(&self.shared.back);
        back.socket.local_addr().unwrap_or(self.shared.upstream)
    }

    /// Restarts both directions' loss generators from `seed`, so a test is repeatable.
    pub fn set_seed(&self, seed: u64) {
        for (lane, seed) in self.shared.lanes.iter().zip(seeds(seed)) {
            lock(lane).rng = Rng::new(seed);
        }
    }

    /// Drops `percent` of the datagrams, both ways, chosen by the seeded generator. 0 turns it off.
    pub fn set_loss(&self, percent: f64) {
        *lock(&self.shared.loss) = percent.clamp(0.0, 100.0);
    }

    /// Drops everything, both ways, for `duration` from now (including what was waiting in the
    /// relay for its delay or the rate limit).
    pub fn burst(&self, duration: Duration) {
        *lock(&self.shared.burst_until) = Some(Instant::now() + duration);
    }

    /// Adds a fixed delay each way. Datagrams keep their order, also when a delay is shortened.
    pub fn set_delay(&self, client_to_upstream: Duration, upstream_to_client: Duration) {
        lock(&self.shared.lanes[Way::ToUpstream as usize]).delay = client_to_upstream;
        lock(&self.shared.lanes[Way::ToClient as usize]).delay = upstream_to_client;
    }

    /// Limits each direction to `bits_per_second` (of UDP payload), with a queue bounded in time:
    /// a datagram that would wait longer than `queue` for the link is dropped. `None` turns the
    /// limit off.
    pub fn set_rate_limit(&self, bits_per_second: Option<u64>, queue: Duration) {
        *lock(&self.shared.rate) = bits_per_second.map(|bits_per_second| RateLimit { bits_per_second, queue });
    }

    /// While true, nothing is forwarded either way and nothing is closed: a dead link, with no
    /// ICMP and no socket closed.
    pub fn set_silence(&self, on: bool) {
        self.shared.silent.store(on, Ordering::SeqCst);
    }

    /// Goes on from a new upstream-facing socket (a new local port), so the upstream sees the
    /// client at a new address; nothing else is interrupted. What the upstream still sends to the
    /// old socket is dropped. Returns the new address. Call it inside the Tokio runtime.
    pub fn change_address(&self) -> io::Result<SocketAddr> {
        new_upstream_socket(&self.shared, upstream_facing(self.shared.upstream))
    }

    /// As [`UdpChaos::change_address`], from a new socket bound to `local` (port 0 for any), so
    /// the upstream sees the client at another IP address too (on loopback: another address of
    /// 127.0.0.0/8).
    pub fn change_address_to(&self, local: SocketAddr) -> io::Result<SocketAddr> {
        new_upstream_socket(&self.shared, local)
    }

    /// While on, a client that moves to another source address (a new socket of its own) is
    /// relayed on from a new upstream-facing socket too, as a NAT maps a new inside socket to a
    /// new outside port; the upstream then sees the client move. Off (the default), the upstream
    /// keeps seeing the relay's one socket.
    pub fn set_follow_client_moves(&self, on: bool) {
        self.shared.follow_moves.store(on, Ordering::SeqCst);
    }

    /// What the relay has forwarded and dropped so far.
    pub fn counters(&self) -> UdpCounters {
        let c = &self.shared.counts;
        let get = |counter: &AtomicU64| counter.load(Ordering::SeqCst);
        UdpCounters {
            to_upstream: Flow { datagrams: get(&c.up_datagrams), bytes: get(&c.up_bytes) },
            to_client: Flow { datagrams: get(&c.down_datagrams), bytes: get(&c.down_bytes) },
            dropped: Dropped {
                loss: get(&c.loss),
                burst: get(&c.burst),
                silence: get(&c.silence),
                queue: get(&c.queue),
                old_address: get(&c.old_address),
                no_client: get(&c.no_client),
                send_failed: get(&c.send_failed),
            },
            receive_errors: get(&c.receive_errors),
        }
    }
}

impl Drop for UdpChaos {
    fn drop(&mut self) {
        // Ends every task; the sockets close with the last of them.
        self.shared.shutdown.cancel();
    }
}

/// The local address for an upstream-facing socket: loopback for a loopback upstream (no
/// firewall prompt for a test), any address otherwise.
/// Goes on from a new upstream-facing socket bound to `local`; its address. Inside the runtime.
fn new_upstream_socket(shared: &Arc<Shared>, local: SocketAddr) -> io::Result<SocketAddr> {
    let socket = Arc::new(bind(local)?);
    let addr = socket.local_addr()?;
    let generation = {
        let mut back = lock(&shared.back);
        back.generation += 1;
        back.socket = Arc::clone(&socket);
        back.generation
    };
    // The old socket stays open (a closed one would answer with ICMP); its task drops what
    // arrives there.
    tokio::spawn(from_upstream(Arc::clone(shared), socket, generation));
    Ok(addr)
}

fn upstream_facing(upstream: SocketAddr) -> SocketAddr {
    let ip = match (upstream.ip(), upstream.ip().is_loopback()) {
        (IpAddr::V4(_), true) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        (IpAddr::V4(_), false) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        (IpAddr::V6(_), true) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        (IpAddr::V6(_), false) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    SocketAddr::new(ip, 0)
}

/// Binds a socket. Needs the Tokio runtime.
fn bind(addr: SocketAddr) -> io::Result<UdpSocket> {
    ready(std::net::UdpSocket::bind(addr)?)
}

/// `socket` with large buffers, for the Tokio runtime.
fn ready(socket: std::net::UdpSocket) -> io::Result<UdpSocket> {
    let sock = socket2::SockRef::from(&socket);
    // Best effort: the OS may grant less.
    let _ = sock.set_recv_buffer_size(SOCKET_BUFFER);
    let _ = sock.set_send_buffer_size(SOCKET_BUFFER);
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket)
}

/// Receives on `socket` until the relay is dropped; `None` once it is.
async fn receive(shared: &Shared, socket: &UdpSocket, buf: &mut [u8]) -> Option<(usize, SocketAddr)> {
    loop {
        tokio::select! {
            () = shared.shutdown.cancelled() => return None,
            got = socket.recv_from(buf) => match got {
                Ok(got) => return Some(got),
                // Windows reports an ICMP "port unreachable" for an earlier send as an error of
                // a later receive; that is no reason to stop relaying.
                Err(_) => bump(&shared.counts.receive_errors, 1),
            },
        }
    }
}

/// Datagrams from the client: remembers where it is now and admits them toward the upstream.
async fn from_client(shared: Arc<Shared>) {
    let mut buf = vec![0u8; 65536];
    let front = Arc::clone(&shared.front);
    while let Some((n, from)) = receive(&shared, &front, &mut buf).await {
        let previous = lock(&shared.client).replace(from);
        if shared.follow_moves.load(Ordering::SeqCst)
            && previous.is_some_and(|previous| previous != from)
            && let Err(error) = new_upstream_socket(&shared, upstream_facing(shared.upstream))
        {
            // The client is then relayed on from the socket it had; nothing else changes.
            drop(error);
        }
        shared.admit(Way::ToUpstream, buf[..n].to_vec());
    }
}

/// Datagrams from the upstream on the upstream-facing socket of `generation`: admitted toward the
/// client while that socket is the current one, dropped once it has been replaced.
async fn from_upstream(shared: Arc<Shared>, socket: Arc<UdpSocket>, generation: u64) {
    let mut buf = vec![0u8; 65536];
    while let Some((n, _)) = receive(&shared, &socket, &mut buf).await {
        if lock(&shared.back).generation != generation {
            bump(&shared.counts.old_address, 1);
            continue;
        }
        shared.admit(Way::ToClient, buf[..n].to_vec());
    }
}

/// Sends what was admitted one way, each datagram at its time, in order.
async fn send_on(shared: Arc<Shared>, way: Way, mut queue: mpsc::UnboundedReceiver<(Instant, Vec<u8>)>) {
    loop {
        let (release, data) = tokio::select! {
            () = shared.shutdown.cancelled() => return,
            next = queue.recv() => match next {
                Some(next) => next,
                None => return,
            },
        };
        tokio::select! {
            () = shared.shutdown.cancelled() => return,
            () = tokio::time::sleep_until(release) => {}
        }
        // Silence or a burst that began while the datagram waited drops it too.
        if let Some(cause) = shared.blocked() {
            bump(cause, 1);
            continue;
        }
        let (socket, to, sent_datagrams, sent_bytes) = match way {
            Way::ToUpstream => {
                let socket = Arc::clone(&lock(&shared.back).socket);
                (socket, shared.upstream, &shared.counts.up_datagrams, &shared.counts.up_bytes)
            }
            Way::ToClient => {
                let Some(client) = *lock(&shared.client) else {
                    bump(&shared.counts.no_client, 1);
                    continue;
                };
                (Arc::clone(&shared.front), client, &shared.counts.down_datagrams, &shared.counts.down_bytes)
            }
        };
        match socket.send_to(&data, to).await {
            Ok(_) => {
                bump(sent_datagrams, 1);
                bump(sent_bytes, data.len() as u64);
            }
            Err(_) => bump(&shared.counts.send_failed, 1),
        }
    }
}
