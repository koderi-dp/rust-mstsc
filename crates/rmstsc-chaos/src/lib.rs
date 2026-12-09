//! TCP fault-injection proxy for tests.
//!
//! `ChaosProxy` listens on a loopback port and forwards every connection to an
//! upstream address, with switches to kill, refuse or blackhole traffic.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
struct Shared {
    refuse: AtomicBool,
    blackhole: AtomicBool,
    accepted: AtomicU64,
    /// Parent of every connection token; cancelled when the proxy is dropped.
    shutdown: CancellationToken,
    /// Token for connections accepted from now on; replaced by `kill_connections`.
    generation: Mutex<CancellationToken>,
}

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
            accepted: AtomicU64::new(0),
            generation: Mutex::new(shutdown.child_token()),
            shutdown,
        });
        tokio::spawn(accept_loop(listener, upstream, Arc::clone(&shared)));
        Ok(Self { addr, shared })
    }

    /// The address clients should connect to.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Abruptly closes every open connection (both directions).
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

    /// Number of connections accepted by the listener (refused ones included).
    pub fn connections_accepted(&self) -> u64 {
        self.shared.accepted.load(Ordering::SeqCst)
    }
}

impl Drop for ChaosProxy {
    fn drop(&mut self) {
        // Stops the accept loop and cancels every connection token derived from it.
        self.shared.shutdown.cancel();
    }
}

fn lock(m: &Mutex<CancellationToken>) -> MutexGuard<'_, CancellationToken> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn accept_loop(listener: TcpListener, upstream: SocketAddr, shared: Arc<Shared>) {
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
        tokio::spawn(handle_connection(
            client,
            upstream,
            Arc::clone(&shared),
            token,
        ));
    }
}

async fn handle_connection(
    client: TcpStream,
    upstream: SocketAddr,
    shared: Arc<Shared>,
    token: CancellationToken,
) {
    let Ok(server) = TcpStream::connect(upstream).await else {
        return;
    };
    let (client_read, client_write) = client.into_split();
    let (server_read, server_write) = server.into_split();
    tokio::select! {
        () = token.cancelled() => {}
        () = async {
            tokio::join!(
                pump(client_read, server_write, &shared, &token),
                pump(server_read, client_write, &shared, &token),
            );
        } => {}
    }
}

/// Copies bytes from `reader` to `writer` until EOF, error or cancellation.
/// While the blackhole is on, bytes are read and discarded.
async fn pump<R, W>(mut reader: R, mut writer: W, shared: &Shared, token: &CancellationToken)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = [0u8; 8192];
    loop {
        let n = tokio::select! {
            () = token.cancelled() => return,
            read = reader.read(&mut buf) => match read {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            },
        };
        if shared.blackhole.load(Ordering::SeqCst) {
            continue;
        }
        if writer.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
    // Propagate EOF to the peer so the opposite direction can finish.
    let _ = writer.shutdown().await;
}
