//! x86_64 only: the test server's rustls crypto provider (`ring`) needs clang-cl to build on ARM64 Windows.
#![cfg(target_arch = "x86_64")]
#![allow(clippy::unwrap_used)]

mod support;

use std::time::Duration;

use rmstsc_chaos::ChaosProxy;
use rmstsc_resilience::{Backoff, Limits, ReconnectController, StopReason};
use rmstsc_session::{IronRdpEngine, SessionEvent, Supervisor, Target};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

struct Rig {
    _server: support::TestServer,
    proxy: ChaosProxy,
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
    let (tx, rx) = mpsc::channel(256);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()));
    let task = tokio::spawn(supervisor.run(tx, close.clone()));
    Rig { _server: server, proxy, rx, close, task }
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

async fn limit<F: std::future::Future>(f: F) -> F::Output {
    timeout(Duration::from_secs(60), f).await.expect("test timed out")
}

#[tokio::test]
async fn connects_and_receives_a_frame() {
    limit(async {
        let mut r = rig("pass").await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let SessionEvent::Frame(f) = wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Frame(_))).await else {
            unreachable!()
        };
        assert_eq!((f.width, f.height), (800, 600));
        r.close.cancel();
    })
    .await;
}

#[tokio::test]
async fn recovers_after_connection_is_killed() {
    limit(async {
        let mut r = rig("pass").await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Frame(_))).await;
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
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Frame(_))).await;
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
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Frame(_))).await;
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
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Frame(_))).await;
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
        wait_for(&mut r.rx, |e| matches!(e, SessionEvent::Frame(_))).await;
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
