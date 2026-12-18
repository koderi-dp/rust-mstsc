//! TCP fault-injection proxy for tests.
//!
//! `ChaosProxy` listens on a loopback port and forwards every connection to an
//! upstream address, with switches to kill, refuse, blackhole or hold traffic. It can move to another
//! upstream for new connections, records what each client sent, and can hold every byte for a
//! fixed delay each way (no loss: TCP cannot lose bytes, and the proxy sees none).
//!
//! `UdpChaos` (module `udp`) does the same for datagrams: a relay between one client and one
//! upstream address with loss, bursts, delay, a rate limit, silence and a change of address.

pub mod udp;

pub use udp::{Dropped, Flow, UdpChaos, UdpCounters};

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
struct Shared {
    refuse: AtomicBool,
    blackhole: AtomicBool,
    hold_upstream: AtomicBool,
    hold_downstream: AtomicBool,
    accepted: AtomicU64,
    /// Parent of every connection token; cancelled when the proxy is dropped.
    shutdown: CancellationToken,
    /// Token for connections accepted from now on; replaced by `kill_connections`.
    generation: Mutex<CancellationToken>,
    /// Where new connections go.
    upstream: Mutex<SocketAddr>,
    /// What each forwarded client sent, in the order the connections were accepted.
    recorded: Mutex<Vec<Recording>>,
    /// The delay to the upstream and to the client, for connections accepted from now on.
    delay: Mutex<(Duration, Duration)>,
}

/// The bytes one client sent, up to `RECORD_LIMIT`.
type Recording = Arc<Mutex<Vec<u8>>>;

/// At most this much is recorded per connection; tests look at the start of a connection.
const RECORD_LIMIT: usize = 1 << 20;

/// Idle time before the proxy probes its upstream connection, and the time between probes.
const UPSTREAM_KEEPALIVE: Duration = Duration::from_secs(1);

/// A TCP proxy that forwards to an upstream address and can inject faults.
#[derive(Debug)]
pub struct ChaosProxy {
    addr: SocketAddr,
    shared: Arc<Shared>,
}

impl ChaosProxy {
    /// Listens on 127.0.0.1:0 and forwards each connection to `upstream`.
    pub async fn start(upstream: SocketAddr) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let shutdown = CancellationToken::new();
        let shared = Arc::new(Shared {
            refuse: AtomicBool::new(false),
            blackhole: AtomicBool::new(false),
            hold_upstream: AtomicBool::new(false),
            hold_downstream: AtomicBool::new(false),
            accepted: AtomicU64::new(0),
            generation: Mutex::new(shutdown.child_token()),
            shutdown,
            upstream: Mutex::new(upstream),
            recorded: Mutex::new(Vec::new()),
            delay: Mutex::new((Duration::ZERO, Duration::ZERO)),
        });
        tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        Ok(Self { addr, shared })
    }

    /// The address clients should connect to.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Abruptly closes every open connection (both directions) with a TCP reset (SO_LINGER 0).
    pub fn kill_connections(&self) {
        let mut current = lock(&self.shared.generation);
        current.cancel();
        *current = self.shared.shutdown.child_token();
    }

    /// While true, new connections are accepted and immediately closed.
    pub fn set_refuse(&self, refuse: bool) {
        self.shared.refuse.store(refuse, Ordering::SeqCst);
    }

    /// While true, bytes are read but not forwarded in either direction.
    pub fn set_blackhole(&self, on: bool) {
        self.shared.blackhole.store(on, Ordering::SeqCst);
    }

    /// While true, what clients send waits in the proxy instead of going to the server (nothing is
    /// lost: it goes on once the hold is lifted); what the server sends still reaches the client.
    pub fn set_hold_upstream(&self, on: bool) {
        self.shared.hold_upstream.store(on, Ordering::SeqCst);
    }

    /// While true, the proxy stops reading what the server sends, as a client that stops reading
    /// would: the server's writes back up until its socket takes no more. Nothing is lost.
    pub fn set_hold_downstream(&self, on: bool) {
        self.shared.hold_downstream.store(on, Ordering::SeqCst);
    }

    /// Number of connections accepted by the listener (refused ones included).
    pub fn connections_accepted(&self) -> u64 {
        self.shared.accepted.load(Ordering::SeqCst)
    }

    /// Sends connections accepted from now on to `upstream`; open connections stay where they are.
    pub fn set_upstream(&self, upstream: SocketAddr) {
        *lock(&self.shared.upstream) = upstream;
    }

    /// What each forwarded client has sent so far (the first MiB of each), one entry per
    /// connection in the order they were accepted. Refused connections are not listed.
    pub fn client_bytes(&self) -> Vec<Vec<u8>> {
        lock(&self.shared.recorded).iter().map(|r| lock(r).clone()).collect()
    }

    /// Holds what goes from the client to the upstream for `to_upstream`, and back for
    /// `to_client`, in connections accepted from now on. Order is kept.
    pub fn set_delay(&self, to_upstream: Duration, to_client: Duration) {
        *lock(&self.shared.delay) = (to_upstream, to_client);
    }
}

impl Drop for ChaosProxy {
    fn drop(&mut self) {
        // Stops the accept loop and cancels every connection token derived from it.
        self.shared.shutdown.cancel();
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        let client = tokio::select! {
            () = shared.shutdown.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(_) => continue,
            },
        };
        shared.accepted.fetch_add(1, Ordering::SeqCst);
        if shared.refuse.load(Ordering::SeqCst) {
            drop(client);
            continue;
        }
        let token = lock(&shared.generation).clone();
        let upstream = *lock(&shared.upstream);
        let delay = *lock(&shared.delay);
        let recording = Recording::default();
        lock(&shared.recorded).push(Arc::clone(&recording));
        tokio::spawn(handle_connection(
            client,
            upstream,
            Arc::clone(&shared),
            token,
            recording,
            delay,
        ));
    }
}

async fn handle_connection(
    client: TcpStream,
    upstream: SocketAddr,
    shared: Arc<Shared>,
    token: CancellationToken,
    recording: Recording,
    (to_upstream, to_client): (Duration, Duration),
) {
    let Ok(server) = TcpStream::connect(upstream).await else {
        return;
    };
    // A server may end a connection without a word: Linux ends one on `TCP_USER_TIMEOUT` (also
    // after a receive window stayed closed) without sending a reset. On a direct path the client's
    // keepalive would reach the server's host and get the reset; through the proxy its probes are
    // answered by the proxy's own kernel. So the proxy probes the upstream side itself, and a reset
    // there ends both sides as it would end the client's connection.
    let keepalive = socket2::TcpKeepalive::new().with_time(UPSTREAM_KEEPALIVE).with_interval(UPSTREAM_KEEPALIVE);
    let _ = socket2::SockRef::from(&server).set_tcp_keepalive(&keepalive);
    let (mut client_read, mut client_write) = client.into_split();
    let (mut server_read, mut server_write) = server.into_split();
    tokio::select! {
        () = token.cancelled() => {}
        () = async {
            tokio::join!(
                pump(&mut client_read, &mut server_write, &shared, &token, Some(&recording), true, to_upstream),
                pump(&mut server_read, &mut client_write, &shared, &token, None, false, to_client),
            );
        } => {}
    }
    // The pumps also return on cancellation, so check the token rather than which branch won.
    if token.is_cancelled() {
        // SO_LINGER 0 makes dropping the sockets send a TCP reset instead of a clean FIN.
        // Dropping a write half would send a FIN first, so reunite the halves before closing.
        for stream in [client_read.reunite(client_write), server_read.reunite(server_write)].into_iter().flatten() {
            let _ = stream.set_zero_linger();
        }
    }
}

/// Copies bytes from `reader` to `writer` until EOF, error or cancellation, adding what was read
/// to `recording` if given. While the blackhole is on, bytes are read and discarded. `upstream`
/// (client to server) bytes wait while the upstream hold is on; downstream (server to client)
/// bytes are not read while the downstream hold is on. With a `delay`, each read is written that
/// long after it was read, in order; reading goes on meanwhile (up to `DELAY_QUEUE` reads ahead).
async fn pump<R, W>(
    mut reader: R,
    mut writer: W,
    shared: &Shared,
    token: &CancellationToken,
    recording: Option<&Recording>,
    upstream: bool,
    delay: Duration,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = [0u8; 8192];
    if delay.is_zero() {
        while let Some(n) = next_chunk(&mut reader, &mut buf, shared, token, recording, upstream).await {
            if writer.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
    } else {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(tokio::time::Instant, Vec<u8>)>(DELAY_QUEUE);
        let read = async {
            while let Some(n) = next_chunk(&mut reader, &mut buf, shared, token, recording, upstream).await {
                if tx.send((tokio::time::Instant::now() + delay, buf[..n].to_vec())).await.is_err() {
                    break;
                }
            }
            drop(tx);
        };
        let write = async {
            while let Some((due, data)) = rx.recv().await {
                tokio::select! {
                    () = token.cancelled() => return,
                    () = tokio::time::sleep_until(due) => {}
                }
                if writer.write_all(&data).await.is_err() {
                    return;
                }
            }
        };
        tokio::join!(read, write);
    }
    // Propagate EOF to the peer so the opposite direction can finish; a kill (cancellation) ends
    // with a reset instead, so no FIN may go first.
    if !token.is_cancelled() {
        let _ = writer.shutdown().await;
    }
}

/// Reads with a delay may run this many reads (of up to 8 KiB) ahead of the writes.
const DELAY_QUEUE: usize = 4096;

/// The next bytes to forward, read into `buf`: their length, or `None` at EOF, an error or
/// cancellation. Applies the holds, the blackhole and the recording.
async fn next_chunk<R>(
    reader: &mut R,
    buf: &mut [u8; 8192],
    shared: &Shared,
    token: &CancellationToken,
    recording: Option<&Recording>,
    upstream: bool,
) -> Option<usize>
where
    R: AsyncRead + Unpin,
{
    loop {
        while !upstream && shared.hold_downstream.load(Ordering::SeqCst) {
            tokio::select! {
                () = token.cancelled() => return None,
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        let n = tokio::select! {
            () = token.cancelled() => return None,
            read = reader.read(buf) => match read {
                Ok(0) | Err(_) => return None,
                Ok(n) => n,
            },
        };
        if let Some(recording) = recording {
            let mut recorded = lock(recording);
            let room = RECORD_LIMIT.saturating_sub(recorded.len());
            recorded.extend_from_slice(&buf[..n.min(room)]);
        }
        if shared.blackhole.load(Ordering::SeqCst) {
            continue;
        }
        // A read that was already waiting when the hold began waits here with what it got.
        while shared.hold_upstream.load(Ordering::SeqCst) && upstream || shared.hold_downstream.load(Ordering::SeqCst) && !upstream {
            tokio::select! {
                () = token.cancelled() => return None,
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        return Some(n);
    }
}
