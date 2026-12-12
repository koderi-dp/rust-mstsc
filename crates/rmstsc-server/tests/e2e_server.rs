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
use rmstsc_session::{IronRdpEngine, InputHandle, Secret, SessionEvent, SessionInput, SharedFramebuffer, Supervisor, Target, input_channel};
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
/// stripes. `None` while the client's picture has no bar on its middle row.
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
/// [`BLINK`]: the case measured on a real host, where every blink cost two key frames.
struct BlinkScreen {
    blinks: Arc<AtomicU64>,
}

const BLINK: Duration = Duration::from_millis(400);
const BLINK_CURSOR: Rect = Rect { x: 400, y: 300, width: 2, height: 20 };
const PARKED_BAR: u16 = 700;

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

struct BlinkSource {
    blinks: Arc<AtomicU64>,
    /// When the cursor next changes; `None` before the first picture.
    next_at: Option<Instant>,
    on: bool,
}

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
