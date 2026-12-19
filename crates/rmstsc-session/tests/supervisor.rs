use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmstsc_resilience::{Backoff, ConnectFailure, Limits, ReconnectController, ServerEndReason, SessionEnd};
use rmstsc_resilience::StopReason;
use rmstsc_session::{DisplayReset, Engine, EngineEvent, InputHandle, NetworkChanges, PointerEvent, RetryNow, SessionEvent, SessionInput, Supervisor, input_channel};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
enum Step {
    Connected,
    Reconnected,
    /// Emit this many frames as fast as the channel takes them.
    Frames(u32),
    Ended(SessionEnd),
    Wait(Duration),
    /// A reconnect prompt carrying the engine's attempt number.
    Prompt(u32),
    PointerHidden,
    PointerPosition(u16, u16),
    WaitForClose,
    /// Waits until the supervisor breaks the connection (`Engine::break_connection`), as a
    /// connection whose socket was shut down would notice it.
    WaitForBreak,
    /// Reports a rejected certificate with this first fingerprint byte.
    CertificateRejected(u8),
    /// The connection went silent (the own transport's pause).
    Paused,
    /// Packets arrive again on the same connection.
    Resumed,
}

/// Input received by the fake engine: (zero-based engine run, resize width used as a marker, or
/// [`CLIPBOARD`]).
type Received = Arc<Mutex<Vec<(u32, u16)>>>;

/// Marks a clipboard message among the received input.
const CLIPBOARD: u16 = u16::MAX;

struct ScriptedEngine {
    scripts: Arc<Mutex<VecDeque<Vec<Step>>>>,
    starts: Arc<AtomicU32>,
    answers: Arc<Mutex<Vec<bool>>>,
    received: Received,
    /// Calls of `break_connection`, and a wake-up for `Step::WaitForBreak`.
    breaks: Arc<AtomicU32>,
    broken: Arc<tokio::sync::Notify>,
}

impl Engine for ScriptedEngine {
    fn break_connection(&self) {
        self.breaks.fetch_add(1, Ordering::SeqCst);
        self.broken.notify_one();
    }

    fn start(
        &self,
        events: mpsc::Sender<EngineEvent>,
        mut input: mpsc::Receiver<SessionInput>,
        close: CancellationToken,
    ) -> JoinHandle<()> {
        let run = self.starts.fetch_add(1, Ordering::SeqCst);
        let received = self.received.clone();
        tokio::spawn(async move {
            while let Some(i) = input.recv().await {
                let marker = match i {
                    SessionInput::Resize { width, .. } => width,
                    SessionInput::Clipboard(_) => CLIPBOARD,
                    SessionInput::FastPath(_) => continue,
                };
                #[allow(clippy::unwrap_used)]
                received.lock().unwrap().push((run, marker));
            }
        });
        #[allow(clippy::unwrap_used)]
        let script = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
        let answers = self.answers.clone();
        let broken = self.broken.clone();
        tokio::spawn(async move {
            for step in script {
                match step {
                    Step::Connected => drop(events.send(EngineEvent::Connected).await),
                    Step::Reconnected => drop(events.send(EngineEvent::Reconnected).await),
                    Step::PointerHidden => drop(events.send(EngineEvent::Pointer(PointerEvent::Hidden)).await),
                    Step::PointerPosition(x, y) => {
                        drop(events.send(EngineEvent::Pointer(PointerEvent::Position { x, y })).await);
                    }
                    Step::Frames(n) => {
                        for _ in 0..n {
                            // Frame notifications are droppable: a full channel must not stall the engine.
                            drop(events.try_send(EngineEvent::FrameReady));
                            tokio::task::yield_now().await;
                        }
                    }
                    Step::Ended(e) => {
                        drop(events.send(EngineEvent::Ended(e)).await);
                        return;
                    }
                    Step::Wait(d) => tokio::time::sleep(d).await,
                    Step::Prompt(attempt) => {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        drop(events.send(EngineEvent::ReconnectPrompt { attempt, respond: tx }).await);
                        if let Ok(a) = rx.await {
                            #[allow(clippy::unwrap_used)]
                            answers.lock().unwrap().push(a);
                        }
                    }
                    Step::WaitForBreak => broken.notified().await,
                    Step::Paused => drop(events.send(EngineEvent::Paused).await),
                    Step::Resumed => drop(events.send(EngineEvent::Resumed).await),
                    Step::CertificateRejected(first) => {
                        let mut certificate = rmstsc_session::ServerCertificate::describe(b"certificate", "UnknownIssuer", std::time::SystemTime::now());
                        certificate.sha256[0] = first;
                        drop(events.send(EngineEvent::CertificateRejected(certificate)).await);
                    }
                    Step::WaitForClose => {
                        close.cancelled().await;
                        drop(events.send(EngineEvent::Ended(SessionEnd::UserClosed)).await);
                        return;
                    }
                }
            }
        })
    }
}

struct Harness {
    retry_now: RetryNow,
    display_reset: DisplayReset,
    breaks: Arc<AtomicU32>,
    network: NetworkChanges,
    starts: Arc<AtomicU32>,
    answers: Arc<Mutex<Vec<bool>>>,
    received: Received,
    input: InputHandle,
    close: CancellationToken,
    rx: mpsc::Receiver<SessionEvent>,
    task: tokio::task::JoinHandle<StopReason>,
}

fn setup(scripts: Vec<Vec<Step>>) -> Harness {
    setup_with(Backoff::default(), scripts)
}

fn setup_with(backoff: Backoff, scripts: Vec<Vec<Step>>) -> Harness {
    setup_full(backoff, Limits::default(), scripts)
}

fn setup_full(backoff: Backoff, limits: Limits, scripts: Vec<Vec<Step>>) -> Harness {
    let breaks = Arc::new(AtomicU32::new(0));
    let starts = Arc::new(AtomicU32::new(0));
    let answers = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::new(Mutex::new(Vec::new()));
    let engine = ScriptedEngine {
        scripts: Arc::new(Mutex::new(scripts.into())),
        starts: starts.clone(),
        answers: answers.clone(),
        received: received.clone(),
        breaks: breaks.clone(),
        broken: Arc::new(tokio::sync::Notify::new()),
    };
    let (input, source) = input_channel(16);
    let network = NetworkChanges::default();
    let sup = Supervisor::new(engine, ReconnectController::new(backoff, limits))
        .with_input(source)
        .with_network_changes(network.clone());
    let retry_now = sup.retry_now();
    let display_reset = sup.display_reset();
    let (tx, rx) = mpsc::channel(64);
    let close = CancellationToken::new();
    let task = tokio::spawn(sup.run(tx, close.clone()));
    Harness { retry_now, display_reset, breaks, network, starts, answers, received, input, close, rx, task }
}

/// Labels for the control events. `InputReset` is left out here (tests about it use `label_all`),
/// so the plan 1 sequences stay as they were.
fn label(e: &SessionEvent) -> Option<String> {
    match e {
        SessionEvent::InputReset | SessionEvent::Pointer(_) => None,
        other => label_all(other),
    }
}

fn label_all(e: &SessionEvent) -> Option<String> {
    Some(match e {
        SessionEvent::Connecting { attempt } => format!("connecting:{attempt}"),
        SessionEvent::Connected => "connected".into(),
        SessionEvent::InputReset => "input_reset".into(),
        SessionEvent::Reconnecting { attempt, .. } => format!("reconnecting:{attempt}"),
        SessionEvent::FrameReady => return None,
        SessionEvent::Pointer(PointerEvent::Hidden) => "pointer:hidden".into(),
        SessionEvent::Pointer(PointerEvent::Position { x, y }) => format!("pointer:{x},{y}"),
        SessionEvent::Pointer(_) => "pointer:other".into(),
        SessionEvent::CertificateRejected(c) => format!("certificate:{:02x}", c.sha256[0]),
        SessionEvent::Paused => "paused".into(),
        SessionEvent::Resumed => "resumed".into(),
        SessionEvent::Stopped(r) => format!("stopped:{r:?}"),
    })
}

fn resize(width: u16) -> SessionInput {
    SessionInput::Resize { width, height: 600, scale_factor: 100 }
}

/// Waits for the next event whose `label_all` equals `want`.
async fn next_labelled(h: &mut Harness, want: &str) {
    while let Some(e) = h.rx.recv().await {
        if label_all(&e).as_deref() == Some(want) {
            return;
        }
    }
    panic!("event stream ended before {want}");
}

/// Lets spawned tasks run (the fake engine forwards input on its own task).
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

/// Collects labels until the channel closes. Cancels `close` after the
/// `nth` (1-based) occurrence of `cancel_on`.
async fn collect(h: &mut Harness, cancel_on: Option<(&str, usize)>) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(e) = h.rx.recv().await {
        if let Some(l) = label(&e) {
            out.push(l.clone());
            if let Some((want, nth)) = cancel_on
                && l == want
                && out.iter().filter(|x| **x == want).count() == nth
            {
                h.close.cancel();
            }
        }
    }
    out
}

fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[tokio::test(start_paused = true)]
async fn auth_failure_stops_without_retry() {
    let mut h = setup(vec![vec![Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Auth))]]);
    let labels = collect(&mut h, None).await;
    assert_eq!(labels, ["connecting:0", "stopped:AuthFailed"]);
    assert_eq!(h.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_rejected_certificate_is_passed_on_and_stops_without_retry() {
    let rejected = vec![Step::CertificateRejected(0xAB), Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Certificate))];
    let mut h = setup(vec![rejected.clone(), rejected]);
    let labels = collect(&mut h, None).await;
    assert_eq!(labels, ["connecting:0", "certificate:ab", "stopped:CertificateRejected"]);
    assert_eq!(h.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_certificate_rejected_on_a_reconnect_stops_the_session_instead_of_retrying() {
    // A TLS failure after a first success is retried as a broken link; a certificate the user has
    // to decide on is not, however long the session ran.
    let mut h = setup(vec![
        vec![Step::Connected, Step::Wait(s(60)), Step::Ended(SessionEnd::TransportLost)],
        vec![Step::CertificateRejected(0xCD), Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Certificate))],
        vec![Step::Connected, Step::WaitForClose],
    ]);
    let labels = collect(&mut h, None).await;
    assert_eq!(
        labels,
        ["connecting:0", "connected", "reconnecting:1", "connecting:1", "certificate:cd", "stopped:CertificateRejected"]
    );
    assert_eq!(h.starts.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn transport_loss_without_cookie_reconnects_with_new_engine_run() {
    let mut h = setup(vec![
        vec![Step::Connected, Step::Wait(s(60)), Step::Ended(SessionEnd::TransportLost)],
        vec![Step::Connected, Step::WaitForClose],
    ]);
    let labels = collect(&mut h, Some(("connected", 2))).await;
    assert_eq!(
        labels,
        ["connecting:0", "connected", "reconnecting:1", "connecting:1", "connected", "stopped:UserClosed"]
    );
    assert_eq!(h.starts.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn cookie_prompt_is_answered_true_and_session_continues() {
    let mut h = setup(vec![vec![
        Step::Connected,
        Step::Wait(s(60)),
        Step::Prompt(1),
        Step::Reconnected,
        Step::WaitForClose,
    ]]);
    let labels = collect(&mut h, Some(("connected", 2))).await;
    #[allow(clippy::unwrap_used)]
    let answers = h.answers.lock().unwrap().clone();
    assert_eq!(answers, [true]);
    assert_eq!(
        labels,
        ["connecting:0", "connected", "reconnecting:1", "connected", "stopped:UserClosed"]
    );
    assert_eq!(h.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn close_during_backoff_stops_without_new_attempt() {
    let mut h = setup(vec![
        vec![Step::Connected, Step::Wait(s(60)), Step::Ended(SessionEnd::TransportLost)],
        vec![Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Network))],
    ]);
    let labels = collect(&mut h, Some(("reconnecting:2", 1))).await;
    #[allow(clippy::unwrap_used)]
    let last = labels.last().unwrap();
    assert_eq!(last, "stopped:UserClosed");
    assert_eq!(h.starts.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn server_close_stops() {
    let mut h = setup(vec![vec![Step::Connected, Step::Ended(SessionEnd::ServerClosed(ServerEndReason::LoggedOff))]]);
    let labels = collect(&mut h, None).await;
    assert_eq!(labels, ["connecting:0", "connected", "stopped:ServerClosed(LoggedOff)"]);
}

#[tokio::test(start_paused = true)]
async fn a_server_ending_keeps_its_reason_and_is_not_retried_also_after_a_reconnect() {
    use ServerEndReason as R;
    for reason in [R::LoggedOff, R::Disconnected, R::Replaced, R::LogonRefused, R::TimedOut, R::Other(Some(0x102)), R::Other(None)] {
        let mut h = setup(vec![
            vec![Step::Connected, Step::Wait(s(60)), Step::Ended(SessionEnd::TransportLost)],
            vec![Step::Connected, Step::Ended(SessionEnd::ServerClosed(reason))],
        ]);
        let mut stopped = None;
        while let Some(e) = h.rx.recv().await {
            if let SessionEvent::Stopped(r) = e {
                stopped = Some(r);
            }
        }
        assert_eq!(stopped, Some(StopReason::ServerClosed(reason)), "the window is told why");
        #[allow(clippy::unwrap_used)]
        let returned = (&mut h.task).await.unwrap();
        assert_eq!(returned, StopReason::ServerClosed(reason), "the supervisor's outcome says why");
        assert_eq!(h.starts.load(Ordering::SeqCst), 2, "no attempt after the server's ending: {reason:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn gives_up_after_three_failed_initial_connects() {
    let fail = vec![Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Network))];
    let mut h = setup(vec![fail.clone(), fail.clone(), fail.clone(), fail]);
    let labels = collect(&mut h, None).await;
    #[allow(clippy::unwrap_used)]
    let last = labels.last().unwrap();
    assert_eq!(last, "stopped:AttemptsExhausted");
    assert_eq!(h.starts.load(Ordering::SeqCst), 4);
}

#[tokio::test(start_paused = true)]
async fn second_cookie_prompt_is_declined_and_real_error_decides() {
    // IronRDP re-prompts after every failed cookie reconnect and hides the error; answering
    // `false` on the second prompt makes it report the real failure (here: wrong password).
    let mut h = setup(vec![vec![
        Step::Connected,
        Step::Wait(s(60)),
        Step::Prompt(1),
        Step::Prompt(2),
        Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Auth)),
    ]]);
    let labels = collect(&mut h, None).await;
    tokio::task::yield_now().await;
    #[allow(clippy::unwrap_used)]
    let answers = h.answers.lock().unwrap().clone();
    assert_eq!(answers, [true, false]);
    assert_eq!(labels, ["connecting:0", "connected", "reconnecting:1", "stopped:AuthFailed"]);
    assert_eq!(h.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn close_during_prompt_wait_answers_false() {
    // The second prompt of the run waits for a real backoff delay (>= 4 s with this backoff).
    let backoff = Backoff { base: s(10), cap: s(15) };
    let mut h = setup_with(
        backoff,
        vec![vec![
            Step::Connected,
            Step::Wait(s(60)),
            Step::Prompt(1),
            Step::Reconnected,
            Step::Wait(s(1)),
            Step::Prompt(1),
            Step::WaitForClose,
        ]],
    );
    let labels = collect(&mut h, Some(("reconnecting:2", 1))).await;
    for _ in 0..3 {
        tokio::task::yield_now().await;
    }
    #[allow(clippy::unwrap_used)]
    let answers = h.answers.lock().unwrap().clone();
    assert_eq!(answers, [true, false]);
    #[allow(clippy::unwrap_used)]
    let last = labels.last().unwrap();
    assert_eq!(last, "stopped:UserClosed");
    assert_eq!(h.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn input_reaches_the_current_engine_run() {
    let mut h = setup(vec![vec![Step::Connected, Step::WaitForClose]]);
    next_labelled(&mut h, "connected").await;
    assert!(h.input.send(resize(1)));
    settle().await;
    h.close.cancel();
    collect(&mut h, None).await;
    #[allow(clippy::unwrap_used)]
    let received = h.received.lock().unwrap().clone();
    assert_eq!(received, [(0, 1)]);
}

#[tokio::test(start_paused = true)]
async fn input_while_disconnected_is_discarded() {
    // Input sent before the first connection and during the backoff after a drop must never be
    // replayed into a session: stale keystrokes would type into whatever has focus remotely.
    let mut h = setup(vec![
        vec![Step::Wait(s(1)), Step::Connected, Step::Wait(s(60)), Step::Ended(SessionEnd::TransportLost)],
        vec![Step::Wait(s(1)), Step::Connected, Step::WaitForClose],
    ]);
    assert!(h.input.send(resize(1))); // before the first connection
    next_labelled(&mut h, "connected").await;
    next_labelled(&mut h, "reconnecting:1").await;
    assert!(h.input.send(resize(2))); // during the backoff
    next_labelled(&mut h, "connected").await;
    assert!(h.input.send(resize(3))); // connected again
    settle().await;
    h.close.cancel();
    collect(&mut h, None).await;
    #[allow(clippy::unwrap_used)]
    let received = h.received.lock().unwrap().clone();
    assert_eq!(received, [(1, 3)]);
}

fn clipboard() -> SessionInput {
    SessionInput::Clipboard(ironrdp_cliprdr::backend::ClipboardMessage::SendInitiateCopy(Vec::new()))
}

#[tokio::test(start_paused = true)]
async fn clipboard_messages_reach_the_engine_run_before_it_reports_connected() {
    // The client's answer to the server's Monitor Ready is made while the engine processes the
    // server's first messages, and can reach the supervisor before the engine's `Connected` does
    // (seen against our own server, which sends Monitor Ready at once). Only the engine run knows
    // whether its clipboard channel can take a message, so clipboard messages go to it whatever the
    // supervisor has heard; keystrokes while connecting are still discarded.
    let mut h = setup(vec![
        vec![Step::Wait(s(1)), Step::Connected, Step::Wait(s(60)), Step::Ended(SessionEnd::TransportLost)],
        vec![Step::Wait(s(1)), Step::Connected, Step::WaitForClose],
    ]);
    assert!(h.input.send(clipboard())); // while the first run connects
    assert!(h.input.send(resize(1)));
    settle().await;
    next_labelled(&mut h, "connected").await;
    next_labelled(&mut h, "reconnecting:1").await;
    assert!(h.input.send(resize(2))); // during the backoff
    assert!(h.input.send(clipboard())); // during the backoff: for the next run to decide
    next_labelled(&mut h, "connected").await;
    settle().await;
    h.close.cancel();
    collect(&mut h, None).await;
    #[allow(clippy::unwrap_used)]
    let received = h.received.lock().unwrap().clone();
    assert_eq!(received, [(0, CLIPBOARD), (1, CLIPBOARD)]);
}

#[tokio::test(start_paused = true)]
async fn input_while_a_reconnect_prompt_waits_is_discarded() {
    // After the prompt is answered the engine needs 5 s to resume with the cookie; the link is down
    // for that whole time.
    let mut h = setup(vec![vec![
        Step::Connected,
        Step::Wait(s(60)),
        Step::Prompt(1),
        Step::Wait(s(5)),
        Step::Reconnected,
        Step::WaitForClose,
    ]]);
    next_labelled(&mut h, "connected").await;
    next_labelled(&mut h, "reconnecting:1").await;
    assert!(h.input.send(resize(2))); // the link is down while the cookie reconnect runs
    next_labelled(&mut h, "connected").await;
    assert!(h.input.send(resize(3)));
    settle().await;
    h.close.cancel();
    collect(&mut h, None).await;
    #[allow(clippy::unwrap_used)]
    let received = h.received.lock().unwrap().clone();
    assert_eq!(received, [(0, 3)]);
}

#[tokio::test(start_paused = true)]
async fn input_releases_all_keys_after_reconnect() {
    // Every connection, including a cookie reconnect inside one engine run, is preceded by
    // InputReset, so the window clears its held keys and buttons before sending new input.
    let mut h = setup(vec![
        vec![Step::Connected, Step::Wait(s(60)), Step::Prompt(1), Step::Reconnected, Step::Wait(s(60)),
             Step::Ended(SessionEnd::TransportLost)],
        vec![Step::Connected, Step::WaitForClose],
    ]);
    let mut labels = Vec::new();
    while let Some(e) = h.rx.recv().await {
        if let Some(l) = label_all(&e) {
            let third_connect = l == "connected" && labels.iter().filter(|x| *x == "connected").count() == 2;
            labels.push(l);
            if third_connect {
                h.close.cancel();
            }
        }
    }
    assert_eq!(
        labels,
        [
            "connecting:0", "input_reset", "connected",
            "reconnecting:1", "input_reset", "connected",
            // The cookie session was stable for 60 s, so the attempt count starts over.
            "reconnecting:1", "connecting:1", "input_reset", "connected",
            "stopped:UserClosed",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn slow_consumer_does_not_block_control_events() {
    // The consumer reads nothing while the engine floods frames. Frames are dropped when the
    // channel is nearly full, so the supervisor still reaches its stop decision and can deliver
    // the control events (a blocked supervisor would, for example, answer a reconnect prompt too late).
    let mut h = setup(vec![vec![Step::Connected, Step::Frames(10_000), Step::Ended(SessionEnd::ServerClosed(ServerEndReason::Replaced))]]);
    let reason = tokio::time::timeout(s(5), &mut h.task)
        .await
        .expect("supervisor blocked on a slow frame consumer")
        .expect("supervisor task panicked");
    assert_eq!(reason, StopReason::ServerClosed(ServerEndReason::Replaced));
    let mut labels = Vec::new();
    let mut frames = 0usize;
    while let Some(e) = h.rx.recv().await {
        match label(&e) {
            Some(l) => labels.push(l),
            None => frames += 1,
        }
    }
    assert_eq!(labels, ["connecting:0", "connected", "stopped:ServerClosed(Replaced)"]);
    assert!(frames < 10_000, "frames must be dropped when the consumer is slow, got {frames}");
}

#[tokio::test(start_paused = true)]
async fn pointer_events_reach_the_window() {
    let mut h = setup(vec![vec![Step::Connected, Step::PointerHidden, Step::PointerPosition(3, 4), Step::WaitForClose]]);
    let mut labels = Vec::new();
    while let Some(e) = h.rx.recv().await {
        if let Some(l) = label_all(&e) {
            let done = l == "pointer:3,4";
            labels.push(l);
            if done {
                h.close.cancel();
            }
        }
    }
    assert_eq!(labels, ["connecting:0", "input_reset", "connected", "pointer:hidden", "pointer:3,4", "stopped:UserClosed"]);
}

#[tokio::test(start_paused = true)]
async fn retry_now_skips_the_backoff_wait() {
    // The reconnect card's "Try now": the second retry would wait at least 10 s with this backoff.
    let backoff = Backoff { base: s(10), cap: s(15) };
    let mut h = setup_with(
        backoff,
        vec![
            vec![Step::Connected, Step::Wait(s(60)), Step::Ended(SessionEnd::TransportLost)],
            vec![Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Network))],
            vec![Step::Connected, Step::WaitForClose],
        ],
    );
    let mut waiting_since = None;
    let mut waited = None;
    while let Some(e) = h.rx.recv().await {
        match e {
            SessionEvent::Reconnecting { attempt: 2, delay } => {
                assert!(delay >= s(5), "the test needs a real wait, got {delay:?}");
                waiting_since = Some(tokio::time::Instant::now());
                h.retry_now.trigger();
            }
            SessionEvent::Connecting { attempt: 2 } => {
                waited = waiting_since.map(|t| t.elapsed());
            }
            SessionEvent::Connected if waited.is_some() => h.close.cancel(),
            _ => {}
        }
    }
    let waited = waited.expect("no second retry");
    assert!(waited < s(1), "Try now must start the attempt at once, waited {waited:?}");
}

#[tokio::test(start_paused = true)]
async fn retry_now_while_connected_does_not_shorten_a_later_wait() {
    // A stray "Try now" must not be remembered and spent on the next outage's wait.
    let backoff = Backoff { base: s(10), cap: s(15) };
    let mut h = setup_with(
        backoff,
        vec![
            vec![Step::Connected, Step::Wait(s(60)), Step::Ended(SessionEnd::TransportLost)],
            vec![Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Network))],
            vec![Step::Connected, Step::WaitForClose],
        ],
    );
    let mut waiting_since = None;
    let mut waited = None;
    let mut wanted_delay = None;
    while let Some(e) = h.rx.recv().await {
        match e {
            SessionEvent::Connected if waiting_since.is_none() && waited.is_none() => h.retry_now.trigger(),
            SessionEvent::Reconnecting { attempt: 2, delay } => {
                waiting_since = Some(tokio::time::Instant::now());
                wanted_delay = Some(delay);
            }
            SessionEvent::Connecting { attempt: 2 } => waited = waiting_since.map(|t| t.elapsed()),
            SessionEvent::Connected if waited.is_some() => h.close.cancel(),
            _ => {}
        }
    }
    // tokio's timer rounds to whole milliseconds, so the wait can end up to 1 ms past the delay.
    let (waited, wanted) = (waited.expect("no second retry"), wanted_delay.expect("no second wait"));
    assert!(waited + Duration::from_millis(1) >= wanted, "the full backoff must be waited: {waited:?} < {wanted:?}");
}

/// Runs a session that drops, fails one reconnect and then reconnects, with a backoff whose second
/// wait is at least 5 s. `signal_on` picks the event at which the network change is signalled.
/// Returns the delay announced for the second attempt and how long the supervisor really waited.
async fn second_wait_with_a_network_change(
    failed_attempt: Vec<Step>,
    signal_on: fn(&SessionEvent) -> bool,
) -> (Duration, Duration) {
    let backoff = Backoff { base: s(10), cap: s(15) };
    let mut h = setup_with(
        backoff,
        vec![
            vec![Step::Connected, Step::Wait(s(60)), Step::Ended(SessionEnd::TransportLost)],
            failed_attempt,
            vec![Step::Connected, Step::WaitForClose],
        ],
    );
    let mut waiting_since = None;
    let mut announced = None;
    let mut waited = None;
    let mut signalled = false;
    while let Some(e) = h.rx.recv().await {
        if !signalled && signal_on(&e) {
            signalled = true;
            h.network.signal();
        }
        match e {
            SessionEvent::Reconnecting { attempt: 2, delay } => {
                waiting_since = Some(tokio::time::Instant::now());
                announced = Some(delay);
            }
            SessionEvent::Connecting { attempt: 2 } => waited = waiting_since.map(|t| t.elapsed()),
            SessionEvent::Connected if waited.is_some() => h.close.cancel(),
            _ => {}
        }
    }
    assert!(signalled, "the event to signal on never came");
    let announced = announced.expect("no second retry");
    assert!(announced >= s(5), "the test needs a real wait, got {announced:?}");
    (announced, waited.expect("no second attempt"))
}

#[tokio::test(start_paused = true)]
async fn network_change_during_the_wait_starts_the_next_attempt_at_once() {
    let (_, waited) = second_wait_with_a_network_change(
        vec![Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Network))],
        |e| matches!(e, SessionEvent::Reconnecting { attempt: 2, .. }),
    )
    .await;
    assert!(waited < s(1), "a returning network must start the attempt at once, waited {waited:?}");
}

#[tokio::test(start_paused = true)]
async fn network_change_during_a_failed_attempt_skips_the_wait_after_it() {
    // The network returns while an attempt is still running into its timeout: that attempt was
    // made without a network, so the next one must not wait for the backoff.
    let (_, waited) = second_wait_with_a_network_change(
        vec![Step::Wait(s(2)), Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Network))],
        |e| matches!(e, SessionEvent::Connecting { attempt: 1 }),
    )
    .await;
    assert!(waited < s(1), "the wait after the failed attempt must be skipped, waited {waited:?}");
}

#[tokio::test(start_paused = true)]
async fn network_change_while_connected_does_not_shorten_a_later_wait() {
    let (announced, waited) = second_wait_with_a_network_change(
        vec![Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Network))],
        |e| matches!(e, SessionEvent::Connected),
    )
    .await;
    assert!(waited >= announced, "waited {waited:?}, announced {announced:?}");
}

#[tokio::test(start_paused = true)]
async fn without_a_network_change_the_full_backoff_is_waited() {
    let (announced, waited) = second_wait_with_a_network_change(
        vec![Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Network))],
        |e| matches!(e, SessionEvent::Stopped(_)),
    )
    .await;
    assert!(waited >= announced, "waited {waited:?}, announced {announced:?}");
}

// ---------------------------------------------------------------------------------------------
// Display resets: the window lost its graphics device, and with it the picture state of a session
// composed on the GPU; only a new connection makes the server send everything again.

/// Waits for `connected`, lets the supervisor settle into its wait, then asks for a display reset.
async fn reset_once_connected(h: &mut Harness) {
    next_labelled(h, "connected").await;
    settle().await;
    h.display_reset.request();
}

#[tokio::test(start_paused = true)]
async fn a_display_reset_breaks_the_connection_and_resumes_it_with_the_cookie_at_once() {
    let mut h = setup(vec![vec![Step::Connected, Step::WaitForBreak, Step::Prompt(1), Step::Reconnected, Step::WaitForClose]]);
    reset_once_connected(&mut h).await;
    let started = tokio::time::Instant::now();
    let labels = collect(&mut h, Some(("connected", 1))).await;
    assert!(started.elapsed() < s(1), "the resume must not wait for a backoff: {:?}", started.elapsed());
    #[allow(clippy::unwrap_used)]
    let answers = h.answers.lock().unwrap().clone();
    assert_eq!(answers, [true], "the cookie prompt is answered yes");
    assert_eq!(labels, ["reconnecting:1", "connected", "stopped:UserClosed"]);
    assert_eq!(h.breaks.load(Ordering::SeqCst), 1);
    assert_eq!(h.starts.load(Ordering::SeqCst), 1, "no fresh run, so no new login with the password");
}

#[tokio::test(start_paused = true)]
async fn display_resets_do_not_use_up_the_reconnect_budget() {
    // One reconnect per outage allowed. Counted, the second reset of a short connection would stop
    // the session (attempts exhausted).
    let limits = Limits { max_attempts: 1, ..Limits::default() };
    let resumed = [Step::WaitForBreak, Step::Prompt(1), Step::Reconnected];
    let mut script = vec![Step::Connected];
    for _ in 0..3 {
        script.extend(resumed);
    }
    // A real outage afterwards still gets its reconnect.
    script.extend([Step::Wait(s(1)), Step::Prompt(1), Step::Reconnected, Step::WaitForClose]);
    let mut h = setup_full(Backoff::default(), limits, vec![script]);
    for _ in 0..3 {
        reset_once_connected(&mut h).await;
    }
    let labels = collect(&mut h, Some(("connected", 2))).await;
    #[allow(clippy::unwrap_used)]
    let answers = h.answers.lock().unwrap().clone();
    assert_eq!(answers, [true, true, true, true]);
    assert_eq!(labels, ["reconnecting:1", "connected", "reconnecting:1", "connected", "stopped:UserClosed"]);
    assert_eq!(h.breaks.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn a_display_reset_while_not_connected_is_ignored() {
    // Connecting: the connection that comes up gets its graphics from the display as it is then.
    let mut h = setup(vec![vec![Step::Wait(s(2)), Step::Connected, Step::WaitForClose]]);
    next_labelled(&mut h, "connecting:0").await;
    settle().await;
    h.display_reset.request();
    next_labelled(&mut h, "connected").await;
    settle().await;
    h.close.cancel();
    let labels = collect(&mut h, None).await;
    assert_eq!(labels, ["stopped:UserClosed"]);
    assert_eq!(h.breaks.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_failed_resume_after_a_display_reset_is_never_retried_with_the_password() {
    // The cookie resume fails and IronRDP prompts again: declined, the real error (a rejected
    // password) decides, and the session stops without another login.
    let mut h = setup(vec![vec![
        Step::Connected,
        Step::WaitForBreak,
        Step::Prompt(1),
        Step::Prompt(2),
        Step::Ended(SessionEnd::ConnectFailed(ConnectFailure::Auth)),
    ]]);
    reset_once_connected(&mut h).await;
    let labels = collect(&mut h, None).await;
    tokio::task::yield_now().await;
    #[allow(clippy::unwrap_used)]
    let answers = h.answers.lock().unwrap().clone();
    assert_eq!(answers, [true, false]);
    assert_eq!(labels, ["reconnecting:1", "stopped:AuthFailed"]);
    assert_eq!(h.starts.load(Ordering::SeqCst), 1);
}

/// Limits under which a pause counted as an attempt or as part of an outage would stop the session:
/// one attempt per outage, an outage of at most 10 s, and no connection stable enough to start the
/// count over.
fn tight_limits() -> Limits {
    Limits { max_attempts: 1, initial_attempts: 1, max_outage: s(10), stable_after: s(100_000) }
}

#[tokio::test(start_paused = true)]
async fn a_pause_counts_no_attempt_and_no_outage() {
    // Two pauses of a minute each inside one connection, then a real drop: its cookie reconnect is
    // still the outage's first attempt, and the outage starts at the drop, not at the first pause.
    let mut h = setup_full(Backoff::default(), tight_limits(), vec![vec![
        Step::Connected,
        Step::Paused,
        Step::Wait(s(60)),
        Step::Resumed,
        Step::Wait(s(1)),
        Step::Paused,
        Step::Wait(s(60)),
        Step::Resumed,
        Step::Wait(s(1)),
        Step::Prompt(1),
        Step::Reconnected,
        Step::WaitForClose,
    ]]);
    let labels = collect(&mut h, Some(("connected", 2))).await;
    assert_eq!(
        labels,
        ["connecting:0", "connected", "paused", "resumed", "paused", "resumed", "reconnecting:1", "connected", "stopped:UserClosed"]
    );
    #[allow(clippy::unwrap_used)]
    let answers = h.answers.lock().unwrap().clone();
    assert_eq!(answers, [true], "the cookie reconnect after the pauses was allowed");
    assert_eq!(h.starts.load(Ordering::SeqCst), 1, "a pause starts no engine run");
}

#[tokio::test(start_paused = true)]
async fn a_pause_that_ends_resumes_without_a_prompt() {
    // Input typed while paused is dropped; on resume the window first clears its held keys
    // (InputReset), then input goes to the same connection again.
    let mut h = setup(vec![vec![Step::Connected, Step::Paused, Step::Wait(s(10)), Step::Resumed, Step::WaitForClose]]);
    next_labelled(&mut h, "connected").await;
    next_labelled(&mut h, "paused").await;
    assert!(h.input.send(resize(1))); // while paused
    settle().await;
    let mut after = Vec::new();
    while let Some(e) = h.rx.recv().await {
        if let Some(l) = label_all(&e) {
            let resumed = l == "resumed";
            after.push(l);
            if resumed {
                break;
            }
        }
    }
    assert_eq!(after, ["input_reset", "resumed"], "resumed with the keys cleared first, and no prompt");
    assert!(h.input.send(resize(2))); // resumed
    settle().await;
    h.close.cancel();
    collect(&mut h, None).await;
    #[allow(clippy::unwrap_used)]
    let received = h.received.lock().unwrap().clone();
    assert_eq!(received, [(0, 2)], "input while paused was dropped");
    assert!(h.answers.lock().is_ok_and(|a| a.is_empty()), "no reconnect prompt");
    assert_eq!(h.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_pause_that_outlasts_the_limit_becomes_a_lost_transport_and_reconnects_as_before() {
    // After the idle time the connection ends as a lost transport: the engine prompts for the
    // cookie as after any drop, and the supervisor answers by its rules; a second prompt (the
    // cookie refused) is declined, and the real error decides. Nothing about the pause changes it.
    let mut h = setup(vec![
        vec![
            Step::Connected,
            Step::Paused,
            Step::Wait(s(75)),
            Step::Prompt(1),
            Step::Prompt(2),
            Step::Ended(SessionEnd::TransportLost),
        ],
        vec![Step::Connected, Step::WaitForClose],
    ]);
    let labels = collect(&mut h, Some(("connected", 2))).await;
    assert_eq!(
        labels,
        ["connecting:0", "connected", "paused", "reconnecting:1", "reconnecting:2", "connecting:2", "connected", "stopped:UserClosed"]
    );
    #[allow(clippy::unwrap_used)]
    let answers = h.answers.lock().unwrap().clone();
    assert_eq!(answers, [true, false], "the cookie once, then the engine's real error");
    assert_eq!(h.starts.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_resume_after_a_reconnect_prompt_does_not_count_as_connected() {
    // The own transport may report its new connection as not paused while the cookie reconnect
    // runs: the link stays down until the engine reports `Reconnected`.
    let mut h = setup(vec![vec![
        Step::Connected,
        Step::Paused,
        Step::Wait(s(75)),
        Step::Prompt(1),
        Step::Resumed,
        Step::Wait(s(5)),
        Step::Reconnected,
        Step::WaitForClose,
    ]]);
    let mut labels = Vec::new();
    while let Some(e) = h.rx.recv().await {
        let Some(l) = label(&e) else { continue };
        labels.push(l.clone());
        if l == "reconnecting:1" {
            settle().await;
            assert!(h.input.send(resize(1))); // the cookie reconnect runs
        }
        if l == "connected" && labels.iter().filter(|x| *x == "connected").count() == 2 {
            h.close.cancel();
        }
    }
    assert_eq!(labels, ["connecting:0", "connected", "paused", "reconnecting:1", "connected", "stopped:UserClosed"]);
    #[allow(clippy::unwrap_used)]
    let received = h.received.lock().unwrap().clone();
    assert!(received.is_empty(), "{received:?}");
}
