//! A measurement, not a check (plan 7, "Measured under loss"): the picture and the keys through
//! the chaos relays at a round trip of 5 ms and of 50 ms, with no loss, 0.5 %, 1 % and 3 % of the
//! datagrams lost, and a burst of 100 ms every 5 s, for two screens: console text scrolling a line
//! in every picture, and a whole screen of moving grain. Three ways to carry the session:
//!
//! - `frames`: the own transport with frame streams (RDP inside QUIC, input and picture on
//!   streams of their own);
//! - `quic-rdp`: the own transport's first stage, RDP inside the QUIC stream with the picture in
//!   RDP's graphics channel and input in RDP;
//! - `tcp+udp`: RDP over TCP with RDP's UDP side channel, which carries the graphics. The TCP
//!   relay can only delay: the loss applies to the UDP side channel alone, and RDP's other
//!   traffic (input, the frame acknowledgements) sees the delay but no loss.
//!
//! Every test is ignored; `just loss` runs them one at a time and prints a table of the rows
//! starting `LOSS|`. `RMSTSC_LOSS_SECONDS` shortens the measured time of each run (30 s by
//! default). The relays' loss is seeded, the same seed for every run. Windows only: elsewhere our
//! client has no H.264 decoder.
#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_input::{Database, Operation, Scancode};
use rmstsc_chaos::{ChaosProxy, UdpChaos};
use rmstsc_resilience::{Backoff, Limits, ReconnectController, StopReason};
use rmstsc_server::{
    Authentication, Credentials, DisplaySource, Held, InjectedInput, InjectedScreen, Input, InputSink, OwnTransport, ScreenMap, Server,
    ServerConfig, ServerStats,
};
use rmstsc_session::{
    GraphicsSinkFactory, InputHandle, IronRdpEngine, QuicOffer, Secret, SessionEvent, SessionInput, SharedUdp, Supervisor, Target, UdpOffer,
    UdpState, input_channel,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod common;
use common::*;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Pictures a second the screens make: 60.
const INTERVAL: Duration = Duration::from_micros(16_667);
/// After the connection, before the loss starts: the window opens, the rate settles.
const WARM_UP: Duration = Duration::from_secs(3);
/// Between key presses.
const KEY_EVERY: Duration = Duration::from_millis(200);
/// The seed of the relays' loss, every run.
const SEED: u64 = 0x10_55;
/// The bursts: this long, every so often, the first a second into the measurement.
const BURST: Duration = Duration::from_millis(100);
const BURST_EVERY: Duration = Duration::from_secs(5);

/// The measured time of each run.
fn measured() -> Duration {
    let seconds = std::env::var("RMSTSC_LOSS_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(30);
    Duration::from_secs(seconds)
}

// ---- The figures --------------------------------------------------------------------------------------

/// The nearest-rank percentile `p` (0 to 100) of `sorted` (ascending); `None` when empty.
fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    let rank = (p / 100.0 * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.clamp(1, sorted.len().max(1)) - 1).copied()
}

/// What the shown frames say, in milliseconds.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct FrameFigures {
    age_p50: f64,
    age_p95: f64,
    /// A frame's age minus the median age of the same configuration without loss (`base`).
    added_p50: f64,
    added_p95: f64,
    /// How long a frame waited behind the one before it: the frame before it was shown only after
    /// this frame would have been shown at the usual age (its capture time plus `base`).
    hol_p95: f64,
    hol_max: f64,
}

/// The figures of `frames` (when each was captured, when it was shown, in ms, in the order shown)
/// against `base`, the median age without loss (`None`: this run's own median).
fn figures(frames: &[(f64, f64)], base: Option<f64>) -> FrameFigures {
    let sorted = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v
    };
    let ages = sorted(frames.iter().map(|(captured, shown)| shown - captured).collect());
    let p = |v: &[f64], p| percentile(v, p).unwrap_or(f64::NAN);
    let base = base.unwrap_or_else(|| p(&ages, 50.0));
    let added: Vec<f64> = ages.iter().map(|a| a - base).collect();
    let mut hol = vec![0.0; frames.len().min(1)];
    hol.extend(frames.windows(2).map(|w| (w[0].1 - (w[1].0 + base)).max(0.0)));
    let hol = sorted(hol);
    FrameFigures {
        age_p50: p(&ages, 50.0),
        age_p95: p(&ages, 95.0),
        added_p50: p(&added, 50.0),
        added_p95: p(&added, 95.0),
        hol_p95: p(&hol, 95.0),
        hol_max: hol.last().copied().unwrap_or(f64::NAN),
    }
}

#[test]
fn percentile_is_the_nearest_rank() {
    let values: Vec<f64> = (1..=100).map(f64::from).collect();
    assert_eq!(percentile(&values, 50.0), Some(50.0));
    assert_eq!(percentile(&values, 95.0), Some(95.0));
    assert_eq!(percentile(&values, 100.0), Some(100.0));
    assert_eq!(percentile(&[7.0], 95.0), Some(7.0));
    assert_eq!(percentile(&[1.0, 2.0, 3.0], 50.0), Some(2.0));
    assert_eq!(percentile(&[], 50.0), None);
}

#[test]
fn a_late_frame_holds_back_the_ones_after_it() {
    // A picture every 10 ms, usually shown 20 ms later; picture 3 is 25 ms late, and 4 and 5,
    // which arrived in time, are shown just after it.
    let mut frames: Vec<(f64, f64)> = (0..10).map(|n| (f64::from(n) * 10.0, f64::from(n) * 10.0 + 20.0)).collect();
    frames[3].1 = 75.0;
    frames[4].1 = 76.0;
    frames[5].1 = 77.0;
    let f = figures(&frames, Some(20.0));
    // Ages: 20 everywhere but 45, 36 and 27.
    assert_eq!(f.age_p50, 20.0);
    assert_eq!(f.age_p95, 45.0);
    assert_eq!(f.added_p50, 0.0);
    assert_eq!(f.added_p95, 25.0);
    // Picture 4 would have been shown at 60 but 3 came at 75: 15 ms behind it; 5 would have been
    // at 70, behind 4 (76): 6 ms; 6 was due at 80, after 5. Picture 3 itself waited behind nothing.
    assert_eq!(f.hol_max, 15.0);
    assert_eq!(f.hol_p95, 15.0);
    // Without a base, the run's own median.
    assert_eq!(figures(&frames, None), f);
}

// ---- The server, with a recording input sink ------------------------------------------------------------

/// Records when each key reached the server's input.
#[derive(Default)]
struct TimedInput {
    sent: Vec<(Instant, Input)>,
    held: Held,
}

impl InputSink for TimedInput {
    fn send(&mut self, input: Input) -> std::io::Result<()> {
        self.held.note(&input);
        self.sent.push((Instant::now(), input));
        Ok(())
    }

    fn holds_any(&self) -> bool {
        !self.held.is_empty()
    }

    fn release_all(&mut self) -> std::io::Result<()> {
        let now = Instant::now();
        let releases = self.held.take_releases();
        self.sent.extend(releases.into_iter().map(|r| (now, r)));
        Ok(())
    }

    fn set_screen_map(&mut self, _map: ScreenMap) {}
}

type Sink = Arc<Mutex<TimedInput>>;

/// The key the test presses: A.
const KEY: u8 = 0x1E;

struct TestServer {
    tcp: SocketAddr,
    quic: SocketAddr,
    sha256: [u8; 32],
    stats: Arc<ServerStats>,
    sink: Sink,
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

/// The server on 127.0.0.1 with TCP (and RDP's UDP side channel) and QUIC, showing `screen`,
/// for "user"/"pass", its input going to a recording sink. The H.264 encoder is the GPU's where
/// there is one, OpenH264 elsewhere.
async fn spawn_server(screen: ClockScreen) -> TestServer {
    let dir = std::env::temp_dir().join(format!("rmstsc-server-e2e-loss-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let mut config = ServerConfig::new(0, dir.clone());
    // The server takes UDP on the port it listens on, and binds it only when a client asks.
    config.listen = vec![localhost(rmstsc_chaos::port_for_tcp_and_udp().unwrap())];
    config.authentication = Authentication::FixedForTests {
        accounts: vec![Credentials { username: "user".to_owned(), password: "pass".to_owned(), domain: None }],
        allowed_user: Some("user".to_owned()),
    };
    config.display = DisplaySource::Injected(InjectedScreen(Arc::new(screen)));
    config.inject_input = false;
    // The GPU's encoder, as on a real screen (`Auto` takes OpenH264 for pictures in memory).
    config.encoder = rmstsc_server::h264::EncoderPreference::HardwareOnly;
    let sink: Sink = Arc::default();
    let injected: Arc<Mutex<dyn InputSink>> = sink.clone();
    config.injected_input = Some(InjectedInput(injected));
    config.own_transport = Some(OwnTransport::new(vec![localhost(0)]));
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
    TestServer { tcp, quic, sha256, stats, sink, dir, shutdown: Some(shutdown) }
}

fn get(counter: &AtomicU64) -> u64 {
    ServerStats::get(counter)
}

// ---- The runs -------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transport {
    /// The own transport with frame streams.
    Frames,
    /// RDP inside the QUIC stream, picture and input in RDP.
    QuicRdp,
    /// RDP over TCP with RDP's UDP side channel for the graphics.
    TcpUdp,
}

impl Transport {
    fn label(self) -> &'static str {
        match self {
            Self::Frames => "frames",
            Self::QuicRdp => "quic-rdp",
            Self::TcpUdp => "tcp+udp",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    /// Console text, scrolled a line in every picture.
    Text,
    /// A whole screen of moving grain.
    Pattern,
}

impl Screen {
    fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Pattern => "pattern",
        }
    }

    fn clock(self) -> ClockScreen {
        ClockScreen { text: self == Self::Text, grain: self == Self::Pattern, interval: Some(INTERVAL), ..ClockScreen::default() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Loss {
    Percent(f64),
    Bursts,
}

impl Loss {
    fn label(self) -> String {
        match self {
            Self::Percent(p) => format!("{p}%"),
            Self::Bursts => format!("{} ms/{} s", BURST.as_millis(), BURST_EVERY.as_secs()),
        }
    }
}

const LOSSES: [Loss; 5] = [Loss::Percent(0.0), Loss::Percent(0.5), Loss::Percent(1.0), Loss::Percent(3.0), Loss::Bursts];

/// Our client with an input channel, once it shows frames; its events are drained from then on.
struct Client {
    input: InputHandle,
    udp: SharedUdp,
    close: CancellationToken,
    task: tokio::task::JoinHandle<StopReason>,
}

/// The relays in front of the server: the UDP relay carries what can be lost (QUIC, or RDP's UDP
/// side channel); the TCP proxy, for `tcp+udp`, only delays.
struct Relays {
    udp: Arc<UdpChaos>,
    _tcp: Option<ChaosProxy>,
}

async fn connect(server: &TestServer, transport: Transport, round_trip: Duration, canvas: &SharedCanvas) -> (Relays, Client) {
    let half = round_trip / 2;
    let (relays, port, own, udp) = match transport {
        Transport::Frames | Transport::QuicRdp => {
            let udp = UdpChaos::start(server.quic).await.unwrap();
            udp.set_follow_client_moves(true);
            udp.set_delay(half, half);
            let port = udp.addr().port();
            (Relays { udp: Arc::new(udp), _tcp: None }, server.tcp.port(), Some(QuicOffer { port }), None)
        }
        Transport::TcpUdp => {
            // The client sends its UDP to the port it reached over TCP.
            let (tcp, udp) = ChaosProxy::start_with_udp(server.tcp).await.unwrap();
            tcp.set_delay(half, half);
            udp.set_delay(half, half);
            let port = tcp.addr().port();
            (Relays { udp: Arc::new(udp), _tcp: Some(tcp) }, port, None, Some(UdpOffer::Default))
        }
    };
    let sink = canvas.clone();
    let target = Target {
        host: server.tcp.ip().to_string(),
        port,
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
        udp,
        h264: true,
        decode: rmstsc_session::H264Decode::Cpu,
        graphics: Some(GraphicsSinkFactory::new(move || Box::new(CanvasSink(sink.clone())))),
        own_transport: own,
    };
    let mut engine = IronRdpEngine::new(&target).unwrap();
    if transport == Transport::QuicRdp {
        engine = engine.with_own_frames(false).with_own_input(false);
    }
    let udp = engine.udp();
    let (input, source) = input_channel(64);
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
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
    (relays, Client { input, udp, close, task })
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    let started = Instant::now();
    while !check() {
        assert!(started.elapsed() < Duration::from_secs(30), "{what}: not within 30 s");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The counter readings shown after `from`, and how many shown frames had no readable counter.
fn shown_after(canvas: &SharedCanvas, from: Instant) -> (Vec<(Instant, u64)>, usize) {
    let canvas = canvas.lock().unwrap();
    let all: Vec<_> = canvas.stamps.as_ref().unwrap().iter().filter(|(at, _)| *at > from).copied().collect();
    let readable: Vec<_> = all.iter().filter_map(|(at, n)| Some((*at, (*n)?))).collect();
    let unreadable = all.len() - readable.len();
    (readable, unreadable)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn signed_ms(a: Instant, b: Instant) -> f64 {
    if a >= b { ms(a - b) } else { -ms(b - a) }
}

/// One run: the figures as a table row, and the median age (the base of the runs with loss).
async fn run(transport: Transport, round_trip: Duration, screen: Screen, loss: Loss, base: Option<f64>) -> f64 {
    let clock = screen.clock();
    let server = spawn_server(clock.clone()).await;
    let canvas = SharedCanvas::default();
    {
        let mut c = canvas.lock().unwrap();
        c.stamps = Some(Vec::new());
        c.counter_only = true;
    }
    let (relays, c) = connect(&server, transport, round_trip, &canvas).await;
    let stats = server.stats.clone();
    eventually("frames shown", || canvas.lock().unwrap().stamps.as_ref().unwrap().len() >= 10).await;
    match transport {
        Transport::Frames => assert!(get(&stats.h264_stream_frames) > 0, "frames on streams"),
        Transport::QuicRdp => assert_eq!(get(&stats.h264_stream_frames), 0, "no frame on a stream"),
        Transport::TcpUdp => eventually("RDP's UDP side channel carries the graphics", || c.udp.get() == UdpState::InUse).await,
    }
    tokio::time::sleep(WARM_UP).await;

    // The loss, the bursts and the keys, for the measured time.
    let relay = relays.udp.clone();
    relay.set_seed(SEED);
    let length = measured();
    let start = Instant::now();
    let end = start + length;
    let bursts = match loss {
        Loss::Percent(p) => {
            relay.set_loss(p);
            None
        }
        Loss::Bursts => {
            let relay = relay.clone();
            Some(tokio::spawn(async move {
                let mut next = start + Duration::from_secs(1);
                while next < end {
                    tokio::time::sleep_until(next.into()).await;
                    relay.burst(BURST);
                    next += BURST_EVERY;
                }
            }))
        }
    };
    let before = (get(&stats.h264_bytes), relay.counters(), get(&stats.h264_key_frames), get(&stats.h264_restart_frames), get(&stats.stream_stale));
    let hardware = get(&stats.h264_hardware_frames);
    let mut db = Database::new();
    let mut presses = Vec::new();
    let mut offset = 0;
    while Instant::now() < end {
        offset = offset.max(get(&stats.h264_motion_qp_offset));
        presses.push(Instant::now());
        assert!(c.input.send(SessionInput::FastPath(db.apply([Operation::KeyPressed(Scancode::from_u8(false, KEY))]))));
        tokio::time::sleep(KEY_EVERY / 2).await;
        assert!(c.input.send(SessionInput::FastPath(db.apply([Operation::KeyReleased(Scancode::from_u8(false, KEY))]))));
        tokio::time::sleep(KEY_EVERY / 2).await;
    }
    let seconds = start.elapsed().as_secs_f64();
    let (picture, counters, keys, restarts, stale) = (
        get(&stats.h264_bytes) - before.0,
        relay.counters(),
        get(&stats.h264_key_frames) - before.2,
        get(&stats.h264_restart_frames) - before.3,
        get(&stats.stream_stale) - before.4,
    );
    if let Some(bursts) = bursts {
        bursts.abort();
    }
    relay.set_loss(0.0);
    // The last keys and frames arrive.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let (shown, unreadable) = shown_after(&canvas, start);
    let shown: Vec<_> = shown.into_iter().filter(|(at, _)| *at <= end).collect();
    let frames: Vec<(f64, f64)> = shown.iter().filter_map(|(at, n)| Some((signed_ms(clock.captured(*n)?, start), signed_ms(*at, start)))).collect();
    let out_of_order = shown.windows(2).filter(|w| w[1].1 < w[0].1).count();
    let f = figures(&frames, base);
    let arrivals: Vec<Instant> =
        server.sink.lock().unwrap().sent.iter().filter(|(_, i)| *i == Input::Key { scancode: KEY, extended: false, down: true }).map(|(at, _)| *at).collect();
    let mut key_delays: Vec<f64> = presses.iter().zip(&arrivals).map(|(pressed, arrived)| signed_ms(*arrived, *pressed)).collect();
    key_delays.sort_by(f64::total_cmp);
    let missing_keys = presses.len().saturating_sub(arrivals.len());
    let lost = counters.dropped.loss + counters.dropped.burst - before.1.dropped.loss - before.1.dropped.burst;
    let datagrams = counters.to_client.datagrams + counters.to_upstream.datagrams - before.1.to_client.datagrams - before.1.to_upstream.datagrams;
    let down = counters.to_client.bytes - before.1.to_client.bytes;
    let mut notes = vec![if get(&stats.h264_hardware_frames) > hardware { "gpu" } else { "openh264" }.to_owned()];
    notes.push(format!("offset up to {offset}, {keys} key"));
    if transport == Transport::Frames {
        notes.push(format!("{restarts} restart, {stale} stale"));
    }
    if unreadable > 0 {
        notes.push(format!("{unreadable} unreadable"));
    }
    if out_of_order > 0 {
        notes.push(format!("{out_of_order} out of order"));
    }
    if missing_keys > 0 {
        notes.push(format!("{missing_keys} keys missing"));
    }
    if get(&stats.sessions_started) != 1 {
        notes.push(format!("{} sessions", get(&stats.sessions_started)));
    }
    if transport == Transport::TcpUdp && c.udp.get() != UdpState::InUse {
        notes.push(format!("UDP {:?}", c.udp.get()));
    }
    let pct = |v: &[f64], p| percentile(v, p).map_or("-".to_owned(), |v| format!("{v:.1}"));
    println!(
        "LOSS| {} | {} | {} | {} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {} | {} | {:.0} | {:.0} | {lost}/{datagrams} | {} |",
        transport.label(),
        round_trip.as_millis(),
        screen.label(),
        loss.label(),
        shown.len() as f64 / seconds,
        f.age_p50,
        f.age_p95,
        f.added_p50,
        f.added_p95,
        f.hol_p95,
        f.hol_max,
        pct(&key_delays, 50.0),
        pct(&key_delays, 95.0),
        picture as f64 * 8.0 / seconds / 1000.0,
        down as f64 * 8.0 / seconds / 1000.0,
        notes.join(", ")
    );
    c.close.cancel();
    assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
    drop(relays);
    f.age_p50
}

/// Every loss for one transport, round trip and screen: no loss first, its median age the base of
/// the others.
async fn series(transport: Transport, round_trip_ms: u64, screen: Screen) {
    let limit = (WARM_UP + measured() + Duration::from_secs(60)) * u32::try_from(LOSSES.len()).unwrap();
    tokio::time::timeout(limit, async {
        let mut base = None;
        for loss in LOSSES {
            let median = run(transport, Duration::from_millis(round_trip_ms), screen, loss, base).await;
            base.get_or_insert(median);
        }
    })
    .await
    .expect("the series timed out");
}

macro_rules! series {
    ($($name:ident: $transport:ident, $rtt:literal, $screen:ident;)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a measurement: just loss"]
        async fn $name() {
            series(Transport::$transport, $rtt, Screen::$screen).await;
        }
    )*};
}

series! {
    frame_streams_at_5_ms_scrolling_text: Frames, 5, Text;
    frame_streams_at_5_ms_moving_pattern: Frames, 5, Pattern;
    frame_streams_at_50_ms_scrolling_text: Frames, 50, Text;
    frame_streams_at_50_ms_moving_pattern: Frames, 50, Pattern;
    rdp_inside_quic_at_5_ms_scrolling_text: QuicRdp, 5, Text;
    rdp_inside_quic_at_5_ms_moving_pattern: QuicRdp, 5, Pattern;
    rdp_inside_quic_at_50_ms_scrolling_text: QuicRdp, 50, Text;
    rdp_inside_quic_at_50_ms_moving_pattern: QuicRdp, 50, Pattern;
    tcp_with_udp_at_5_ms_scrolling_text: TcpUdp, 5, Text;
    tcp_with_udp_at_5_ms_moving_pattern: TcpUdp, 5, Pattern;
    tcp_with_udp_at_50_ms_scrolling_text: TcpUdp, 50, Text;
    tcp_with_udp_at_50_ms_moving_pattern: TcpUdp, 50, Pattern;
}
