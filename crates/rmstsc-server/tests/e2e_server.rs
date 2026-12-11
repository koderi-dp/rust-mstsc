//! End to end: our own client (the supervisor from `rmstsc-session`) against `rmstsc-server`, with
//! fixed test accounts (Windows accounts cannot be exercised by an automated test). The test
//! pattern stands in for the screen, except in the one test of the real screen, which injects no
//! input.
#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rmstsc_chaos::ChaosProxy;
use rmstsc_resilience::{Backoff, Limits, ReconnectController, StopReason};
use rmstsc_server::{
    AddressPolicy, Authentication, CaptureError, Credentials, DisplaySource, Server, ServerConfig, ServerStats, ThrottlePolicy, pattern,
};
use rmstsc_session::{IronRdpEngine, Secret, SessionEvent, SharedFramebuffer, Supervisor, Target};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const WIDTH: u16 = 800;
const HEIGHT: u16 = 600;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestServer {
    addr: SocketAddr,
    sha256: [u8; 32],
    stats: Arc<ServerStats>,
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

/// The server on 127.0.0.1 (a port of its own), with "user"/"pass", which may log on, and
/// "other"/"pass2", whose password is right but who may not, as under the Windows account rule.
/// It shows the test pattern unless `tweak` chooses otherwise.
async fn spawn_server(tweak: impl FnOnce(&mut ServerConfig) + Send + 'static) -> TestServer {
    try_spawn_server(tweak).await.unwrap()
}

async fn try_spawn_server(tweak: impl FnOnce(&mut ServerConfig) + Send + 'static) -> anyhow::Result<TestServer> {
    let dir = std::env::temp_dir().join(format!(
        "rmstsc-server-e2e-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut config = ServerConfig::new(0, dir.clone());
    config.listen = vec![SocketAddr::from(([127, 0, 0, 1], 0))];
    config.authentication = Authentication::FixedForTests {
        accounts: vec![account("user", "pass"), account("other", "pass2")],
        allowed_user: Some("user".to_owned()),
    };
    config.display = DisplaySource::TestPattern { width: WIDTH, height: HEIGHT };
    tweak(&mut config);

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    // The server is not `Send`: it gets a thread with a current-thread runtime.
    std::thread::Builder::new()
        .name("rmstsc-server-under-test".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let server = match Server::bind(config).await {
                    Ok(server) => server,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok((server.local_addrs()[0], server.certificate_sha256(), server.stats())));
                tokio::select! {
                    r = server.run() => r.unwrap(),
                    _ = shutdown_rx => {}
                }
            });
        })
        .unwrap();
    match ready_rx.await.unwrap() {
        Ok((addr, sha256, stats)) => Ok(TestServer { addr, sha256, stats, dir, shutdown: Some(shutdown) }),
        Err(error) => {
            drop(std::fs::remove_dir_all(&dir));
            Err(error)
        }
    }
}

/// Our client, pinning the server's certificate by its fingerprint as a user would.
fn target(addr: SocketAddr, user: &str, password: &str, pin: [u8; 32]) -> Target {
    Target {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: user.to_owned(),
        domain: None,
        password: Secret::new(password.to_owned()),
        width: WIDTH,
        height: HEIGHT,
        accept_invalid_certificate: false,
        allow_tls_only: false,
        pinned_cert_sha256: Some(pin),
        ask_about_certificate: false,
        silence_timeout: None,
        scale_factor: None,
        sound: false,
        clipboard: None,
        udp: None,
        h264: false,
        decode: rmstsc_session::H264Decode::Cpu,
        graphics: None,
    }
}

struct Client {
    framebuffer: SharedFramebuffer,
    rx: mpsc::Receiver<SessionEvent>,
    close: CancellationToken,
    task: tokio::task::JoinHandle<StopReason>,
}

fn start_client(target: &Target, limits: Limits) -> Client {
    let engine = IronRdpEngine::new(target).unwrap();
    let framebuffer = engine.framebuffer();
    let (tx, rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), limits));
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    Client { framebuffer, rx, close, task }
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

/// The largest per-channel difference between two `0x00RRGGBB` pixels.
fn distance(a: u32, b: u32) -> u32 {
    (0..3).map(|i| ((a >> (8 * i)) & 0xFF).abs_diff((b >> (8 * i)) & 0xFF)).max().unwrap_or(0)
}

/// The bar's left edge on the middle row of the client's picture, if the picture is the pattern:
/// the right size, mostly background, and one bar of the right width. RemoteFX is lossy, so
/// colours are compared with a tolerance.
fn bar_position(framebuffer: &SharedFramebuffer) -> Option<u16> {
    framebuffer.take_dirty(|s| {
        assert_eq!((s.width, s.height), (WIDTH, HEIGHT), "the client's desktop has the server's size");
        let background = s.pixels.iter().filter(|p| distance(**p, pattern::BACKGROUND) <= 8).count();
        assert!(background * 100 >= s.pixels.len() * 90, "the picture is mostly the pattern's background");
        let row = &s.pixels[usize::from(HEIGHT / 2) * usize::from(WIDTH)..][..usize::from(WIDTH)];
        let bar: Vec<usize> = (0..row.len()).filter(|x| distance(row[*x], pattern::BAR) <= 24).collect();
        let (first, last) = (*bar.first()?, *bar.last()?);
        let width = last - first + 1;
        assert!(
            width.abs_diff(usize::from(pattern::BAR_WIDTH)) <= 2 && bar.len() + 2 >= width,
            "one bar {} pixels wide, got pixels {first}..={last} ({} of them)",
            pattern::BAR_WIDTH,
            bar.len()
        );
        u16::try_from(first).ok()
    })?
}

#[test]
fn the_server_prints_the_fingerprint_in_the_clients_form() {
    let digest: [u8; 32] = core::array::from_fn(|i| u8::try_from(i * 7).unwrap());
    let text = rmstsc_server::format_sha256(&digest);
    assert_eq!(text, rmstsc_session::format_sha256(&digest));
    assert_eq!(rmstsc_session::parse_sha256_hex(&text), Ok(digest));
}

#[tokio::test]
async fn our_client_connects_and_sees_the_moving_pattern() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let mut c = start_client(&target(server.addr, "user", "pass", server.sha256), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let mut positions = Vec::new();
        while positions.len() < 2 || positions.iter().all(|p| *p == positions[0]) {
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
            if let Some(x) = bar_position(&c.framebuffer) {
                positions.push(x);
            }
            assert!(positions.len() < 200, "the bar never moved: {positions:?}");
        }
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 1);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[tokio::test]
async fn after_the_link_is_cut_the_client_resumes_with_the_cookie() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let mut c = start_client(&target(proxy.addr(), "user", "pass", server.sha256), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        // Give the server time to deliver the cookie (sent with the logon notification).
        tokio::time::sleep(Duration::from_secs(1)).await;
        proxy.kill_connections();

        // The cookie path resumes inside the same engine run: Reconnecting then Connected, and no
        // `Connecting`, which would be a fresh logon with the password.
        let mut saw_reconnecting = false;
        timeout(Duration::from_secs(20), async {
            while let Some(ev) = c.rx.recv().await {
                match ev {
                    SessionEvent::Reconnecting { .. } => saw_reconnecting = true,
                    SessionEvent::Connecting { attempt } => panic!("fresh run started (attempt {attempt}), cookie not used"),
                    SessionEvent::Connected if saw_reconnecting => return,
                    SessionEvent::Stopped(reason) => panic!("stopped: {reason:?}"),
                    _ => {}
                }
            }
            panic!("event stream ended");
        })
        .await
        .expect("no reconnect within 20 s");
        assert!(proxy.connections_accepted() >= 2, "a new TCP connection");
        // The server saw the second session start from its own cookie.
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 2);
        assert_eq!(ServerStats::get(&server.stats.sessions_resumed_with_cookie), 1);
        // And the picture comes again.
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[tokio::test]
async fn a_wrong_password_is_refused_and_not_retried() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let mut c = start_client(&target(proxy.addr(), "user", "wrong", server.sha256), Limits::default());
        let ev = wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::AuthFailed)), "got {ev:?}");
        assert_eq!(c.task.await.unwrap(), StopReason::AuthFailed);
        assert_eq!(proxy.connections_accepted(), 1, "the wrong password must not be tried again");
        assert_eq!(ServerStats::get(&server.stats.logons_failed), 1);
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 0);
    })
    .await;
}

#[tokio::test]
async fn another_accounts_right_password_is_refused_and_not_retried() {
    limit(async {
        // "other" knows its own password, but only "user" may log on: the rule that lets in only
        // the session's own Windows account, with test accounts.
        let server = spawn_server(|_| {}).await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let mut c = start_client(&target(proxy.addr(), "other", "pass2", server.sha256), Limits::default());
        let ev = wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::AuthFailed)), "got {ev:?}");
        assert_eq!(proxy.connections_accepted(), 1, "a refused account must not be tried again");
        assert_eq!(ServerStats::get(&server.stats.logons_failed), 1);
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 0);
    })
    .await;
}

#[tokio::test]
async fn a_client_from_an_address_that_is_not_allowed_is_closed_at_once() {
    limit(async {
        // Loopback is always a private address, so this test's rule allows nothing at all.
        let server = spawn_server(|c| c.address_policy = AddressPolicy::Custom(|_| false)).await;
        let limits = Limits { initial_attempts: 1, ..Limits::default() };
        let mut c = start_client(&target(server.addr, "user", "pass", server.sha256), limits);
        let ev = timeout(
            Duration::from_secs(30),
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)),
        )
        .await
        .expect("the client gives up");
        assert!(matches!(ev, SessionEvent::Stopped(_)), "got {ev:?}");
        assert!(ServerStats::get(&server.stats.connections_refused_by_address) >= 1);
        assert_eq!(ServerStats::get(&server.stats.logons_failed), 0, "never got as far as a logon");
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 0);
    })
    .await;
}

/// Runs one client to its end (a refused logon) and says how long it took.
async fn failed_logon(server: &TestServer) -> Duration {
    let started = Instant::now();
    let mut c = start_client(&target(server.addr, "user", "wrong", server.sha256), Limits::default());
    let ev = wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
    assert!(matches!(ev, SessionEvent::Stopped(StopReason::AuthFailed)), "got {ev:?}");
    started.elapsed()
}

#[tokio::test]
async fn failed_logons_from_one_address_are_slowed_down_until_one_succeeds() {
    limit(async {
        let delay = Duration::from_millis(1500);
        let server = spawn_server(move |c| {
            c.throttle = ThrottlePolicy { free_failures: 1, base_delay: delay, ..ThrottlePolicy::default() };
        })
        .await;
        // The first failure is free.
        let first = failed_logon(&server).await;
        assert!(first < delay, "the first attempt waited {first:?}");
        assert_eq!(ServerStats::get(&server.stats.logons_delayed), 0);
        // The next attempt is held until the delay has passed since the last one.
        let second = failed_logon(&server).await;
        assert!(second + first >= delay, "the second attempt was not held back: {first:?} then {second:?}");
        assert_eq!(ServerStats::get(&server.stats.logons_delayed), 1);
        // The right password still gets in, after its own wait (now twice as long) ...
        let mut c = start_client(&target(server.addr, "user", "pass", server.sha256), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        assert_eq!(ServerStats::get(&server.stats.logons_delayed), 2);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
        // ... and a success clears the count: the next failure is not held back.
        failed_logon(&server).await;
        assert_eq!(ServerStats::get(&server.stats.logons_delayed), 2);
    })
    .await;
}

#[tokio::test]
async fn our_client_sees_the_real_screen_at_the_displays_size() {
    limit(async {
        // The real screen, with input only counted: a test must never type or click on this
        // machine (CLAUDE.md).
        let server = match try_spawn_server(|c| {
            c.display = DisplaySource::Screen;
            c.inject_input = false;
        })
        .await
        {
            Ok(server) => server,
            Err(error) => match error.downcast_ref::<CaptureError>() {
                Some(capture) if capture.is_unavailable_here() || *capture == CaptureError::AccessDenied => {
                    eprintln!("SKIPPED: the screen cannot be captured here: {capture}");
                    return;
                }
                _ => panic!("the server did not start: {error:#}"),
            },
        };
        let display = rmstsc_server::primary_display().expect("the display the server captures");
        // The client asks for 800x600; the server keeps the display's resolution (decision 5).
        let mut c = start_client(&target(server.addr, "user", "pass", server.sha256), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let started = Instant::now();
        // The whole picture arrives in many tiles; wait until what has come is not one colour.
        loop {
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
            let Some((width, height, varied)) = c.framebuffer.take_dirty(|s| {
                let first = s.pixels[0];
                (s.width, s.height, s.pixels.iter().any(|p| *p != first))
            }) else {
                continue;
            };
            assert_eq!(
                (u32::from(width), u32::from(height)),
                (display.width, display.height),
                "the client's desktop is the display's size"
            );
            if varied {
                println!("a {width}x{height} picture with content after {:?}", started.elapsed());
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "the picture stayed a single colour");
        }
        // The picture keeps coming: wait for one more frame (the clock, the cursor's blink, this
        // terminal) for a while, but do not require one: a still screen sends nothing.
        let more = timeout(Duration::from_secs(3), wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady))).await.is_ok();
        println!("another frame within 3 s: {more}");
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 1);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}
