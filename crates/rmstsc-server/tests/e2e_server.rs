//! End to end: our own client (the supervisor from `rmstsc-session`) against `rmstsc-server`, with
//! fixed test accounts (Windows accounts cannot be exercised by an automated test). The test
//! pattern stands in for the screen, except in the one test of the real screen, which injects no
//! input.
#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rmstsc_chaos::ChaosProxy;
use rmstsc_resilience::{Backoff, Limits, ReconnectController, StopReason};
use rmstsc_server::{
    AddressPolicy, Authentication, Button, CaptureError, Credentials, DisplaySource, DisplayState, FrameInfo, Held as HeldInput, InjectedInput,
    InjectedScreen, Input, InputSink, OutputInfo, Rect, Refusal, ScreenAccess, ScreenMap, ScreenSource, Server, ServerConfig,
    ServerStats, SourceEvent, ThrottlePolicy, pattern,
};
use rmstsc_session::{
    IronRdpEngine, InputHandle, Secret, SessionEvent, SessionInput, SharedFramebuffer, SharedUdp, Supervisor, Target, UdpState, input_channel,
};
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
    /// Why the screen could not be captured when the server started, if so.
    screen_unavailable: Option<CaptureError>,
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
                let _ = ready_tx.send(Ok((
                    server.local_addrs()[0],
                    server.certificate_sha256(),
                    server.stats(),
                    server.screen_unavailable().cloned(),
                )));
                tokio::select! {
                    r = server.run() => r.unwrap(),
                    _ = shutdown_rx => {}
                }
            });
        })
        .unwrap();
    match ready_rx.await.unwrap() {
        Ok((addr, sha256, stats, screen_unavailable)) => {
            Ok(TestServer { addr, sha256, stats, screen_unavailable, dir, shutdown: Some(shutdown) })
        }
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
    /// The UDP side channel as the client reports it.
    udp: SharedUdp,
    rx: mpsc::Receiver<SessionEvent>,
    close: CancellationToken,
    task: tokio::task::JoinHandle<StopReason>,
}

fn start_client(target: &Target, limits: Limits) -> Client {
    let engine = IronRdpEngine::new(target).unwrap();
    let framebuffer = engine.framebuffer();
    let udp = engine.udp();
    let (tx, rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), limits));
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    Client { framebuffer, udp, rx, close, task }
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
                Some(capture) if capture.is_unavailable_here() => {
                    eprintln!("SKIPPED: the screen cannot be captured here: {capture}");
                    return;
                }
                _ => panic!("the server did not start: {error:#}"),
            },
        };
        // The lock screen showing (or the display asleep) while the tests run: the server starts,
        // but there is no picture to check.
        if let Some(capture) = &server.screen_unavailable {
            eprintln!("SKIPPED: the screen cannot be captured at the moment: {capture}");
            return;
        }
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

/// The colour the fake screen shows, as BGRX bytes and as the client's `0x00RRGGBB` pixel.
const FAKE_BGRX: [u8; 4] = [0x30, 0x60, 0x90, 0xFF];
const FAKE_PIXEL: u32 = 0x0090_6030;

/// A screen that cannot be captured (its display asleep) until the test says otherwise, and that
/// records what the server does to its display.
#[derive(Default)]
struct FakeScreen {
    available: AtomicBool,
    refused_opens: AtomicU64,
    wakes: AtomicU64,
    /// Requests to keep the display on that are alive.
    held: Arc<AtomicI64>,
}

fn fake_output() -> OutputInfo {
    OutputInfo {
        name: "FAKE".to_owned(),
        width: u32::from(WIDTH),
        height: u32::from(HEIGHT),
        left: 0,
        top: 0,
        desktop: (0, 0, u32::from(WIDTH), u32::from(HEIGHT)),
    }
}

/// Alive while the server keeps the fake display on.
struct Held(Arc<AtomicI64>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ScreenAccess for FakeScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(fake_output())
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        if self.available.load(Ordering::SeqCst) {
            Ok(Box::new(FakeSource { delivered: false }))
        } else {
            self.refused_opens.fetch_add(1, Ordering::SeqCst);
            Err(CaptureError::Refused(Refusal { display_off: Some(true), secure_desktop: Some(false) }))
        }
    }

    fn display_state(&self) -> Option<DisplayState> {
        Some(if self.available.load(Ordering::SeqCst) { DisplayState::On } else { DisplayState::Off })
    }

    fn wake_display(&self) -> std::io::Result<()> {
        self.wakes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn keep_display_on(&self) -> std::io::Result<Box<dyn std::any::Any>> {
        self.held.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Held(self.held.clone())))
    }
}

/// One picture of a single colour, then nothing changes.
struct FakeSource {
    delivered: bool,
}

impl ScreenSource for FakeSource {
    fn output(&self) -> OutputInfo {
        fake_output()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        if self.delivered {
            std::thread::sleep(timeout);
            return Ok(SourceEvent::NoChange);
        }
        self.delivered = true;
        let whole = Rect::new(0, 0, u32::from(WIDTH), u32::from(HEIGHT));
        Ok(SourceEvent::Frame(FrameInfo { desktop_updated: true, dirty: vec![whole], ..FrameInfo::default() }))
    }

    fn has_image(&self) -> bool {
        self.delivered
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        Ok(rects
            .iter()
            .map(|r| {
                let r = r.clip(u32::from(WIDTH), u32::from(HEIGHT));
                FAKE_BGRX.repeat(usize::try_from(r.width * r.height).unwrap())
            })
            .collect())
    }
}

/// Polls `condition` every 50 ms until it holds, for up to 20 s.
async fn eventually(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "not within 20 s: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_screen_that_is_unavailable_at_start_is_shared_once_it_comes_back() {
    limit(async {
        let fake = Arc::new(FakeScreen::default());
        let injected = InjectedScreen(fake.clone());
        // The server starts although its screen cannot be captured, and says why.
        let server = spawn_server(move |c| {
            c.display = DisplaySource::Injected(injected);
            c.inject_input = false;
        })
        .await;
        assert!(
            matches!(server.screen_unavailable, Some(CaptureError::Refused(_))),
            "the server reports the screen as unavailable: {:?}",
            server.screen_unavailable
        );
        let refused_at_start = fake.refused_opens.load(Ordering::SeqCst);
        assert_eq!(fake.held.load(Ordering::SeqCst), 0, "nothing keeps the display on without a client");
        assert_eq!(fake.wakes.load(Ordering::SeqCst), 0, "the display is not woken without a client");

        // A client connects, and its session stays up while capture keeps being tried.
        let mut c = start_client(&target(server.addr, "user", "pass", server.sha256), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        eventually("the session wakes the display", || fake.wakes.load(Ordering::SeqCst) >= 1).await;
        eventually("capture is tried again during the session", || {
            fake.refused_opens.load(Ordering::SeqCst) >= refused_at_start + 2
        })
        .await;
        assert_eq!(fake.held.load(Ordering::SeqCst), 1, "the display is kept on while the client is connected");
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 1);

        // The display comes on: the picture arrives without the client doing anything.
        fake.available.store(true, Ordering::SeqCst);
        let started = Instant::now();
        loop {
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
            let whole = c.framebuffer.take_dirty(|s| {
                assert_eq!((s.width, s.height), (WIDTH, HEIGHT));
                // Lossy coding may change a few pixels.
                let matching = s.pixels.iter().filter(|p| distance(**p, FAKE_PIXEL) <= 8).count();
                matching * 100 >= s.pixels.len() * 99
            });
            if whole == Some(true) {
                println!("the picture arrived {:?} after the screen came back", started.elapsed());
                break;
            }
        }
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 1, "the same session, not a new one");

        // The client leaves: the display may sleep again.
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
        eventually("the display is let go after the client left", || fake.held.load(Ordering::SeqCst) == 0).await;
    })
    .await;
}

/// How far the client's picture is from the pattern screen with its bar where the client shows
/// it: the mean largest-channel difference over the whole picture and over the still block of
/// stripes. `None` while the client's picture has no bar on its middle row. For the H.264 tests,
/// which run where our client decodes H.264 (Windows; see below).
#[cfg(windows)]
fn pattern_error(framebuffer: &SharedFramebuffer) -> Option<(u16, f64, f64)> {
    framebuffer.take_dirty(|s| {
        assert_eq!((s.width, s.height), (WIDTH, HEIGHT), "the client's desktop has the server's size");
        let row = &s.pixels[usize::from(HEIGHT / 2) * usize::from(WIDTH)..][..usize::from(WIDTH)];
        let bar = u16::try_from((0..row.len()).find(|x| distance(row[*x], pattern::BAR) <= 24)?).ok()?;
        let (left, top, width, height) = pattern::DETAIL;
        let (mut all, mut block, mut block_count) = (0u64, 0u64, 0u64);
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let d = u64::from(distance(s.pixels[usize::from(y) * usize::from(WIDTH) + usize::from(x)], pattern::screen_pixel(bar, x, y)));
                all += d;
                if (left..left + width).contains(&x) && (top..top + height).contains(&y) {
                    block += d;
                    block_count += 1;
                }
            }
        }
        Some((bar, all as f64 / (f64::from(WIDTH) * f64::from(HEIGHT)), block as f64 / block_count as f64))
    })?
}

/// The pattern in place of the screen, with its switch for the bar's motion.
fn pattern_server_config(screen: &Arc<pattern::PatternScreen>) -> impl FnOnce(&mut ServerConfig) + Send + 'static {
    let injected = InjectedScreen(screen.clone());
    move |c: &mut ServerConfig| {
        c.display = DisplaySource::Injected(injected);
        c.inject_input = false;
    }
}

fn h264_target(addr: SocketAddr, server: &TestServer) -> Target {
    Target { h264: true, ..target(addr, "user", "pass", server.sha256) }
}

// Our client decodes H.264 with Windows' decoder (Media Foundation); elsewhere it has none, does not
// offer AVC420, and gets bitmaps (see the test below).
#[cfg(windows)]
#[tokio::test]
async fn our_client_decodes_the_h264_pattern_and_gets_it_sharp_once_it_stops_moving() {
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let server = spawn_server(pattern_server_config(&screen)).await;
        let mut c = start_client(&h264_target(server.addr, &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;

        // While the bar moves: the picture is the pattern, within H.264's tolerance.
        let mut moving = Vec::new();
        while moving.len() < 5 {
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
            if let Some(seen) = pattern_error(&c.framebuffer) {
                moving.push(seen);
            }
        }
        assert!(ServerStats::get(&server.stats.h264_frames) >= 5, "the pattern came as H.264");
        let bars: Vec<u16> = moving.iter().map(|m| m.0).collect();
        assert!(bars.iter().any(|b| *b != bars[0]), "the bar moved: {bars:?}");
        for (bar, mean, block) in &moving {
            println!("moving, bar at {bar}: mean error {mean:.2}, stripes {block:.2}");
            assert!(*mean <= 3.0, "the decoded picture is the pattern: mean error {mean:.2}");
        }

        // The bar stops: a sharp pass follows, and the picture is closer still.
        screen.motion().store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let sharp_before = ServerStats::get(&server.stats.h264_sharp_frames);
        eventually("a sharp pass after the motion stopped", || ServerStats::get(&server.stats.h264_sharp_frames) > sharp_before).await;
        let deadline = Instant::now() + Duration::from_secs(20);
        let (bar, mean, block) = loop {
            assert!(Instant::now() < deadline, "no sharp picture arrived");
            if timeout(Duration::from_millis(500), wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady))).await.is_err() {
                continue;
            }
            if let Some(seen) = pattern_error(&c.framebuffer)
                && seen.1 <= 1.0
            {
                break seen;
            }
        };
        println!("still, bar at {bar}: mean error {mean:.2}, stripes {block:.2}");
        // At motion quality the stripes come out at a mean error of 2 to 3 (measured 2026-12-12).
        assert!(block <= 1.5, "the 1-pixel stripes are sharp: mean error {block:.2}");
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// The GPU's encoder (task 4): the pattern, encoded by the GPU, decoded by our client's decoder,
/// is the pattern within a tolerance while it moves and closer once it stops; changing quality
/// costs no key frame where the encoder sharpens with ordinary frames. Skipped where this machine
/// has no hardware H.264 encoder.
#[cfg(windows)]
#[tokio::test]
async fn our_client_decodes_the_pattern_encoded_by_the_gpu() {
    if let Err(why) = rmstsc_server::h264::hardware_encoder_available(u32::from(WIDTH), u32::from(HEIGHT)) {
        eprintln!("SKIPPED: no hardware H.264 encoder here: {why}");
        return;
    }
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let configure = pattern_server_config(&screen);
        let server = spawn_server(move |c| {
            configure(c);
            c.encoder = rmstsc_server::h264::EncoderPreference::HardwareOnly;
        })
        .await;
        let mut c = start_client(&h264_target(server.addr, &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let stats = server.stats.clone();

        let mut moving = Vec::new();
        while moving.len() < 10 {
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
            if let Some(seen) = pattern_error(&c.framebuffer) {
                moving.push(seen);
            }
        }
        let frames = ServerStats::get(&stats.h264_frames);
        assert!(frames >= 10, "the pattern came as H.264: {frames} frames");
        assert_eq!(ServerStats::get(&stats.h264_hardware_frames), frames, "every frame from the GPU's encoder");
        let bars: Vec<u16> = moving.iter().map(|m| m.0).collect();
        assert!(bars.iter().any(|b| *b != bars[0]), "the bar moved: {bars:?}");
        for (bar, mean, block) in &moving {
            println!("GPU, moving, bar at {bar}: mean error {mean:.2}, stripes {block:.2}");
            // The same bound as OpenH264's moving picture; the GPU's colour conversion is up to
            // about one level off in colour (measured 2026-12-12: mean 2.0 on this pattern).
            assert!(*mean <= 3.0, "the decoded picture is the pattern: mean error {mean:.2}");
        }

        screen.motion().store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let sharp_before = ServerStats::get(&stats.h264_sharp_frames);
        eventually("a sharp pass after the motion stopped", || ServerStats::get(&stats.h264_sharp_frames) > sharp_before).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let deadline = Instant::now() + Duration::from_secs(20);
        let (bar, mean, block) = loop {
            assert!(Instant::now() < deadline, "no sharp picture arrived");
            if timeout(Duration::from_millis(500), wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady))).await.is_err() {
                continue;
            }
            if let Some(seen) = pattern_error(&c.framebuffer) {
                break seen;
            }
        };
        let (frames, keys) = (ServerStats::get(&stats.h264_frames), ServerStats::get(&stats.h264_key_frames));
        let micros = ServerStats::get(&stats.h264_encode_micros);
        println!(
            "GPU, still, bar at {bar}: mean error {mean:.2}, stripes {block:.2}; {frames} frames, {keys} key frames, {:.1} ms encode on average",
            micros as f64 / frames as f64 / 1000.0
        );
        assert!(mean <= 2.5 && block <= 1.5, "the still picture is the pattern: mean error {mean:.2}, stripes {block:.2}");
        assert_eq!(keys, 1, "only the first frame is a key frame: motion and the sharp pass are ordinary frames");
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[cfg(windows)]
#[tokio::test]
async fn a_full_acknowledgement_window_stops_submissions_until_acknowledgements_come_back() {
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let server = spawn_server(pattern_server_config(&screen)).await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let mut c = start_client(&h264_target(proxy.addr(), &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let stats = server.stats.clone();
        eventually("frames flow", || ServerStats::get(&stats.h264_frames) >= 5).await;

        // The client's acknowledgements stop reaching the server; the bar keeps moving.
        proxy.set_hold_upstream(true);
        tokio::time::sleep(Duration::from_millis(700)).await;
        let held = ServerStats::get(&stats.h264_frames);
        let acknowledged = ServerStats::get(&stats.h264_frames_acknowledged);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(ServerStats::get(&stats.h264_frames), held, "nothing is encoded while the window is full");
        assert!(held - acknowledged <= 3, "at most the window's 3 frames unacknowledged: {held} sent, {acknowledged} acknowledged");
        assert!(ServerStats::get(&stats.h264_window_full) >= 1);

        // The acknowledgements arrive: frames flow again.
        proxy.set_hold_upstream(false);
        eventually("frames flow again", || ServerStats::get(&stats.h264_frames) > held + 3).await;
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// A still desktop (the pattern's, its bar parked) with a text cursor that blinks every
/// [`BLINK`]: the case measured on a real host, where every blink cost two key frames. For the
/// H.264 test below, Windows only like it.
#[cfg(windows)]
struct BlinkScreen {
    blinks: Arc<AtomicU64>,
}

#[cfg(windows)]
const BLINK: Duration = Duration::from_millis(400);
#[cfg(windows)]
const BLINK_CURSOR: Rect = Rect { x: 400, y: 300, width: 2, height: 20 };
#[cfg(windows)]
const PARKED_BAR: u16 = 700;

#[cfg(windows)]
impl ScreenAccess for BlinkScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(fake_output())
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(BlinkSource { blinks: self.blinks.clone(), next_at: None, on: false }))
    }

    fn display_state(&self) -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    fn wake_display(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn keep_display_on(&self) -> std::io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
}

#[cfg(windows)]
struct BlinkSource {
    blinks: Arc<AtomicU64>,
    /// When the cursor next changes; `None` before the first picture.
    next_at: Option<Instant>,
    on: bool,
}

#[cfg(windows)]
impl ScreenSource for BlinkSource {
    fn output(&self) -> OutputInfo {
        fake_output()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        let Some(next_at) = self.next_at else {
            self.next_at = Some(Instant::now() + BLINK);
            let whole = Rect::new(0, 0, u32::from(WIDTH), u32::from(HEIGHT));
            return Ok(SourceEvent::Frame(FrameInfo { desktop_updated: true, dirty: vec![whole], ..FrameInfo::default() }));
        };
        let now = Instant::now();
        if now < next_at {
            std::thread::sleep((next_at - now).min(timeout));
            if Instant::now() < next_at {
                return Ok(SourceEvent::NoChange);
            }
        }
        self.on = !self.on;
        self.next_at = Some(next_at + BLINK);
        self.blinks.fetch_add(1, Ordering::SeqCst);
        Ok(SourceEvent::Frame(FrameInfo { desktop_updated: true, dirty: vec![BLINK_CURSOR], ..FrameInfo::default() }))
    }

    fn has_image(&self) -> bool {
        self.next_at.is_some()
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        let cursor = |x: u32, y: u32| {
            self.on && (BLINK_CURSOR.x..BLINK_CURSOR.right()).contains(&x) && (BLINK_CURSOR.y..BLINK_CURSOR.bottom()).contains(&y)
        };
        Ok(rects
            .iter()
            .map(|r| r.clip(u32::from(WIDTH), u32::from(HEIGHT)))
            .map(|r| {
                (r.y..r.bottom())
                    .flat_map(|y| (r.x..r.right()).map(move |x| (x, y)))
                    .flat_map(|(x, y)| {
                        let pixel = if cursor(x, y) {
                            0
                        } else {
                            pattern::screen_pixel(PARKED_BAR, u16::try_from(x).unwrap(), u16::try_from(y).unwrap())
                        };
                        let [_, r, g, b] = pixel.to_be_bytes();
                        [b, g, r, 0xFF]
                    })
                    .collect()
            })
            .collect())
    }
}

#[cfg(windows)]
#[tokio::test]
async fn a_blinking_cursor_on_a_still_desktop_costs_small_sharp_frames_and_no_key_frames() {
    limit(async {
        let blinks = Arc::new(AtomicU64::new(0));
        let injected = InjectedScreen(Arc::new(BlinkScreen { blinks: blinks.clone() }));
        let server = spawn_server(move |c| {
            c.display = DisplaySource::Injected(injected);
            c.inject_input = false;
        })
        .await;
        let mut c = start_client(&h264_target(server.addr, &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let stats = server.stats.clone();
        eventually("the first picture", || ServerStats::get(&stats.h264_frames) >= 1).await;
        let (first_keys, first_frames, first_bytes) =
            (ServerStats::get(&stats.h264_key_frames), ServerStats::get(&stats.h264_frames), ServerStats::get(&stats.h264_bytes));
        let blinks_before = blinks.load(Ordering::SeqCst);

        // About 4 s of blinking: 10 blinks.
        eventually("10 blinks", || blinks.load(Ordering::SeqCst) >= blinks_before + 10).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let keys = ServerStats::get(&stats.h264_key_frames) - first_keys;
        let frames = ServerStats::get(&stats.h264_frames) - first_frames;
        let sharp = ServerStats::get(&stats.h264_sharp_frames);
        let bytes = ServerStats::get(&stats.h264_bytes) - first_bytes;
        println!(
            "first picture: {first_frames} frames, {first_keys} key frames, {first_bytes} bytes; \
             then {frames} frames for {} blinks, {keys} key frames, {bytes} bytes; {sharp} sharp in all",
            blinks.load(Ordering::SeqCst) - blinks_before
        );
        assert_eq!(first_keys, 1, "the first picture is one key frame");
        assert_eq!(keys, 0, "a blink is no key frame");
        assert!((10..=12).contains(&frames), "one frame per blink: {frames}");
        assert_eq!(sharp, first_frames + frames, "every frame sharp: no motion step, no sharp pass after it");
        // Measured 2026-12-12: 675 bytes for 10 blinks. With a key frame per change of step it was
        // 34 KB for 10 blinks (18 key frames), at this size and with this flat picture.
        assert!(bytes <= frames * 512, "a blink costs a small frame: {bytes} bytes in {frames} frames");
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// A client that does not ask for H.264 (`--no-h264`) gets bitmaps from a server that offers it,
/// even where the client has an H.264 decoder.
#[tokio::test]
async fn a_client_that_does_not_ask_for_h264_gets_bitmaps() {
    limit(async {
        // H.264 on (the default): the pattern goes through the capture thread, as the screen does.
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
        assert_eq!(ServerStats::get(&server.stats.h264_frames), 0, "no H.264 for a client that did not ask for it");
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[tokio::test]
async fn with_h264_off_the_server_sends_the_pattern_as_bitmaps() {
    limit(async {
        let server = spawn_server(|c| c.h264 = false).await;
        let mut c = start_client(&h264_target(server.addr, &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let mut positions = Vec::new();
        while positions.len() < 2 || positions.iter().all(|p| *p == positions[0]) {
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
            if let Some(x) = bar_position(&c.framebuffer) {
                positions.push(x);
            }
            assert!(positions.len() < 200, "the bar never moved: {positions:?}");
        }
        assert_eq!(ServerStats::get(&server.stats.h264_frames), 0, "no H.264 without the pipeline");
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// Records what the server would put into this machine's input, and what that would hold down. No
/// real input is sent anywhere (CLAUDE.md).
#[derive(Default)]
struct FakeInput {
    sent: Vec<Input>,
    held: HeldInput,
}

impl InputSink for FakeInput {
    fn send(&mut self, input: Input) -> std::io::Result<()> {
        self.held.note(&input);
        self.sent.push(input);
        Ok(())
    }

    fn holds_any(&self) -> bool {
        !self.held.is_empty()
    }

    fn release_all(&mut self) -> std::io::Result<()> {
        let releases = self.held.take_releases();
        self.sent.extend(releases);
        Ok(())
    }

    fn set_screen_map(&mut self, _map: ScreenMap) {}
}

/// Our client with an input channel, as the window drives it. Its events are drained once it is
/// connected, so the supervisor never waits on them.
async fn connect_with_input(target: &Target) -> (InputHandle, CancellationToken, tokio::task::JoinHandle<StopReason>) {
    let engine = IronRdpEngine::new(target).unwrap();
    let (input, source) = input_channel(64);
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
    let (tx, mut rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    wait_for(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    (input, close, task)
}

/// Whether `wanted` appears in `sent` in this order (other events may come between).
fn in_order(sent: &[Input], wanted: &[Input]) -> bool {
    let mut rest = sent.iter();
    wanted.iter().all(|w| rest.any(|s| s == w))
}

#[tokio::test]
async fn the_clients_input_reaches_the_machines_input_and_what_it_holds_is_let_go() {
    use ironrdp_input::{Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations};
    limit(async {
        let fake = Arc::new(std::sync::Mutex::new(FakeInput::default()));
        let sink: Arc<std::sync::Mutex<dyn InputSink>> = fake.clone();
        let server = spawn_server(move |c| c.injected_input = Some(InjectedInput(sink))).await;
        let sent = || fake.lock().unwrap().sent.clone();
        let holds = || fake.lock().unwrap().holds_any();

        // The first client presses a key, types a character, moves, holds a button, turns the wheel.
        let (input, close_first, first) = connect_with_input(&target(server.addr, "user", "pass", server.sha256)).await;
        let mut db = Database::new();
        for op in [
            Operation::KeyPressed(Scancode::from_u8(false, 0x1E)),
            Operation::UnicodeKeyPressed('\u{e9}'),
            Operation::MouseMove(MousePosition { x: 10, y: 20 }),
            Operation::MouseButtonPressed(MouseButton::Left),
            Operation::WheelRotations(WheelRotations { is_vertical: true, rotation_units: 120 }),
        ] {
            assert!(input.send(SessionInput::FastPath(db.apply([op]))));
        }
        let expected = [
            Input::Key { scancode: 0x1E, extended: false, down: true },
            Input::Unicode { unit: 0xE9, down: true },
            Input::MoveTo { x: 10, y: 20 },
            Input::Button { button: Button::Left, down: true, at: Some((10, 20)) },
            Input::Wheel { delta: 120, horizontal: false },
        ];
        eventually("the client's input arrives as the platform's input", || in_order(&sent(), &expected)).await;
        assert!(holds(), "the key, the character and the button are held");

        // A second client takes the session over: what the first one held is let go.
        let before = sent().len();
        let (input, close_second, second) = connect_with_input(&target(server.addr, "user", "pass", server.sha256)).await;
        close_first.cancel();
        let releases = [
            Input::Button { button: Button::Left, down: false, at: None },
            Input::Unicode { unit: 0xE9, down: false },
            Input::Key { scancode: 0x1E, extended: false, down: false },
        ];
        eventually("the first client's keys and button are let go", || !holds() && in_order(&sent()[before..], &releases)).await;
        drop(first.await);

        // The second client holds a key and leaves: it is let go when its session ends.
        let mut db = Database::new();
        assert!(input.send(SessionInput::FastPath(db.apply([Operation::KeyPressed(Scancode::from_u8(true, 0x1D))]))));
        eventually("the second client's key arrives", holds).await;
        let before = sent().len();
        close_second.cancel();
        assert_eq!(second.await.unwrap(), StopReason::UserClosed);
        let release = [Input::Key { scancode: 0x1D, extended: true, down: false }];
        eventually("the key is let go when the session ends", || !holds() && in_order(&sent()[before..], &release)).await;
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 2);
    })
    .await;
}

// ---- Clipboard and sound (plan 5 task 5) ---------------------------------------------------------
//
// Both ends use fakes: the server a fake clipboard and a fake sound source, our client a recording
// clipboard backend and a recording sound handler. The laptop's own clipboard is never read or
// written, and nothing is played.

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
use ironrdp_rdpsnd::client::RdpsndClientHandler;
use ironrdp_rdpsnd::pdu::{AudioFormat, AudioFormatFlags, PitchPdu, VolumePdu, WaveFormat};
use rmstsc_server::{
    ClipboardAccess, ClipboardShare, InjectedClipboard, InjectedSound, LoopbackEvent, LoopbackFormat, SampleType, SoundAccess, SoundError,
    SoundPacket, SoundSource,
};
use rmstsc_session::{ClipboardFactory, SoundHandlerFactory};

/// What a clipboard backend was told, by which end (`0..` the server's shares in order, `CLIENT`).
#[derive(Debug, Clone, PartialEq)]
enum Clip {
    Ready,
    RequestFormatList,
    RemoteCopy(Vec<u32>),
    DataRequest(u32),
    DataResponse(Option<Vec<u8>>),
}

const CLIENT: usize = usize::MAX;

#[derive(Debug)]
struct RecordingClipboard {
    end: usize,
    events: mpsc::UnboundedSender<(usize, Clip)>,
}

ironrdp_svc::impl_as_any!(RecordingClipboard);

impl RecordingClipboard {
    fn note(&self, clip: Clip) {
        drop(self.events.send((self.end, clip)));
    }
}

impl CliprdrBackend for RecordingClipboard {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::empty()
    }
    fn on_ready(&mut self) {
        self.note(Clip::Ready);
    }
    fn on_request_format_list(&mut self) {
        self.note(Clip::RequestFormatList);
    }
    fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {}
    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.note(Clip::RemoteCopy(available_formats.iter().map(|f| f.id().0).collect()));
    }
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.note(Clip::DataRequest(request.format.0));
    }
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.note(Clip::DataResponse((!response.is_error()).then(|| response.data().to_vec())));
    }
    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _data_id: LockDataId) {}
    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

/// Our client's clipboard: records what it is told.
struct ClientClipboard(mpsc::UnboundedSender<(usize, Clip)>);

impl CliprdrBackendFactory for ClientClipboard {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(RecordingClipboard { end: CLIENT, events: self.0.clone() })
    }
}

/// The server's clipboard: each share records what it is told and keeps the way to the client, so
/// the test can copy and answer as the machine's clipboard would.
#[derive(Default)]
struct FakeClipboardState {
    to_client: Vec<Box<dyn ClipboardMessageProxy>>,
    stopped: usize,
}

struct FakeClipboard {
    state: Arc<std::sync::Mutex<FakeClipboardState>>,
    events: mpsc::UnboundedSender<(usize, Clip)>,
}

impl FakeClipboard {
    fn started(state: &std::sync::Mutex<FakeClipboardState>) -> usize {
        state.lock().unwrap().to_client.len()
    }
    fn stopped(state: &std::sync::Mutex<FakeClipboardState>) -> usize {
        state.lock().unwrap().stopped
    }
    /// What the share `index` hands to the client (as the machine's clipboard would).
    fn send(state: &std::sync::Mutex<FakeClipboardState>, index: usize, message: ClipboardMessage) {
        state.lock().unwrap().to_client[index].send_clipboard_message(message);
    }
}

struct FakeShare {
    index: usize,
    state: Arc<std::sync::Mutex<FakeClipboardState>>,
    events: mpsc::UnboundedSender<(usize, Clip)>,
}

impl ClipboardShare for FakeShare {
    fn backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(RecordingClipboard { end: self.index, events: self.events.clone() })
    }
}

impl Drop for FakeShare {
    fn drop(&mut self) {
        self.state.lock().unwrap().stopped += 1;
    }
}

impl ClipboardAccess for FakeClipboard {
    fn share(&self, to_client: Box<dyn ClipboardMessageProxy>) -> anyhow::Result<Box<dyn ClipboardShare>> {
        let mut state = self.state.lock().unwrap();
        state.to_client.push(to_client);
        Ok(Box::new(FakeShare { index: state.to_client.len() - 1, state: self.state.clone(), events: self.events.clone() }))
    }
}

/// Waits for `wanted` from `end`, skipping everything else.
async fn clip(rx: &mut mpsc::UnboundedReceiver<(usize, Clip)>, end: usize, wanted: Clip) {
    while let Some((from, got)) = rx.recv().await {
        if from == end && got == wanted {
            return;
        }
    }
    panic!("the clipboard events ended before {wanted:?} from {end}");
}

/// Our client with an input channel and, optionally, a recording sound handler.
async fn connect_client(target: &Target, sound: Option<SoundHandlerFactory>) -> (InputHandle, CancellationToken, tokio::task::JoinHandle<StopReason>) {
    let engine = match sound {
        Some(handler) => IronRdpEngine::new_with_sound_handler(target, handler).unwrap(),
        None => IronRdpEngine::new(target).unwrap(),
    };
    let (input, source) = input_channel(64);
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
    let (tx, mut rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    wait_for(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    (input, close, task)
}

fn clipboard_target(server: &TestServer, events: &mpsc::UnboundedSender<(usize, Clip)>) -> Target {
    let mut t = target(server.addr, "user", "pass", server.sha256);
    t.clipboard = Some(ClipboardFactory::new(Box::new(ClientClipboard(events.clone()))));
    t
}

/// Brings the client's clipboard channel up: it offers its (empty) clipboard when asked, which
/// the server's clipboard takes as its start.
async fn clipboard_ready(rx: &mut mpsc::UnboundedReceiver<(usize, Clip)>, input: &InputHandle, share: usize) {
    clip(rx, CLIENT, Clip::RequestFormatList).await;
    assert!(input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiateCopy(Vec::new()))));
    clip(rx, share, Clip::Ready).await;
}

const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
const IMAGE: ClipboardFormatId = ClipboardFormatId::CF_DIB;

fn utf16z(text: &str) -> Vec<u8> {
    text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// A tiny 2 x 2 bottom-up 32-bit DIB (BITMAPINFOHEADER and pixels), as an image copy carries.
fn dib(seed: u8) -> Vec<u8> {
    let mut data = Vec::new();
    for v in [40u32, 2, 2] {
        data.extend_from_slice(&v.to_le_bytes());
    }
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&32u16.to_le_bytes());
    data.extend_from_slice(&[0; 24]);
    data.extend((0..16).map(|i| seed.wrapping_add(i)));
    data
}

#[tokio::test]
async fn text_and_images_are_copied_both_ways_while_a_client_is_connected() {
    limit(async {
        let (events, mut rx) = mpsc::unbounded_channel();
        let state = Arc::new(std::sync::Mutex::new(FakeClipboardState::default()));
        let access = FakeClipboard { state: state.clone(), events: events.clone() };
        let server = spawn_server(move |c| c.injected_clipboard = Some(InjectedClipboard(Arc::new(access)))).await;
        assert_eq!(FakeClipboard::started(&state), 0, "nothing is shared before a client connects");

        // A client without the clipboard: the share starts with its session (it authenticated),
        // but nothing is asked of it, and it stops when the session ends.
        let (_input, close, task) = connect_client(&target(server.addr, "user", "pass", server.sha256), None).await;
        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
        eventually("the share stops with the session", || FakeClipboard::stopped(&state) == FakeClipboard::started(&state)).await;
        let first = FakeClipboard::started(&state);

        let (input, close, task) = connect_client(&clipboard_target(&server, &events), None).await;
        clipboard_ready(&mut rx, &input, first).await;

        // From the client to the server: text, then an image.
        let text = utf16z("Grüße from the client");
        let image = dib(7);
        assert!(input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT), ClipboardFormat::new(IMAGE)]))));
        clip(&mut rx, first, Clip::RemoteCopy(vec![TEXT.0, IMAGE.0])).await;
        for (format, data) in [(TEXT, &text), (IMAGE, &image)] {
            FakeClipboard::send(&state, first, ClipboardMessage::SendInitiatePaste(format));
            clip(&mut rx, CLIENT, Clip::DataRequest(format.0)).await;
            assert!(input.send(SessionInput::Clipboard(ClipboardMessage::SendFormatData(FormatDataResponse::new_data(data.clone())))));
            clip(&mut rx, first, Clip::DataResponse(Some(data.clone()))).await;
        }

        // From the server to the client.
        let text = utf16z("and back from the server");
        let image = dib(99);
        FakeClipboard::send(&state, first, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(IMAGE), ClipboardFormat::new(TEXT)]));
        clip(&mut rx, CLIENT, Clip::RemoteCopy(vec![IMAGE.0, TEXT.0])).await;
        for (format, data) in [(IMAGE, &image), (TEXT, &text)] {
            assert!(input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiatePaste(format))));
            clip(&mut rx, first, Clip::DataRequest(format.0)).await;
            FakeClipboard::send(&state, first, ClipboardMessage::SendFormatData(FormatDataResponse::new_data(data.clone())));
            clip(&mut rx, CLIENT, Clip::DataResponse(Some(data.clone()))).await;
        }
        assert!(ServerStats::get(&server.stats.clipboard_messages_to_client) >= 5);

        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
        eventually("the share stops when the session ends", || FakeClipboard::stopped(&state) == first + 1).await;
        assert_eq!(FakeClipboard::started(&state), first + 1);
    })
    .await;
}

/// Our client's clipboard as the real one behaves: asked for its format list (Monitor Ready), it
/// answers on its own, at once, through the session's input, as the Windows backend does through
/// the window's `ClipboardToSession`; the test does not wait for `Connected` first.
struct AnsweringClientClipboard {
    events: mpsc::UnboundedSender<(usize, Clip)>,
    input: Arc<std::sync::Mutex<Option<InputHandle>>>,
}

impl CliprdrBackendFactory for AnsweringClientClipboard {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(AnsweringBackend { inner: RecordingClipboard { end: CLIENT, events: self.events.clone() }, input: self.input.clone() })
    }
}

#[derive(Debug)]
struct AnsweringBackend {
    inner: RecordingClipboard,
    input: Arc<std::sync::Mutex<Option<InputHandle>>>,
}

ironrdp_svc::impl_as_any!(AnsweringBackend);

impl CliprdrBackend for AnsweringBackend {
    fn temporary_directory(&self) -> &str {
        self.inner.temporary_directory()
    }
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        self.inner.client_capabilities()
    }
    fn on_ready(&mut self) {
        self.inner.on_ready();
    }
    fn on_request_format_list(&mut self) {
        self.inner.on_request_format_list();
        if let Some(input) = self.input.lock().unwrap().as_ref() {
            input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiateCopy(Vec::new())));
        }
    }
    fn on_process_negotiated_capabilities(&mut self, capabilities: ClipboardGeneralCapabilityFlags) {
        self.inner.on_process_negotiated_capabilities(capabilities);
    }
    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.inner.on_remote_copy(available_formats);
    }
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.inner.on_format_data_request(request);
    }
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.inner.on_format_data_response(response);
    }
    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _data_id: LockDataId) {}
    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

/// The server's clipboard channel answers Monitor Ready's format list straight away, faster than
/// Windows' own host (whose clipboard process starts after the logon). The client's answer, sent
/// by its clipboard the moment it is asked, must reach the server, or the client's channel never
/// becomes ready and every paste on either side waits for nothing (seen on `nuck10`, 2026-12-12).
#[tokio::test]
async fn the_clipboard_channel_comes_up_when_the_clients_answer_beats_connected() {
    limit(async {
        for round in 0..3 {
            let (events, mut rx) = mpsc::unbounded_channel();
            let state = Arc::new(std::sync::Mutex::new(FakeClipboardState::default()));
            let access = FakeClipboard { state: state.clone(), events: events.clone() };
            let server = spawn_server(move |c| c.injected_clipboard = Some(InjectedClipboard(Arc::new(access)))).await;

            let slot = Arc::new(std::sync::Mutex::new(None));
            let mut t = target(server.addr, "user", "pass", server.sha256);
            t.clipboard = Some(ClipboardFactory::new(Box::new(AnsweringClientClipboard { events: events.clone(), input: slot.clone() })));
            let engine = IronRdpEngine::new(&t).unwrap();
            let (input, source) = input_channel(64);
            // As the window does: the clipboard's way into the session is set when it starts.
            *slot.lock().unwrap() = Some(input.clone());
            let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
            let (tx, mut session) = mpsc::channel(256);
            let close = CancellationToken::new();
            let task = tokio::spawn(supervisor.run(tx, close.clone()));
            // The supervisor starts the engine run, then its thread is busy (this test's runtime
            // is the supervisor's) while the connection comes up on the engine's own thread: the
            // engine's `Connected` and the clipboard's answer to Monitor Ready both wait for it.
            tokio::task::yield_now().await;
            std::thread::sleep(Duration::from_secs(3));
            wait_for(&mut session, |e| matches!(e, SessionEvent::Connected)).await;
            tokio::spawn(async move { while session.recv().await.is_some() {} });

            let up = timeout(Duration::from_secs(5), async {
                clip(&mut rx, 0, Clip::Ready).await;
                clip(&mut rx, CLIENT, Clip::Ready).await;
            })
            .await;
            assert!(up.is_ok(), "round {round}: the server never got the client's format list, so neither side is ready");
            // The client's side is ready too: a paste reaches the server.
            assert!(input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiatePaste(TEXT))));
            let pasted = timeout(Duration::from_secs(5), clip(&mut rx, 0, Clip::DataRequest(TEXT.0))).await;
            assert!(pasted.is_ok(), "round {round}: the client's channel is not ready, so its paste never left");

            close.cancel();
            assert_eq!(task.await.unwrap(), StopReason::UserClosed);
        }
    })
    .await;
}

/// This machine's clipboard as text, through PowerShell (UTF-8 both ways); `None` if it holds none.
fn machine_clipboard_text() -> Option<String> {
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", "[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-Clipboard -Raw"])
        .output()
        .unwrap();
    assert!(out.status.success(), "Get-Clipboard failed: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    // PowerShell ends its output with a line break of its own.
    let text = text.strip_suffix("\r\n").unwrap_or(&text);
    (!text.is_empty()).then(|| text.to_owned())
}

/// Puts `text` on this machine's clipboard, through PowerShell.
fn set_machine_clipboard_text(text: &str) {
    use std::io::Write as _;
    let mut child = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::InputEncoding = [Text.Encoding]::UTF8; Set-Clipboard -Value ([Console]::In.ReadToEnd())",
        ])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success(), "Set-Clipboard failed");
}

/// Runs a PowerShell command in a single-threaded apartment (as `System.Windows.Forms` needs) and
/// returns what it printed.
fn powershell_sta(command: &str) -> String {
    let out = std::process::Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-STA", "-Command", command]).output().unwrap();
    assert!(out.status.success(), "PowerShell failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Waits for `blocking` (which reads this machine's clipboard, so the server's clipboard asks the
/// client for the data) while answering every data request the client gets with `answer`.
async fn answering_until<T: Send + 'static>(
    rx: &mut mpsc::UnboundedReceiver<(usize, Clip)>,
    input: &InputHandle,
    blocking: impl FnOnce() -> T + Send + 'static,
    answer: impl Fn(u32) -> Option<Vec<u8>>,
) -> (T, Vec<u32>) {
    let mut task = tokio::task::spawn_blocking(blocking);
    let mut asked = Vec::new();
    loop {
        tokio::select! {
            done = &mut task => return (done.unwrap(), asked),
            Some((from, got)) = rx.recv() => {
                if let (CLIENT, Clip::DataRequest(format)) = (from, got) {
                    asked.push(format);
                    let response = match answer(format) {
                        Some(data) => FormatDataResponse::new_data(data),
                        None => FormatDataResponse::new_error(),
                    };
                    assert!(input.send(SessionInput::Clipboard(ClipboardMessage::SendFormatData(response))));
                }
            }
        }
    }
}

/// UTF-16LE bytes as text, up to the first NUL.
fn from_utf16z(data: &[u8]) -> String {
    let units: Vec<u16> = data.as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair)).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}

/// The real server-side clipboard end to end: this machine's clipboard (`MachineClipboard`:
/// IronRDP's `WinClipboard` in the server role, on its own thread) shared with our client's
/// clipboard channel, whose local end is the recording backend that answers Monitor Ready by
/// itself, as the Windows one does. Text both ways, an image both ways.
///
/// Ignored: there is only one clipboard per Windows session (a window station of its own would
/// give one, but creating one is refused in some environments), so it uses the user's. The text
/// found there is put back at the end; anything else on it (an image, files) is lost.
/// `cargo test -p rmstsc-server --test e2e_server -- --ignored this_machines_clipboard`
#[tokio::test]
#[ignore = "uses this machine's clipboard (its text is restored, other content is not)"]
async fn this_machines_clipboard_is_shared_both_ways() {
    if !rmstsc_platform::server_clipboard_supported() {
        return;
    }
    let saved = machine_clipboard_text();
    let outcome = tokio::spawn(limit(machine_clipboard_both_ways())).await;
    match &saved {
        Some(text) => set_machine_clipboard_text(text),
        None => drop(powershell_sta("Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.Clipboard]::Clear()")),
    }
    if let Err(error) = outcome {
        std::panic::resume_unwind(error.into_panic());
    }
}

async fn machine_clipboard_both_ways() {
    let (events, mut rx) = mpsc::unbounded_channel();
    let server = spawn_server(|c| c.injected_clipboard = Some(InjectedClipboard(Arc::new(rmstsc_server::MachineClipboard)))).await;
    let slot = Arc::new(std::sync::Mutex::new(None));
    let mut t = target(server.addr, "user", "pass", server.sha256);
    t.clipboard = Some(ClipboardFactory::new(Box::new(AnsweringClientClipboard { events: events.clone(), input: slot.clone() })));
    let engine = IronRdpEngine::new(&t).unwrap();
    let (input, source) = input_channel(64);
    *slot.lock().unwrap() = Some(input.clone());
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
    let (tx, mut session) = mpsc::channel(256);
    let close = CancellationToken::new();
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    // As on `nuck10`: the client's answer to Monitor Ready is ready before the supervisor hears
    // `Connected` (see `the_clipboard_channel_comes_up_when_the_clients_answer_beats_connected`).
    tokio::task::yield_now().await;
    std::thread::sleep(Duration::from_secs(3));
    wait_for(&mut session, |e| matches!(e, SessionEvent::Connected)).await;
    tokio::spawn(async move { while session.recv().await.is_some() {} });
    let wait = Duration::from_secs(15);
    timeout(wait, clip(&mut rx, CLIENT, Clip::Ready)).await.expect("the clipboard channel came up");
    assert_eq!(ServerStats::get(&server.stats.clipboard_shares_started), 1);

    // This machine to the client: text.
    let text = format!("from this machine {} Grüße", std::process::id());
    let copied = text.clone();
    tokio::task::spawn_blocking(move || set_machine_clipboard_text(&copied)).await.unwrap();
    let formats = timeout(wait, async {
        loop {
            match rx.recv().await {
                Some((CLIENT, Clip::RemoteCopy(formats))) if formats.contains(&TEXT.0) => break formats,
                Some(_) => {}
                None => panic!("the clipboard events ended"),
            }
        }
    })
    .await
    .expect("the server announced this machine's text");
    assert!(formats.contains(&TEXT.0), "{formats:?}");
    assert!(input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiatePaste(TEXT))));
    let pasted = timeout(wait, async {
        loop {
            match rx.recv().await {
                Some((CLIENT, Clip::DataResponse(data))) => break data,
                Some(_) => {}
                None => panic!("the clipboard events ended"),
            }
        }
    })
    .await
    .expect("the client got the text");
    assert_eq!(from_utf16z(&pasted.expect("data, not an error")), text);

    // This machine to the client: an image.
    tokio::task::spawn_blocking(|| {
        powershell_sta(
            "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; $b = New-Object System.Drawing.Bitmap 7, 5; \
             $g = [System.Drawing.Graphics]::FromImage($b); $g.Clear([System.Drawing.Color]::FromArgb(255, 200, 40, 90)); $g.Dispose(); \
             [Windows.Forms.Clipboard]::SetImage($b)",
        )
    })
    .await
    .unwrap();
    timeout(wait, async {
        loop {
            match rx.recv().await {
                Some((CLIENT, Clip::RemoteCopy(formats))) if formats.contains(&IMAGE.0) => break,
                Some(_) => {}
                None => panic!("the clipboard events ended"),
            }
        }
    })
    .await
    .expect("the server announced this machine's image");
    assert!(input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiatePaste(IMAGE))));
    let pasted = timeout(wait, async {
        loop {
            match rx.recv().await {
                Some((CLIENT, Clip::DataResponse(data))) => break data,
                Some(_) => {}
                None => panic!("the clipboard events ended"),
            }
        }
    })
    .await
    .expect("the client got the image")
    .expect("data, not an error");
    // A DIB: its header's size, then the width and height.
    let header = |i: usize| i32::from_le_bytes(pasted[i..i + 4].try_into().unwrap());
    assert!(header(0) >= 40, "a BITMAPINFOHEADER or larger: {}", header(0));
    assert_eq!((header(4), header(8).abs()), (7, 5));

    // The client to this machine: text, read back by a program here.
    let text = format!("from the client {} Grüße", std::process::id());
    assert!(input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]))));
    // The server takes the clipboard (its data is fetched when a program asks).
    tokio::time::sleep(Duration::from_millis(500)).await;
    let data = utf16z(&text);
    let (read, asked) = timeout(wait, answering_until(&mut rx, &input, machine_clipboard_text, |format| (format == TEXT.0).then(|| data.clone())))
        .await
        .expect("a program here read the client's text");
    assert_eq!(read.as_deref(), Some(text.as_str()), "asked for {asked:?}");

    // The client to this machine: an image.
    let image = dib(7);
    assert!(input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(IMAGE)]))));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (read, asked) = timeout(
        wait,
        answering_until(
            &mut rx,
            &input,
            || {
                powershell_sta(
                    "Add-Type -AssemblyName System.Windows.Forms; $i = [Windows.Forms.Clipboard]::GetImage(); \
                     if ($i) { '{0}x{1}' -f $i.Width, $i.Height } else { 'no image' }",
                )
            },
            |format| (format == IMAGE.0).then(|| image.clone()),
        ),
    )
    .await
    .expect("a program here read the client's image");
    assert_eq!(read, "2x2", "asked for {asked:?}");

    close.cancel();
    assert_eq!(task.await.unwrap(), StopReason::UserClosed);
    eventually("the share stops when the session ends", || ServerStats::get(&server.stats.clipboard_shares_stopped) == 1).await;
}

#[tokio::test]
async fn with_the_clipboard_off_nothing_is_shared() {
    limit(async {
        let (events, _rx) = mpsc::unbounded_channel();
        let state = Arc::new(std::sync::Mutex::new(FakeClipboardState::default()));
        let access = FakeClipboard { state: state.clone(), events: events.clone() };
        let server = spawn_server(move |c| {
            c.injected_clipboard = Some(InjectedClipboard(Arc::new(access)));
            c.clipboard = false;
        })
        .await;
        let (_input, close, task) = connect_client(&clipboard_target(&server, &events), None).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
        assert_eq!(FakeClipboard::started(&state), 0);
    })
    .await;
}

/// The machine's sound, faked: each open gives the next of `opens` (the last one again when they
/// run out), and its source delivers a packet of 10 ms every 10 ms holding `level` in every sample,
/// or silence while `silent` is set.
struct FakeSound {
    opens: std::sync::Mutex<std::collections::VecDeque<FakeOpen>>,
    opened: AtomicU64,
    live: Arc<AtomicI64>,
    silent: Arc<AtomicBool>,
}

#[derive(Clone)]
enum FakeOpen {
    Fails(SoundError),
    /// The format, and after how many packets the device changes (if it does).
    Plays(LoopbackFormat, Option<usize>),
}

impl FakeSound {
    fn new(opens: impl IntoIterator<Item = FakeOpen>) -> Self {
        Self { opens: std::sync::Mutex::new(opens.into_iter().collect()), opened: AtomicU64::new(0), live: Arc::default(), silent: Arc::default() }
    }
}

const LEVEL: f32 = 0.25;
/// `LEVEL` as the client gets it.
const LEVEL_PCM: i16 = 8192;

struct FakeSoundSource {
    format: LoopbackFormat,
    change_after: Option<usize>,
    packets: usize,
    next_due: Instant,
    live: Arc<AtomicI64>,
    silent: Arc<AtomicBool>,
}

impl Drop for FakeSoundSource {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SoundSource for FakeSoundSource {
    fn format(&self) -> LoopbackFormat {
        self.format
    }

    fn next(&mut self, timeout: Duration) -> Result<LoopbackEvent, SoundError> {
        let now = Instant::now();
        if self.next_due > now + timeout {
            std::thread::sleep(timeout);
            return Ok(LoopbackEvent::Nothing);
        }
        std::thread::sleep(self.next_due.saturating_duration_since(now));
        self.next_due += Duration::from_millis(10);
        if self.change_after == Some(self.packets) {
            return Ok(LoopbackEvent::DeviceChanged);
        }
        self.packets += 1;
        let frames = (self.format.sample_rate / 100) as usize;
        let silent = self.silent.load(Ordering::SeqCst);
        let sample: Vec<u8> = match self.format.sample {
            SampleType::F32 => LEVEL.to_le_bytes().to_vec(),
            SampleType::I16 => ((LEVEL * 32768.0) as i16).to_le_bytes().to_vec(),
            other => unreachable!("the fake does not make {other:?}"),
        };
        let data = if silent { vec![0; frames * self.format.frame_bytes()] } else { sample.repeat(frames * usize::from(self.format.channels)) };
        Ok(LoopbackEvent::Audio(SoundPacket { data, silent, discontinuity: false, age: Some(Duration::from_millis(10)) }))
    }
}

impl SoundAccess for FakeSound {
    fn open(&self) -> Result<Box<dyn SoundSource>, SoundError> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        let open = {
            let mut opens = self.opens.lock().unwrap();
            if opens.len() > 1 { opens.pop_front() } else { opens.front().cloned() }
        };
        match open.expect("the fake has a plan") {
            FakeOpen::Fails(error) => Err(error),
            FakeOpen::Plays(format, change_after) => {
                self.live.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(FakeSoundSource {
                    format,
                    change_after,
                    packets: 0,
                    next_due: Instant::now(),
                    live: self.live.clone(),
                    silent: self.silent.clone(),
                }))
            }
        }
    }
}

fn float_stereo(rate: u32) -> LoopbackFormat {
    LoopbackFormat { sample_rate: rate, channels: 2, sample: SampleType::F32, channel_mask: 0x3 }
}

/// Our client's audio: records the waves (nothing is played).
#[derive(Debug)]
struct Hear {
    formats: Vec<AudioFormat>,
    waves: Waves,
}

impl RdpsndClientHandler for Hear {
    fn get_flags(&self) -> AudioFormatFlags {
        AudioFormatFlags::ALIVE
    }
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }
    fn wave(&mut self, format: &AudioFormat, _ts: u32, data: std::borrow::Cow<'_, [u8]>) {
        self.waves.lock().unwrap().push((format.clone(), data.into_owned()));
    }
    fn set_volume(&mut self, _volume: VolumePdu) {}
    fn set_pitch(&mut self, _pitch: PitchPdu) {}
    fn close(&mut self) {}
}

type Waves = Arc<std::sync::Mutex<Vec<(AudioFormat, Vec<u8>)>>>;

/// A recording handler that takes 16-bit PCM at 48 and 44.1 kHz stereo, as IronRDP's player does.
fn hearing() -> (SoundHandlerFactory, Waves) {
    let waves = Waves::default();
    let pcm = |rate: u32| AudioFormat {
        format: WaveFormat::PCM,
        n_channels: 2,
        n_samples_per_sec: rate,
        n_avg_bytes_per_sec: rate * 4,
        n_block_align: 4,
        bits_per_sample: 16,
        data: None,
    };
    let recorded = waves.clone();
    let factory: SoundHandlerFactory = Arc::new(move || Box::new(Hear { formats: vec![pcm(48_000), pcm(44_100)], waves: recorded.clone() }));
    (factory, waves)
}

fn heard_samples(waves: &Waves) -> Vec<i16> {
    waves.lock().unwrap().iter().flat_map(|(_, data)| data.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect::<Vec<_>>()).collect()
}

fn heard_ms(waves: &Waves) -> usize {
    waves.lock().unwrap().iter().map(|(_, data)| data.len()).sum::<usize>() / (48 * 4)
}

#[tokio::test]
async fn the_client_hears_the_machines_sound_in_its_format_and_nothing_is_captured_without_it() {
    limit(async {
        let fake = Arc::new(FakeSound::new([FakeOpen::Plays(float_stereo(44_100), None)]));
        let access = fake.clone();
        let server = spawn_server(move |c| c.injected_sound = Some(InjectedSound(access))).await;
        assert_eq!(fake.opened.load(Ordering::SeqCst), 0, "nothing is captured before a client connects");

        // A client that asks for no audio: nothing is captured.
        let (_input, close, task) = connect_client(&target(server.addr, "user", "pass", server.sha256), None).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(fake.opened.load(Ordering::SeqCst), 0, "a client without audio starts no capture");
        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);

        // A client that asks for audio hears it as 16-bit PCM at 48 kHz stereo (converted from
        // 44.1 kHz float).
        let (handler, waves) = hearing();
        let (_input, close, task) = connect_client(&target(server.addr, "user", "pass", server.sha256), Some(handler)).await;
        eventually("half a second of sound arrives", || heard_ms(&waves) >= 500).await;
        assert_eq!(fake.opened.load(Ordering::SeqCst), 1);
        {
            let heard = waves.lock().unwrap();
            assert!(heard.iter().all(|(f, _)| f.n_samples_per_sec == 48_000 && f.n_channels == 2 && f.bits_per_sample == 16));
        }
        let samples = heard_samples(&waves);
        assert!(samples.iter().all(|s| *s == LEVEL_PCM), "every sample is the source's level");
        let stats = &server.stats;
        let sent = ServerStats::get(&stats.sound_waves);
        let average = Duration::from_micros(ServerStats::get(&stats.sound_delay_micros) / sent.max(1));
        let longest = Duration::from_micros(ServerStats::get(&stats.sound_longest_delay_micros));
        eprintln!("{sent} waves, capture to connection: average {average:?}, longest {longest:?} (the fake's packets are 10 ms old when read)");
        assert!(average < Duration::from_millis(40), "average delay {average:?}");

        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
        eventually("the capture stops when the session ends", || fake.live.load(Ordering::SeqCst) == 0).await;
    })
    .await;
}

#[tokio::test]
async fn silence_is_not_sent_and_the_capture_follows_a_missing_or_changed_device() {
    limit(async {
        // No device at first; then 48 kHz float stereo, whose device changes after 50 packets to
        // one that plays 16-bit mono at 22.05 kHz.
        let mono = LoopbackFormat { sample_rate: 22_050, channels: 1, sample: SampleType::I16, channel_mask: 0 };
        let fake = Arc::new(FakeSound::new([
            FakeOpen::Fails(SoundError::NoDevice),
            FakeOpen::Plays(float_stereo(48_000), Some(50)),
            FakeOpen::Plays(mono, None),
        ]));
        fake.silent.store(true, Ordering::SeqCst);
        let access = fake.clone();
        let server = spawn_server(move |c| c.injected_sound = Some(InjectedSound(access))).await;
        let (handler, waves) = hearing();
        let (_input, close, task) = connect_client(&target(server.addr, "user", "pass", server.sha256), Some(handler)).await;

        // The capture is retried until a device appears; silence is captured but not sent.
        eventually("the capture opens after the device appears", || fake.live.load(Ordering::SeqCst) == 1).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(heard_ms(&waves), 0, "silence is not sent");

        // Sound: it arrives, and goes on from the new device after the change.
        fake.silent.store(false, Ordering::SeqCst);
        eventually("sound from the new device arrives", || fake.opened.load(Ordering::SeqCst) == 3 && heard_ms(&waves) >= 600).await;
        let samples = heard_samples(&waves);
        let off = samples.iter().filter(|s| (**s - LEVEL_PCM).abs() > 1).count();
        // Only the first frame after the change may start from the converter's fresh state.
        assert!(off <= 2, "{off} of {} samples are not the level", samples.len());
        assert_eq!(fake.live.load(Ordering::SeqCst), 1, "the old device's capture was closed");

        // Silence again: the stream stops after its short tail.
        fake.silent.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let quiet = heard_ms(&waves);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(heard_ms(&waves), quiet, "nothing is sent during silence");

        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
        eventually("the capture stops when the session ends", || fake.live.load(Ordering::SeqCst) == 0).await;
    })
    .await;
}

#[tokio::test]
async fn with_sound_off_nothing_is_captured() {
    limit(async {
        let fake = Arc::new(FakeSound::new([FakeOpen::Plays(float_stereo(48_000), None)]));
        let access = fake.clone();
        let server = spawn_server(move |c| {
            c.injected_sound = Some(InjectedSound(access));
            c.sound = false;
        })
        .await;
        let (handler, waves) = hearing();
        let (_input, close, task) = connect_client(&target(server.addr, "user", "pass", server.sha256), Some(handler)).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
        assert_eq!(fake.opened.load(Ordering::SeqCst), 0);
        assert_eq!(heard_ms(&waves), 0);
    })
    .await;
}

#[tokio::test]
async fn a_client_that_takes_the_session_over_gets_the_sound_and_clipboard_and_the_first_gets_nothing_more() {
    limit(async {
        let fake = Arc::new(FakeSound::new([FakeOpen::Plays(float_stereo(48_000), None)]));
        let (events, mut rx) = mpsc::unbounded_channel();
        let state = Arc::new(std::sync::Mutex::new(FakeClipboardState::default()));
        let clipboard = FakeClipboard { state: state.clone(), events: events.clone() };
        let access = fake.clone();
        let server = spawn_server(move |c| {
            c.injected_sound = Some(InjectedSound(access));
            c.injected_clipboard = Some(InjectedClipboard(Arc::new(clipboard)));
        })
        .await;

        let (first_hears, first_waves) = hearing();
        let (first_input, close_first, first) = connect_client(&clipboard_target(&server, &events), Some(first_hears)).await;
        clipboard_ready(&mut rx, &first_input, 0).await;
        eventually("the first client hears", || heard_ms(&first_waves) >= 200).await;

        // A second client of the same user takes the session over.
        let (second_events, mut second_rx) = mpsc::unbounded_channel();
        let (second_hears, second_waves) = hearing();
        let (second_input, close_second, second) = connect_client(&clipboard_target(&server, &second_events), Some(second_hears)).await;
        close_first.cancel();
        drop(first.await);
        // The second client's clipboard reports to its own channel, the server's shares to `rx`.
        clip(&mut second_rx, CLIENT, Clip::RequestFormatList).await;
        assert!(second_input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiateCopy(Vec::new()))));
        clip(&mut rx, 1, Clip::Ready).await;
        eventually("the second client hears", || heard_ms(&second_waves) >= 200).await;
        eventually("the first session's capture and share stopped", || {
            fake.live.load(Ordering::SeqCst) == 1 && FakeClipboard::stopped(&state) == 1
        })
        .await;
        let first_heard = heard_ms(&first_waves);

        // What the first session's share still says goes nowhere; the second's reaches its client.
        FakeClipboard::send(&state, 0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(IMAGE)]));
        FakeClipboard::send(&state, 1, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]));
        // Everything the second client is told until the second share's copy arrives, then a while.
        loop {
            let (end, got) = second_rx.recv().await.unwrap();
            assert_ne!((end, &got), (CLIENT, &Clip::RemoteCopy(vec![IMAGE.0])), "the first share's copy reached the second client");
            if (end, &got) == (CLIENT, &Clip::RemoteCopy(vec![TEXT.0])) {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        while let Ok((end, got)) = second_rx.try_recv() {
            assert_ne!((end, got), (CLIENT, Clip::RemoteCopy(vec![IMAGE.0])), "the first share's copy reached the second client");
        }
        while let Ok((end, got)) = rx.try_recv() {
            assert_ne!((end, got), (CLIENT, Clip::RemoteCopy(vec![IMAGE.0])), "the first share's copy reached the first client");
        }
        assert_eq!(heard_ms(&first_waves), first_heard, "the first client hears nothing more");
        assert_eq!(fake.opened.load(Ordering::SeqCst), 2);

        close_second.cancel();
        assert_eq!(second.await.unwrap(), StopReason::UserClosed);
        eventually("everything stops with the last session", || fake.live.load(Ordering::SeqCst) == 0 && FakeClipboard::stopped(&state) == 2).await;
    })
    .await;
}

// ---- Transport and resilience (plan 5 task 6) ----------------------------------------------------
//
// The UDP side channel through a relay the test controls, a client that stops reading or stops
// acknowledging (through `rmstsc-chaos`), a cut link and a restarted server, and a display mode
// change on the server's side. A link that dies silently cannot be shown on loopback (the proxy's
// own kernel answers TCP's probes); the socket settings for it are checked in `listen`'s tests.

use rmstsc_session::UdpOffer;
use tokio::net::UdpSocket;

/// A UDP relay in front of the server, on the port the client uses for TCP (the client sends its
/// UDP to the address and port it reached over TCP): counts what passes each way and can drop
/// everything, as a firewall would.
struct UdpRelay {
    up: Arc<AtomicU64>,
    down: Arc<AtomicU64>,
    /// Switched only by the tests in which the graphics go over UDP, which need H.264 (Windows).
    #[cfg(windows)]
    dropping: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for UdpRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl UdpRelay {
    async fn start(listen: SocketAddr, server: SocketAddr) -> Self {
        let front = UdpSocket::bind(listen).await.unwrap();
        let back = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        back.connect(server).await.unwrap();
        let (up, down, dropping) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
        let (u, d, x) = (up.clone(), down.clone(), dropping.clone());
        let task = tokio::spawn(async move {
            let mut client = None;
            let (mut from_client, mut from_server) = (vec![0u8; 65536], vec![0u8; 65536]);
            loop {
                tokio::select! {
                    got = front.recv_from(&mut from_client) => {
                        let Ok((n, peer)) = got else { continue };
                        client = Some(peer);
                        if !x.load(Ordering::SeqCst) {
                            u.fetch_add(n as u64, Ordering::SeqCst);
                            let _ = back.send(&from_client[..n]).await;
                        }
                    }
                    got = back.recv(&mut from_server) => {
                        let Ok(n) = got else { continue };
                        if let Some(peer) = client && !x.load(Ordering::SeqCst) {
                            d.fetch_add(n as u64, Ordering::SeqCst);
                            let _ = front.send_to(&from_server[..n], peer).await;
                        }
                    }
                }
            }
        });
        Self {
            up,
            down,
            #[cfg(windows)]
            dropping,
            task,
        }
    }

    fn down(&self) -> u64 {
        self.down.load(Ordering::SeqCst)
    }

    fn up(&self) -> u64 {
        self.up.load(Ordering::SeqCst)
    }

    #[cfg(windows)]
    fn set_dropping(&self, on: bool) {
        self.dropping.store(on, Ordering::SeqCst);
    }
}

fn udp_target(addr: SocketAddr, server: &TestServer) -> Target {
    Target { udp: Some(UdpOffer::Default), ..h264_target(addr, server) }
}

/// The graphics travel over UDP: what the relay carries to the client keeps pace with the H.264
/// the server hands to the pipeline.
#[cfg(windows)]
#[tokio::test]
async fn the_graphics_go_over_udp_when_the_client_offers_it() {
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let server = spawn_server(pattern_server_config(&screen)).await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let relay = UdpRelay::start(proxy.addr(), server.addr).await;
        let mut c = start_client(&udp_target(proxy.addr(), &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let stats = server.stats.clone();
        eventually("UDP carries data to the client", || relay.down() > 100_000).await;
        let (frames, h264, down) = (ServerStats::get(&stats.h264_frames), ServerStats::get(&stats.h264_bytes), relay.down());
        tokio::time::sleep(Duration::from_secs(2)).await;
        let frames = ServerStats::get(&stats.h264_frames) - frames;
        let (h264, down) = (ServerStats::get(&stats.h264_bytes) - h264, relay.down() - down);
        println!("in 2 s: {frames} frames, {h264} bytes of H.264 handed over, {down} bytes over UDP to the client, {} from it in all", relay.up());
        assert!(frames >= 20, "frames flow: {frames} in 2 s");
        assert!(down >= h264 * 9 / 10, "the graphics go over UDP: {down} bytes over UDP for {h264} of H.264");
        assert_eq!(c.udp.get(), UdpState::InUse, "the client says its graphics come over UDP");
        // The UDP transport's own round trip reaches the window (its connection-info panel).
        let round_trip = c.udp.round_trip().expect("the round trip of the UDP transport in use");
        assert!(round_trip.samples >= 1, "{round_trip:?}");
        assert!(round_trip.smoothed.is_some_and(|rtt| rtt < Duration::from_secs(1)), "{round_trip:?}");
        assert!(round_trip.lowest <= round_trip.smoothed, "{round_trip:?}");
        assert_eq!(ServerStats::get(&stats.sessions_started), 1);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// Rate control gets auto-detect's round trip from our client: the server probes while the session
/// lasts, never before a client or after it went. With `udp` the graphics go over UDP; the probes
/// still travel on the TCP connection's message channel.
#[cfg(windows)]
async fn rate_control_gets_round_trips(udp: bool) {
    let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
    let server = spawn_server(pattern_server_config(&screen)).await;
    let stats = server.stats.clone();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(ServerStats::get(&stats.autodetect_probes), 0, "no probes without a client");

    let proxy = ChaosProxy::start(server.addr).await.unwrap();
    let relay = if udp { Some(UdpRelay::start(proxy.addr(), server.addr).await) } else { None };
    let target = if udp { udp_target(proxy.addr(), &server) } else { h264_target(proxy.addr(), &server) };
    let mut c = start_client(&target, Limits::default());
    wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
    if let Some(relay) = &relay {
        eventually("UDP carries the graphics", || relay.down() > 50_000).await;
    }
    eventually("rate control sees auto-detect's round trip", || ServerStats::get(&stats.rate_rtt_looks) > 0).await;
    // A few seconds of frames, so the figures settle and a bandwidth measurement can complete.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (looks, frames) = (ServerStats::get(&stats.rate_rtt_looks), ServerStats::get(&stats.h264_frames));
    let rtt = ServerStats::get(&stats.rate_rtt_ms);
    let probes = ServerStats::get(&stats.autodetect_probes);
    println!(
        "udp {udp}: {probes} probes, round trip {rtt} ms at {looks} of {frames} frames; bandwidth {} kbit/s at {} frames; \
         motion quantiser raised by {}",
        ServerStats::get(&stats.rate_bandwidth_kbps),
        ServerStats::get(&stats.rate_bandwidth_looks),
        ServerStats::get(&stats.h264_motion_qp_offset),
    );
    assert!(rtt < 1000, "a loopback round trip: {rtt} ms");
    assert!(looks * 2 >= frames, "most frames see a round trip: {looks} of {frames}");
    c.close.cancel();
    assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);

    // The session is gone: the probes stop.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let after = ServerStats::get(&stats.autodetect_probes);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(ServerStats::get(&stats.autodetect_probes), after, "no probes once the client is gone");
}

#[cfg(windows)]
#[tokio::test]
async fn rate_control_gets_round_trips_from_our_client() {
    limit(rate_control_gets_round_trips(false)).await;
}

#[cfg(windows)]
#[tokio::test]
async fn rate_control_gets_round_trips_while_the_graphics_go_over_udp() {
    limit(rate_control_gets_round_trips(true)).await;
}

/// Polls `condition` every 50 ms until it holds, for up to `within`; how long that took.
async fn eventually_within(what: &str, within: Duration, condition: impl Fn() -> bool) -> Duration {
    let started = Instant::now();
    while !condition() {
        assert!(started.elapsed() < within, "not within {within:?}: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    started.elapsed()
}

/// Waits until the supervisor resumed the session inside the same run (`Reconnecting`, then
/// `Connected`, never `Connecting`, which would be a fresh logon), within `within`.
async fn resumes_with_the_cookie(rx: &mut mpsc::Receiver<SessionEvent>, within: Duration) {
    let mut saw_reconnecting = false;
    timeout(within, async {
        while let Some(ev) = rx.recv().await {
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
    .expect("the session did not resume in time");
}

/// What the 15 s stall limit allows: noticed after the limit, and not much later (the capture
/// thread looks at the window every few milliseconds, the write timer fires at its deadline).
/// The limit is on unacknowledged H.264 frames, so its tests run where our client decodes H.264.
#[cfg(windows)]
fn within_the_stall_limit(took: Duration) -> bool {
    (Duration::from_secs(15)..Duration::from_secs(19)).contains(&took)
}

#[cfg(windows)]
#[tokio::test]
async fn when_udp_is_lost_the_session_ends_after_15_s_and_resumes_on_tcp() {
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let server = spawn_server(pattern_server_config(&screen)).await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let relay = UdpRelay::start(proxy.addr(), server.addr).await;
        let mut c = start_client(&udp_target(proxy.addr(), &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let stats = server.stats.clone();
        eventually("UDP carries the graphics", || relay.down() > 50_000).await;

        // UDP stops getting through (both ways), with no sign on TCP. The graphics and their
        // acknowledgements were on UDP: the window fills, and the session ends after the limit.
        relay.set_dropping(true);
        let took = eventually_within("the session ends", Duration::from_secs(30), || {
            ServerStats::get(&stats.sessions_ended_frames_unacknowledged) == 1
        })
        .await;
        println!("UDP lost: the session ended {took:?} later");
        assert!(within_the_stall_limit(took), "ended after {took:?}");

        // The client resumes with the cookie; the new session's UDP setup does not get through,
        // and its graphics go over TCP.
        let started = Instant::now();
        resumes_with_the_cookie(&mut c.rx, Duration::from_secs(20)).await;
        let (frames, down) = (ServerStats::get(&stats.h264_frames), relay.down());
        eventually("frames flow again", || ServerStats::get(&stats.h264_frames) > frames + 20).await;
        println!("resumed and frames flowing {:?} after the session ended", started.elapsed());
        assert_eq!(relay.down(), down, "nothing over UDP: the frames go over TCP");
        assert_eq!(ServerStats::get(&stats.sessions_started), 2);
        assert_eq!(ServerStats::get(&stats.sessions_resumed_with_cookie), 1);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[cfg(windows)]
#[tokio::test]
async fn when_udp_is_blocked_from_the_start_the_session_runs_on_tcp() {
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let server = spawn_server(pattern_server_config(&screen)).await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        // A firewall that drops UDP without a word.
        let relay = UdpRelay::start(proxy.addr(), server.addr).await;
        relay.set_dropping(true);
        let started = Instant::now();
        let mut c = start_client(&udp_target(proxy.addr(), &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let stats = server.stats.clone();
        eventually("frames flow on TCP", || ServerStats::get(&stats.h264_frames_acknowledged) >= 20).await;
        println!("connected and 20 frames acknowledged {:?} after the start, UDP dropped", started.elapsed());
        assert_eq!(c.udp.get(), UdpState::SettingUp, "the client is still setting UDP up");
        // The setup gives up after 15 s on both ends; the session goes on, on TCP.
        tokio::time::sleep(Duration::from_secs(17)).await;
        println!("the client's UDP side channel: {:?}", c.udp.get());
        assert!(matches!(c.udp.get(), UdpState::Failed(_)), "the client says why UDP failed: {:?}", c.udp.get());
        let acked = ServerStats::get(&stats.h264_frames_acknowledged);
        eventually("frames still flow", || ServerStats::get(&stats.h264_frames_acknowledged) > acked + 20).await;
        assert_eq!(relay.down(), 0);
        assert_eq!(ServerStats::get(&stats.sessions_started), 1, "one session throughout");
        assert_eq!(ServerStats::get(&stats.sessions_ended_frames_unacknowledged), 0);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[tokio::test]
async fn with_udp_off_nothing_is_offered() {
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let configure = pattern_server_config(&screen);
        let server = spawn_server(move |c| {
            configure(c);
            c.udp = false;
        })
        .await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let relay = UdpRelay::start(proxy.addr(), server.addr).await;
        let mut c = start_client(&udp_target(proxy.addr(), &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        for _ in 0..20 {
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!((relay.up(), relay.down()), (0, 0), "the client never tried UDP");
        assert_eq!(c.udp.get(), UdpState::NotOffered);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// The pattern, counting the requests to keep the display on that are alive.
struct CountingScreen {
    pattern: pattern::PatternScreen,
    held: Arc<AtomicI64>,
}

impl ScreenAccess for CountingScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        self.pattern.primary_output()
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        self.pattern.open()
    }

    fn display_state(&self) -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    fn wake_display(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn keep_display_on(&self) -> std::io::Result<Box<dyn std::any::Any>> {
        self.held.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Held(self.held.clone())))
    }
}

/// The pattern as the screen, and the count of requests that keep the display on.
fn counting_screen() -> (InjectedScreen, Arc<AtomicI64>) {
    let held = Arc::new(AtomicI64::new(0));
    (InjectedScreen(Arc::new(CountingScreen { pattern: pattern::PatternScreen::new(WIDTH, HEIGHT), held: held.clone() })), held)
}

#[tokio::test]
async fn a_client_that_stops_reading_is_ended_after_15_s_and_resumes_with_the_cookie() {
    limit(async {
        let (screen, held) = counting_screen();
        let server = spawn_server(move |c| {
            c.display = DisplaySource::Injected(screen);
            c.inject_input = false;
        })
        .await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        // Bitmaps: the moving bar (about 250 KB/s, measured 2026-12-12) keeps the server writing,
        // so the socket's buffers fill once nothing is read.
        let mut c = start_client(&target(proxy.addr(), "user", "pass", server.sha256), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let stats = server.stats.clone();
        assert_eq!(held.load(Ordering::SeqCst), 1, "the display is kept on during the session");

        // The client stops reading (its OS still acknowledges what it has room for).
        proxy.set_hold_downstream(true);
        let ended = || {
            (ServerStats::get(&stats.connections_ended_write_stalled), ServerStats::get(&stats.connections_timed_out_by_the_os))
        };
        let took = eventually_within("the server ends the connection", Duration::from_secs(40), || ended() != (0, 0)).await;
        let (stalled, timed_out) = ended();
        println!(
            "a client that stopped reading: its connection ended {took:?} later; by the stall watch {stalled}, by the OS's timeout {timed_out}"
        );
        assert!(took >= Duration::from_secs(15) && took < Duration::from_secs(25), "ended after {took:?}");
        // Windows' bound on unacknowledged data does not cover a closed receive window: the stall
        // watch ends the connection, 15 s after the send buffer filled. Linux's (`TCP_USER_TIMEOUT`)
        // does, 15 s after the window closed, which is before the send buffer has filled and the
        // stall watch has even started; there the OS ends it (`liveness.rs`).
        if cfg!(windows) {
            assert_eq!((stalled, timed_out), (1, 0), "the stall watch ended it");
        } else {
            assert_eq!(stalled + timed_out, 1, "ended once: {stalled} by the stall watch, {timed_out} by the OS");
        }
        eventually("the display is let go", || held.load(Ordering::SeqCst) == 0).await;

        // It reads again: it finds the connection gone and resumes with the cookie.
        proxy.set_hold_downstream(false);
        resumes_with_the_cookie(&mut c.rx, Duration::from_secs(20)).await;
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(ServerStats::get(&stats.sessions_started), 2);
        assert_eq!(ServerStats::get(&stats.sessions_resumed_with_cookie), 1);
        assert_eq!(ServerStats::get(&stats.logons_delayed), 0, "the throttle lets a resumed session through");
        assert_eq!(held.load(Ordering::SeqCst), 1);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[cfg(windows)]
#[tokio::test]
async fn a_client_that_stops_acknowledging_frames_is_ended_after_15_s_and_resumes_with_a_key_frame() {
    limit(async {
        let (screen, held) = counting_screen();
        let server = spawn_server(move |c| {
            c.display = DisplaySource::Injected(screen);
            c.inject_input = false;
        })
        .await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let mut c = start_client(&h264_target(proxy.addr(), &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let stats = server.stats.clone();
        eventually("frames flow", || ServerStats::get(&stats.h264_frames) >= 5).await;

        // Nothing the client sends reaches the server: no acknowledgement, while it still reads.
        proxy.set_hold_upstream(true);
        let took = eventually_within("the session ends", Duration::from_secs(30), || {
            ServerStats::get(&stats.sessions_ended_frames_unacknowledged) == 1
        })
        .await;
        println!("a client that stopped acknowledging: its session ended {took:?} later");
        assert!(within_the_stall_limit(took), "ended after {took:?}");
        eventually("the display is let go", || held.load(Ordering::SeqCst) == 0).await;
        assert_eq!(ServerStats::get(&stats.connections_ended_write_stalled), 0, "the connection was read");

        let keys = ServerStats::get(&stats.h264_key_frames);
        proxy.set_hold_upstream(false);
        resumes_with_the_cookie(&mut c.rx, Duration::from_secs(20)).await;
        eventually("the picture restarts with a key frame", || ServerStats::get(&stats.h264_key_frames) > keys).await;
        let frames = ServerStats::get(&stats.h264_frames);
        eventually("frames flow again", || ServerStats::get(&stats.h264_frames) > frames + 10).await;
        assert_eq!(ServerStats::get(&stats.sessions_started), 2);
        assert_eq!(ServerStats::get(&stats.sessions_resumed_with_cookie), 1);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// Samples `value` every few milliseconds until dropped, keeping the highest it saw.
struct Highest {
    highest: Arc<AtomicI64>,
    task: tokio::task::JoinHandle<()>,
}

impl Highest {
    fn watch(value: impl Fn() -> i64 + Send + 'static) -> Self {
        let highest = Arc::new(AtomicI64::new(i64::MIN));
        let h = highest.clone();
        let task = tokio::spawn(async move {
            loop {
                h.fetch_max(value(), Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        Self { highest, task }
    }

    fn get(&self) -> i64 {
        self.highest.load(Ordering::SeqCst)
    }
}

impl Drop for Highest {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A cut link: the client resumes without a new logon, the old session's capture, sound, clipboard
/// and held keys are let go before the new session has its own, and the picture restarts: with a
/// key frame where our client decodes H.264 (Windows), with bitmaps elsewhere.
#[tokio::test]
async fn after_a_cut_the_session_resumes_and_everything_comes_back() {
    use ironrdp_input::{Database, Operation, Scancode};
    let h264 = cfg!(windows);
    limit(async {
        let (screen, held) = counting_screen();
        let fake_sound = Arc::new(FakeSound::new([FakeOpen::Plays(float_stereo(48_000), None)]));
        let (events, mut rx) = mpsc::unbounded_channel();
        let state = Arc::new(std::sync::Mutex::new(FakeClipboardState::default()));
        let clipboard = FakeClipboard { state: state.clone(), events: events.clone() };
        let input = Arc::new(std::sync::Mutex::new(FakeInput::default()));
        let sink: Arc<std::sync::Mutex<dyn InputSink>> = input.clone();
        let sound = fake_sound.clone();
        let server = spawn_server(move |c| {
            c.display = DisplaySource::Injected(screen);
            c.inject_input = false;
            c.injected_input = Some(InjectedInput(sink));
            c.injected_sound = Some(InjectedSound(sound));
            c.injected_clipboard = Some(InjectedClipboard(Arc::new(clipboard)));
        })
        .await;
        let stats = server.stats.clone();
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let live_sound = {
            let fake = fake_sound.clone();
            Highest::watch(move || fake.live.load(Ordering::SeqCst))
        };
        let live_display = {
            let held = held.clone();
            Highest::watch(move || held.load(Ordering::SeqCst))
        };

        let mut t = clipboard_target(&server, &events);
        t.host = proxy.addr().ip().to_string();
        t.port = proxy.addr().port();
        t.h264 = h264;
        let (hears, waves) = hearing();
        let engine = IronRdpEngine::new_with_sound_handler(&t, hears).unwrap();
        let (keys, source) = input_channel(64);
        let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
        let (tx, mut c_rx) = mpsc::channel(256);
        let close = CancellationToken::new();
        let task = tokio::spawn(supervisor.run(tx, close.clone()));
        wait_for(&mut c_rx, |e| matches!(e, SessionEvent::Connected)).await;

        // The client holds a key, shares its clipboard, hears the sound, sees the picture.
        let mut db = Database::new();
        assert!(keys.send(SessionInput::FastPath(db.apply([Operation::KeyPressed(Scancode::from_u8(false, 0x2A))]))));
        eventually("the key is held", || input.lock().unwrap().holds_any()).await;
        clipboard_ready(&mut rx, &keys, 0).await;
        eventually("the client hears", || heard_ms(&waves) >= 200).await;
        if h264 {
            eventually("frames flow", || ServerStats::get(&stats.h264_frames) >= 5).await;
        } else {
            wait_for(&mut c_rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        }
        let key_frames = ServerStats::get(&stats.h264_key_frames);
        tokio::time::sleep(Duration::from_millis(500)).await;

        proxy.kill_connections();
        let cut = Instant::now();
        resumes_with_the_cookie(&mut c_rx, Duration::from_secs(20)).await;
        println!("resumed {:?} after the cut", cut.elapsed());
        assert_eq!(ServerStats::get(&stats.sessions_started), 2);
        assert_eq!(ServerStats::get(&stats.sessions_resumed_with_cookie), 1);
        assert_eq!(ServerStats::get(&stats.logons_failed), 0);
        assert_eq!(ServerStats::get(&stats.logons_delayed), 0, "the throttle lets a resumed session through");

        // The key is let go; nothing held carries into the new session.
        eventually("the key held before the cut is let go", || !input.lock().unwrap().holds_any()).await;
        let release = [Input::Key { scancode: 0x2A, extended: false, down: false }];
        assert!(in_order(&input.lock().unwrap().sent, &release));
        // The picture restarts, with H.264 with a key frame.
        if h264 {
            eventually("a key frame for the new session", || ServerStats::get(&stats.h264_key_frames) > key_frames).await;
        }
        wait_for(&mut c_rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        // Sound and clipboard come back for the new session; the old session's are gone.
        let heard = heard_ms(&waves);
        eventually("the sound comes back", || heard_ms(&waves) >= heard + 200).await;
        clip(&mut rx, CLIENT, Clip::RequestFormatList).await;
        assert!(keys.send(SessionInput::Clipboard(ClipboardMessage::SendInitiateCopy(Vec::new()))));
        clip(&mut rx, 1, Clip::Ready).await;
        assert_eq!(FakeClipboard::stopped(&state), 1, "the old session's clipboard share stopped");
        assert_eq!(fake_sound.opened.load(Ordering::SeqCst), 2);
        assert_eq!(fake_sound.live.load(Ordering::SeqCst), 1);
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(live_sound.get(), 1, "never two sound captures at once");
        assert_eq!(live_display.get(), 1, "never two sessions keeping the display on at once");

        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
        eventually("everything stops with the session", || {
            fake_sound.live.load(Ordering::SeqCst) == 0 && FakeClipboard::stopped(&state) == 2 && held.load(Ordering::SeqCst) == 0
        })
        .await;
    })
    .await;
}

/// A server restarted with the same certificate has a new cookie secret: the client's cookie fails.
/// With NLA the client still has the password it logged on with, and logs on with it once, without
/// asking the user; with a password that no longer works it stops, and does not try again.
#[tokio::test]
async fn after_the_server_restarts_the_client_logs_on_again_once_with_its_password() {
    for password_still_right in [true, false] {
        limit(async {
            let dir = std::env::temp_dir().join(format!("rmstsc-server-e2e-restart-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
            let first_dir = dir.clone();
            let first = spawn_server(move |c| c.data_dir = first_dir).await;
            let proxy = ChaosProxy::start(first.addr).await.unwrap();
            let mut c = start_client(&target(proxy.addr(), "user", "pass", first.sha256), Limits::default());
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
            tokio::time::sleep(Duration::from_secs(1)).await;

            let second_dir = dir.clone();
            let second = spawn_server(move |c| {
                c.data_dir = second_dir;
                if !password_still_right {
                    c.authentication = Authentication::FixedForTests {
                        accounts: vec![account("user", "changed")],
                        allowed_user: Some("user".to_owned()),
                    };
                }
            })
            .await;
            assert_eq!(second.sha256, first.sha256, "the same certificate");
            proxy.set_upstream(second.addr);
            let before = proxy.connections_accepted();
            drop(first);

            if password_still_right {
                wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
                wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
                assert_eq!(ServerStats::get(&second.stats.sessions_started), 1);
                assert_eq!(ServerStats::get(&second.stats.sessions_resumed_with_cookie), 0, "the old cookie is not accepted");
                assert_eq!(ServerStats::get(&second.stats.logons_failed), 0);
                c.close.cancel();
                assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
            } else {
                let ev = wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
                assert!(matches!(ev, SessionEvent::Stopped(StopReason::AuthFailed)), "got {ev:?}");
                assert_eq!(c.task.await.unwrap(), StopReason::AuthFailed);
                tokio::time::sleep(Duration::from_secs(1)).await;
                assert_eq!(ServerStats::get(&second.stats.logons_failed), 1);
                assert_eq!(ServerStats::get(&second.stats.sessions_started), 0);
            }
            assert_eq!(proxy.connections_accepted() - before, 1, "one logon with the password, not retried");
            drop(second);
            drop(std::fs::remove_dir_all(&dir));
        })
        .await;
    }
}

/// A display whose mode the test changes: width, height and the one colour (BGRX) it shows. A
/// capture open while the mode changes reports a restart at the new size, as the platform's
/// capture does after a mode change.
#[derive(Clone)]
struct ModeScreen(Arc<std::sync::Mutex<(u32, u32, [u8; 4])>>);

impl ModeScreen {
    fn output(&self) -> OutputInfo {
        let (width, height, _) = *self.0.lock().unwrap();
        OutputInfo { name: "MODE".to_owned(), width, height, left: 0, top: 0, desktop: (0, 0, width, height) }
    }

    fn set(&self, width: u32, height: u32, colour: [u8; 4]) {
        *self.0.lock().unwrap() = (width, height, colour);
    }
}

impl ScreenAccess for ModeScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(self.output())
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(ModeSource { screen: self.clone(), mode: *self.0.lock().unwrap(), delivered: false }))
    }

    fn display_state(&self) -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    fn wake_display(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn keep_display_on(&self) -> std::io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
}

struct ModeSource {
    screen: ModeScreen,
    mode: (u32, u32, [u8; 4]),
    delivered: bool,
}

impl ScreenSource for ModeSource {
    fn output(&self) -> OutputInfo {
        let (width, height, _) = self.mode;
        OutputInfo { name: "MODE".to_owned(), width, height, left: 0, top: 0, desktop: (0, 0, width, height) }
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        let now = *self.screen.0.lock().unwrap();
        if now != self.mode {
            let size_changed = (now.0, now.1) != (self.mode.0, self.mode.1);
            self.mode = now;
            self.delivered = false;
            return Ok(SourceEvent::Restarted { output: self.output(), size_changed });
        }
        if self.delivered {
            std::thread::sleep(timeout.min(Duration::from_millis(20)));
            return Ok(SourceEvent::NoChange);
        }
        self.delivered = true;
        Ok(SourceEvent::Frame(FrameInfo { desktop_updated: true, dirty: vec![Rect::new(0, 0, self.mode.0, self.mode.1)], ..FrameInfo::default() }))
    }

    fn has_image(&self) -> bool {
        self.delivered
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        let (width, height, colour) = self.mode;
        Ok(rects.iter().map(|r| r.clip(width, height)).map(|r| colour.repeat(usize::try_from(r.width * r.height).unwrap())).collect())
    }
}

/// `0x00RRGGBB` of a BGRX colour.
fn pixel_of(bgrx: [u8; 4]) -> u32 {
    u32::from_be_bytes([0, bgrx[2], bgrx[1], bgrx[0]])
}

/// Waits until the client's picture is `width` x `height` and (nearly) all `colour`.
async fn shows(c: &mut Client, width: u16, height: u16, colour: [u8; 4]) {
    let wanted = pixel_of(colour);
    loop {
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let ok = c.framebuffer.take_dirty(|s| {
            (s.width, s.height) == (width, height) && s.pixels.iter().filter(|p| distance(**p, wanted) <= 8).count() * 100 >= s.pixels.len() * 99
        });
        if ok == Some(true) {
            return;
        }
    }
}

/// Someone changes the server display's resolution during a session: the session follows it (a
/// reactivation at the new size, a new capture, a new surface and encoder, a key frame), and the
/// client's picture takes the new size. Without H.264 the bitmaps follow it the same way.
async fn a_mode_change_on_the_server_is_followed(h264: bool) {
    let screen = ModeScreen(Arc::new(std::sync::Mutex::new((u32::from(WIDTH), u32::from(HEIGHT), FAKE_BGRX))));
    let injected = InjectedScreen(Arc::new(screen.clone()));
    let server = spawn_server(move |c| {
        c.display = DisplaySource::Injected(injected);
        c.inject_input = false;
    })
    .await;
    let stats = server.stats.clone();
    let t = Target { h264, ..target(server.addr, "user", "pass", server.sha256) };
    let mut c = start_client(&t, Limits::default());
    wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
    shows(&mut c, WIDTH, HEIGHT, FAKE_BGRX).await;
    let (surfaces, keys, advertised) =
        (ServerStats::get(&stats.h264_surfaces_created), ServerStats::get(&stats.h264_key_frames), ServerStats::get(&stats.gfx_capabilities_advertised));

    let other = [0xC0, 0x40, 0x20, 0xFF];
    screen.set(1024, 768, other);
    let changed = Instant::now();
    shows(&mut c, 1024, 768, other).await;
    println!(
        "h264 {h264}: the client shows the new mode {:?} after the change; surfaces {surfaces} -> {}, key frames {keys} -> {}, capabilities advertised {advertised} -> {}",
        changed.elapsed(),
        ServerStats::get(&stats.h264_surfaces_created),
        ServerStats::get(&stats.h264_key_frames),
        ServerStats::get(&stats.gfx_capabilities_advertised),
    );
    assert_eq!(ServerStats::get(&stats.sessions_started), 1, "the same session, reactivated");
    if h264 {
        assert_eq!(ServerStats::get(&stats.h264_surfaces_created), surfaces + 1, "a new surface at the new size");
        assert!(ServerStats::get(&stats.h264_key_frames) > keys, "the new size starts with a key frame");
    }

    // A rotation of the same display: the size swaps.
    screen.set(768, 1024, FAKE_BGRX);
    shows(&mut c, 768, 1024, FAKE_BGRX).await;
    c.close.cancel();
    assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
}

#[tokio::test]
async fn a_mode_change_on_the_server_is_followed_with_bitmaps() {
    limit(a_mode_change_on_the_server_is_followed(false)).await;
}

#[cfg(windows)]
#[tokio::test]
async fn a_mode_change_on_the_server_is_followed_with_a_new_surface_and_a_key_frame() {
    limit(a_mode_change_on_the_server_is_followed(true)).await;
}

/// Decision 5: the server keeps its display's resolution, whatever size the client asks for, and
/// the client scales; the client is not offered a way to ask for another (no Display Control).
#[tokio::test]
async fn a_client_that_asks_for_another_size_gets_the_displays_size() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let t = Target { width: 1280, height: 1024, ..target(server.addr, "user", "pass", server.sha256) };
        let mut c = start_client(&t, Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        // `bar_position` checks the size is the server's.
        while bar_position(&c.framebuffer).is_none() {
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        }
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// A screen whose capture thread is stuck for 2 s at a time after the first picture, as a hung
/// hardware encoder holds it (task 4: up to 2 s per frame).
struct HangingScreen;

struct HangingSource {
    delivered: bool,
}

const HANG: Duration = Duration::from_secs(2);

impl ScreenAccess for HangingScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(fake_output())
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(HangingSource { delivered: false }))
    }

    fn display_state(&self) -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    fn wake_display(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn keep_display_on(&self) -> std::io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
}

impl ScreenSource for HangingSource {
    fn output(&self) -> OutputInfo {
        fake_output()
    }

    fn next_event(&mut self, _timeout: Duration) -> Result<SourceEvent, CaptureError> {
        if self.delivered {
            std::thread::sleep(HANG);
            return Ok(SourceEvent::NoChange);
        }
        self.delivered = true;
        Ok(SourceEvent::Frame(FrameInfo { desktop_updated: true, dirty: vec![Rect::new(0, 0, u32::from(WIDTH), u32::from(HEIGHT))], ..FrameInfo::default() }))
    }

    fn has_image(&self) -> bool {
        self.delivered
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        Ok(rects.iter().map(|r| r.clip(u32::from(WIDTH), u32::from(HEIGHT))).map(|r| FAKE_BGRX.repeat(usize::try_from(r.width * r.height).unwrap())).collect())
    }
}

/// The capture thread being stuck (a hung encoder) holds up neither the client's input, which the
/// server's runtime handles, nor the session that follows a cut, which waits for the stuck thread
/// at most as long as it is stuck.
#[tokio::test]
async fn a_capture_thread_stuck_for_2_s_holds_up_neither_input_nor_the_next_session() {
    use ironrdp_input::{Database, Operation, Scancode};
    limit(async {
        let input = Arc::new(std::sync::Mutex::new(FakeInput::default()));
        let sink: Arc<std::sync::Mutex<dyn InputSink>> = input.clone();
        let server = spawn_server(move |c| {
            c.display = DisplaySource::Injected(InjectedScreen(Arc::new(HangingScreen)));
            c.inject_input = false;
            c.injected_input = Some(InjectedInput(sink));
        })
        .await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let t = target(proxy.addr(), "user", "pass", server.sha256);
        let engine = IronRdpEngine::new(&t).unwrap();
        let (keys, source) = input_channel(64);
        let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
        let (tx, mut rx) = mpsc::channel(256);
        let close = CancellationToken::new();
        let task = tokio::spawn(supervisor.run(tx, close.clone()));
        wait_for(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;

        // The capture thread is now stuck in 2 s steps.
        let mut db = Database::new();
        for (i, code) in [0x10u8, 0x11, 0x12].into_iter().enumerate() {
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert!(keys.send(SessionInput::FastPath(db.apply([Operation::KeyPressed(Scancode::from_u8(false, code))]))));
            let took = eventually_within("the key arrives", Duration::from_secs(5), || input.lock().unwrap().sent.len() > i).await;
            println!("key {i} reached the machine's input {took:?} after it was sent");
            assert!(took < Duration::from_millis(500), "input waited for the capture thread: {took:?}");
        }

        proxy.kill_connections();
        let cut = Instant::now();
        resumes_with_the_cookie(&mut rx, Duration::from_secs(20)).await;
        let took = cut.elapsed();
        println!("resumed {took:?} after the cut, with the old capture thread stuck");
        assert!(took < Duration::from_secs(5), "the next session waited too long: {took:?}");
        wait_for(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// A link that goes silent: the client gives up on it first (its silence limit, 3 s here) and
/// comes back while the server still holds the old session, which the new connection takes over.
/// (After its silence limit our client starts a fresh run, a logon with the password it holds, not
/// the cookie.) The old session is let go before the new one starts, and the new session's
/// graphics go over UDP again.
#[cfg(windows)]
#[tokio::test]
async fn a_client_that_comes_back_before_the_server_noticed_takes_the_session_over_and_gets_udp_again() {
    limit(async {
        let (screen, held) = counting_screen();
        let server = spawn_server(move |c| {
            c.display = DisplaySource::Injected(screen);
            c.inject_input = false;
        })
        .await;
        let stats = server.stats.clone();
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let relay = UdpRelay::start(proxy.addr(), server.addr).await;
        let live_display = {
            let held = held.clone();
            Highest::watch(move || held.load(Ordering::SeqCst))
        };
        let t = Target { silence_timeout: Some(Duration::from_secs(3)), ..udp_target(proxy.addr(), &server) };
        let mut c = start_client(&t, Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        eventually("UDP carries the graphics", || relay.down() > 50_000).await;

        // Nothing gets through either way, TCP or UDP, and nothing says so.
        proxy.set_blackhole(true);
        relay.set_dropping(true);
        let cut = Instant::now();
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Reconnecting { .. })).await;
        println!("the client gave up on the silent link {:?} after the cut", cut.elapsed());
        proxy.set_blackhole(false);
        relay.set_dropping(false);
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        println!("connected again {:?} after the cut", cut.elapsed());
        assert_eq!(ServerStats::get(&stats.sessions_started), 2);
        assert_eq!(ServerStats::get(&stats.logons_delayed), 0);
        assert_eq!(ServerStats::get(&stats.sessions_ended_frames_unacknowledged), 0, "the new connection came first");

        let down = relay.down();
        let took = eventually_within("the new session's graphics go over UDP", Duration::from_secs(20), || relay.down() > down + 50_000).await;
        println!("UDP carries the new session's graphics {took:?} after it connected");
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(live_display.get(), 1, "the old session's capture ended before the new one began");
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// After a cut the server noticed at once (a reset), the new session's graphics go over UDP again.
#[cfg(windows)]
#[tokio::test]
async fn after_a_cut_the_resumed_session_gets_udp_again() {
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let server = spawn_server(pattern_server_config(&screen)).await;
        let proxy = ChaosProxy::start(server.addr).await.unwrap();
        let relay = UdpRelay::start(proxy.addr(), server.addr).await;
        let mut c = start_client(&udp_target(proxy.addr(), &server), Limits::default());
        wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        eventually("UDP carries the graphics", || relay.down() > 50_000).await;
        proxy.kill_connections();
        resumes_with_the_cookie(&mut c.rx, Duration::from_secs(20)).await;
        let down = relay.down();
        let took = eventually_within("the new session's graphics go over UDP", Duration::from_secs(20), || relay.down() > down + 50_000).await;
        println!("UDP carries the resumed session's graphics {took:?} after it resumed");
        assert_eq!(ServerStats::get(&server.stats.sessions_resumed_with_cookie), 1);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

// ---- The pointer through a window drag (reported 2026-12-12) --------------------------------------
//
// A scripted machine stands in for the screen and the input: the client's moves and buttons put
// the pointer where they say, and the capture reports it as DXGI would, with the whole desktop
// changing while a window is dragged. Nothing reaches this laptop's input.

use rmstsc_server::{CursorState, CursorVisibility, PointerPosition, PointerShape, PointerShapeKind};
use rmstsc_session::PointerEvent;

const ARROW: u32 = 32;
const ARROW_HOT: (u32, u32) = (1, 2);

/// Whether a pixel of the test arrow is drawn: a triangle in its top-left corner.
fn in_arrow(x: u32, y: u32) -> bool {
    x <= y / 2 && y < 24
}

/// The test arrow, stored as the capture gives a shape of `kind`.
fn arrow(kind: PointerShapeKind) -> PointerShape {
    let pixels = |inside: [u8; 4], outside: [u8; 4]| -> Vec<u8> {
        (0..ARROW).flat_map(|y| (0..ARROW).flat_map(move |x| if in_arrow(x, y) { inside } else { outside })).collect()
    };
    let (pitch, data) = match kind {
        PointerShapeKind::Color => (ARROW * 4, pixels([0x10, 0x20, 0x30, 0xFF], [0, 0, 0, 0])),
        // Alpha 0: the colour replaces the screen; 0xFF: XORed with it (0 leaves it as it is).
        PointerShapeKind::MaskedColor => (ARROW * 4, pixels([0x10, 0x20, 0x30, 0x00], [0, 0, 0, 0xFF])),
        // The AND mask (1 outside: transparent), then the XOR mask (0: black inside).
        PointerShapeKind::Monochrome => {
            let and: Vec<u8> = (0..ARROW)
                .flat_map(|y| {
                    let bits = (0..ARROW).fold(0u32, |bits, x| if in_arrow(x, y) { bits } else { bits | (0x8000_0000 >> x) });
                    bits.to_be_bytes()
                })
                .collect();
            (ARROW / 8, [and, vec![0; (ARROW * ARROW / 8) as usize]].concat())
        }
    };
    PointerShape { kind, width: ARROW, height: ARROW, pitch, hot_x: ARROW_HOT.0, hot_y: ARROW_HOT.1, data }
}

/// The scripted machine's pointer.
struct DeskState {
    /// The hot spot, where the client's input last put it.
    at: (u32, u32),
    /// `at` changed since the capture last reported it.
    moved: bool,
    dragging: bool,
    /// The capture reports the pointer as not visible.
    hidden: bool,
    /// The capture stops reporting the pointer visible from the first button press on, as the
    /// real machine seemed to when a window was dragged.
    hide_on_drag: bool,
    /// The capture reports the pointer visible again when the button is let go.
    show_on_release: bool,
    kind: PointerShapeKind,
    /// What the system says about its pointer while the capture reports it not visible.
    cursor: Option<CursorState>,
}

type Desk = Arc<std::sync::Mutex<DeskState>>;

fn desk(kind: PointerShapeKind, hide_on_drag: bool, cursor: Option<CursorState>) -> Desk {
    Arc::new(std::sync::Mutex::new(DeskState { at: (100, 100), moved: false, dragging: false, hidden: false, hide_on_drag, show_on_release: false, kind, cursor }))
}

struct DeskInput(Desk);

impl InputSink for DeskInput {
    fn send(&mut self, input: Input) -> std::io::Result<()> {
        let mut desk = self.0.lock().unwrap();
        match input {
            Input::MoveTo { x, y } | Input::Button { at: Some((x, y)), .. } => {
                desk.at = (x, y);
                desk.moved = true;
            }
            _ => {}
        }
        if let Input::Button { button: Button::Left, down, .. } = input {
            desk.dragging = down;
            if down && desk.hide_on_drag {
                desk.hidden = true;
            }
            if !down && desk.show_on_release {
                desk.hidden = false;
            }
        }
        Ok(())
    }

    fn holds_any(&self) -> bool {
        false
    }

    fn release_all(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn set_screen_map(&mut self, _map: ScreenMap) {}
}

struct DeskScreen(Desk);

impl ScreenAccess for DeskScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(fake_output())
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(DeskSource { desk: self.0.clone(), started: false }))
    }

    fn display_state(&self) -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    fn wake_display(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn keep_display_on(&self) -> std::io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
}

struct DeskSource {
    desk: Desk,
    started: bool,
}

impl ScreenSource for DeskSource {
    fn output(&self) -> OutputInfo {
        fake_output()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        std::thread::sleep(timeout.min(Duration::from_millis(8)));
        let mut desk = self.desk.lock().unwrap();
        let position = |desk: &DeskState| PointerPosition {
            x: i32::try_from(desk.at.0).unwrap() - i32::try_from(ARROW_HOT.0).unwrap(),
            y: i32::try_from(desk.at.1).unwrap() - i32::try_from(ARROW_HOT.1).unwrap(),
            visible: !desk.hidden,
        };
        let whole = Rect::new(0, 0, u32::from(WIDTH), u32::from(HEIGHT));
        if !self.started {
            self.started = true;
            desk.moved = false;
            return Ok(SourceEvent::Frame(FrameInfo {
                desktop_updated: true,
                dirty: vec![whole],
                pointer_position: Some(position(&desk)),
                pointer_shape: Some(arrow(desk.kind)),
                ..FrameInfo::default()
            }));
        }
        if !desk.moved {
            return Ok(SourceEvent::NoChange);
        }
        desk.moved = false;
        // A dragged window repaints much of the desktop with every move.
        let dirty = if desk.dragging { vec![whole] } else { Vec::new() };
        Ok(SourceEvent::Frame(FrameInfo {
            desktop_updated: desk.dragging,
            dirty,
            pointer_position: Some(position(&desk)),
            ..FrameInfo::default()
        }))
    }

    fn has_image(&self) -> bool {
        self.started
    }

    fn cursor_state(&self) -> Option<CursorState> {
        self.desk.lock().unwrap().cursor
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        Ok(rects
            .iter()
            .map(|r| FAKE_BGRX.repeat(usize::try_from(r.clip(u32::from(WIDTH), u32::from(HEIGHT)).width * r.height).unwrap()))
            .collect())
    }
}

#[derive(Clone, Copy, Debug)]
enum GraphicsPath {
    Bitmaps,
    /// The H.264 paths exist where our client decodes H.264 (Windows).
    #[cfg(windows)]
    H264,
    #[cfg(windows)]
    H264OverUdp,
}

/// What the client's window was told about the pointer, in order.
type PointerLog = Arc<std::sync::Mutex<Vec<PointerEvent>>>;

/// Whether the client shows a pointer after `events`: it starts with its own arrow, and only a
/// hide takes it away until the next shape.
fn client_shows_a_pointer(events: &[PointerEvent]) -> bool {
    !matches!(events.iter().rev().find(|e| !matches!(e, PointerEvent::Position { .. })), Some(PointerEvent::Hidden))
}

/// Connects our client over `path` to a server on `desk`, drags a window (button down, sixty moves
/// that repaint the whole desktop, button up), then moves on without a button. Returns what the
/// client was told about the pointer and the positions it sent.
async fn drag_a_window(desk: &Desk, path: GraphicsPath) -> (Vec<PointerEvent>, Vec<(u16, u16)>) {
    use ironrdp_input::{Database, MouseButton, MousePosition, Operation};
    let (screen, sink) = (InjectedScreen(Arc::new(DeskScreen(desk.clone()))), Arc::new(std::sync::Mutex::new(DeskInput(desk.clone()))));
    let server = spawn_server(move |c| {
        c.display = DisplaySource::Injected(screen);
        c.injected_input = Some(InjectedInput(sink));
    })
    .await;
    let base = target(server.addr, "user", "pass", server.sha256);
    let target = match path {
        GraphicsPath::Bitmaps => base,
        #[cfg(windows)]
        GraphicsPath::H264 => Target { h264: true, ..base },
        #[cfg(windows)]
        GraphicsPath::H264OverUdp => Target { h264: true, udp: Some(UdpOffer::Default), ..base },
    };
    let engine = IronRdpEngine::new(&target).unwrap();
    #[cfg(windows)]
    let udp = engine.udp();
    let (input, source) = input_channel(256);
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
    let (tx, mut rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    wait_for(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
    let log: PointerLog = Arc::default();
    let frames = Arc::new(AtomicU64::new(0));
    {
        let (log, frames) = (log.clone(), frames.clone());
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                match event {
                    SessionEvent::Pointer(pointer) => log.lock().unwrap().push(pointer),
                    SessionEvent::FrameReady => drop(frames.fetch_add(1, Ordering::SeqCst)),
                    _ => {}
                }
            }
        });
    }
    eventually("the first pointer shape", || log.lock().unwrap().iter().any(|e| matches!(e, PointerEvent::Shape(_)))).await;
    eventually("the first picture", || frames.load(Ordering::SeqCst) > 0).await;

    let mut db = Database::new();
    let mut sent = Vec::new();
    let mut send = |op: Operation, sent: &mut Vec<(u16, u16)>| {
        if let Operation::MouseMove(MousePosition { x, y }) = op {
            sent.push((x, y));
        }
        assert!(input.send(SessionInput::FastPath(db.apply([op]))));
    };
    send(Operation::MouseMove(MousePosition { x: 200, y: 200 }), &mut sent);
    tokio::time::sleep(Duration::from_millis(50)).await;
    send(Operation::MouseButtonPressed(MouseButton::Left), &mut sent);
    for i in 1..=60u16 {
        send(Operation::MouseMove(MousePosition { x: 200 + 5 * i, y: 200 + 2 * i }), &mut sent);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    send(Operation::MouseButtonReleased(MouseButton::Left), &mut sent);
    for i in 1..=20u16 {
        send(Operation::MouseMove(MousePosition { x: 500 + i, y: 320 + i }), &mut sent);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let last = sent.last().copied().unwrap();
    eventually("the capture reported the last move", || {
        let d = desk.lock().unwrap();
        d.at == (u32::from(last.0), u32::from(last.1)) && !d.moved
    })
    .await;
    // Whatever the server says about that move has time to arrive.
    tokio::time::sleep(Duration::from_millis(700)).await;
    #[cfg(windows)]
    if matches!(path, GraphicsPath::H264OverUdp) {
        assert_eq!(udp.get(), UdpState::InUse, "the graphics came over UDP");
    }
    if !matches!(path, GraphicsPath::Bitmaps) {
        assert!(ServerStats::get(&server.stats.h264_frames) >= 5, "the drag went as H.264");
    }
    close.cancel();
    assert_eq!(task.await.unwrap(), StopReason::UserClosed);
    let events = log.lock().unwrap().clone();
    let count = |f: fn(&PointerEvent) -> bool| events.iter().filter(|e| f(e)).count();
    println!(
        "{path:?}: {} shapes, {} defaults, {} hides, {} positions",
        count(|e| matches!(e, PointerEvent::Shape(_))),
        count(|e| matches!(e, PointerEvent::Default)),
        count(|e| matches!(e, PointerEvent::Hidden)),
        count(|e| matches!(e, PointerEvent::Position { .. })),
    );
    (events, sent)
}

/// The pointer events without the shapes' pixels.
fn summary(events: &[PointerEvent]) -> String {
    let names: Vec<String> = events
        .iter()
        .map(|e| match e {
            PointerEvent::Shape(s) => format!("Shape {}x{}", s.width, s.height),
            other => format!("{other:?}"),
        })
        .collect();
    names.join(", ")
}

/// The client is never pulled away from where it put its own pointer: every position the server
/// sends is one the client sent (an echo is not sent at all).
fn no_position_pulls_the_pointer_away(events: &[PointerEvent], sent: &[(u16, u16)]) {
    for event in events {
        if let PointerEvent::Position { x, y } = *event {
            assert!(
                sent.iter().any(|(sx, sy)| sx.abs_diff(x) <= 1 && sy.abs_diff(y) <= 1),
                "a position the client did not send: ({x}, {y})"
            );
        }
    }
}

async fn the_pointer_survives_a_drag(path: GraphicsPath) {
    limit(async {
        let desk = desk(PointerShapeKind::Color, false, None);
        let (events, sent) = drag_a_window(&desk, path).await;
        assert!(client_shows_a_pointer(&events), "{path:?}: the client shows a pointer after the drag: {}", summary(&events));
        assert!(!events.iter().any(|e| matches!(e, PointerEvent::Hidden)), "{path:?}: never hidden");
        no_position_pulls_the_pointer_away(&events, &sent);
    })
    .await;
}

#[tokio::test]
async fn the_pointer_survives_a_window_drag_with_bitmaps() {
    the_pointer_survives_a_drag(GraphicsPath::Bitmaps).await;
}

#[cfg(windows)]
#[tokio::test]
async fn the_pointer_survives_a_window_drag_with_h264() {
    the_pointer_survives_a_drag(GraphicsPath::H264).await;
}

#[cfg(windows)]
#[tokio::test]
async fn the_pointer_survives_a_window_drag_with_h264_over_udp() {
    the_pointer_survives_a_drag(GraphicsPath::H264OverUdp).await;
}

/// The capture stops reporting the pointer visible when the drag starts and never again, though
/// nothing hid it on purpose (the system says it is suppressed, on a machine without a mouse): the
/// client that keeps moving it must still see one.
async fn a_pointer_the_system_stops_drawing_still_shows(path: GraphicsPath) {
    limit(async {
        let suppressed = CursorState { visibility: CursorVisibility::Suppressed, has_shape: false, mouse_present: false };
        let desk = desk(PointerShapeKind::Color, true, Some(suppressed));
        let (events, sent) = drag_a_window(&desk, path).await;
        assert!(client_shows_a_pointer(&events), "{path:?}: the client shows a pointer after the drag: {}", summary(&events));
        no_position_pulls_the_pointer_away(&events, &sent);
    })
    .await;
}

/// What the Intel machine did (2026-12-12): during a window drag the capture reported the pointer
/// not visible while the system said it showed it, and it was not in the picture either. The
/// client keeps its pointer.
async fn a_pointer_the_capture_loses_while_the_system_shows_it_still_shows(path: GraphicsPath) {
    limit(async {
        let showing = CursorState { visibility: CursorVisibility::Showing, has_shape: true, mouse_present: true };
        let desk = desk(PointerShapeKind::Color, true, Some(showing));
        let (events, sent) = drag_a_window(&desk, path).await;
        assert!(client_shows_a_pointer(&events), "{path:?}: the client shows a pointer after the drag: {}", summary(&events));
        assert!(!events.iter().any(|e| matches!(e, PointerEvent::Hidden)), "{path:?}: never hidden: {}", summary(&events));
        no_position_pulls_the_pointer_away(&events, &sent);
    })
    .await;
}

#[tokio::test]
async fn a_pointer_the_capture_loses_while_the_system_shows_it_still_shows_with_bitmaps() {
    a_pointer_the_capture_loses_while_the_system_shows_it_still_shows(GraphicsPath::Bitmaps).await;
}

#[cfg(windows)]
#[tokio::test]
async fn a_pointer_the_capture_loses_while_the_system_shows_it_still_shows_with_h264_over_udp() {
    a_pointer_the_capture_loses_while_the_system_shows_it_still_shows(GraphicsPath::H264OverUdp).await;
}

/// A program hides the pointer during the drag and shows it again when the button is let go,
/// without a new shape: the client gets the last shape again.
#[tokio::test]
async fn a_pointer_a_program_shows_again_comes_back_with_its_shape() {
    limit(async {
        let hidden = CursorState { visibility: CursorVisibility::Hidden, has_shape: true, mouse_present: true };
        let desk = desk(PointerShapeKind::Color, true, Some(hidden));
        desk.lock().unwrap().show_on_release = true;
        let (events, _) = drag_a_window(&desk, GraphicsPath::Bitmaps).await;
        let after_hide = events.iter().skip_while(|e| !matches!(e, PointerEvent::Hidden)).skip(1);
        assert!(
            after_hide.filter(|e| matches!(e, PointerEvent::Shape(_))).count() == 1 && client_shows_a_pointer(&events),
            "hidden, then the shape again: {}",
            summary(&events)
        );
    })
    .await;
}

/// A program hides the pointer on purpose (a mouse installed): the client hides it too.
#[tokio::test]
async fn a_pointer_a_program_hides_is_hidden_on_the_client() {
    limit(async {
        let hidden = CursorState { visibility: CursorVisibility::Hidden, has_shape: true, mouse_present: true };
        let desk = desk(PointerShapeKind::Color, true, Some(hidden));
        let (events, sent) = drag_a_window(&desk, GraphicsPath::Bitmaps).await;
        assert!(!client_shows_a_pointer(&events), "the client hides its pointer: {}", summary(&events));
        no_position_pulls_the_pointer_away(&events, &sent);
    })
    .await;
}

#[tokio::test]
async fn a_pointer_the_system_stops_drawing_during_a_drag_still_shows_with_bitmaps() {
    a_pointer_the_system_stops_drawing_still_shows(GraphicsPath::Bitmaps).await;
}

#[cfg(windows)]
#[tokio::test]
async fn a_pointer_the_system_stops_drawing_during_a_drag_still_shows_with_h264_over_udp() {
    a_pointer_the_system_stops_drawing_still_shows(GraphicsPath::H264OverUdp).await;
}

/// Each kind of pointer shape the capture gives reaches the client as the same arrow, the right
/// way up, with its hot spot.
#[tokio::test]
async fn every_pointer_shape_kind_reaches_the_client_as_the_same_arrow() {
    limit(async {
        for kind in [PointerShapeKind::Color, PointerShapeKind::MaskedColor, PointerShapeKind::Monochrome] {
            let desk = desk(kind, false, None);
            let (events, _) = drag_a_window(&desk, GraphicsPath::Bitmaps).await;
            let Some(PointerEvent::Shape(shape)) = events.iter().find(|e| matches!(e, PointerEvent::Shape(_))) else {
                panic!("{kind:?}: no shape reached the client: {}", summary(&events))
            };
            assert_eq!((u32::from(shape.width), u32::from(shape.height)), (ARROW, ARROW), "{kind:?}");
            assert_eq!((u32::from(shape.hotspot_x), u32::from(shape.hotspot_y)), ARROW_HOT, "{kind:?}");
            for y in 0..ARROW {
                for x in 0..ARROW {
                    let alpha = shape.rgba[usize::try_from((y * ARROW + x) * 4 + 3).unwrap()];
                    let wanted = if in_arrow(x, y) { 0xFF } else { 0 };
                    assert_eq!(alpha, wanted, "{kind:?}: alpha at ({x}, {y})");
                }
            }
        }
    })
    .await;
}

// ---- The agent link (plan 6 task 4) --------------------------------------------------------------
//
// The screen behind an agent on a thread, linked to the server over in-memory pipes: what the
// service in session 0 will do with an agent in a Windows session.

use rmstsc_server::link::{Agent, AgentConnector, AgentServer, memory};

/// Starts an agent serving `screen` on a thread for each connection asked for.
fn agents_for(screen: Arc<dyn ScreenAccess>) -> impl AgentConnector {
    move || {
        let (service, agent, _cut) = memory::duplex();
        let server = AgentServer::new(screen.clone());
        std::thread::spawn(move || server.serve(agent));
        Ok(service)
    }
}

/// The server with `agent`'s screen as its display.
fn linked_server_config(agent: &Agent) -> impl FnOnce(&mut ServerConfig) + Send + 'static {
    let injected = InjectedScreen(Arc::new(agent.screen()));
    move |c: &mut ServerConfig| {
        c.display = DisplaySource::Injected(injected);
        c.inject_input = false;
    }
}

#[tokio::test]
async fn the_pattern_reaches_a_client_through_the_agent_link() {
    limit(async {
        let screen: Arc<dyn ScreenAccess> = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let agent = tokio::task::spawn_blocking(move || Agent::connect(agents_for(screen))).await.unwrap().unwrap();
        let server = spawn_server(linked_server_config(&agent)).await;

        // Bitmaps: the changed areas are copied over the link.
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
        assert_eq!(ServerStats::get(&server.stats.h264_frames), 0);
        c.close.cancel();
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);

        // H.264, encoded by OpenH264 on the agent, where our client decodes it (Windows).
        #[cfg(windows)]
        {
            let mut c = start_client(&h264_target(server.addr, &server), Limits::default());
            wait_for(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
            let mut moving = Vec::new();
            while moving.len() < 5 {
                wait_for(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
                if let Some(seen) = pattern_error(&c.framebuffer) {
                    moving.push(seen);
                }
            }
            assert!(ServerStats::get(&server.stats.h264_frames) >= 5, "the pattern came as H.264");
            let bars: Vec<u16> = moving.iter().map(|m| m.0).collect();
            assert!(bars.iter().any(|b| *b != bars[0]), "the bar moved: {bars:?}");
            for (bar, mean, block) in &moving {
                println!("through the agent link, bar at {bar}: mean error {mean:.2}, stripes {block:.2}");
                assert!(*mean <= 3.0, "the decoded picture is the pattern: mean error {mean:.2}");
            }
            c.close.cancel();
            assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
        }
        assert!(agent.is_linked(), "one agent served both sessions");
    })
    .await;
}

/// The pattern, whose capture stops answering while `stall` is set (as an agent that hangs).
struct StallingScreen {
    pattern: pattern::PatternScreen,
    stall: Arc<AtomicBool>,
}

struct StallingSource {
    inner: Box<dyn ScreenSource>,
    stall: Arc<AtomicBool>,
}

impl ScreenAccess for StallingScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        self.pattern.primary_output()
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(StallingSource { inner: self.pattern.open()?, stall: self.stall.clone() }))
    }

    fn display_state(&self) -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    fn wake_display(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn keep_display_on(&self) -> std::io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
}

impl ScreenSource for StallingSource {
    fn output(&self) -> OutputInfo {
        self.inner.output()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        while self.stall.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.inner.next_event(timeout)
    }

    fn has_image(&self) -> bool {
        self.inner.has_image()
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        self.inner.copy_to_memory(rects)
    }
}

#[tokio::test]
async fn a_slow_agent_does_not_stall_the_server() {
    limit(async {
        let stall = Arc::new(AtomicBool::new(false));
        let screen: Arc<dyn ScreenAccess> = Arc::new(StallingScreen { pattern: pattern::PatternScreen::new(WIDTH, HEIGHT), stall: stall.clone() });
        // Requests wait at most 1 s for their answers (3 s by default).
        let agent = tokio::task::spawn_blocking(move || Agent::connect_with_timeout(agents_for(screen), Duration::from_secs(1)))
            .await
            .unwrap()
            .unwrap();
        let server = spawn_server(linked_server_config(&agent)).await;
        let mut first = start_client(&target(server.addr, "user", "pass", server.sha256), Limits::default());
        wait_for(&mut first.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut first.rx, |e| matches!(e, SessionEvent::FrameReady)).await;

        // The agent stops answering; the capture thread waits on it.
        stall.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let started = Instant::now();
        first.close.cancel();
        let closed = timeout(Duration::from_secs(10), first.task).await.expect("the first client's disconnect is handled");
        assert_eq!(closed.unwrap(), StopReason::UserClosed);
        let left = started.elapsed();

        let started = Instant::now();
        let mut second = start_client(&target(server.addr, "user", "pass", server.sha256), Limits::default());
        timeout(Duration::from_secs(10), wait_for(&mut second.rx, |e| matches!(e, SessionEvent::Connected)))
            .await
            .expect("a second client connects while the agent does not answer");
        let connected = started.elapsed();
        println!("with the agent not answering: the first client left in {left:?}, the second connected in {connected:?}");
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 2);
        // Longer than a request's time limit: the silent link is given up, and the agents started
        // in its place do not answer either.
        tokio::time::sleep(Duration::from_millis(2500)).await;

        // The agent answers again (a new one: the silent link was given up): the picture comes back.
        stall.store(false, Ordering::SeqCst);
        timeout(Duration::from_secs(20), wait_for(&mut second.rx, |e| matches!(e, SessionEvent::FrameReady)))
            .await
            .expect("the picture comes back");
        second.close.cancel();
        assert_eq!(second.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}
