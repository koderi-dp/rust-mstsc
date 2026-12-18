//! End to end, the picture on streams of its own (plan 7, "A stream per frame"): our client's
//! engine with the own transport and a graphics sink against `rmstsc-server` with QUIC. The sink
//! here composes on the CPU into memory, so the picture can be compared with the one that came
//! through RDP's graphics channel. Windows only: elsewhere our client has no H.264 decoder and
//! the server sends bitmaps.
#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmstsc_resilience::{Backoff, Limits, ReconnectController, StopReason};
use rmstsc_server::{
    Authentication, CaptureError, Credentials, DisplaySource, DisplayState, FrameInfo, InjectedScreen, OutputInfo, OwnTransport, Rect,
    ScreenAccess, ScreenSource, Server, ServerConfig, ServerStats, SourceEvent, pattern,
};
use rmstsc_session::graphics::{Avc444Variant, Avc444View, Color, Picture, Point, Rect as SinkRect, Region};
use rmstsc_session::{GraphicsSink, GraphicsSinkFactory, IronRdpEngine, QuicOffer, Secret, SessionEvent, Supervisor, Target};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const WIDTH: u16 = 800;
const HEIGHT: u16 = 600;

static COUNTER: AtomicU64 = AtomicU64::new(0);

// ---- A sink that composes into memory ------------------------------------------------------------

/// What the sink composed: each surface's pixels (`0x00RRGGBB`), the mapped one, and counts.
#[derive(Default)]
struct Canvas {
    surfaces: HashMap<u16, (u16, u16, Vec<u32>)>,
    shown: Option<u16>,
    frames: u64,
    pictures: u64,
    /// Pictures for a surface the sink does not have, or larger than it.
    stray: u64,
    /// With [`ClockScreen`]: each frame that drew the counter, when it ended and the counter's
    /// value then (`None`: unreadable).
    stamps: Option<Vec<(Instant, Option<u64>)>>,
    /// The frame being drawn drew over the counter.
    counter_drawn: bool,
    /// Only the counter's strip is painted (composing the whole picture of every frame is slow in
    /// a debug build).
    counter_only: bool,
}

impl Canvas {
    /// The mapped surface's size and pixels.
    fn picture(&self) -> Option<(u16, u16, Vec<u32>)> {
        self.surfaces.get(&self.shown?).cloned()
    }
}

type SharedCanvas = Arc<Mutex<Canvas>>;

struct CanvasSink(SharedCanvas);

/// MS-RDPEGFX's conversion of AVC420 pictures: BT.709, full range.
fn rgb(y: u8, u: u8, v: u8) -> u32 {
    let (y, u, v) = (f32::from(y), f32::from(u) - 128.0, f32::from(v) - 128.0);
    let clamp = |c: f32| c.round().clamp(0.0, 255.0) as u32;
    let r = clamp(y + 1.5748 * v);
    let g = clamp(y - 0.1873 * u - 0.4681 * v);
    let b = clamp(y + 1.8556 * u);
    (r << 16) | (g << 8) | b
}

impl CanvasSink {
    /// `rect` of `picture` (from `from` of the picture) onto `surface`.
    fn paint(&self, surface: u16, picture: &Picture<'_>, rect: SinkRect, from: (u16, u16)) {
        let mut canvas = self.0.lock().unwrap();
        canvas.pictures += 1;
        let Picture::Planes(planes) = picture else {
            canvas.stray += 1;
            return;
        };
        let Some(&(w, h, _)) = canvas.surfaces.get(&surface) else {
            canvas.stray += 1;
            return;
        };
        if rect.right > w || rect.bottom > h {
            canvas.stray += 1;
        }
        let Some((_, _, pixels)) = canvas.surfaces.get_mut(&surface) else { return };
        for y in rect.top..rect.bottom.min(h) {
            let py = usize::from(y - rect.top + from.1);
            let (Some(luma), Some(u), Some(v)) = (planes.luma_row(py), planes.u_row(py / 2), planes.v_row(py / 2)) else { continue };
            for x in rect.left..rect.right.min(w) {
                let px = usize::from(x - rect.left + from.0);
                if let (Some(&l), Some(&u), Some(&v)) = (luma.get(px), u.get(px / 2), v.get(px / 2)) {
                    pixels[usize::from(y) * usize::from(w) + usize::from(x)] = rgb(l, u, v);
                }
            }
        }
    }
}

impl GraphicsSink for CanvasSink {
    fn reset(&mut self, _: u16, _: u16) {
        let mut canvas = self.0.lock().unwrap();
        canvas.surfaces.clear();
        canvas.shown = None;
    }
    fn restart(&mut self) {
        self.reset(0, 0);
    }
    fn create_surface(&mut self, surface: u16, width: u16, height: u16) {
        let pixels = vec![0; usize::from(width) * usize::from(height)];
        self.0.lock().unwrap().surfaces.insert(surface, (width, height, pixels));
    }
    fn delete_surface(&mut self, surface: u16) {
        self.0.lock().unwrap().surfaces.remove(&surface);
    }
    fn map_surface(&mut self, surface: u16, _: u32, _: u32) {
        self.0.lock().unwrap().shown = Some(surface);
    }
    fn map_surface_scaled(&mut self, surface: u16, _: u32, _: u32, _: u32, _: u32) {
        self.0.lock().unwrap().shown = Some(surface);
    }
    fn upload_rgba(&mut self, surface: u16, dest: SinkRect, rgba: &[u8]) {
        let mut canvas = self.0.lock().unwrap();
        let Some((w, h, pixels)) = canvas.surfaces.get_mut(&surface) else { return };
        let (w, h) = (*w, *h);
        let row = usize::from(dest.right - dest.left);
        for y in dest.top..dest.bottom.min(h) {
            for x in dest.left..dest.right.min(w) {
                let i = (usize::from(y - dest.top) * row + usize::from(x - dest.left)) * 4;
                if let Some(p) = rgba.get(i..i + 3) {
                    pixels[usize::from(y) * usize::from(w) + usize::from(x)] = (u32::from(p[0]) << 16) | (u32::from(p[1]) << 8) | u32::from(p[2]);
                }
            }
        }
    }
    fn invalidate(&mut self, _: u16, _: SinkRect) {}
    fn write_alpha(&mut self, _: u16, _: SinkRect, _: &[u8]) {}
    fn solid_fill(&mut self, surface: u16, color: Color, rects: &[SinkRect]) {
        let mut canvas = self.0.lock().unwrap();
        let Some((w, h, pixels)) = canvas.surfaces.get_mut(&surface) else { return };
        let (w, h) = (*w, *h);
        let c = (u32::from(color.r) << 16) | (u32::from(color.g) << 8) | u32::from(color.b);
        for r in rects {
            for y in r.top..r.bottom.min(h) {
                for x in r.left..r.right.min(w) {
                    pixels[usize::from(y) * usize::from(w) + usize::from(x)] = c;
                }
            }
        }
    }
    fn surface_to_surface(&mut self, _: u16, _: SinkRect, _: u16, _: &[Point]) {}
    fn surface_to_cache(&mut self, _: u16, _: SinkRect, _: u16) {}
    fn cache_to_surface(&mut self, _: u16, _: u16, _: &[Point]) {}
    fn evict(&mut self, _: u16) {}
    fn avc420(&mut self, surface: u16, picture: Picture<'_>, regions: &[Region]) {
        if regions.iter().any(|r| r.rect.bottom > STRIP.1 && r.rect.left < STRIP.0) {
            self.0.lock().unwrap().counter_drawn = true;
        }
        let counter_only = self.0.lock().unwrap().counter_only;
        for region in regions {
            let mut rect = region.rect;
            if counter_only {
                rect.top = rect.top.max(STRIP.1);
                rect.right = rect.right.min(STRIP.0);
                if rect.top >= rect.bottom || rect.left >= rect.right {
                    continue;
                }
            }
            self.paint(surface, &picture, rect, (rect.left, rect.top));
        }
    }
    fn avc420_at(&mut self, surface: u16, picture: Picture<'_>, dest: SinkRect) {
        self.paint(surface, &picture, dest, (0, 0));
    }
    fn avc444(&mut self, _: u16, _: Avc444Variant, _: Option<Avc444View<'_>>, _: Option<Avc444View<'_>>) {
        self.0.lock().unwrap().stray += 1;
    }
    fn start_frame(&mut self) {}
    fn end_frame(&mut self) {
        let mut canvas = self.0.lock().unwrap();
        canvas.frames += 1;
        if std::mem::take(&mut canvas.counter_drawn) && canvas.stamps.is_some() {
            let value = canvas.picture().and_then(|(w, _, pixels)| read_counter(w, &pixels));
            canvas.stamps.as_mut().unwrap().push((Instant::now(), value));
        }
    }
}

// ---- The server and the client ---------------------------------------------------------------------

struct TestServer {
    tcp: SocketAddr,
    quic: SocketAddr,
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

fn localhost(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// The server on 127.0.0.1 with TCP and QUIC, showing `screen`, for "user"/"pass".
async fn spawn_server(screen: Arc<dyn ScreenAccess>, tweak: impl FnOnce(&mut ServerConfig) + Send + 'static) -> TestServer {
    let dir = std::env::temp_dir().join(format!("rmstsc-server-e2e-frames-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let mut config = ServerConfig::new(0, dir.clone());
    config.listen = vec![localhost(0)];
    config.authentication = Authentication::FixedForTests {
        accounts: vec![Credentials { username: "user".to_owned(), password: "pass".to_owned(), domain: None }],
        allowed_user: Some("user".to_owned()),
    };
    config.display = DisplaySource::Injected(InjectedScreen(screen));
    config.inject_input = false;
    config.own_transport = Some(OwnTransport::new(vec![localhost(0)]));
    tweak(&mut config);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("rmstsc-server-under-test".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let server = Server::bind(config).await.unwrap();
                let _ = ready_tx.send((server.local_addrs()[0], server.quic_addrs()[0], server.certificate_sha256(), server.stats()));
                tokio::select! {
                    r = server.run() => r.unwrap(),
                    _ = shutdown_rx => {}
                }
            });
        })
        .unwrap();
    let (tcp, quic, sha256, stats) = ready_rx.await.unwrap();
    TestServer { tcp, quic, sha256, stats, dir, shutdown: Some(shutdown) }
}

/// H.264, the own transport when `own`, and a sink composing into `canvas` when given.
fn target(server: &TestServer, own: bool, canvas: Option<&SharedCanvas>) -> Target {
    Target {
        host: server.tcp.ip().to_string(),
        port: server.tcp.port(),
        username: "user".to_owned(),
        domain: None,
        password: Secret::new("pass".to_owned()),
        width: WIDTH,
        height: HEIGHT,
        accept_invalid_certificate: false,
        allow_tls_only: false,
        pinned_cert_sha256: Some(server.sha256),
        ask_about_certificate: false,
        silence_timeout: None,
        scale_factor: None,
        sound: false,
        clipboard: None,
        udp: None,
        h264: true,
        decode: rmstsc_session::H264Decode::Cpu,
        graphics: canvas.cloned().map(|canvas| GraphicsSinkFactory::new(move || Box::new(CanvasSink(canvas.clone())))),
        own_transport: own.then_some(QuicOffer { port: server.quic.port() }),
    }
}

struct Client {
    close: CancellationToken,
    task: tokio::task::JoinHandle<StopReason>,
}

/// Our client, once connected; its events are drained from then on.
async fn connect(target: &Target) -> Client {
    connect_with(target, |e| e).await
}

async fn connect_with(target: &Target, tweak: impl FnOnce(IronRdpEngine) -> IronRdpEngine) -> Client {
    let engine = tweak(IronRdpEngine::new(target).unwrap());
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()));
    let (tx, mut rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    loop {
        match rx.recv().await {
            Some(SessionEvent::Connected) => break,
            Some(SessionEvent::Stopped(why)) => panic!("stopped: {why:?}"),
            Some(_) => {}
            None => panic!("the events ended before the connection"),
        }
    }
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    Client { close, task }
}

async fn stop(c: Client) {
    c.close.cancel();
    assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
}

async fn limit<F: std::future::Future>(f: F) -> F::Output {
    timeout(Duration::from_secs(120), f).await.expect("test timed out")
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    let started = Instant::now();
    while !check() {
        assert!(started.elapsed() < Duration::from_secs(20), "{what}: not within 20 s");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn get(counter: &AtomicU64) -> u64 {
    ServerStats::get(counter)
}

/// The largest difference of one colour channel.
fn distance(a: u32, b: u32) -> u32 {
    let channel = |v: u32, shift: u32| (v >> shift) & 0xFF;
    [0, 8, 16].iter().map(|s| channel(a, *s).abs_diff(channel(b, *s))).max().unwrap_or(0)
}

/// Where the pattern's bar is in `pixels`, by the middle row.
fn bar_of(pixels: &[u32]) -> Option<u16> {
    let row = &pixels[usize::from(HEIGHT / 2) * usize::from(WIDTH)..][..usize::from(WIDTH)];
    u16::try_from((0..row.len()).find(|x| distance(row[*x], pattern::BAR) <= 24)?).ok()
}

// ---- The picture ---------------------------------------------------------------------------------

/// The still pattern as the client's sink composed it, once the sharp pass after the motion has
/// been shown; with `own`, through frame streams (none of the frames after the move in RDP's
/// channel). The encoder is the GPU's with `gpu`.
async fn still_pattern(own: bool, gpu: bool) -> Vec<u32> {
    let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
    let server = spawn_server(screen.clone(), move |c| {
        if gpu {
            c.encoder = rmstsc_server::h264::EncoderPreference::HardwareOnly;
        }
    })
    .await;
    let canvas = SharedCanvas::default();
    let c = connect(&target(&server, own, Some(&canvas))).await;
    let stats = server.stats.clone();
    if own {
        eventually("frames on streams", || get(&stats.h264_stream_frames) >= 5).await;
    } else {
        eventually("frames in RDP's channel", || get(&stats.h264_rdp_frames) >= 5).await;
    }
    screen.motion().store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let sharp = get(&stats.h264_sharp_frames);
    eventually("a sharp pass after the motion stopped", || get(&stats.h264_sharp_frames) > sharp).await;
    // Nothing more is sent once the picture is sharp and still; it has arrived when it is shown.
    let mut last = get(&stats.h264_frames);
    loop {
        tokio::time::sleep(Duration::from_millis(700)).await;
        let now = get(&stats.h264_frames);
        if now == last {
            break;
        }
        last = now;
    }
    if own {
        eventually("every frame on a stream reported", || get(&stats.stream_frames_shown) + get(&stats.stream_frames_dropped) == get(&stats.h264_stream_frames))
            .await;
    }
    let (w, h, pixels) = canvas.lock().unwrap().picture().expect("a picture");
    assert_eq!((w, h), (WIDTH, HEIGHT));
    assert_eq!(canvas.lock().unwrap().stray, 0, "no picture for a surface the sink does not have");
    println!(
        "own {own}, gpu {gpu}: {} frames in RDP's channel, {} on streams ({} shown, {} dropped), {} key frames",
        get(&stats.h264_rdp_frames),
        get(&stats.h264_stream_frames),
        get(&stats.stream_frames_shown),
        get(&stats.stream_frames_dropped),
        get(&stats.h264_key_frames)
    );
    if own {
        assert!(get(&stats.h264_stream_frames) >= 5);
        assert_eq!(get(&stats.stream_frames_dropped), 0, "every frame on a stream shown");
    } else {
        assert_eq!(get(&stats.h264_stream_frames), 0);
    }
    stop(c).await;
    pixels
}

/// Compares the picture through frame streams with the one through RDP's channel where the
/// pattern is the same in both (the bar may have stopped elsewhere).
fn compare(own: &[u32], rdp: &[u32], what: &str) {
    let (bar_own, bar_rdp) = (bar_of(own).expect("the bar, own"), bar_of(rdp).expect("the bar, RDP"));
    let (mut sum, mut count, mut worst) = (0u64, 0u64, 0u32);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            if pattern::screen_pixel(bar_own, x, y) != pattern::screen_pixel(bar_rdp, x, y) {
                continue;
            }
            let i = usize::from(y) * usize::from(WIDTH) + usize::from(x);
            let d = distance(own[i], rdp[i]);
            sum += u64::from(d);
            worst = worst.max(d);
            count += 1;
        }
    }
    let mean = sum as f64 / count as f64;
    println!("{what}: {count} still pixels compared, mean difference {mean:.3}, largest {worst}");
    assert!(count > u64::from(WIDTH) * u64::from(HEIGHT) / 2, "most of the picture is still in both");
    assert!(mean <= 0.5, "{what}: the picture through frame streams is the one through RDP's channel: mean difference {mean:.3}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pattern_reaches_the_sink_through_frame_streams() {
    limit(async {
        let rdp = still_pattern(false, false).await;
        let own = still_pattern(true, false).await;
        compare(&own, &rdp, "OpenH264");
        match rmstsc_server::h264::hardware_encoder_available(u32::from(WIDTH), u32::from(HEIGHT)) {
            Ok(()) => {
                let rdp = still_pattern(false, true).await;
                let own = still_pattern(true, true).await;
                compare(&own, &rdp, "GPU encoder");
            }
            Err(why) => eprintln!("SKIPPED the GPU encoder: none here: {why}"),
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_picture_data_travels_in_rdps_graphics_channel_on_the_own_carrier() {
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let server = spawn_server(screen.clone(), |_| {}).await;
        let canvas = SharedCanvas::default();
        let c = connect(&target(&server, true, Some(&canvas))).await;
        let stats = server.stats.clone();
        eventually("frames on streams", || get(&stats.h264_stream_frames) >= 3).await;
        let (rdp_frames, rdp_bytes, streams, shown) =
            (get(&stats.h264_rdp_frames), get(&stats.h264_rdp_bytes), get(&stats.h264_stream_bytes), canvas.lock().unwrap().frames);
        // The bar keeps moving for a second.
        tokio::time::sleep(Duration::from_secs(1)).await;
        println!(
            "before the move to streams: {rdp_frames} frames, {rdp_bytes} bytes in RDP's channel; in a second after: {} bytes on streams, {} frames shown",
            get(&stats.h264_stream_bytes) - streams,
            canvas.lock().unwrap().frames - shown
        );
        assert_eq!((get(&stats.h264_rdp_frames), get(&stats.h264_rdp_bytes)), (rdp_frames, rdp_bytes), "nothing more in RDP's channel");
        assert!(get(&stats.h264_stream_bytes) > streams, "the picture goes on streams");
        assert!(canvas.lock().unwrap().frames >= shown + 10, "and the client shows it");
        assert_eq!(get(&stats.quic_feedback_streams), 1);
        stop(c).await;
    })
    .await;
}

/// The client's hello comes late: the first frames go in RDP's channel, and once every one of them
/// is acknowledged the frames move to streams, starting with a key frame, and the picture goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_move_from_rdps_channel_to_streams_when_the_hellos_come_late() {
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let server = spawn_server(screen.clone(), |_| {}).await;
        let canvas = SharedCanvas::default();
        let c = connect_with(&target(&server, true, Some(&canvas)), |e| e.with_hello_reply_delay(Duration::from_millis(1500))).await;
        let stats = server.stats.clone();
        eventually("frames in RDP's channel", || get(&stats.h264_rdp_frames) >= 5).await;
        assert_eq!(get(&stats.h264_stream_frames), 0);
        eventually("frames on streams", || get(&stats.stream_frames_shown) >= 10).await;
        let rdp = get(&stats.h264_rdp_frames);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(get(&stats.h264_rdp_frames), rdp, "none in RDP's channel after the move");
        assert_eq!(get(&stats.stream_frames_dropped), 0);
        assert_eq!(canvas.lock().unwrap().stray, 0);
        println!("{rdp} frames in RDP's channel, then {} on streams", get(&stats.h264_stream_frames));
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_without_composition_keeps_h264_in_rdp() {
    limit(async {
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let server = spawn_server(screen, |_| {}).await;
        let c = connect(&target(&server, true, None)).await;
        let stats = server.stats.clone();
        eventually("the hellos", || get(&stats.quic_hellos_received) == 1).await;
        eventually("frames in RDP's channel", || get(&stats.h264_rdp_frames) >= 10).await;
        assert_eq!(get(&stats.h264_stream_frames), 0, "no frame on a stream");
        assert_eq!(get(&stats.quic_feedback_streams), 0);
        stop(c).await;
    })
    .await;
}

// ---- Blinks ----------------------------------------------------------------------------------------

/// A still desktop (the pattern's, its bar parked) with a text cursor that blinks every
/// [`BLINK`], as in plan 5's test.
struct BlinkScreen {
    blinks: Arc<AtomicU64>,
}

const BLINK: Duration = Duration::from_millis(400);
const BLINK_CURSOR: Rect = Rect { x: 400, y: 300, width: 2, height: 20 };
const PARKED_BAR: u16 = 700;

fn output() -> OutputInfo {
    OutputInfo { name: "FAKE".to_owned(), width: u32::from(WIDTH), height: u32::from(HEIGHT), left: 0, top: 0, desktop: (0, 0, u32::from(WIDTH), u32::from(HEIGHT)) }
}

impl ScreenAccess for BlinkScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(output())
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
    next_at: Option<Instant>,
    on: bool,
}

impl ScreenSource for BlinkSource {
    fn output(&self) -> OutputInfo {
        output()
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
        let cursor =
            |x: u32, y: u32| self.on && (BLINK_CURSOR.x..BLINK_CURSOR.right()).contains(&x) && (BLINK_CURSOR.y..BLINK_CURSOR.bottom()).contains(&y);
        Ok(rects
            .iter()
            .map(|r| r.clip(u32::from(WIDTH), u32::from(HEIGHT)))
            .map(|r| {
                (r.y..r.bottom())
                    .flat_map(|y| (r.x..r.right()).map(move |x| (x, y)))
                    .flat_map(|(x, y)| {
                        let pixel = if cursor(x, y) { 0 } else { pattern::screen_pixel(PARKED_BAR, u16::try_from(x).unwrap(), u16::try_from(y).unwrap()) };
                        let [_, r, g, b] = pixel.to_be_bytes();
                        [b, g, r, 0xFF]
                    })
                    .collect()
            })
            .collect())
    }
}

/// Plan 5's blinking cursor, on frame streams: each blink one small sharp frame, no key frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ten_blinks_are_ten_small_frames() {
    limit(async {
        let blinks = Arc::new(AtomicU64::new(0));
        let server = spawn_server(Arc::new(BlinkScreen { blinks: blinks.clone() }), |_| {}).await;
        let canvas = SharedCanvas::default();
        let c = connect(&target(&server, true, Some(&canvas))).await;
        let stats = server.stats.clone();
        eventually("the whole picture on a stream", || get(&stats.stream_frames_shown) >= 1).await;
        // From here every frame goes on a stream.
        let (keys, frames, bytes, rdp, sharp) =
            (get(&stats.h264_key_frames), get(&stats.h264_stream_frames), get(&stats.h264_bytes), get(&stats.h264_rdp_frames), get(&stats.h264_sharp_frames));
        let blinks_before = blinks.load(Ordering::SeqCst);
        eventually("10 blinks", || blinks.load(Ordering::SeqCst) >= blinks_before + 10).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let keys = get(&stats.h264_key_frames) - keys;
        let frames = get(&stats.h264_stream_frames) - frames;
        let bytes = get(&stats.h264_bytes) - bytes;
        let sharp = get(&stats.h264_sharp_frames) - sharp;
        println!("{frames} frames on streams for {} blinks, {keys} key frames, {bytes} bytes, {sharp} sharp", blinks.load(Ordering::SeqCst) - blinks_before);
        assert_eq!(keys, 0, "a blink is no key frame");
        assert!((10..=12).contains(&frames), "one frame per blink: {frames}");
        assert_eq!(sharp, frames, "every frame sharp");
        assert!(bytes <= frames * 512, "a blink costs a small frame: {bytes} bytes in {frames} frames");
        assert_eq!(get(&stats.h264_rdp_frames), rdp, "none in RDP's channel");
        eventually("every blink reported shown", || get(&stats.stream_frames_shown) + get(&stats.stream_frames_dropped) == get(&stats.h264_stream_frames)).await;
        assert_eq!(get(&stats.stream_frames_dropped), 0);
        stop(c).await;
    })
    .await;
}

// ---- A resolution change: a new graphics epoch -----------------------------------------------------

/// A display whose mode the test changes (as plan 5's test has it): width, height and the one
/// colour (BGRX) it shows.
#[derive(Clone)]
struct ModeScreen(Arc<Mutex<(u32, u32, [u8; 4])>>);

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

/// Waits until the sink shows `width` x `height`, (nearly) all `colour` (BGRX).
async fn shows(canvas: &SharedCanvas, width: u16, height: u16, colour: [u8; 4]) {
    let wanted = u32::from_be_bytes([0, colour[2], colour[1], colour[0]]);
    eventually(&format!("the sink shows {width} x {height}"), || {
        canvas.lock().unwrap().picture().is_some_and(|(w, h, pixels)| {
            (w, h) == (width, height) && pixels.iter().filter(|p| distance(**p, wanted) <= 8).count() * 100 >= pixels.len() * 99
        })
    })
    .await;
}

/// The server's display changes its resolution: the surface is made again in RDP's channel (a
/// new graphics epoch), and the frames on streams that follow are drawn on the new surface only,
/// none on a surface that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolution_change_starts_a_new_epoch_and_frames_follow_it() {
    limit(async {
        let first = [0x30, 0x60, 0x90, 0xFF];
        let screen = ModeScreen(Arc::new(Mutex::new((u32::from(WIDTH), u32::from(HEIGHT), first))));
        let server = spawn_server(Arc::new(screen.clone()), |_| {}).await;
        let canvas = SharedCanvas::default();
        let c = connect(&target(&server, true, Some(&canvas))).await;
        let stats = server.stats.clone();
        eventually("a frame on a stream", || get(&stats.stream_frames_shown) >= 1).await;
        shows(&canvas, WIDTH, HEIGHT, first).await;
        let (surfaces, streams, rdp) = (get(&stats.h264_surfaces_created), get(&stats.h264_stream_frames), get(&stats.h264_rdp_frames));

        let other = [0xC0, 0x40, 0x20, 0xFF];
        screen.set(1024, 768, other);
        shows(&canvas, 1024, 768, other).await;
        screen.set(768, 1024, first);
        shows(&canvas, 768, 1024, first).await;
        println!(
            "surfaces {surfaces} -> {}, frames on streams {streams} -> {} ({} shown, {} dropped), in RDP's channel {rdp} -> {}",
            get(&stats.h264_surfaces_created),
            get(&stats.h264_stream_frames),
            get(&stats.stream_frames_shown),
            get(&stats.stream_frames_dropped),
            get(&stats.h264_rdp_frames)
        );
        assert_eq!(get(&stats.h264_surfaces_created), surfaces + 2, "a surface for each mode");
        assert!(get(&stats.h264_stream_frames) > streams, "the new modes' pictures came on streams");
        assert_eq!(get(&stats.h264_rdp_frames), rdp, "none in RDP's channel");
        assert_eq!(canvas.lock().unwrap().stray, 0, "no picture for a surface that is gone or of another size");
        assert_eq!(get(&stats.sessions_started), 1, "the same session, reactivated");
        stop(c).await;
    })
    .await;
}

// ---- After a stall, one fresh frame ---------------------------------------------------------------

/// Where the counter's strip starts: its blocks lie left of `.0`, below `.1`.
const STRIP: (u16, u16) = (COUNTER_BITS * COUNTER_BLOCK, HEIGHT - COUNTER_BLOCK);
const COUNTER_BITS: u16 = 16;
const COUNTER_BLOCK: u16 = 32;

/// The counter's value in a picture `width` wide, when every block is plainly black or white.
fn read_counter(width: u16, pixels: &[u32]) -> Option<u64> {
    let mut value = 0;
    for bit in 0..COUNTER_BITS {
        let (x, y) = (bit * COUNTER_BLOCK + COUNTER_BLOCK / 2, STRIP.1 + COUNTER_BLOCK / 2);
        let pixel = *pixels.get(usize::from(y) * usize::from(width) + usize::from(x))?;
        if distance(pixel, 0xFF_FFFF) <= 48 {
            value |= 1 << bit;
        } else if distance(pixel, 0) > 48 {
            return None;
        }
    }
    Some(value)
}

/// The moving pattern with a counter along the bottom: the number of the picture in sixteen black
/// or white blocks. The picture moves on with the clock, as the pattern's does; when each one was
/// captured is noted, so the client's sink can tell a shown frame's age. With `noise`, an area of
/// that size in the middle is new noise in every picture, which no encoder makes small.
#[derive(Clone, Default)]
struct ClockScreen {
    captured: Arc<Mutex<HashMap<u64, Instant>>>,
    noise: Option<(u16, u16)>,
    /// A grain (see [`grain_amplitude`]) over the whole picture, new in every picture: the whole screen moves,
    /// and how large a frame is depends on the quantiser.
    grain: bool,
}

/// Where the noise lies, for a size.
fn noise_rect((width, height): (u16, u16)) -> Rect {
    Rect::new(u32::from((WIDTH - width) / 2), u32::from((HEIGHT - height) / 2), u32::from(width), u32::from(height))
}

impl ClockScreen {
    fn captured(&self, number: u64) -> Option<Instant> {
        self.captured.lock().unwrap().get(&number).copied()
    }
}

impl ScreenAccess for ClockScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(output())
    }
    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(ClockSource { captured: self.captured.clone(), noise: self.noise.map(noise_rect), grain: self.grain, started: Instant::now(), number: 0 }))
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

/// The grain's amplitude: each pixel goes up to this much lighter or darker, by bands of 16 rows
/// from 4 to 48 (so the frames shrink step by step as the quantiser rises, not all at once).
fn grain_amplitude(y: u32) -> i16 {
    4 + i16::try_from((y / 16) % 12).unwrap() * 4
}
/// The grain's table: four screens' worth of offsets. Picture `n` reads it from an offset of its
/// own, so one picture's grain is another's moved by a random distance, too far for an encoder to
/// find (a hash per pixel is too slow in a debug build).
const GRAIN_TABLE: usize = 4 * WIDTH as usize * HEIGHT as usize;

fn grain_table() -> &'static [i16] {
    static TABLE: std::sync::OnceLock<Vec<i16>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut h: u64 = 0x2545_F491_4F6C_DD1D;
        (0..GRAIN_TABLE)
            .map(|_| {
                h ^= h << 13;
                h ^= h >> 7;
                h ^= h << 17;
                i16::try_from(h >> 56).unwrap() - 128
            })
            .collect()
    })
}

struct ClockSource {
    captured: Arc<Mutex<HashMap<u64, Instant>>>,
    noise: Option<Rect>,
    grain: bool,
    started: Instant,
    /// The picture the capture has; 0 before the first.
    number: u64,
}

impl ClockSource {
    fn bar(&self, number: u64) -> Rect {
        Rect::new(u32::from(pattern::bar_x(number, WIDTH)), 0, u32::from(pattern::BAR_WIDTH), u32::from(HEIGHT))
    }

    /// A cheap hash of the place and the picture's number.
    fn hash(&self, x: u16, y: u16) -> u32 {
        let mut h = (u64::from(x) << 32 | u64::from(y) << 16) ^ self.number.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h = (h ^ (h >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        u32::try_from((h ^ (h >> 32)) & 0xFF_FFFF).unwrap()
    }

    /// `r` of the picture with the grain over it, as BGRA.
    fn grain_rect(&self, r: Rect) -> Vec<u8> {
        let table = grain_table();
        let key = usize::try_from(self.number.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40).unwrap() % GRAIN_TABLE;
        let mut out = Vec::with_capacity(usize::try_from(r.width * r.height * 4).unwrap());
        for y in r.y..r.bottom() {
            let amplitude = grain_amplitude(y);
            for x in r.x..r.right() {
                let base = self.pixel(x as u16, y as u16);
                let g = if y >= u32::from(STRIP.1) && x < u32::from(STRIP.0) { 0 } else { table[(y as usize * usize::from(WIDTH) + x as usize + key) % GRAIN_TABLE] * amplitude / 128 };
                let channel = |shift: u32| ((base >> shift) & 0xFF) as i16;
                let add = |c: i16| (c + g).clamp(0, 255) as u8;
                out.extend_from_slice(&[add(channel(0)), add(channel(8)), add(channel(16)), 0xFF]);
            }
        }
        out
    }

    fn pixel(&self, x: u16, y: u16) -> u32 {
        if y >= STRIP.1 && x < STRIP.0 {
            if self.number >> (x / COUNTER_BLOCK) & 1 == 1 { 0xFF_FFFF } else { 0 }
        } else if self.noise.is_some_and(|n| (n.x..n.right()).contains(&u32::from(x)) && (n.y..n.bottom()).contains(&u32::from(y))) {
            self.hash(x, y)
        } else {
            pattern::screen_pixel(pattern::bar_x(self.number, WIDTH), x, y)
        }
    }
}

impl ScreenSource for ClockSource {
    fn output(&self) -> OutputInfo {
        output()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        let due = |n: u64| self.started + pattern::FRAME_INTERVAL * u32::try_from(n).unwrap();
        if self.number > 0 {
            let next = due(self.number);
            let now = Instant::now();
            if now < next {
                std::thread::sleep((next - now).min(timeout));
                if Instant::now() < next {
                    return Ok(SourceEvent::NoChange);
                }
            }
        }
        let before = self.number;
        let number = 1 + u64::try_from(self.started.elapsed().as_millis() / pattern::FRAME_INTERVAL.as_millis()).unwrap();
        self.number = number;
        self.captured.lock().unwrap().insert(number, Instant::now());
        // The whole picture first, and every time with the grain.
        let dirty = if before == 0 || self.grain {
            vec![Rect::new(0, 0, u32::from(WIDTH), u32::from(HEIGHT))]
        } else {
            let mut dirty = vec![self.bar(before), self.bar(number), Rect::new(0, u32::from(STRIP.1), u32::from(STRIP.0), u32::from(COUNTER_BLOCK))];
            dirty.extend(self.noise);
            dirty
        };
        Ok(SourceEvent::Frame(FrameInfo { desktop_updated: true, dirty, ..FrameInfo::default() }))
    }

    fn has_image(&self) -> bool {
        self.number > 0
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        if self.grain {
            return Ok(rects.iter().map(|r| self.grain_rect(r.clip(u32::from(WIDTH), u32::from(HEIGHT)))).collect());
        }
        Ok(rects
            .iter()
            .map(|r| r.clip(u32::from(WIDTH), u32::from(HEIGHT)))
            .map(|r| {
                (r.y..r.bottom())
                    .flat_map(|y| (r.x..r.right()).map(move |x| (x, y)))
                    .flat_map(|(x, y)| {
                        let [_, r, g, b] = self.pixel(u16::try_from(x).unwrap(), u16::try_from(y).unwrap()).to_be_bytes();
                        [b, g, r, 0xFF]
                    })
                    .collect()
            })
            .collect())
    }
}

/// The clock screen's server, and our client with frame streams through the UDP relay; the
/// sink's counter readings are kept.
async fn clock_session(noise: Option<(u16, u16)>) -> (ClockScreen, TestServer, rmstsc_chaos::UdpChaos, SharedCanvas, Client) {
    clock_session_of(ClockScreen { noise, ..ClockScreen::default() }, false).await
}

/// [`clock_session`] with `screen`; for the rate tests (`rate`) with the GPU's encoder, the
/// relay's round trip of [`RATE_ROUND_TRIP`] from the start, and only the counter painted.
async fn clock_session_of(screen: ClockScreen, rate: bool) -> (ClockScreen, TestServer, rmstsc_chaos::UdpChaos, SharedCanvas, Client) {
    let server = spawn_server(Arc::new(screen.clone()), move |c| {
        if rate {
            c.encoder = rmstsc_server::h264::EncoderPreference::HardwareOnly;
        }
    })
    .await;
    let relay = rmstsc_chaos::UdpChaos::start(server.quic).await.unwrap();
    relay.set_follow_client_moves(true);
    let canvas = SharedCanvas::default();
    canvas.lock().unwrap().stamps = Some(Vec::new());
    if rate {
        canvas.lock().unwrap().counter_only = true;
        relay.set_delay(RATE_ROUND_TRIP / 2, RATE_ROUND_TRIP / 2);
    }
    let target = Target { own_transport: Some(QuicOffer { port: relay.addr().port() }), ..target(&server, true, Some(&canvas)) };
    let c = connect(&target).await;
    eventually("frames on streams shown", || get(&server.stats.stream_frames_shown) >= 10).await;
    (screen, server, relay, canvas, c)
}

/// The counter readings shown after `from`.
fn stamps_after(canvas: &SharedCanvas, from: Instant) -> Vec<(Instant, u64)> {
    canvas.lock().unwrap().stamps.as_ref().unwrap().iter().filter(|(at, _)| *at > from).filter_map(|(at, n)| Some((*at, (*n)?))).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_the_link_is_silent_nothing_is_encoded() {
    limit(async {
        let (_screen, server, relay, _canvas, c) = clock_session(None).await;
        let stats = server.stats.clone();
        let before = get(&stats.h264_frames);
        relay.set_silence(true);
        let cut = Instant::now();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let early = get(&stats.h264_frames);
        tokio::time::sleep(Duration::from_secs(3).saturating_sub(cut.elapsed())).await;
        let late = get(&stats.h264_frames);
        relay.set_silence(false);
        println!("frames encoded in the first 400 ms of silence: {}, in the rest of the 3 s: {}", early - before, late - early);
        assert_eq!(late, early, "nothing is encoded once the frames in flight are stale");
        assert!(early - before <= 4, "at most the frames the client had room for: {}", early - before);
        eventually("the picture goes on", || get(&stats.h264_frames) > late + 5).await;
        assert_eq!(get(&stats.sessions_started), 1);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_silence_one_restart_frame_arrives_and_it_shows_the_current_screen() {
    limit(async {
        let (screen, server, relay, canvas, c) = clock_session(None).await;
        let stats = server.stats.clone();
        let (restarts, keys) = (get(&stats.h264_restart_frames), get(&stats.h264_key_frames));
        relay.set_silence(true);
        tokio::time::sleep(Duration::from_secs(3)).await;
        relay.set_silence(false);
        let back = Instant::now();
        eventually("frames shown after the silence", || stamps_after(&canvas, back).len() >= 10).await;
        let shown = stamps_after(&canvas, back);
        let (first_at, first) = shown[0];
        let captured = screen.captured(first).expect("the first frame's picture was captured");
        println!(
            "first frame shown {:?} after the silence: picture {first}, captured {:?} after the silence; {} restart frames, {} key frames, {} streams reset",
            first_at - back,
            captured.saturating_duration_since(back),
            get(&stats.h264_restart_frames) - restarts,
            get(&stats.h264_key_frames) - keys,
            get(&stats.stream_frames_reset)
        );
        assert!(captured >= back, "the first frame shown after the silence shows the screen as it is after it, not from before: picture {first} captured {:?} before the link came back", back - captured);
        assert!(shown.windows(2).all(|w| w[0].1 <= w[1].1), "no frame from before is shown after it: {:?}", shown.iter().map(|s| s.1).collect::<Vec<_>>());
        assert_eq!(get(&stats.h264_restart_frames) - restarts, 1, "one restart frame");
        assert!(get(&stats.stream_stale) >= 1);
        assert_eq!(get(&stats.sessions_started), 1);
        assert_eq!(canvas.lock().unwrap().stray, 0);
        stop(c).await;
    })
    .await;
}

/// The noise in the slow link's picture: more than 1 Mbit/s at 30 pictures a second.
const NOISE: (u16, u16) = (96, 72);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_link_gets_fewer_frames_not_older_ones() {
    limit(async {
        let (screen, server, relay, canvas, c) = clock_session(Some(NOISE)).await;
        let stats = server.stats.clone();
        let round_trip = Duration::from_millis(20);
        relay.set_delay(round_trip / 2, round_trip / 2);
        relay.set_rate_limit(Some(1_000_000), Duration::from_millis(200));
        // The link settles: what was in flight drains, the window adapts.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let from = Instant::now();
        let (frames, bytes) = (get(&stats.h264_stream_frames), get(&stats.h264_stream_bytes));
        tokio::time::sleep(Duration::from_secs(10)).await;
        let shown = stamps_after(&canvas, from);
        let ages: Vec<Duration> = shown.iter().filter_map(|(at, n)| Some(at.saturating_duration_since(screen.captured(*n)?))).collect();
        let mut sorted = ages.clone();
        sorted.sort();
        let seconds = from.elapsed().as_secs_f64();
        println!(
            "1 Mbit/s, {round_trip:?} round trip: {:.1} frames/s sent, {:.0} kbit/s, {} frames shown with the counter; age median {:?}, 95th {:?}, largest {:?}; {} stale",
            (get(&stats.h264_stream_frames) - frames) as f64 / seconds,
            (get(&stats.h264_stream_bytes) - bytes) as f64 * 8.0 / seconds / 1000.0,
            ages.len(),
            sorted.get(sorted.len() / 2),
            sorted.get(sorted.len() * 95 / 100),
            sorted.last(),
            get(&stats.stream_stale)
        );
        assert!(ages.len() >= 10, "frames are shown");
        let limit = Duration::from_millis(250) + round_trip;
        assert!(sorted.last().is_some_and(|a| *a <= limit), "every frame shown is younger than {limit:?}: largest {:?}", sorted.last());
        assert!(shown.windows(2).all(|w| w[0].1 <= w[1].1), "in order");
        stop(c).await;
    })
    .await;
}

// ---- The encoder follows the connection -------------------------------------------------------------

/// The rate tests measure time: one at a time.
static RATE_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `screen` with the GPU's encoder (whose quantiser follows rate control), once the offset has
/// settled at zero; `None` where there is no GPU encoder.
async fn rate_session(screen: ClockScreen) -> Option<(ClockScreen, TestServer, rmstsc_chaos::UdpChaos, SharedCanvas, Client)> {
    if let Err(why) = rmstsc_server::h264::hardware_encoder_available(u32::from(WIDTH), u32::from(HEIGHT)) {
        eprintln!("SKIPPED: no GPU encoder here (OpenH264's quantiser does not follow rate control): {why}");
        return None;
    }
    let session = clock_session_of(screen, true).await;
    // The window starts small: the first frames are held back and go coarser until it has grown.
    let settled = offset_back(&session.1.stats, Duration::from_secs(10)).await;
    println!("the offset settled at zero {settled:?} after the start");
    assert!(settled.is_some(), "the offset settles at zero on the free link");
    Some(session)
}

/// Bytes and frames a second on streams over the next `time`.
async fn rate_over(stats: &ServerStats, time: Duration) -> (f64, f64) {
    let (frames, bytes, from) = (get(&stats.h264_stream_frames), get(&stats.h264_stream_bytes), Instant::now());
    tokio::time::sleep(time).await;
    let seconds = from.elapsed().as_secs_f64();
    ((get(&stats.h264_stream_bytes) - bytes) as f64 / seconds, (get(&stats.h264_stream_frames) - frames) as f64 / seconds)
}

/// The ages of the frames shown after `from`, sorted.
fn ages_after(screen: &ClockScreen, canvas: &SharedCanvas, from: Instant) -> Vec<Duration> {
    let mut ages: Vec<Duration> = stamps_after(canvas, from).iter().filter_map(|(at, n)| Some(at.saturating_duration_since(screen.captured(*n)?))).collect();
    ages.sort();
    ages
}

/// The offset over its next `time`: the largest, and the last.
async fn watch_offset(stats: &ServerStats, time: Duration) -> (u64, u64) {
    let end = Instant::now() + time;
    let mut largest = 0;
    while Instant::now() < end {
        largest = largest.max(get(&stats.h264_motion_qp_offset));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (largest, get(&stats.h264_motion_qp_offset))
}

/// How long until the offset is back at zero (and stays so for half a second), at most `within`.
async fn offset_back(stats: &ServerStats, within: Duration) -> Option<Duration> {
    let start = Instant::now();
    let mut zero_since: Option<Instant> = None;
    while start.elapsed() < within + Duration::from_millis(500) {
        if get(&stats.h264_motion_qp_offset) == 0 {
            let since = *zero_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(500) {
                return Some(since - start).filter(|t| *t <= within);
            }
        } else {
            zero_since = None;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

/// How long until the offset is at zero and the frames flow at half of `fps` or more, both for
/// half a second, at most `within`: when that half second began.
async fn quality_back(stats: &ServerStats, fps: f64, within: Duration) -> Option<Duration> {
    let start = Instant::now();
    let mut since = (Instant::now(), get(&stats.h264_stream_frames));
    let mut trace = Vec::new();
    while start.elapsed() < within + Duration::from_millis(500) {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if trace.last().is_none_or(|(at, _, _, _): &(Duration, u64, u64, u64)| start.elapsed() >= *at + Duration::from_millis(250)) {
            trace.push((start.elapsed(), get(&stats.h264_motion_qp_offset), get(&stats.h264_stream_frames), get(&stats.h264_stream_bytes) / 1000));
        }
        if get(&stats.h264_motion_qp_offset) != 0 {
            since = (Instant::now(), get(&stats.h264_stream_frames));
            continue;
        }
        let span = since.0.elapsed();
        if span >= Duration::from_millis(500) {
            if (get(&stats.h264_stream_frames) - since.1) as f64 >= fps / 2.0 * span.as_secs_f64() {
                return Some(since.0 - start).filter(|t| *t <= within);
            }
            since = (Instant::now(), get(&stats.h264_stream_frames));
        }
    }
    println!("not back; every 250 ms (since, offset, frames sent): {trace:?}");
    None
}

const FIVE_MEGABITS: u64 = 5_000_000;
const RATE_ROUND_TRIP: Duration = Duration::from_millis(20);

/// Limits the relay to 5 Mbit/s with a queue of 200 ms.
fn five_megabits(relay: &rmstsc_chaos::UdpChaos) {
    relay.set_rate_limit(Some(FIVE_MEGABITS), Duration::from_millis(200));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn at_five_megabits_the_picture_stays_under_the_limit_and_current() {
    let _one = RATE_TESTS.lock().await;
    limit(async {
        let Some((screen, server, relay, canvas, c)) = rate_session(ClockScreen { grain: true, ..ClockScreen::default() }).await else { return };
        let stats = server.stats.clone();
        let (unlimited, unlimited_fps) = rate_over(&stats, Duration::from_secs(2)).await;
        let unlimited = unlimited * 8.0 / 1000.0;
        five_megabits(&relay);
        let (settle_offset, _) = watch_offset(&stats, Duration::from_secs(3)).await;
        let from = Instant::now();
        let (frames, bytes, held) = (get(&stats.h264_stream_frames), get(&stats.h264_stream_bytes), get(&stats.stream_held_back));
        let (largest_offset, _) = watch_offset(&stats, Duration::from_secs(10)).await;
        let seconds = from.elapsed().as_secs_f64();
        let kbps = (get(&stats.h264_stream_bytes) - bytes) as f64 * 8.0 / seconds / 1000.0;
        let ages = ages_after(&screen, &canvas, from);
        println!(
            "unlimited: {unlimited:.0} kbit/s, {unlimited_fps:.1} frames/s; at 5 Mbit/s, {RATE_ROUND_TRIP:?} round trip, after 3 s (offset up to {settle_offset}): {kbps:.0} kbit/s, {:.1} frames/s, {} shown; age median {:?}, 95th {:?}, largest {:?}; offset up to {largest_offset}, {} waits for the window, {} stale",
            (get(&stats.h264_stream_frames) - frames) as f64 / seconds,
            ages.len(),
            ages.get(ages.len() / 2),
            ages.get(ages.len() * 95 / 100),
            ages.last(),
            get(&stats.stream_held_back) - held,
            get(&stats.stream_stale)
        );
        assert!(unlimited > FIVE_MEGABITS as f64 / 1000.0 * 1.5, "the moving screen needs more than the limit at full quality: {unlimited:.0} kbit/s");
        assert!(kbps <= FIVE_MEGABITS as f64 / 1000.0 * 1.2, "within the limit plus a fifth: {kbps:.0} kbit/s");
        assert!(settle_offset.max(largest_offset) > 0, "motion frames went coarser");
        assert!(ages.len() >= 20, "frames are shown: {}", ages.len());
        let limit = Duration::from_millis(250) + RATE_ROUND_TRIP;
        assert!(ages.last().is_some_and(|a| *a <= limit), "every frame shown is younger than {limit:?}: largest {:?}", ages.last());
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn when_the_limit_is_lifted_the_quality_returns_within_five_seconds() {
    let _one = RATE_TESTS.lock().await;
    limit(async {
        let Some((_screen, server, relay, _canvas, c)) = rate_session(ClockScreen { grain: true, ..ClockScreen::default() }).await else { return };
        let stats = server.stats.clone();
        five_megabits(&relay);
        let (largest, _) = watch_offset(&stats, Duration::from_secs(5)).await;
        assert!(largest > 0, "motion frames went coarser at 5 Mbit/s");
        relay.set_rate_limit(None, Duration::ZERO);
        let back = offset_back(&stats, Duration::from_secs(5)).await;
        println!("offset up to {largest} at 5 Mbit/s; back at zero {back:?} after the limit was lifted");
        assert!(back.is_some(), "the offset is back at zero within 5 s");
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_pause_the_quality_is_back_within_five_seconds() {
    let _one = RATE_TESTS.lock().await;
    limit(async {
        let Some((_screen, server, relay, canvas, c)) = rate_session(ClockScreen { noise: Some(NOISE), ..ClockScreen::default() }).await else { return };
        let stats = server.stats.clone();
        let (_, fps) = rate_over(&stats, Duration::from_secs(2)).await;
        let (restarts, sharp_restarts) = (get(&stats.h264_restart_frames), get(&stats.h264_restart_frames_sharp));
        // A pause: the client hears nothing for 4 s, the server stops; the window starts again at
        // its minimum. (The moving pattern with an area of noise: the whole screen of grain needs
        // more than 20 Mbit/s at full quality, and a window that grows back from its minimum
        // takes longer than 5 s to carry that; measured separately.)
        relay.set_silence(true);
        tokio::time::sleep(Duration::from_secs(4)).await;
        relay.set_silence(false);
        let back = Instant::now();
        let returned = quality_back(&stats, fps, Duration::from_secs(5)).await;
        let (_, fps_after) = rate_over(&stats, Duration::from_secs(1)).await;
        println!(
            "{fps:.1} frames/s before the pause; quality back {returned:?} after it (offset zero, at least half the frames), then {fps_after:.1} frames/s; {} restart frames ({} sharp), {} shown since",
            get(&stats.h264_restart_frames) - restarts,
            get(&stats.h264_restart_frames_sharp) - sharp_restarts,
            stamps_after(&canvas, back).len()
        );
        assert_eq!(get(&stats.h264_restart_frames) - restarts, 1, "one restart frame");
        assert_eq!(get(&stats.h264_restart_frames_sharp) - sharp_restarts, 0, "the restart goes at motion quality");
        assert!(returned.is_some(), "the offset is back at zero and the frames flow at half their rate or more within 5 s");
        assert_eq!(get(&stats.sessions_started), 1);
        stop(c).await;
    })
    .await;
}
