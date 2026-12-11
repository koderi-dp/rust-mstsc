#![allow(clippy::unwrap_used)]

mod support;

use std::time::Duration;

use rmstsc_chaos::ChaosProxy;
use rmstsc_resilience::{Backoff, Limits, ReconnectController, StopReason};
use rmstsc_session::{CertificateProblem, IronRdpEngine, ServerCertificate, SessionEvent, Supervisor, Target, UdpOffer, graphics};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

struct Rig {
    _server: support::TestServer,
    proxy: ChaosProxy,
    framebuffer: rmstsc_session::SharedFramebuffer,
    link: rmstsc_session::SharedLink,
    rx: mpsc::Receiver<SessionEvent>,
    close: CancellationToken,
    task: tokio::task::JoinHandle<StopReason>,
}

async fn rig(password: &str) -> Rig {
    rig_with(password, |_| {}).await
}

async fn rig_with(password: &str, tweak: impl FnOnce(&mut Target)) -> Rig {
    let server = support::spawn_test_server().await.unwrap();
    rig_on(server, password, tweak).await
}

async fn rig_on(server: support::TestServer, password: &str, tweak: impl FnOnce(&mut Target)) -> Rig {
    let proxy = ChaosProxy::start(server.addr).await.unwrap();
    let mut target = support::target(proxy.addr(), password);
    tweak(&mut target);
    let engine = IronRdpEngine::new(&target).unwrap();
    let framebuffer = engine.framebuffer();
    let link = engine.link();
    let (tx, rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()));
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    Rig { _server: server, proxy, framebuffer, link, rx, close, task }
}

/// Consumes events until `pred` matches one; returns it.
async fn wait_for(rx: &mut mpsc::Receiver<SessionEvent>, pred: impl Fn(&SessionEvent) -> bool) -> SessionEvent {
    while let Some(ev) = rx.recv().await {
        if pred(&ev) {
            return ev;
        }
    }
    panic!("event stream ended before the expected event");
}

/// The largest per-channel difference between two `0x00RRGGBB` pixels.
fn channel_distance(a: u32, b: u32) -> u32 {
    (0..3).map(|i| ((a >> (8 * i)) & 0xFF).abs_diff((b >> (8 * i)) & 0xFF)).max().unwrap_or(0)
}

async fn limit<F: std::future::Future>(f: F) -> F::Output {
    timeout(Duration::from_secs(60), f).await.expect("test timed out")
}

#[tokio::test]
async fn connects_and_receives_a_frame() {
    limit(async {
        let mut r = rig("pass").await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        // The test server paints its whole 800x600 desktop in one colour, sent as BGRA bytes
        // 80 40 20 FF, which is 0x00204080 in IronRDP's 0x00RRGGBB form. It encodes with RemoteFX,
        // which is lossy: measured 2026-12-10, 99.7% of pixels are within 2 of the colour per
        // channel and a few tile-edge pixels stray further. A black or wrong picture fails this.
        let (size, close_enough, dirty) = r
            .framebuffer
            .take_dirty(|s| {
                let near = s.pixels.iter().filter(|p| channel_distance(**p, 0x0020_4080) <= 4).count();
                ((s.width, s.height), near * 100 >= s.pixels.len() * 99, s.dirty)
            })
            .expect("FrameReady without a changed framebuffer");
        assert_eq!(size, (800, 600));
        assert!(close_enough, "framebuffer does not hold the server's picture");
        assert_eq!(dirty, rmstsc_session::Rect { x: 0, y: 0, width: 800, height: 600 });
        r.close.cancel();
    })
    .await;
}

#[tokio::test]
async fn asking_for_udp_does_no_harm_when_the_server_offers_none() {
    limit(async {
        // The test server offers no UDP side channel, so the session must stay on TCP and work.
        let mut r = rig_with("pass", |t| t.udp = Some(UdpOffer::Default)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        r.close.cancel();
        assert_eq!(r.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[tokio::test]
async fn asking_for_h264_does_no_harm_when_the_server_sends_none() {
    limit(async {
        // The test server sends its picture as plain bitmaps, not through the graphics pipeline,
        // so this checks only that advertising mstsc's graphics sets does not break a session.
        let mut r = rig_with("pass", |t| t.h264 = true).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        r.close.cancel();
        assert_eq!(r.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

/// A graphics sink that counts how often it was made and otherwise ignores everything.
struct CountedSink;

impl rmstsc_session::GraphicsSink for CountedSink {
    fn reset(&mut self, _: u16, _: u16) {}
    fn restart(&mut self) {}
    fn create_surface(&mut self, _: u16, _: u16, _: u16) {}
    fn delete_surface(&mut self, _: u16) {}
    fn map_surface(&mut self, _: u16, _: u32, _: u32) {}
    fn map_surface_scaled(&mut self, _: u16, _: u32, _: u32, _: u32, _: u32) {}
    fn upload_rgba(&mut self, _: u16, _: graphics::Rect, _: &[u8]) {}
    fn invalidate(&mut self, _: u16, _: graphics::Rect) {}
    fn write_alpha(&mut self, _: u16, _: graphics::Rect, _: &[u8]) {}
    fn solid_fill(&mut self, _: u16, _: graphics::Color, _: &[graphics::Rect]) {}
    fn surface_to_surface(&mut self, _: u16, _: graphics::Rect, _: u16, _: &[graphics::Point]) {}
    fn surface_to_cache(&mut self, _: u16, _: graphics::Rect, _: u16) {}
    fn cache_to_surface(&mut self, _: u16, _: u16, _: &[graphics::Point]) {}
    fn evict(&mut self, _: u16) {}
    fn avc420(&mut self, _: u16, _: graphics::Picture<'_>, _: &[graphics::Region]) {}
    fn avc420_at(&mut self, _: u16, _: graphics::Picture<'_>, _: graphics::Rect) {}
    fn avc444(&mut self, _: u16, _: graphics::Avc444Variant, _: Option<graphics::Avc444View<'_>>, _: Option<graphics::Avc444View<'_>>) {}
    fn start_frame(&mut self) {}
    fn end_frame(&mut self) {}
}

#[tokio::test]
async fn a_session_with_a_graphics_sink_still_gets_the_servers_bitmaps_and_closes_normally() {
    limit(async {
        // The test server has no graphics pipeline: its bitmaps still reach the framebuffer, and
        // the sink only sits there.
        let made = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = made.clone();
        let mut r = rig_with("pass", move |t| {
            t.graphics = Some(rmstsc_session::GraphicsSinkFactory::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::new(CountedSink)
            }));
        })
        .await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let near = r
            .framebuffer
            .take_dirty(|s| s.pixels.iter().filter(|p| channel_distance(**p, 0x0020_4080) <= 4).count() * 100 >= s.pixels.len() * 99)
            .expect("FrameReady without a changed framebuffer");
        assert!(near, "framebuffer does not hold the server's picture");
        assert!(made.load(std::sync::atomic::Ordering::SeqCst) >= 1, "the connection got a sink");
        r.close.cancel();
        assert_eq!(r.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[tokio::test]
async fn recovers_after_connection_is_killed() {
    limit(async {
        let mut r = rig("pass").await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        r.proxy.kill_connections();
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Reconnecting { .. })).await;
        timeout(
            Duration::from_secs(10),
            wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)),
        )
        .await
        .expect("no reconnect within 10 s");
        assert!(r.proxy.connections_accepted() >= 2);
        r.close.cancel();
    })
    .await;
}

#[tokio::test]
async fn recovers_after_short_outage() {
    limit(async {
        let mut r = rig("pass").await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        r.proxy.set_refuse(true);
        r.proxy.kill_connections();
        tokio::time::sleep(Duration::from_secs(3)).await;
        r.proxy.set_refuse(false);
        timeout(
            Duration::from_secs(20),
            wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)),
        )
        .await
        .expect("no reconnect within 20 s of lifting the refusal");
        r.close.cancel();
    })
    .await;
}

#[tokio::test]
async fn wrong_password_is_not_retried() {
    limit(async {
        let mut r = rig("wrong").await;
        let ev = wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Stopped(_))).await;
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::AuthFailed)), "got {ev:?}");
        assert_eq!(r.proxy.connections_accepted(), 1);
        assert_eq!(r.task.await.unwrap(), StopReason::AuthFailed);
    })
    .await;
}

#[tokio::test]
async fn user_close_stops_cleanly() {
    limit(async {
        let mut r = rig("pass").await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        r.close.cancel();
        let ev = timeout(
            Duration::from_secs(5),
            wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Stopped(_))),
        )
        .await
        .expect("no stop within 5 s");
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::UserClosed)), "got {ev:?}");
    })
    .await;
}

#[cfg(any(windows, target_os = "linux"))]
#[tokio::test]
async fn the_link_reports_traffic_and_lets_go_of_the_socket_when_the_session_ends() {
    limit(async {
        let mut r = rig("pass").await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let stats = r.link.stats().expect("a connected session has link statistics");
        assert!(stats.bytes_in > 0 && stats.bytes_out > 0, "{stats:?}");
        r.close.cancel();
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Stopped(_))).await;
        // A duplicate still held would keep the connection open after IronRDP closed it.
        assert_eq!(r.link.stats(), None);
    })
    .await;
}

#[tokio::test]
async fn self_signed_certificate_is_rejected_by_default() {
    limit(async {
        let mut r = rig_with("pass", |t| t.accept_invalid_certificate = false).await;
        let ev = wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::NegotiationFailed)), "got {ev:?}");
        assert_eq!(r.proxy.connections_accepted(), 1, "a certificate failure must not be retried");
    })
    .await;
}

#[tokio::test]
async fn pinned_self_signed_certificate_is_accepted() {
    limit(async {
        let server = support::spawn_test_server().await.unwrap();
        let pin = server.cert_sha256;
        let mut r = rig_on(server, "pass", |t| {
            t.accept_invalid_certificate = false;
            t.pinned_cert_sha256 = Some(pin);
        })
        .await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        r.close.cancel();
    })
    .await;
}

#[tokio::test]
async fn wrong_pin_is_rejected_without_retry() {
    limit(async {
        let mut r = rig_with("pass", |t| {
            t.accept_invalid_certificate = false;
            t.pinned_cert_sha256 = Some([0xAB; 32]);
        })
        .await;
        let ev = wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::NegotiationFailed)), "got {ev:?}");
        assert_eq!(r.proxy.connections_accepted(), 1, "a certificate failure must not be retried");
    })
    .await;
}

#[tokio::test]
async fn wrong_password_against_tls_only_server_is_not_retried() {
    limit(async {
        let server = support::spawn_tls_only_test_server().await.unwrap();
        let mut r = rig_on(server, "wrong", |t| t.allow_tls_only = true).await;
        let ev = wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Stopped(_))).await;
        println!("stop event: {ev:?}");
        assert!(
            matches!(ev, SessionEvent::Stopped(StopReason::AuthFailed | StopReason::ConnectRejected)),
            "got {ev:?}"
        );
        assert_eq!(r.proxy.connections_accepted(), 1, "a rejected login must not be retried");
    })
    .await;
}

#[tokio::test]
async fn recovers_after_link_goes_silent() {
    limit(async {
        // The silence watchdog is opt-in; this is a link that really does drop silently.
        let mut r = rig_with("pass", |t| t.silence_timeout = Some(Duration::from_secs(5))).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        // The link keeps accepting bytes but nothing reaches either side: no error ever surfaces
        // from the socket, so only the client's own liveness check can notice.
        r.proxy.set_blackhole(true);
        timeout(
            Duration::from_secs(30),
            wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Reconnecting { .. })),
        )
        .await
        .expect("silent link not detected within 30 s");
        r.proxy.set_blackhole(false);
        timeout(
            Duration::from_secs(30),
            wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)),
        )
        .await
        .expect("no reconnect after the link came back");
        r.close.cancel();
    })
    .await;
}

/// A real server whose desktop does not change sends nothing for as long as it is idle. That is
/// not a dead link, so the session must stay up well past the old 20 s liveness window.
#[tokio::test]
async fn idle_session_is_not_reconnected() {
    limit(async {
        let server = support::spawn_static_test_server().await.unwrap();
        let mut r = rig_on(server, "pass", |_| {}).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let quiet = timeout(Duration::from_secs(25), async {
            while let Some(ev) = r.rx.recv().await {
                match ev {
                    SessionEvent::Reconnecting { .. } | SessionEvent::Stopped(_) => return Some(ev),
                    _ => {}
                }
            }
            None
        })
        .await;
        assert!(quiet.is_err(), "an idle session was torn down: {quiet:?}");
        assert_eq!(r.proxy.connections_accepted(), 1);
        r.close.cancel();
    })
    .await;
}

#[tokio::test]
async fn recovers_via_reconnect_cookie() {
    limit(async {
        let server = support::spawn_cookie_test_server().await.unwrap();
        let mut r = rig_on(server, "pass", |_| {}).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        // Give the server time to deliver the cookie (it is sent with the logon notification).
        tokio::time::sleep(Duration::from_secs(1)).await;
        r.proxy.kill_connections();

        // The cookie path resumes inside the same engine run: Reconnecting then Connected, and no
        // `Connecting` event (which would mean the supervisor started a fresh run with credentials).
        let mut saw_reconnecting = false;
        timeout(Duration::from_secs(15), async {
            while let Some(ev) = r.rx.recv().await {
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
        .expect("no cookie reconnect within 15 s");
        assert!(r.proxy.connections_accepted() >= 2, "the engine must have opened a new TCP connection");
        r.close.cancel();
    })
    .await;
}

/// Like `rig_on`, with the supervisor's display reset and a sink factory that counts its sinks.
async fn rig_with_display_reset(
    server: support::TestServer,
    password: &str,
    limits: Limits,
) -> (Rig, rmstsc_session::DisplayReset, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let made = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = made.clone();
    let proxy = ChaosProxy::start(server.addr).await.unwrap();
    let mut target = support::target(proxy.addr(), password);
    target.graphics = Some(rmstsc_session::GraphicsSinkFactory::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::new(CountedSink)
    }));
    let engine = IronRdpEngine::new(&target).unwrap();
    let framebuffer = engine.framebuffer();
    let link = engine.link();
    let (tx, rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), limits));
    let reset = supervisor.display_reset();
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    (Rig { _server: server, proxy, framebuffer, link, rx, close, task }, reset, made)
}

#[tokio::test]
async fn a_display_reset_resumes_the_session_with_the_cookie_and_spends_no_attempt() {
    limit(async {
        // One reconnect per outage: counted, the second reset of these short connections would
        // stop the session.
        let limits = Limits { max_attempts: 1, ..Limits::default() };
        let server = support::spawn_cookie_test_server().await.unwrap();
        let (mut r, reset, sinks) = rig_with_display_reset(server, "pass", limits).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        for round in 1..=2 {
            wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
            // Give the server time to deliver the cookie (it is sent with the logon notification).
            tokio::time::sleep(Duration::from_secs(1)).await;
            let sinks_before = sinks.load(std::sync::atomic::Ordering::SeqCst);
            reset.request();
            // Resumed inside the same engine run: no `Connecting`, which would be a fresh login.
            let mut saw_reconnecting = false;
            timeout(Duration::from_secs(15), async {
                while let Some(ev) = r.rx.recv().await {
                    match ev {
                        SessionEvent::Reconnecting { .. } => saw_reconnecting = true,
                        SessionEvent::Connecting { attempt } => panic!("round {round}: fresh run started (attempt {attempt}), cookie not used"),
                        SessionEvent::Connected if saw_reconnecting => return,
                        SessionEvent::Stopped(reason) => panic!("round {round}: stopped: {reason:?}"),
                        _ => {}
                    }
                }
                panic!("event stream ended");
            })
            .await
            .expect("no resume within 15 s of the display reset");
            assert_eq!(r.proxy.connections_accepted(), round + 1, "round {round}: one new TCP connection per reset");
            assert!(sinks.load(std::sync::atomic::Ordering::SeqCst) > sinks_before, "round {round}: the resumed connection got a new sink");
        }
        r.close.cancel();
        assert_eq!(r.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[tokio::test]
async fn display_resets_while_a_wrong_password_is_tried_cause_no_retry() {
    limit(async {
        let server = support::spawn_cookie_test_server().await.unwrap();
        let (mut r, reset, _) = rig_with_display_reset(server, "wrong", Limits::default()).await;
        let stopped = timeout(Duration::from_secs(20), async {
            loop {
                reset.request();
                tokio::select! {
                    ev = r.rx.recv() => match ev {
                        Some(SessionEvent::Stopped(reason)) => return reason,
                        Some(_) => {}
                        None => panic!("event stream ended"),
                    },
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
        })
        .await
        .expect("no stop within 20 s");
        assert_eq!(stopped, StopReason::AuthFailed);
        assert_eq!(r.proxy.connections_accepted(), 1, "the password was tried once");
    })
    .await;
}

// ── An untrusted certificate, decided by the user (the window's prompt) ──────────────────────────

/// Starts a supervisor on `target` (through no proxy of its own).
fn supervise(target: &Target) -> (mpsc::Receiver<SessionEvent>, CancellationToken, tokio::task::JoinHandle<StopReason>) {
    let engine = IronRdpEngine::new(target).unwrap();
    let (tx, rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()));
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    (rx, close, task)
}

/// Strict validation, and a rejected certificate reported for the user to decide on.
fn asking(t: &mut Target) {
    t.accept_invalid_certificate = false;
    t.ask_about_certificate = true;
}

/// The certificate reported before the session stops, and why it stopped.
async fn rejected_then_stopped(rx: &mut mpsc::Receiver<SessionEvent>) -> (Option<ServerCertificate>, StopReason) {
    let mut reported = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            SessionEvent::CertificateRejected(certificate) => reported = Some(certificate),
            SessionEvent::Stopped(reason) => return (reported, reason),
            SessionEvent::Connected => panic!("connected with a certificate that should have been rejected"),
            _ => {}
        }
    }
    panic!("event stream ended before Stopped");
}

/// What the client sent on one connection, split into its parts: the X.224 connection request
/// (plain TPKT, before TLS) and then the TLS records as (content type, length).
fn tls_records(sent: &[u8]) -> Vec<(u8, usize)> {
    assert!(sent.len() >= 4 && sent[0] == 3, "the connection starts with a TPKT (X.224 connection request)");
    let tpkt = usize::from(u16::from_be_bytes([sent[2], sent[3]]));
    let mut rest = &sent[tpkt..];
    let mut records = Vec::new();
    while rest.len() >= 5 {
        let length = usize::from(u16::from_be_bytes([rest[3], rest[4]]));
        records.push((rest[0], length));
        rest = &rest[(5 + length).min(rest.len())..];
    }
    records
}

/// TLS records that can carry data after the handshake: application data longer than an encrypted
/// alert. In TLS 1.3 the client's alert after a rejected certificate is itself sent as an
/// application-data record of 19 bytes (2 alert bytes, the content type and a 16-byte tag);
/// CredSSP's first message (an NTLM or Kerberos token) is far larger.
fn data_records(records: &[(u8, usize)]) -> usize {
    const APPLICATION_DATA: u8 = 23;
    const ENCRYPTED_ALERT: usize = 2 + 1 + 16;
    records.iter().filter(|(kind, length)| *kind == APPLICATION_DATA && *length > ENCRYPTED_ALERT).count()
}

#[tokio::test]
async fn an_untrusted_certificate_is_reported_and_no_credentials_follow_the_tls_handshake() {
    limit(async {
        let server = support::spawn_test_server().await.unwrap();
        let fingerprint = server.cert_sha256;
        let mut r = rig_on(server, "pass", asking).await;
        let (reported, reason) = rejected_then_stopped(&mut r.rx).await;
        assert_eq!(reason, StopReason::CertificateRejected);
        let certificate = reported.expect("the rejected certificate is reported before the stop");
        assert_eq!(certificate.sha256, fingerprint);
        // rcgen's self-signed test certificate.
        assert!(certificate.subject.contains("CN="), "{certificate:?}");
        assert_eq!(certificate.subject, certificate.issuer, "self-signed");
        assert!(certificate.problems.contains(&CertificateProblem::UntrustedIssuer), "{certificate:?}");
        assert!(certificate.not_before.is_some() && certificate.not_after.is_some());
        assert!(!certificate.error.is_empty());
        assert_eq!(r.proxy.connections_accepted(), 1, "a rejected certificate is not retried");
        // Everything the client sent: the connection request, its TLS handshake, at most an alert.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let sent = r.proxy.client_bytes();
        assert_eq!(sent.len(), 1);
        let records = tls_records(&sent[0]);
        println!("client TLS records (type, length): {records:?}");
        assert!(records.iter().any(|(kind, _)| *kind == 22), "the TLS handshake started: {records:?}");
        assert_eq!(data_records(&records), 0, "data after the TLS handshake (CredSSP): {records:?}");
        assert_eq!(r.task.await.unwrap(), StopReason::CertificateRejected);
    })
    .await;
}

#[tokio::test]
async fn the_credential_check_sees_credssp_once_the_certificate_is_accepted() {
    limit(async {
        // The other side of the test above: with the certificate accepted, CredSSP follows the
        // handshake as application data, which `data_records` finds.
        let server = support::spawn_test_server().await.unwrap();
        let pin = server.cert_sha256;
        let mut r = rig_on(server, "pass", |t| {
            asking(t);
            t.pinned_cert_sha256 = Some(pin);
        })
        .await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let sent = r.proxy.client_bytes();
        let records = tls_records(&sent[0]);
        println!("client TLS records (type, length): {records:?}");
        assert!(data_records(&records) > 0);
        r.close.cancel();
    })
    .await;
}

#[tokio::test]
async fn accepting_the_reported_certificate_connects() {
    limit(async {
        let server = support::spawn_test_server().await.unwrap();
        let mut target = support::target(server.addr, "pass");
        asking(&mut target);
        let (mut rx, _close, task) = supervise(&target);
        let (reported, reason) = rejected_then_stopped(&mut rx).await;
        assert_eq!(reason, StopReason::CertificateRejected);
        assert_eq!(task.await.unwrap(), StopReason::CertificateRejected);
        // The user accepted: a new session with exactly that certificate pinned.
        target.pinned_cert_sha256 = Some(reported.unwrap().sha256);
        let (mut rx, close, task) = supervise(&target);
        wait_for(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[tokio::test]
async fn another_certificate_than_the_accepted_one_is_reported_and_not_retried() {
    limit(async {
        let accepted = support::spawn_test_server().await.unwrap();
        let other = support::spawn_test_server().await.unwrap();
        let (pin, presented) = (accepted.cert_sha256, other.cert_sha256);
        assert_ne!(pin, presented, "each test server has its own key");
        let mut r = rig_on(other, "pass", |t| {
            asking(t);
            t.pinned_cert_sha256 = Some(pin);
        })
        .await;
        let (reported, reason) = rejected_then_stopped(&mut r.rx).await;
        assert_eq!(reason, StopReason::CertificateRejected);
        assert_eq!(reported.map(|c| c.sha256), Some(presented));
        assert_eq!(r.proxy.connections_accepted(), 1);
    })
    .await;
}

/// A session with `first`'s certificate accepted, whose server then presents `second`'s on the
/// reconnect: the session stops on the changed certificate instead of trying again and again.
async fn certificate_changes_on_reconnect(first: support::TestServer, second: support::TestServer) {
    let (pin, changed) = (first.cert_sha256, second.cert_sha256);
    let second_addr = second.addr;
    let mut r = rig_on(first, "pass", |t| {
        asking(t);
        t.pinned_cert_sha256 = Some(pin);
    })
    .await;
    wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
    wait_for(&mut r.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
    // Give a cookie server time to deliver the cookie (it is sent with the logon notification).
    tokio::time::sleep(Duration::from_secs(1)).await;
    r.proxy.set_upstream(second_addr);
    r.proxy.kill_connections();
    let (reported, reason) = timeout(Duration::from_secs(20), rejected_then_stopped(&mut r.rx))
        .await
        .expect("no stop within 20 s of the certificate change");
    assert_eq!(reason, StopReason::CertificateRejected);
    assert_eq!(reported.map(|c| c.sha256), Some(changed));
    assert_eq!(r.proxy.connections_accepted(), 2, "one reconnect, which met the changed certificate");
    drop(second);
}

#[tokio::test]
async fn a_certificate_change_on_reconnect_stops_the_session() {
    limit(async {
        let first = support::spawn_test_server().await.unwrap();
        let second = support::spawn_test_server().await.unwrap();
        certificate_changes_on_reconnect(first, second).await;
    })
    .await;
}

#[tokio::test]
async fn a_certificate_change_on_a_cookie_reconnect_stops_the_session() {
    limit(async {
        let first = support::spawn_cookie_test_server().await.unwrap();
        let second = support::spawn_cookie_test_server().await.unwrap();
        certificate_changes_on_reconnect(first, second).await;
    })
    .await;
}

#[tokio::test]
async fn a_wrong_password_after_accepting_the_certificate_is_not_retried() {
    limit(async {
        let server = support::spawn_test_server().await.unwrap();
        let pin = server.cert_sha256;
        let mut r = rig_on(server, "wrong", |t| {
            asking(t);
            t.pinned_cert_sha256 = Some(pin);
        })
        .await;
        let ev = wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Stopped(_))).await;
        assert!(matches!(ev, SessionEvent::Stopped(StopReason::AuthFailed)), "got {ev:?}");
        assert_eq!(r.proxy.connections_accepted(), 1, "the password was tried once");
    })
    .await;
}

/// A supervised session straight to `addr`, without the chaos proxy: a client sends its UDP
/// handshake to the address it reached the server at over TCP, which must be the server's.
struct Direct {
    rx: mpsc::Receiver<SessionEvent>,
    close: CancellationToken,
    task: tokio::task::JoinHandle<StopReason>,
}

fn start_direct(addr: std::net::SocketAddr, udp: Option<UdpOffer>) -> Direct {
    let mut target = support::target(addr, "pass");
    target.udp = udp;
    let engine = IronRdpEngine::new(&target).unwrap();
    let (tx, rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()));
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    Direct { rx, close, task }
}

/// How long a session to `addr` takes to connect, closed again afterwards.
async fn time_to_connect(addr: std::net::SocketAddr, udp: Option<UdpOffer>) -> Duration {
    let started = std::time::Instant::now();
    let mut s = start_direct(addr, udp);
    wait_for(&mut s.rx, |e| matches!(e, SessionEvent::Connected)).await;
    let elapsed = started.elapsed();
    s.close.cancel();
    assert_eq!(s.task.await.unwrap(), StopReason::UserClosed);
    elapsed
}

#[tokio::test]
async fn udp_that_gets_no_answer_does_not_delay_the_connection() {
    limit(async {
        // The server offers UDP, but the client's handshake goes to the server's address, where
        // only this socket listens and answers nothing, as behind a firewall that drops UDP.
        let server = support::spawn_udp_test_server(|tcp| std::net::SocketAddr::new(tcp.ip(), 0)).await.unwrap();
        let silent = tokio::net::UdpSocket::bind(server.addr).await.unwrap();

        let without_udp = time_to_connect(server.addr, None).await;
        let started = std::time::Instant::now();
        let mut s = start_direct(server.addr, Some(UdpOffer::Default));
        wait_for(&mut s.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let with_udp = started.elapsed();
        assert!(
            with_udp < without_udp + Duration::from_secs(1),
            "unanswered UDP delayed the connection: {with_udp:?}, against {without_udp:?} without UDP"
        );

        // The client did try UDP, alongside the session.
        let mut datagram = [0u8; 2048];
        timeout(Duration::from_secs(5), silent.recv_from(&mut datagram))
            .await
            .expect("the client's UDP handshake reached the server's address")
            .unwrap();
        // Until it gives up: then nothing more comes.
        while timeout(Duration::from_secs(3), silent.recv_from(&mut datagram)).await.is_ok() {}

        // And the session goes on over TCP, never lost on the way.
        loop {
            match s.rx.recv().await.expect("the session goes on") {
                SessionEvent::FrameReady => break,
                SessionEvent::Pointer(_) => {}
                other => panic!("the session must go on over TCP, got {other:?}"),
            }
        }
        let mut seen = Vec::new();
        while let Ok(event) = s.rx.try_recv() {
            seen.push(event);
        }
        assert!(
            seen.iter().all(|e| matches!(e, SessionEvent::FrameReady | SessionEvent::Pointer(_))),
            "got {seen:?}"
        );
        s.close.cancel();
        assert_eq!(s.task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}

#[tokio::test]
async fn a_working_udp_side_channel_leaves_the_session_working() {
    limit(async {
        // The server listens for the UDP handshake on its own address, so the side channel comes
        // up, during the session.
        let server = support::spawn_udp_test_server(|tcp| tcp).await.unwrap();
        let mut target = support::target(server.addr, "pass");
        target.udp = Some(UdpOffer::Default);
        let engine = IronRdpEngine::new(&target).unwrap();
        let (input, source) = rmstsc_session::input_channel(64);
        let supervisor =
            Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
        let (tx, mut rx) = mpsc::channel(256);
        let close = CancellationToken::new();
        let task = tokio::spawn(supervisor.run(tx, close.clone()));
        wait_for(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;

        // Long enough for the side channel to come up on loopback (about 100 ms), then the session
        // must still carry input to the server, without having been lost on the way.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let mut db = ironrdp_input::Database::new();
        let a = ironrdp_input::Scancode::from_u8(false, 0x1E);
        assert!(input.send(rmstsc_session::SessionInput::FastPath(db.apply([ironrdp_input::Operation::KeyPressed(a)]))));
        while server.keys.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        while let Ok(event) = rx.try_recv() {
            assert!(matches!(event, SessionEvent::FrameReady | SessionEvent::Pointer(_)), "got {event:?}");
        }
        close.cancel();
        assert_eq!(task.await.unwrap(), StopReason::UserClosed);
    })
    .await;
}
