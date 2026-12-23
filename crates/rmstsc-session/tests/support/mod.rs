//! In-process RDP server for end-to-end tests, adapted from IronRDP's
//! `crates/ironrdp/examples/server.rs` (same builder calls, TLS security, no sound or clipboard).
#![allow(dead_code, clippy::unwrap_used)]

use core::num::{NonZeroU16, NonZeroUsize};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use sha2::Digest as _;
use ironrdp_server::{
    BitmapUpdate, Credentials, DesktopSize, DisplayUpdate, PixelFormat, RdpServer, RdpServerDisplay,
    RdpServerDisplayUpdates, RdpServerInputHandler, ServerAutoReconnect, TlsIdentityCtx,
};
use rmstsc_session::{Secret, Target};
use tokio::net::TcpListener;

const WIDTH: u16 = 800;
const HEIGHT: u16 = 600;

pub struct TestServer {
    pub addr: SocketAddr,
    /// SHA-256 over the DER bytes of the server's (self-signed) leaf certificate.
    pub cert_sha256: [u8; 32],
    /// Keyboard input the server received, as (scancode, pressed).
    pub keys: Arc<Mutex<Vec<(u8, bool)>>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        drop(self.shutdown.take());
    }
}

struct Handler {
    /// After the first full frame the desktop never changes, so the server sends nothing more.
    static_desktop: bool,
    keys: Arc<Mutex<Vec<(u8, bool)>>>,
}

impl RdpServerInputHandler for Handler {
    fn keyboard(&mut self, event: ironrdp_server::KeyboardEvent) {
        use ironrdp_server::KeyboardEvent as K;
        let key = match event {
            K::Pressed { code, .. } => (code, true),
            K::Released { code, .. } => (code, false),
            _ => return,
        };
        self.keys.lock().unwrap().push(key);
    }
    fn mouse(&mut self, _event: ironrdp_server::MouseEvent) {}
}

/// Sends a full-screen solid-colour bitmap, then a small repaint every 500 ms.
struct Updates {
    first: bool,
    static_desktop: bool,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> ironrdp_server::ServerResult<Option<DisplayUpdate>> {
        let (w, h) = if self.first {
            self.first = false;
            (WIDTH, HEIGHT)
        } else if self.static_desktop {
            std::future::pending::<()>().await;
            return Ok(None);
        } else {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            (64, 64)
        };
        let width = NonZeroU16::new(w).unwrap();
        let height = NonZeroU16::new(h).unwrap();
        let mut data = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
        for _ in 0..(usize::from(w) * usize::from(h)) {
            data.extend_from_slice(&[0x80, 0x40, 0x20, 0xFF]);
        }
        Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate {
            x: 0,
            y: 0,
            width,
            height,
            format: PixelFormat::BgrA32,
            data: data.into(),
            stride: NonZeroUsize::new(usize::from(w) * 4).unwrap(),
        })))
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for Handler {
    async fn size(&mut self) -> DesktopSize {
        DesktopSize { width: WIDTH, height: HEIGHT }
    }
    async fn updates(
        &mut self,
        _: ironrdp_server::DisplayContext,
    ) -> ironrdp_server::ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Ok(Box::new(Updates { first: true, static_desktop: self.static_desktop }))
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Hybrid (TLS + CredSSP, so wrong credentials fail authentication) with a self-signed certificate, user "user" / password "pass", 800x600 solid desktop.
pub async fn spawn_test_server() -> anyhow::Result<TestServer> {
    spawn_server(false, false, false, None).await
}

/// Like `spawn_test_server` but offers RDP's UDP side channel (with Soft-Sync), listening for the
/// client's UDP handshake on the address `udp_bind` picks from the server's TCP address. A client
/// sends its handshake to the address it reached the server at over TCP, so the TCP address
/// itself gives a working side channel; any other port leaves the client's datagrams to whatever
/// listens there.
pub async fn spawn_udp_test_server(udp_bind: fn(SocketAddr) -> SocketAddr) -> anyhow::Result<TestServer> {
    spawn_server(false, false, false, Some(udp_bind)).await
}

/// Like `spawn_test_server` but also issues an auto-reconnect cookie, so a client that loses the
/// connection can resume the session without sending credentials again.
pub async fn spawn_cookie_test_server() -> anyhow::Result<TestServer> {
    spawn_server(false, true, false, None).await
}

/// Like `spawn_test_server` but offers plain TLS security only (no CredSSP), so a wrong password is
/// rejected by the server after the TLS handshake instead of during NLA.
pub async fn spawn_tls_only_test_server() -> anyhow::Result<TestServer> {
    spawn_server(true, false, false, None).await
}

/// Like `spawn_test_server` but the desktop is static after the first frame: an idle server
/// that sends nothing, like a real one whose screen does not change.
pub async fn spawn_static_test_server() -> anyhow::Result<TestServer> {
    spawn_server(false, false, true, None).await
}

async fn spawn_server(
    tls_only: bool,
    cookie: bool,
    static_desktop: bool,
    udp_bind: Option<fn(SocketAddr) -> SocketAddr>,
) -> anyhow::Result<TestServer> {
    let dir = std::env::temp_dir().join(format!(
        "rmstsc-e2e-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir)?;
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, cert.cert.pem())?;
    std::fs::write(&key_path, cert.signing_key.serialize_pem())?;
    let identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path).context("TLS identity")?;
    let acceptor = identity.make_acceptor().context("TLS acceptor")?;
    let cert_sha256: [u8; 32] = sha2::Sha256::digest(cert.cert.der().as_ref()).into();
    let pub_key = identity.pub_key.clone();
    drop(std::fs::remove_dir_all(&dir));

    // A test with UDP binds it on the server's own port, here or in the server.
    let addr = match udp_bind {
        Some(_) => SocketAddr::from(([127, 0, 0, 1], rmstsc_chaos::port_for_tcp_and_udp()?)),
        None => TcpListener::bind("127.0.0.1:0").await?.local_addr()?,
    };
    let udp_bind = udp_bind.map(|pick| pick(addr));

    // `RdpServer::run` is not `Send`, so the server lives on its own thread (as in IronRDP's example,
    // which uses a current-thread runtime).
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let keys = Arc::new(Mutex::new(Vec::new()));
    let server_keys = keys.clone();
    std::thread::Builder::new().name("rmstsc-test-server".into()).spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        rt.block_on(async move {
            let builder = RdpServer::builder().with_addr(addr);
            let builder = if tls_only { builder.with_tls(acceptor) } else { builder.with_hybrid(acceptor, pub_key) };
            let builder = builder
                .with_input_handler(Handler { static_desktop, keys: server_keys.clone() })
                .with_display_handler(Handler { static_desktop, keys: server_keys })
                .with_cliprdr_factory(None)
                .with_sound_factory(None)
                .with_auto_reconnect_cookie(cookie.then_some(ServerAutoReconnect { logon_id: 7, random_bits: [0x5A; 16] }));
            let mut server = match udp_bind {
                Some(udp_bind) => builder.with_udp_transport(udp_bind),
                None => builder,
            }
            .build();
            server.set_credentials(Some(Credentials {
                username: "user".to_owned(),
                password: "pass".to_owned(),
                domain: None,
            }));
            tokio::select! {
                r = Box::pin(server.run()) => drop(r),
                _ = shutdown_rx => {}
            }
        });
    })?;
    // Give the server a moment to bind.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    Ok(TestServer { addr, cert_sha256, keys, shutdown: Some(shutdown) })
}

pub fn target(addr: SocketAddr, password: &str) -> Target {
    Target {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "user".to_owned(),
        domain: None,
        password: Secret::new(password.to_owned()),
        width: WIDTH,
        height: HEIGHT,
        // The test server's certificate is self-signed.
        accept_invalid_certificate: true,
        allow_tls_only: false,
        pinned_cert_sha256: None,
        // As the headless client: a rejected certificate is an ordinary TLS failure.
        ask_about_certificate: false,
        silence_timeout: None,
        scale_factor: None,
        sound: false,
        clipboard: None,
        // No UDP, as most tests are about TCP; the UDP tests ask for it.
        udp: None,
        // IronRDP's default graphics sets, as a user gets by default.
        h264: false,
        // No H.264 reaches the test server's clients, so the choice does not matter.
        decode: rmstsc_session::H264Decode::Cpu,
        // The framebuffer composes, as by default.
        graphics: None,
        own_transport: None,
    }
}
