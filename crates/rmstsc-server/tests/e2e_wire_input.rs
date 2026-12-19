//! End to end, the protocol beside RDP (plan 7): the hellos each way after the logon, and the
//! client's keyboard and mouse on the input stream at the highest priority. Our client's engine
//! with the own transport against `rmstsc-server` with QUIC; the server's input goes to a fake
//! sink that records each event with the time it arrived. No real input is sent anywhere
//! (CLAUDE.md).
#![allow(clippy::unwrap_used)]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
use ironrdp_input::{Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations};
use rmstsc_chaos::UdpChaos;
use rmstsc_resilience::{Backoff, Limits, ReconnectController, StopReason};
use rmstsc_server::{
    Authentication, Button, ClipboardAccess, ClipboardShare, Credentials, DisplaySource, Held, InjectedClipboard, InjectedInput, Input,
    InputSink, OwnTransport, ScreenMap, Server, ServerConfig, ServerStats,
};
use rmstsc_session::{
    ClipboardFactory, InputHandle, IronRdpEngine, OwnTransportState, QuicOffer, Secret, SessionEvent, SessionInput, Supervisor, Target,
    input_channel,
};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const WIDTH: u16 = 800;
const HEIGHT: u16 = 600;

static COUNTER: AtomicU64 = AtomicU64::new(0);

// ---- The server, with a recording input sink and a fake clipboard ----------------------------------

/// Records what the server would put into this machine's input, when, and what that would hold.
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

fn sent(sink: &Sink) -> Vec<Input> {
    sink.lock().unwrap().sent.iter().map(|(_, i)| *i).collect()
}

/// When `wanted` reached the sink, if it did.
fn arrived(sink: &Sink, wanted: &Input) -> Option<Instant> {
    sink.lock().unwrap().sent.iter().find(|(_, i)| i == wanted).map(|(at, _)| *at)
}

/// Whether `wanted` appears in `sent` in this order (other events may come between).
fn in_order(sent: &[Input], wanted: &[Input]) -> bool {
    let mut rest = sent.iter();
    wanted.iter().all(|w| rest.any(|s| s == w))
}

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

/// The server on 127.0.0.1 with TCP and QUIC, the test pattern, "user"/"pass" and the recording
/// input sink.
async fn spawn_server(tweak: impl FnOnce(&mut ServerConfig) + Send + 'static) -> TestServer {
    let dir = std::env::temp_dir().join(format!("rmstsc-server-e2e-wire-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let mut config = ServerConfig::new(0, dir.clone());
    config.listen = vec![localhost(0)];
    config.authentication = Authentication::FixedForTests {
        accounts: vec![Credentials { username: "user".to_owned(), password: "pass".to_owned(), domain: None }],
        allowed_user: Some("user".to_owned()),
    };
    config.display = DisplaySource::TestPattern { width: WIDTH, height: HEIGHT };
    config.own_transport = Some(OwnTransport::new(vec![localhost(0)]));
    let sink: Sink = Arc::default();
    let injected: Arc<Mutex<dyn InputSink>> = sink.clone();
    config.injected_input = Some(InjectedInput(injected));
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
    TestServer { tcp, quic, sha256, stats, sink, dir, shutdown: Some(shutdown) }
}

fn target(server: &TestServer, quic_port: u16) -> Target {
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
        h264: false,
        decode: rmstsc_session::H264Decode::Cpu,
        graphics: None,
        own_transport: Some(QuicOffer { port: quic_port }),
    }
}

// ---- The client --------------------------------------------------------------------------------------

struct Client {
    input: InputHandle,
    own: OwnTransportState,
    close: CancellationToken,
    task: tokio::task::JoinHandle<StopReason>,
}

/// Our client with an input channel, as the window drives it, once connected; its events are
/// drained from then on.
async fn connect(target: &Target, tweak: impl FnOnce(IronRdpEngine) -> IronRdpEngine) -> Client {
    let engine = tweak(IronRdpEngine::new(target).unwrap());
    let own = engine.own_transport().expect("the own transport was asked for");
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
    Client { input, own, close, task }
}

async fn stop(c: Client) {
    c.close.cancel();
    assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
}

fn apply(db: &mut Database, input: &InputHandle, op: Operation) {
    assert!(input.send(SessionInput::FastPath(db.apply([op]))));
}

async fn limit<F: std::future::Future>(f: F) -> F::Output {
    timeout(Duration::from_secs(90), f).await.expect("test timed out")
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

fn key(code: u8, down: bool) -> Input {
    Input::Key { scancode: code, extended: false, down }
}

// ---- Input on its stream -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_and_mouse_reach_the_input_sink_in_order_over_the_input_stream() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let c = connect(&target(&server, server.quic.port()), |e| e).await;
        eventually("the hellos agree on the input stream", || c.own.input_on_stream()).await;
        assert_eq!(get(&server.stats.quic_hellos_sent), 1);
        assert_eq!(get(&server.stats.quic_hellos_received), 1);
        let rdp_before = c.own.counts().input_events_on_rdp;

        let mut db = Database::new();
        for op in [
            Operation::KeyPressed(Scancode::from_u8(false, 0x1E)),
            Operation::UnicodeKeyPressed('\u{e9}'),
            Operation::MouseMove(MousePosition { x: 10, y: 20 }),
            Operation::MouseButtonPressed(MouseButton::Left),
            Operation::WheelRotations(WheelRotations { is_vertical: true, rotation_units: 120 }),
            Operation::MouseButtonReleased(MouseButton::Left),
            Operation::UnicodeKeyReleased('\u{e9}'),
            Operation::KeyReleased(Scancode::from_u8(false, 0x1E)),
        ] {
            apply(&mut db, &c.input, op);
        }
        let expected = [
            key(0x1E, true),
            Input::Unicode { unit: 0xE9, down: true },
            Input::MoveTo { x: 10, y: 20 },
            Input::Button { button: Button::Left, down: true, at: Some((10, 20)) },
            Input::Wheel { delta: 120, horizontal: false },
            Input::Button { button: Button::Left, down: false, at: Some((10, 20)) },
            Input::Unicode { unit: 0xE9, down: false },
            key(0x1E, false),
        ];
        eventually("the events arrive in order", || in_order(&sent(&server.sink), &expected)).await;
        assert_eq!(sent(&server.sink).len(), expected.len(), "each once, nothing else: {:?}", sent(&server.sink));
        assert_eq!(get(&server.stats.quic_input_streams), 1);
        assert_eq!(get(&server.stats.stream_input_events), 8);
        assert_eq!(c.own.counts().input_events_on_rdp, rdp_before, "nothing went by RDP");
        assert_eq!(c.own.counts().input_events_on_stream, 8);
        assert_eq!(get(&server.stats.quic_protocol_errors), 0);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_without_the_feature_sends_input_by_rdp() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let c = connect(&target(&server, server.quic.port()), |e| e.with_own_input(false)).await;
        eventually("the client's hello arrives", || get(&server.stats.quic_hellos_received) == 1).await;
        let mut db = Database::new();
        apply(&mut db, &c.input, Operation::KeyPressed(Scancode::from_u8(false, 0x1E)));
        apply(&mut db, &c.input, Operation::KeyReleased(Scancode::from_u8(false, 0x1E)));
        eventually("the key arrives", || in_order(&sent(&server.sink), &[key(0x1E, true), key(0x1E, false)])).await;
        assert!(!c.own.input_on_stream());
        assert_eq!(c.own.counts().input_events_on_stream, 0);
        assert!(c.own.counts().input_events_on_rdp >= 2);
        assert_eq!(get(&server.stats.quic_input_streams), 0, "no input stream was opened");
        assert_eq!(get(&server.stats.stream_input_events), 0);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_input_is_sent_twice_at_the_switch() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        // The client answers the server's hello late, so a key can be held before the stream is ready.
        let c = connect(&target(&server, server.quic.port()), |e| e.with_hello_reply_delay(Duration::from_millis(1500))).await;
        let mut db = Database::new();
        assert!(!c.own.input_on_stream(), "the stream is not ready yet");
        apply(&mut db, &c.input, Operation::KeyPressed(Scancode::from_u8(false, 0x1E)));
        eventually("the first key arrives", || sent(&server.sink).contains(&key(0x1E, true))).await;
        eventually("the hellos agree on the input stream", || c.own.input_on_stream()).await;
        // A key is held: everything stays on RDP until nothing is.
        apply(&mut db, &c.input, Operation::MouseButtonPressed(MouseButton::Left));
        apply(&mut db, &c.input, Operation::KeyReleased(Scancode::from_u8(false, 0x1E)));
        apply(&mut db, &c.input, Operation::MouseButtonReleased(MouseButton::Left));
        eventually("the release of the button arrives", || sent(&server.sink).contains(&Input::Button { button: Button::Left, down: false, at: Some((0, 0)) })).await;
        assert_eq!(c.own.counts().input_events_on_stream, 0, "nothing on the stream while something was held");
        // Nothing is held: the next key goes on the stream.
        apply(&mut db, &c.input, Operation::KeyPressed(Scancode::from_u8(false, 0x30)));
        apply(&mut db, &c.input, Operation::KeyReleased(Scancode::from_u8(false, 0x30)));
        let expected = [
            key(0x1E, true),
            Input::Button { button: Button::Left, down: true, at: Some((0, 0)) },
            key(0x1E, false),
            Input::Button { button: Button::Left, down: false, at: Some((0, 0)) },
            key(0x30, true),
            key(0x30, false),
        ];
        eventually("every event arrives", || in_order(&sent(&server.sink), &expected)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let got = sent(&server.sink);
        for e in &expected {
            assert_eq!(got.iter().filter(|g| *g == e).count(), 1, "{e:?} exactly once in {got:?}");
        }
        assert_eq!(got.len(), expected.len(), "nothing else: {got:?}");
        assert_eq!(c.own.counts().input_events_on_stream, 2);
        assert_eq!(get(&server.stats.stream_input_events), 2);
        stop(c).await;
    })
    .await;
}

// ---- A key press while a paste runs ---------------------------------------------------------------------

const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
/// The paste: 20 MB from the client to the server.
const PASTE: usize = 20 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
enum Clip {
    Ready,
    RequestFormatList,
    RemoteCopy,
    DataRequest,
    DataResponse(usize),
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
    fn on_remote_copy(&mut self, _available_formats: &[ClipboardFormat]) {
        self.note(Clip::RemoteCopy);
    }
    fn on_format_data_request(&mut self, _request: FormatDataRequest) {
        self.note(Clip::DataRequest);
    }
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.note(Clip::DataResponse(response.data().len()));
    }
    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _data_id: LockDataId) {}
    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

struct ClientClipboard(mpsc::UnboundedSender<(usize, Clip)>);

impl CliprdrBackendFactory for ClientClipboard {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(RecordingClipboard { end: CLIENT, events: self.0.clone() })
    }
}

/// The server's clipboard: records what it is told, keeps the way to the client.
struct FakeClipboard {
    to_client: Arc<Mutex<Vec<Box<dyn ClipboardMessageProxy>>>>,
    events: mpsc::UnboundedSender<(usize, Clip)>,
}

struct FakeShare {
    index: usize,
    events: mpsc::UnboundedSender<(usize, Clip)>,
}

impl ClipboardShare for FakeShare {
    fn backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(RecordingClipboard { end: self.index, events: self.events.clone() })
    }
}

impl ClipboardAccess for FakeClipboard {
    fn share(&self, to_client: Box<dyn ClipboardMessageProxy>) -> anyhow::Result<Box<dyn ClipboardShare>> {
        let mut shares = self.to_client.lock().unwrap();
        shares.push(to_client);
        Ok(Box::new(FakeShare { index: shares.len() - 1, events: self.events.clone() }))
    }
}

async fn clip(rx: &mut mpsc::UnboundedReceiver<(usize, Clip)>, end: usize, wanted: Clip) {
    while let Some((from, got)) = rx.recv().await {
        if from == end && got == wanted {
            return;
        }
    }
    panic!("the clipboard events ended before {wanted:?} from {end}");
}

/// The time a key press takes to reach the server's sink while the client pastes 20 MB to the
/// server, through the UDP relay at 5 Mbit/s with 10 ms each way and a 50 ms queue; `None` when
/// it did not arrive within `wait`; and whether the paste had ended by the time it arrived.
async fn key_latency_during_a_paste(own_input: bool, wait: Duration) -> (Option<Duration>, bool) {
    let (events, mut rx) = mpsc::unbounded_channel();
    let to_client: Arc<Mutex<Vec<Box<dyn ClipboardMessageProxy>>>> = Arc::default();
    let access = FakeClipboard { to_client: to_client.clone(), events: events.clone() };
    let server = spawn_server(move |c| c.injected_clipboard = Some(InjectedClipboard(Arc::new(access)))).await;
    let relay = UdpChaos::start(server.quic).await.unwrap();
    relay.set_rate_limit(Some(5_000_000), Duration::from_millis(50));
    relay.set_delay(Duration::from_millis(10), Duration::from_millis(10));
    let mut t = target(&server, relay.addr().port());
    t.clipboard = Some(ClipboardFactory::new(Box::new(ClientClipboard(events.clone()))));
    let c = connect(&t, |e| e.with_own_input(own_input)).await;
    if own_input {
        eventually("the hellos agree on the input stream", || c.own.input_on_stream()).await;
    }

    // The clipboard channel comes up; the client copies text and the server pastes it.
    clip(&mut rx, CLIENT, Clip::RequestFormatList).await;
    assert!(c.input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiateCopy(Vec::new()))));
    clip(&mut rx, 0, Clip::Ready).await;
    assert!(c.input.send(SessionInput::Clipboard(ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]))));
    clip(&mut rx, 0, Clip::RemoteCopy).await;
    to_client.lock().unwrap()[0].send_clipboard_message(ClipboardMessage::SendInitiatePaste(TEXT));
    clip(&mut rx, CLIENT, Clip::DataRequest).await;
    let text: Vec<u8> = (0..PASTE).map(|i| b"paste "[i % 6]).collect();
    assert!(c.input.send(SessionInput::Clipboard(ClipboardMessage::SendFormatData(FormatDataResponse::new_data(text)))));
    // The paste fills the link: the client has sent 1 MB of it (IronRDP's thread prepares it first).
    let before = c.own.stats().map_or(0, |s| s.bytes_out);
    eventually("the paste is under way", || c.own.stats().is_some_and(|s| s.bytes_out > before + 1_000_000)).await;
    let mut db = Database::new();
    let pressed = Instant::now();
    apply(&mut db, &c.input, Operation::KeyPressed(Scancode::from_u8(false, 0x1E)));
    let started = Instant::now();
    let on_stream_before = c.own.counts().input_events_on_stream;
    let mut handed: Option<Duration> = None;
    let drops_before = relay.counters().dropped.queue;
    let at = loop {
        if handed.is_none() && c.own.counts().input_events_on_stream > on_stream_before {
            handed = Some(pressed.elapsed());
        }
        if let Some(at) = arrived(&server.sink, &key(0x1E, true)) {
            break Some(at);
        }
        if started.elapsed() > wait {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    let latency = at.map(|at| at.saturating_duration_since(pressed));
    // Recorded beside the latency: when the client handed the key to the stream (measured in steps
    // of the test's sleep, about 15 ms on Windows), and the relay's queue drops meanwhile.
    eprintln!(
        "on the stream after {handed:?}; queue drops while it travelled: {}; QUIC: {:?}",
        relay.counters().dropped.queue - drops_before,
        c.own.stats()
    );
    let mut paste_ended = false;
    while let Ok((end, got)) = rx.try_recv() {
        paste_ended |= end == 0 && matches!(got, Clip::DataResponse(_));
    }
    eprintln!(
        "key during a {PASTE}-byte paste, input on {}: {latency:?}, the paste had ended: {paste_ended}",
        if own_input { "its stream" } else { "RDP" }
    );
    stop(c).await;
    (latency, paste_ended)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_press_is_not_delayed_by_a_paste() {
    timeout(Duration::from_secs(120), async {
        let (latency, paste_ended) = key_latency_during_a_paste(true, Duration::from_secs(10)).await;
        let latency = latency.expect("the key arrived");
        assert!(!paste_ended, "the paste was still running when the key arrived");
        assert!(latency < Duration::from_millis(100), "the key took {latency:?}");
    })
    .await
    .expect("test timed out");
}

/// The same with input on RDP: recorded for comparison, not a limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_press_on_rdp_during_a_paste_is_recorded() {
    timeout(Duration::from_secs(120), async {
        let (latency, paste_ended) = key_latency_during_a_paste(false, Duration::from_secs(60)).await;
        eprintln!("recorded: a key on RDP during the paste took {latency:?} (None: not within 60 s); the paste had ended: {paste_ended}");
    })
    .await
    .expect("test timed out");
}

// ---- Nothing of the input is logged ---------------------------------------------------------------------

/// What every thread of this test process logs while `CAPTURING` is on, at every level.
static CAPTURING: AtomicBool = AtomicBool::new(false);
static CAPTURED: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct CaptureWriter;

impl std::io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        CAPTURED.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_logs() {
    use tracing_subscriber::prelude::*;
    static INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    INSTALLED.get_or_init(|| {
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_thread_names(true)
            .with_writer(|| CaptureWriter)
            .with_filter(tracing_subscriber::filter::filter_fn(|_| CAPTURING.load(Ordering::SeqCst)));
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer.with_filter(tracing_subscriber::filter::LevelFilter::TRACE)))
            .expect("no other subscriber in this test process");
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_is_never_logged() {
    // Characters no log line has a reason to contain, typed as Unicode key events on the stream.
    const MARKER: [char; 3] = ['\u{A66E}', '\u{16A0}', '\u{2E3A}'];
    capture_logs();
    limit(async {
        CAPTURED.lock().unwrap().clear();
        CAPTURING.store(true, Ordering::SeqCst);
        let server = spawn_server(|_| {}).await;
        let c = connect(&target(&server, server.quic.port()), |e| e).await;
        eventually("the hellos agree on the input stream", || c.own.input_on_stream()).await;
        let mut db = Database::new();
        for ch in MARKER {
            apply(&mut db, &c.input, Operation::UnicodeKeyPressed(ch));
            apply(&mut db, &c.input, Operation::UnicodeKeyReleased(ch));
        }
        let last = Input::Unicode { unit: u16::try_from(u32::from(MARKER[2])).unwrap(), down: false };
        eventually("the marker arrives", || sent(&server.sink).contains(&last)).await;
        assert_eq!(get(&server.stats.stream_input_events), 6);
        stop(c).await;
        drop(server);
        tokio::time::sleep(Duration::from_millis(500)).await;
        CAPTURING.store(false, Ordering::SeqCst);
    })
    .await;
    let log = String::from_utf8_lossy(&CAPTURED.lock().unwrap()).into_owned();
    assert!(log.contains("input stream"), "the session was logged at every level (the input stream is named)");
    for ch in MARKER {
        let unit = u32::from(ch);
        assert!(!log.contains(ch), "the log contains the typed character U+{unit:04X}");
        // Its code as a number on its own (not part of a longer number, an address or an id).
        for (form, digit) in [(unit.to_string(), is_decimal as fn(char) -> bool), (format!("{unit:x}"), is_hex), (format!("{unit:X}"), is_hex)] {
            assert!(!contains_token(&log, &form, digit), "the log contains {form:?}, the code of a typed character");
        }
    }
}

fn is_decimal(c: char) -> bool {
    c.is_ascii_digit()
}

fn is_hex(c: char) -> bool {
    c.is_ascii_hexdigit()
}

/// Whether `form` appears in `log` with no `digit` right before or after it.
fn contains_token(log: &str, form: &str, digit: fn(char) -> bool) -> bool {
    log.match_indices(form).any(|(at, _)| {
        let before = log[..at].chars().next_back();
        let after = log[at + form.len()..].chars().next();
        !before.is_some_and(digit) && !after.is_some_and(digit)
    })
}
