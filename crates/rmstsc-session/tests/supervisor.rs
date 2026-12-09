use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmstsc_resilience::{Backoff, ConnectFailure, Limits, ReconnectController, SessionEnd};
use rmstsc_resilience::StopReason;
use rmstsc_session::{Engine, EngineEvent, Frame, SessionEvent, Supervisor};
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
    WaitForClose,
}

struct ScriptedEngine {
    scripts: Arc<Mutex<VecDeque<Vec<Step>>>>,
    starts: Arc<AtomicU32>,
    answers: Arc<Mutex<Vec<bool>>>,
}

impl Engine for ScriptedEngine {
    fn start(&self, events: mpsc::Sender<EngineEvent>, close: CancellationToken) -> JoinHandle<()> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        #[allow(clippy::unwrap_used)]
        let script = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
        let answers = self.answers.clone();
        tokio::spawn(async move {
            for step in script {
                match step {
                    Step::Connected => drop(events.send(EngineEvent::Connected).await),
                    Step::Reconnected => drop(events.send(EngineEvent::Reconnected).await),
                    Step::Frames(n) => {
                        for _ in 0..n {
                            let frame = Frame { width: 1, height: 1, pixels: vec![0] };
                            // Frames are droppable: a full channel must not stall the engine.
                            drop(events.try_send(EngineEvent::Frame(frame)));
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
    starts: Arc<AtomicU32>,
    answers: Arc<Mutex<Vec<bool>>>,
    close: CancellationToken,
    rx: mpsc::Receiver<SessionEvent>,
    task: tokio::task::JoinHandle<StopReason>,
}

fn setup(scripts: Vec<Vec<Step>>) -> Harness {
    setup_with(Backoff::default(), scripts)
}

fn setup_with(backoff: Backoff, scripts: Vec<Vec<Step>>) -> Harness {
    let starts = Arc::new(AtomicU32::new(0));
    let answers = Arc::new(Mutex::new(Vec::new()));
    let engine = ScriptedEngine {
        scripts: Arc::new(Mutex::new(scripts.into())),
        starts: starts.clone(),
        answers: answers.clone(),
    };
    let sup = Supervisor::new(engine, ReconnectController::new(backoff, Limits::default()));
    let (tx, rx) = mpsc::channel(64);
    let close = CancellationToken::new();
    let task = tokio::spawn(sup.run(tx, close.clone()));
    Harness { starts, answers, close, rx, task }
}

fn label(e: &SessionEvent) -> Option<String> {
    Some(match e {
        SessionEvent::Connecting { attempt } => format!("connecting:{attempt}"),
        SessionEvent::Connected => "connected".into(),
        SessionEvent::Reconnecting { attempt, .. } => format!("reconnecting:{attempt}"),
        SessionEvent::Frame(_) => return None,
        SessionEvent::Stopped(r) => format!("stopped:{r:?}"),
    })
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
    let mut h = setup(vec![vec![Step::Connected, Step::Ended(SessionEnd::ServerClosed)]]);
    let labels = collect(&mut h, None).await;
    assert_eq!(labels, ["connecting:0", "connected", "stopped:ServerClosed"]);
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
async fn slow_consumer_does_not_block_control_events() {
    // The consumer reads nothing while the engine floods frames. Frames are dropped when the
    // channel is nearly full, so the supervisor still reaches its stop decision and can deliver
    // the control events (a blocked supervisor would, for example, answer a reconnect prompt too late).
    let mut h = setup(vec![vec![Step::Connected, Step::Frames(10_000), Step::Ended(SessionEnd::ServerClosed)]]);
    let reason = tokio::time::timeout(s(5), &mut h.task)
        .await
        .expect("supervisor blocked on a slow frame consumer")
        .expect("supervisor task panicked");
    assert_eq!(reason, StopReason::ServerClosed);
    let mut labels = Vec::new();
    let mut frames = 0usize;
    while let Some(e) = h.rx.recv().await {
        match label(&e) {
            Some(l) => labels.push(l),
            None => frames += 1,
        }
    }
    assert_eq!(labels, ["connecting:0", "connected", "stopped:ServerClosed"]);
    assert!(frames < 10_000, "frames must be dropped when the consumer is slow, got {frames}");
}
