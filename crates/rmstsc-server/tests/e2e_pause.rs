//! End to end, pause and resume instead of reconnect (plan 7, recommendation 8): our client's
//! engine with the own transport against `rmstsc-server` with QUIC on, QUIC through `rmstsc-chaos`'s
//! UDP relay, which silences the link, moves the client to another address or lets a restarted
//! server answer. A pause logs nothing on, the server keeps the session of a silent client, lets go
//! of what it held and restarts its picture with a whole frame when it is heard again.
//!
//! Most tests shorten the pause and stall times to 1 s (`PauseTiming`, `QuicLimits`) so they wait
//! few real seconds; the ten-second silence and the release of a held key keep the plan's times.
#![allow(clippy::unwrap_used)]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rmstsc_chaos::UdpChaos;
use rmstsc_resilience::{Backoff, Limits, ReconnectController, StopReason};
use rmstsc_server::{
    AddressPolicy, Authentication, Credentials, DisplaySource, Held as HeldInput, InjectedInput, InjectedScreen, Input, InputSink, OwnTransport,
    QuicLimits, ScreenMap, Server, ServerConfig, ServerStats, pattern,
};
use rmstsc_session::{
    ChosenTransport, InputHandle, IronRdpEngine, NetworkChanges, OwnTransportState, PauseTiming, QuicOffer, Secret, SessionEvent, SessionInput,
    Supervisor, Target, input_channel,
};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const WIDTH: u16 = 800;
const HEIGHT: u16 = 600;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn localhost(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn get(counter: &AtomicU64) -> u64 {
    ServerStats::get(counter)
}

/// The UDP relay to `quic`, which moves its upstream-facing socket when the client moves to a new
/// socket, as a NAT does (the paused client takes a new socket now and then).
async fn relay_to(quic: SocketAddr) -> UdpChaos {
    let relay = UdpChaos::start(quic).await.unwrap();
    relay.set_follow_client_moves(true);
    relay
}

/// Shortened times: paused, and stalled, after 1 s without a packet.
fn quick_pause() -> PauseTiming {
    PauseTiming { poll: Duration::from_millis(100), after: Duration::from_secs(1), ..PauseTiming::default() }
}

fn quick_stall() -> QuicLimits {
    QuicLimits { stall: Duration::from_secs(1), stall_poll: Duration::from_millis(100), ..QuicLimits::default() }
}

struct TestServer {
    tcp: SocketAddr,
    quic: SocketAddr,
    sha256: [u8; 32],
    stats: Arc<ServerStats>,
    dir: std::path::PathBuf,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Remove `dir` when dropped (not for a server whose successor reuses its certificate).
    owns_dir: bool,
}

impl TestServer {
    /// Stops the server and waits for its thread; its directory (and certificate) stays.
    async fn stop(mut self) -> std::path::PathBuf {
        self.owns_dir = false;
        drop(self.shutdown.take());
        let thread = self.thread.take().unwrap();
        tokio::task::spawn_blocking(move || thread.join().unwrap()).await.unwrap();
        self.dir.clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        drop(self.shutdown.take());
        if self.owns_dir {
            drop(std::fs::remove_dir_all(&self.dir));
        }
    }
}

fn fresh_dir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("rmstsc-server-e2e-pause-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)))
}

/// The server on 127.0.0.1 with TCP and QUIC, the test pattern, and "user"/`password`, in `dir`
/// (its certificate is kept there), QUIC on `quic_port` (0: any).
async fn spawn_server_in(dir: std::path::PathBuf, quic_port: u16, tweak: impl FnOnce(&mut ServerConfig) + Send + 'static) -> TestServer {
    let mut config = ServerConfig::new(0, dir.clone());
    config.listen = vec![localhost(0)];
    config.authentication = Authentication::FixedForTests {
        accounts: vec![Credentials { username: "user".to_owned(), password: "pass".to_owned(), domain: None }],
        allowed_user: Some("user".to_owned()),
    };
    config.display = DisplaySource::TestPattern { width: WIDTH, height: HEIGHT };
    config.own_transport = Some(OwnTransport::new(vec![localhost(quic_port)]));
    tweak(&mut config);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("rmstsc-server-under-test".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                // A restarted server takes the port its predecessor let go of a moment ago.
                let mut tries = 0;
                let server = loop {
                    match Server::bind(config.clone()).await {
                        Ok(server) => break server,
                        Err(error) if tries < 50 => {
                            tries += 1;
                            drop(error);
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        Err(error) => panic!("{error:#}"),
                    }
                };
                let _ = ready_tx.send((server.local_addrs()[0], server.quic_addrs()[0], server.certificate_sha256(), server.stats()));
                tokio::select! {
                    r = server.run() => r.unwrap(),
                    _ = shutdown_rx => {}
                }
            });
        })
        .unwrap();
    let (tcp, quic, sha256, stats) = ready_rx.await.unwrap();
    TestServer { tcp, quic, sha256, stats, dir, shutdown: Some(shutdown), thread: Some(thread), owns_dir: true }
}

async fn spawn_server(tweak: impl FnOnce(&mut ServerConfig) + Send + 'static) -> TestServer {
    spawn_server_in(fresh_dir(), 0, tweak).await
}

/// A target to the server's TCP port with the own transport to `quic`'s port (127.0.0.1), pinned
/// to the server's certificate.
fn target(server: &TestServer, quic: SocketAddr) -> Target {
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
        own_transport: Some(QuicOffer { port: quic.port() }),
    }
}

struct Client {
    rx: mpsc::Receiver<SessionEvent>,
    close: CancellationToken,
    task: tokio::task::JoinHandle<StopReason>,
    own: OwnTransportState,
    network: NetworkChanges,
    input: InputHandle,
}

fn start_client(target: &Target, timing: PauseTiming) -> Client {
    let network = NetworkChanges::default();
    let engine = IronRdpEngine::new(target).unwrap().with_network_changes(network.clone()).with_pause_timing(timing);
    let own = engine.own_transport().expect("the own transport was asked for");
    let (input, source) = input_channel(64);
    let (tx, rx) = mpsc::channel(1024);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()))
        .with_network_changes(network.clone())
        .with_input(source);
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    Client { rx, close, task, own, network, input }
}

/// The next control event (frames and pointer events skipped).
async fn next_control(c: &mut Client) -> SessionEvent {
    loop {
        match c.rx.recv().await.expect("the session's events ended") {
            SessionEvent::FrameReady | SessionEvent::Pointer(_) => {}
            other => return other,
        }
    }
}

/// Waits for the next control event and checks it is `want` (by its variant).
async fn expect_control(c: &mut Client, want: &str) -> SessionEvent {
    let event = next_control(c).await;
    assert!(format!("{event:?}").starts_with(want), "wanted {want}, got {event:?}");
    event
}

/// The client reconnects within `within`. A link that went quiet before it may pause the session
/// first, and packets still on their way may resume it: `Paused`, then `InputReset` and `Resumed`,
/// in that order, may come before `Reconnecting`. Nothing else may.
async fn reconnects(c: &mut Client, within: Duration) {
    let seen = std::sync::Mutex::new(Vec::new());
    let wait = async {
        loop {
            let event = next_control(c).await;
            let mut seen = seen.lock().unwrap();
            let allowed = match (seen.last(), &event) {
                (_, SessionEvent::Reconnecting { attempt: 1, .. }) => return,
                (None | Some(SessionEvent::Resumed), SessionEvent::Paused) => true,
                (Some(SessionEvent::Paused), SessionEvent::InputReset) => true,
                (Some(SessionEvent::InputReset), SessionEvent::Resumed) => true,
                _ => false,
            };
            assert!(allowed, "wanted Reconnecting, got {event:?} after {seen:?}");
            seen.push(event);
        }
    };
    let done = timeout(within, wait).await;
    assert!(done.is_ok(), "no Reconnecting within {within:?}, only {:?}", seen.lock().unwrap());
}

/// Connected, and the first picture arrived.
async fn connected(c: &mut Client) {
    loop {
        match c.rx.recv().await.expect("the session's events ended") {
            SessionEvent::Connected => break,
            SessionEvent::Stopped(reason) => panic!("stopped: {reason:?}"),
            _ => {}
        }
    }
    frame(c).await;
}

/// A picture arrives (any control event in between is a failure).
async fn frame(c: &mut Client) {
    loop {
        match c.rx.recv().await.expect("the session's events ended") {
            SessionEvent::FrameReady => return,
            SessionEvent::Pointer(_) => {}
            other => panic!("wanted a picture, got {other:?}"),
        }
    }
}

/// Paused, resumed, nothing else in between; how long the pause took to be noticed.
async fn pause_and_resume(c: &mut Client, relay: &UdpChaos, silence: Duration) -> Duration {
    relay.set_silence(true);
    let cut = Instant::now();
    expect_control(c, "Paused").await;
    let noticed = cut.elapsed();
    tokio::time::sleep(silence.saturating_sub(cut.elapsed())).await;
    relay.set_silence(false);
    expect_control(c, "InputReset").await;
    expect_control(c, "Resumed").await;
    noticed
}

async fn limit<F: std::future::Future>(f: F) -> F::Output {
    timeout(Duration::from_secs(120), f).await.expect("test timed out")
}

async fn eventually(what: &str, within: Duration, check: impl Fn() -> bool) -> Duration {
    let started = Instant::now();
    while !check() {
        assert!(started.elapsed() < within, "{what}: not within {within:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    started.elapsed()
}

async fn stop(c: Client) {
    c.close.cancel();
    assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);
}

/// One logon, nothing ended, nothing resumed with a cookie: the session went on as it was.
fn one_logon_no_reconnect(server: &TestServer) {
    let s = &server.stats;
    assert_eq!(get(&s.sessions_started), 1, "one logon");
    assert_eq!(get(&s.logons_failed), 0);
    assert_eq!(get(&s.sessions_resumed_with_cookie), 0, "no reconnect");
    assert_eq!(get(&s.connections_ended), 0, "the connection was kept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silence_for_ten_seconds_pauses_and_resumes_one_connect() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let relay = relay_to(server.quic).await;
        let mut c = start_client(&target(&server, relay.addr()), PauseTiming::default());
        connected(&mut c).await;
        assert_eq!(c.own.current(), Some(ChosenTransport::Quic));
        let noticed = pause_and_resume(&mut c, &relay, Duration::from_secs(10)).await;
        // Three seconds without a packet, read twice a second (the target: a card within 4 s).
        assert!(noticed >= Duration::from_millis(2500) && noticed < Duration::from_secs(4), "paused after {noticed:?}");
        assert!(!c.own.paused(), "resumed");
        frame(&mut c).await;
        let counts = c.own.counts();
        assert_eq!((counts.inside_quic, counts.pauses, counts.probe_connections_used), (1, 1, 0));
        assert_eq!(get(&server.stats.quic_stalls), 1, "the server saw its client stall");
        eventually("the server hears its client again", Duration::from_secs(5), || get(&server.stats.quic_stalls_ended) == 1).await;
        one_logon_no_reconnect(&server);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_address_keeps_the_session() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let relay = relay_to(server.quic).await;
        let mut c = start_client(&target(&server, relay.addr()), quick_pause());
        connected(&mut c).await;
        relay.change_address().unwrap();
        eventually("the server sees the client at its new address", Duration::from_secs(10), || get(&server.stats.quic_paths_changed) == 1).await;
        frame(&mut c).await;
        frame(&mut c).await;
        assert_eq!(get(&server.stats.quic_paths_refused), 0);
        one_logon_no_reconnect(&server);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebind_after_a_route_change_keeps_the_session() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        // Straight to the server: it sees the client's own new socket.
        let mut c = start_client(&target(&server, server.quic), quick_pause());
        connected(&mut c).await;
        c.network.signal();
        eventually("the endpoint has a new socket", Duration::from_secs(5), || c.own.counts().rebinds == 1).await;
        eventually("the server sees the client at its new address", Duration::from_secs(10), || get(&server.stats.quic_paths_changed) == 1).await;
        frame(&mut c).await;
        frame(&mut c).await;
        one_logon_no_reconnect(&server);
        stop(c).await;
    })
    .await;
}

/// A server is stopped while its client is paused (the link silent) and started again on the same
/// ports with the same certificate and the accounts `tweak` gives; then the link returns. The
/// client's probes find it; the paused connection, which the new server does not know, is given up.
async fn restart_during_a_pause(tweak: impl FnOnce(&mut ServerConfig) + Send + 'static) -> (TestServer, Client, UdpChaos) {
    restart_during_a_pause_with(quick_pause(), Duration::ZERO, tweak).await
}

/// [`restart_during_a_pause`] with the client's `timing`; the link returns with `delay` each way.
async fn restart_during_a_pause_with(
    timing: PauseTiming,
    delay: Duration,
    tweak: impl FnOnce(&mut ServerConfig) + Send + 'static,
) -> (TestServer, Client, UdpChaos) {
    let first = spawn_server(|_| {}).await;
    let relay = relay_to(first.quic).await;
    let mut c = start_client(&target(&first, relay.addr()), timing);
    connected(&mut c).await;
    relay.set_silence(true);
    expect_control(&mut c, "Paused").await;
    // While paused, nothing logs on at the first server either.
    assert_eq!(get(&first.stats.sessions_started) + get(&first.stats.logons_failed), 1);
    let quic_port = first.quic.port();
    let dir = first.stop().await;
    let second = spawn_server_in(dir, quic_port, tweak).await;
    assert_eq!(second.quic, localhost(quic_port), "the same port");
    relay.set_delay(delay, delay);
    relay.set_silence(false);
    (second, c, relay)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_restarted_during_a_pause_is_found_by_the_probe_and_reconnected() {
    limit(async {
        let started = Instant::now();
        let (second, mut c, _relay) = restart_during_a_pause(|_| {}).await;
        let found = Instant::now();
        expect_control(&mut c, "Reconnecting").await;
        connected(&mut c).await;
        let back = found.elapsed();
        // Far sooner than the idle time.
        assert!(back < Duration::from_secs(15), "back {back:?} after the link returned ({:?} in all)", started.elapsed());
        let counts = c.own.counts();
        assert_eq!(counts.paused_connections_given_up, 1);
        assert_eq!(counts.probe_connections_used, 1, "the probe's connection carried the reconnect");
        assert_eq!(c.own.current(), Some(ChosenTransport::Quic));
        // No handshake but the probes' (one that timed out during the silence may still complete
        // and be closed): the reconnect made none of its own, its session runs in the probe's.
        let handshakes = get(&second.stats.quic_handshakes);
        assert!(handshakes >= 1 && handshakes <= counts.probes_started, "{handshakes} handshakes, {} probes", counts.probes_started);
        eventually("the new server's logon", Duration::from_secs(5), || get(&second.stats.sessions_started) == 1).await;
        assert_eq!(get(&second.stats.logons_failed), 0);
        stop(c).await;
    })
    .await;
}

/// Reconnected once, in a probe's connection: no dead one was tried before it, one logon.
async fn reconnected_in_one_probes_connection(second: &TestServer, c: &mut Client) {
    expect_control(c, "Reconnecting").await;
    connected(c).await;
    let counts = c.own.counts();
    assert_eq!((counts.paused_connections_given_up, counts.probe_connections_used), (1, 1), "given up, probes' connections used");
    eventually("the new server's logon", Duration::from_secs(5), || get(&second.stats.sessions_started) == 1).await;
    assert_eq!(get(&second.stats.logons_failed), 0);
}

/// The client's address changes while a probe's handshake is under way: the client has the
/// server's whole flight and takes the handshake for complete, the server gets the client's last
/// part from another address and ignores it. That connection is dead and must not be used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probes_connection_the_server_never_confirmed_is_not_used() {
    limit(async {
        // No rebind by the client itself: only the relay's one change of address.
        let timing = PauseTiming { rebind_every: Duration::from_secs(600), ..quick_pause() };
        let delay = Duration::from_millis(150);
        let (second, mut c, relay) = restart_during_a_pause_with(timing, delay, |_| {}).await;
        // The first large answers are the server's flight with its certificate. The client's last
        // part then waits in the relay for its delay and leaves it from the new address.
        let before = relay.counters().to_client.bytes;
        eventually("the server's flight for a probe", Duration::from_secs(15), || relay.counters().to_client.bytes >= before + 1000).await;
        relay.change_address().unwrap();
        reconnected_in_one_probes_connection(&second, &mut c).await;
        stop(c).await;
    })
    .await;
}

/// The paused client takes a new socket far more often than a probe's handshake lasts: the
/// handshakes complete all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_sockets_while_paused_do_not_break_a_probes_handshake() {
    limit(async {
        let timing = PauseTiming { poll: Duration::from_millis(10), rebind_every: Duration::from_millis(50), ..quick_pause() };
        let (second, mut c, _relay) = restart_during_a_pause_with(timing, Duration::from_millis(40), |_| {}).await;
        timeout(Duration::from_secs(20), reconnected_in_one_probes_connection(&second, &mut c)).await.expect("no probe's handshake got through within 20 s");
        assert!(c.own.counts().paused_rebinds >= 10, "new sockets all the same: {}", c.own.counts().paused_rebinds);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_password_is_never_sent_by_a_pause_or_a_probe() {
    limit(async {
        // The restarted server takes another password than the client holds.
        let (second, mut c, _relay) = restart_during_a_pause(|config| {
            config.authentication = Authentication::FixedForTests {
                accounts: vec![Credentials { username: "user".to_owned(), password: "other".to_owned(), domain: None }],
                allowed_user: Some("user".to_owned()),
            };
        })
        .await;
        // The probe reaches the new server: a handshake, no credential.
        eventually("a probe reached the new server", Duration::from_secs(15), || get(&second.stats.quic_handshakes) >= 1).await;
        assert_eq!(get(&second.stats.logons_failed) + get(&second.stats.sessions_started), 0, "a probe logs nothing on");
        // The paused connection is given up and IronRDP reconnects as after any lost link: the
        // password is tried once, refused, and never again.
        let reason = loop {
            if let SessionEvent::Stopped(reason) = next_control(&mut c).await {
                break reason;
            }
        };
        assert_eq!(reason, StopReason::AuthFailed);
        assert_eq!(get(&second.stats.logons_failed), 1, "one logon, refused, not retried");
        assert_eq!(get(&second.stats.sessions_started), 0);
        drop(c.task.await);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_held_when_the_link_goes_is_released_on_the_server_within_four_seconds() {
    use ironrdp_input::{Database, Operation, Scancode};
    limit(async {
        let fake = Arc::new(std::sync::Mutex::new(FakeInput::default()));
        let sink: Arc<std::sync::Mutex<dyn InputSink>> = fake.clone();
        let server = spawn_server(move |config| config.injected_input = Some(InjectedInput(sink))).await;
        let relay = relay_to(server.quic).await;
        let mut c = start_client(&target(&server, relay.addr()), PauseTiming::default());
        connected(&mut c).await;
        let holds = || fake.lock().unwrap().holds_any();
        let mut db = Database::new();
        assert!(c.input.send(SessionInput::FastPath(db.apply([Operation::KeyPressed(Scancode::from_u8(false, 0x1E))]))));
        eventually("the key is held on the server", Duration::from_secs(5), holds).await;
        relay.set_silence(true);
        let took = eventually("the key is let go", Duration::from_secs(4), || !holds()).await;
        assert!(took < Duration::from_secs(4), "let go after {took:?}");
        let released = fake.lock().unwrap().sent.last().cloned();
        assert_eq!(released, Some(Input::Key { scancode: 0x1E, extended: false, down: false }));
        expect_control(&mut c, "Paused").await;
        relay.set_silence(false);
        expect_control(&mut c, "InputReset").await;
        expect_control(&mut c, "Resumed").await;
        one_logon_no_reconnect(&server);
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_still_screen_stalls_and_resumes_like_a_moving_one() {
    limit(async {
        for moving in [true, false] {
            let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
            screen.motion().store(moving, Ordering::SeqCst);
            let injected = InjectedScreen(screen);
            let server = spawn_server(move |config| {
                config.display = DisplaySource::Injected(injected);
                config.inject_input = false;
                config.own_transport.as_mut().unwrap().limits = quick_stall();
            })
            .await;
            let relay = relay_to(server.quic).await;
            // H.264 where our client decodes it (Windows): the whole picture after a stall is a
            // key frame. (Bitmaps of a still screen show nothing: IronRDP sends only changed tiles.)
            let h264 = cfg!(windows);
            let mut c = start_client(&Target { h264, ..target(&server, relay.addr()) }, quick_pause());
            connected(&mut c).await;
            if h264 {
                eventually("H.264 frames", Duration::from_secs(10), || get(&server.stats.h264_frames) >= 1).await;
            }
            let keys = get(&server.stats.h264_key_frames);
            pause_and_resume(&mut c, &relay, Duration::from_secs(3)).await;
            assert_eq!(get(&server.stats.quic_stalls), 1, "moving: {moving}");
            // The server hears the client a moment before or after the client hears it.
            eventually("the server hears its client again", Duration::from_secs(5), || get(&server.stats.quic_stalls_ended) == 1).await;
            if h264 {
                eventually("a key frame on return", Duration::from_secs(5), || get(&server.stats.h264_key_frames) > keys).await;
            }
            if moving {
                frame(&mut c).await;
            }
            one_logon_no_reconnect(&server);
            stop(c).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_client_is_kept_for_the_limit_and_gets_a_key_frame_on_return() {
    limit(async {
        let idle = Duration::from_secs(6);
        let screen = Arc::new(pattern::PatternScreen::new(WIDTH, HEIGHT));
        let injected = InjectedScreen(screen);
        let server = spawn_server(move |config| {
            config.display = DisplaySource::Injected(injected);
            config.inject_input = false;
            config.own_transport.as_mut().unwrap().limits = QuicLimits { idle, ..quick_stall() };
        })
        .await;
        let relay = relay_to(server.quic).await;
        // Bitmaps: no acknowledgement window stops the capture here, only the stall does. (The key
        // frame of H.264 on return is checked in `a_still_screen_stalls_and_resumes_like_a_moving_one`.)
        let mut c = start_client(&target(&server, relay.addr()), quick_pause());
        connected(&mut c).await;

        // Silent for less than the idle time: kept, nothing captured for it meanwhile.
        relay.set_silence(true);
        expect_control(&mut c, "Paused").await;
        eventually("the server sees the stall", Duration::from_secs(3), || get(&server.stats.quic_stalls) == 1).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let batches = get(&server.stats.screen_batches);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(get(&server.stats.screen_batches), batches, "nothing is captured for a stalled client");
        relay.set_silence(false);
        expect_control(&mut c, "InputReset").await;
        expect_control(&mut c, "Resumed").await;
        frame(&mut c).await;
        eventually("the picture goes on", Duration::from_secs(5), || get(&server.stats.screen_batches) > batches).await;
        one_logon_no_reconnect(&server);

        // Silent for longer: the connection ends at the idle time, and only then.
        relay.set_silence(true);
        let cut = Instant::now();
        let ended = eventually("the server ends the connection", Duration::from_secs(15), || get(&server.stats.connections_ended) == 1).await;
        assert!(ended + Duration::from_millis(500) >= idle, "ended after {ended:?} of silence");
        assert!(cut.elapsed() < idle + Duration::from_secs(4));
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_returning_from_a_refused_address_is_ended() {
    fn allowed(ip: std::net::IpAddr) -> bool {
        ip != std::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))
    }
    limit(async {
        let server = spawn_server(|config| config.address_policy = AddressPolicy::Custom(allowed)).await;
        let relay = relay_to(server.quic).await;
        let mut c = start_client(&target(&server, relay.addr()), quick_pause());
        connected(&mut c).await;
        relay.change_address_to(SocketAddr::from((Ipv4Addr::new(127, 0, 0, 2), 0))).unwrap();
        eventually("the new address is refused", Duration::from_secs(10), || get(&server.stats.quic_paths_refused) == 1).await;
        eventually("the session's connection ended", Duration::from_secs(10), || get(&server.stats.connections_ended) == 1).await;
        // With the pause after 1 s the client may pause while the server's close is on its way.
        reconnects(&mut c, Duration::from_secs(15)).await;
        stop(c).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_silence_timeout_does_not_end_a_paused_session() {
    limit(async {
        let server = spawn_server(|config| config.own_transport.as_mut().unwrap().limits = quick_stall()).await;
        let relay = relay_to(server.quic).await;
        let target = Target { silence_timeout: Some(Duration::from_secs(2)), ..target(&server, relay.addr()) };
        let mut c = start_client(&target, quick_pause());
        connected(&mut c).await;
        // Silent for twice the silence timeout: paused, not reconnected.
        pause_and_resume(&mut c, &relay, Duration::from_secs(4)).await;
        frame(&mut c).await;
        one_logon_no_reconnect(&server);
        stop(c).await;
    })
    .await;
}

/// Feeds every event to the headless client's metrics until `until` says stop; the event it
/// stopped at is recorded too.
async fn observe_until(c: &mut Client, m: &mut rmstsc::metrics::Metrics, started: Instant, until: impl Fn(&SessionEvent) -> bool) -> SessionEvent {
    loop {
        let event = c.rx.recv().await.expect("the session's events ended");
        m.observe(&event, started.elapsed(), Some(&c.own));
        if until(&event) {
            return event;
        }
        if let SessionEvent::Stopped(reason) = event {
            panic!("stopped: {reason:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_metrics_name_the_transport_and_count_a_pause() {
    limit(async {
        let server = spawn_server(|_| {}).await;
        let relay = relay_to(server.quic).await;
        let mut c = start_client(&target(&server, relay.addr()), quick_pause());
        let started = Instant::now();
        let mut m = rmstsc::metrics::Metrics::default();
        // Inside QUIC there is no TCP socket: the samples come from the QUIC connection.
        let link = rmstsc_session::SharedLink::default();
        observe_until(&mut c, &mut m, started, |e| matches!(e, SessionEvent::Connected)).await;
        observe_until(&mut c, &mut m, started, |e| matches!(e, SessionEvent::FrameReady)).await;
        m.sample(&link, Some(&c.own));
        relay.set_silence(true);
        observe_until(&mut c, &mut m, started, |e| matches!(e, SessionEvent::Paused)).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        relay.set_silence(false);
        observe_until(&mut c, &mut m, started, |e| matches!(e, SessionEvent::Resumed)).await;
        observe_until(&mut c, &mut m, started, |e| matches!(e, SessionEvent::FrameReady)).await;
        m.sample(&link, Some(&c.own));
        // Before the client leaves: the server counts that end too, sooner or later.
        one_logon_no_reconnect(&server);
        c.close.cancel();
        observe_until(&mut c, &mut m, started, |e| matches!(e, SessionEvent::Stopped(_))).await;
        assert_eq!(c.task.await.unwrap(), StopReason::UserClosed);

        assert_eq!(m.transport.as_deref(), Some("quic"));
        assert_eq!(m.transports, ["quic"]);
        assert_eq!(m.pauses_ms.len(), 1, "one pause: {:?}", m.pauses_ms);
        assert!(m.pauses_ms[0] >= 2_000, "the pause lasted the silence: {:?}", m.pauses_ms);
        assert_eq!((m.connects, m.reconnect_attempts), (1, 0), "a pause is no reconnect");
        assert!(m.outages_ms.is_empty());
        assert!(m.bytes_in > 0 && m.bytes_out > 0, "the QUIC connection's traffic: {} in, {} out", m.bytes_in, m.bytes_out);
        let (min, last) = (m.round_trip_ms_min.unwrap(), m.round_trip_ms_last.unwrap());
        assert!(min > 0.0 && last > 0.0, "round trip: lowest {min} ms, last {last} ms");
        // Packets sent into the silence may be declared lost; none are invented without it.
        assert!(m.lost_packets < 10_000, "{} lost", m.lost_packets);
    })
    .await;
}
