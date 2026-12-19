use std::sync::Arc;
use std::time::Duration;

use rmstsc_resilience::{Decision, ReconnectController, SessionEnd, StopReason};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::certificate::ServerCertificate;
use crate::engine::{Engine, EngineEvent, offer_frame};
use crate::frame_stats::{EverySecond, FRAMES_TARGET, ForwardedFrames};
use crate::input::{InputSource, SessionInput, input_channel};
use crate::network::NetworkChanges;
use crate::pointer::PointerEvent;

/// IronRDP adds its own fixed one-second delay after we answer a reconnect prompt.
const IRONRDP_OWN_DELAY: Duration = Duration::from_secs(1);
/// One cookie reconnect is tried per outage; see the prompt handling in `run_inner`.
const MAX_COOKIE_ATTEMPTS: u32 = 1;
/// How long to wait for an engine to acknowledge a close request.
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// Input queued for one engine run.
const RUN_INPUT_CAPACITY: usize = 64;

#[derive(Clone, Debug)]
pub enum SessionEvent {
    /// attempt 0 = first connect
    Connecting { attempt: u32 },
    /// Sent right before every `Connected`: the new connection has no keys or buttons held, so the
    /// window must clear its own input state before sending more input.
    InputReset,
    Connected,
    Reconnecting { attempt: u32, delay: Duration },
    /// The connection went silent and is kept (the own transport's pause): no attempt and no
    /// outage is counted, input is dropped, the picture stays. Ends with `Resumed`, or with
    /// `Reconnecting` when the connection is given up.
    Paused,
    /// The paused connection carries packets again. Sent right after an `InputReset`.
    Resumed,
    /// The framebuffer changed; read it with `SharedFramebuffer::take_dirty`. Notifications are
    /// dropped when the consumer is slow, which loses nothing.
    FrameReady,
    /// The server changed or moved the pointer. Shape changes are never dropped; positions may be.
    Pointer(PointerEvent),
    /// The server's certificate was rejected (see `Target::ask_about_certificate`); the session
    /// then stops with `StopReason::CertificateRejected`, and the user decides.
    CertificateRejected(ServerCertificate),
    Stopped(StopReason),
}

/// Ends the current wait before a reconnect attempt, so the next attempt starts at once (the
/// reconnect card's "Try now"). A trigger while nothing is waiting is not remembered. Cloneable.
#[derive(Clone, Debug, Default)]
pub struct RetryNow(Arc<Notify>);

impl RetryNow {
    pub fn trigger(&self) {
        self.0.notify_waiters();
    }
}

/// Asks the supervisor to replace the current connection by a resumed one, because the window lost
/// what the connection had drawn: its graphics device was lost, and with a desktop composed on the
/// GPU the surfaces and the cache went with it. The window also asks when the GPU decoder's pictures
/// cannot be used, so the resumed connection decodes H.264 on the CPU. Only a new connection makes
/// the server send everything again.
///
/// The supervisor ends the connection as a dropped link would end it, and resumes it the same way:
/// with the reconnect cookie, through the engine's own prompt. That one resume is answered at once
/// and is not counted against the reconnect limits, since nothing failed. Everything after it is
/// the network path unchanged: a second prompt is declined, so a failed resume (a password the
/// server no longer accepts, say) ends in the engine's real error, which stops the session on an
/// authentication failure and is never retried. A request while no connection is up does nothing
/// (the next connection gets the display as it is then); one while nothing listens is not
/// remembered. Cloneable.
#[derive(Clone, Debug, Default)]
pub struct DisplayReset(Arc<Notify>);

impl DisplayReset {
    pub fn request(&self) {
        self.0.notify_waiters();
    }
}

pub struct Supervisor<E: Engine> {
    engine: E,
    controller: ReconnectController,
    input: InputSource,
    retry_now: RetryNow,
    display_reset: DisplayReset,
    network: NetworkChanges,
}

impl<E: Engine> Supervisor<E> {
    pub fn new(engine: E, controller: ReconnectController) -> Self {
        // Without `with_input` there is no input: the sender is dropped at once.
        let (_, input) = input_channel(1);
        Self {
            engine,
            controller,
            input,
            retry_now: RetryNow::default(),
            display_reset: DisplayReset::default(),
            network: NetworkChanges::default(),
        }
    }

    /// A handle that makes the supervisor replace the current connection (see [`DisplayReset`]).
    pub fn display_reset(&self) -> DisplayReset {
        self.display_reset.clone()
    }

    /// A handle that cuts short the wait before the next reconnect attempt.
    pub fn retry_now(&self) -> RetryNow {
        self.retry_now.clone()
    }

    /// Takes the window's input. It is forwarded to the current connection only while one is up;
    /// input that arrives while connecting, backing off or answering a reconnect prompt is discarded.
    /// Clipboard messages are the exception: they go to the current engine run, which passes on
    /// only what its clipboard channel can take (see `ClipboardFactory`).
    #[must_use]
    pub fn with_input(mut self, input: InputSource) -> Self {
        self.input = input;
        self
    }

    /// Takes the network-change signal. A change that arrives during a connection attempt or
    /// during the wait before the next one starts that next attempt at once. The attempt and
    /// outage limits stay as they are.
    #[must_use]
    pub fn with_network_changes(mut self, network: NetworkChanges) -> Self {
        self.network = network;
        self
    }

    /// Runs until a stop decision. Always sends `Stopped` last.
    pub async fn run(mut self, out: mpsc::Sender<SessionEvent>, close: CancellationToken) -> StopReason {
        let reason = self.run_inner(&out, &close).await;
        drop(out.send(SessionEvent::Stopped(reason)).await);
        reason
    }

    async fn run_inner(&mut self, out: &mpsc::Sender<SessionEvent>, close: &CancellationToken) -> StopReason {
        let Self { engine, controller, input, retry_now, display_reset, network } = self;
        let frames = &mut EverySecond::<ForwardedFrames>::new();
        let input = &mut input.0;
        let mut attempt = 0u32;
        loop {
            if close.is_cancelled() {
                return StopReason::UserClosed;
            }
            // The change count when the running connection attempt started; `None` while a
            // connection is up. A change after this point means the attempt was made on a network
            // that has since returned or moved, so the wait after it is skipped.
            let mut attempt_baseline = Some(network.count());
            drop(out.send(SessionEvent::Connecting { attempt }).await);
            let (tx, mut rx) = mpsc::channel(64);
            let (run_input, run_input_rx) = mpsc::channel::<SessionInput>(RUN_INPUT_CAPACITY);
            let run_close = close.child_token();
            let handle = engine.start(tx, run_input_rx, run_close.clone());
            // Whether a connection is up right now; input is forwarded only then.
            let mut connected = false;
            // A display reset broke the connection; its cookie resume is not counted.
            let mut reset_pending = false;
            // The connection is paused (see `EngineEvent::Paused`).
            let mut paused = false;

            // Drive one engine run until it ends or we decide to stop.
            let end = loop {
                let event = tokio::select! {
                    biased;
                    () = close.cancelled() => {
                        // The child token is cancelled too; give the engine a moment to wind down.
                        drop(tokio::time::timeout(CLOSE_GRACE, async { while rx.recv().await.is_some() {} }).await);
                        handle.abort();
                        return StopReason::UserClosed;
                    }
                    ev = rx.recv() => ev,
                    Some(item) = input.recv() => {
                        // Clipboard messages go to the run whatever we have heard: the answer to
                        // the server's Monitor Ready can come before the engine's `Connected`
                        // reaches us, and the run knows whether its channel can take them.
                        if connected || matches!(item, SessionInput::Clipboard(_)) {
                            // Never wait: a full queue means the engine is stuck, and dropped
                            // input is harmless because the window keeps its own key state.
                            drop(run_input.try_send(item));
                        }
                        continue;
                    }
                    () = display_reset.0.notified(), if connected => {
                        tracing::info!("the display was reset; resuming the connection");
                        reset_pending = true;
                        engine.break_connection();
                        continue;
                    }
                };
                match event {
                    None => break SessionEnd::TransportLost,
                    Some(EngineEvent::Ended(end)) => break end,
                    Some(EngineEvent::Connected | EngineEvent::Reconnected) => {
                        paused = false;
                        // Drop whatever was queued while no connection was up, apart from clipboard
                        // messages (see above).
                        while let Ok(item) = input.try_recv() {
                            if matches!(item, SessionInput::Clipboard(_)) {
                                drop(run_input.try_send(item));
                            }
                        }
                        controller.on_connected(now());
                        attempt_baseline = None;
                        drop(out.send(SessionEvent::InputReset).await);
                        drop(out.send(SessionEvent::Connected).await);
                        connected = true;
                    }
                    Some(EngineEvent::Paused) => {
                        // The connection is kept and nothing is counted: no attempt, no outage, no
                        // credential. Input is dropped until it resumes.
                        if connected {
                            connected = false;
                            paused = true;
                            drop(out.send(SessionEvent::Paused).await);
                        }
                    }
                    Some(EngineEvent::Resumed) => {
                        // Only a pause of this connection ends here; after a reconnect prompt the
                        // link is down until the engine reports `Reconnected`.
                        if std::mem::take(&mut paused) {
                            while let Ok(item) = input.try_recv() {
                                if matches!(item, SessionInput::Clipboard(_)) {
                                    drop(run_input.try_send(item));
                                }
                            }
                            // The window lets go of the keys it holds before input goes on.
                            drop(out.send(SessionEvent::InputReset).await);
                            drop(out.send(SessionEvent::Resumed).await);
                            connected = true;
                        }
                    }
                    Some(EngineEvent::Pointer(pointer)) => {
                        if pointer.is_droppable() {
                            offer_frame(out, SessionEvent::Pointer(pointer));
                        } else {
                            drop(out.send(SessionEvent::Pointer(pointer)).await);
                        }
                    }
                    Some(EngineEvent::CertificateRejected(certificate)) => {
                        drop(out.send(SessionEvent::CertificateRejected(certificate)).await);
                    }
                    Some(EngineEvent::FrameReady) => {
                        // Droppable: never let a slow consumer delay control events.
                        let delivered = offer_frame(out, SessionEvent::FrameReady);
                        record_forwarded(frames, delivered);
                    }
                    Some(EngineEvent::ReconnectPrompt { attempt, respond }) => {
                        // The link is down until the engine reports `Reconnected`.
                        connected = false;
                        paused = false;
                        // IronRDP prompts again after every failed cookie reconnect and hides why it
                        // failed. A second prompt means the cookie did not work (possibly a wrong
                        // password, where more tries risk an account lockout). Declining makes IronRDP
                        // report the real error, which the normal fresh-run path then classifies.
                        if attempt > MAX_COOKIE_ATTEMPTS {
                            let _ = respond.send(false);
                            continue;
                        }
                        if std::mem::take(&mut reset_pending) {
                            // Asked for, not a failure: resume at once, without spending an attempt.
                            drop(out.send(SessionEvent::Reconnecting { attempt: 1, delay: Duration::ZERO }).await);
                            attempt_baseline = Some(network.count());
                            let _ = respond.send(true);
                            continue;
                        }
                        match controller.on_end(SessionEnd::TransportLost, now(), fastrand::f64()) {
                            Decision::RetryAfter { attempt, delay } => {
                                drop(out.send(SessionEvent::Reconnecting { attempt, delay }).await);
                                let wait = delay.saturating_sub(IRONRDP_OWN_DELAY);
                                tokio::select! {
                                    biased;
                                    () = close.cancelled() => {
                                        let _ = respond.send(false);
                                        run_close.cancel();
                                        return StopReason::UserClosed;
                                    }
                                    () = tokio::time::sleep(wait) => {}
                                    () = retry_now.0.notified() => {}
                                    () = network.changed_since(attempt_baseline.unwrap_or_else(|| network.count())) => {}
                                }
                                // The cookie reconnect is a connection attempt of its own.
                                attempt_baseline = Some(network.count());
                                let _ = respond.send(true);
                            }
                            Decision::Stop(r) => {
                                let _ = respond.send(false);
                                run_close.cancel();
                                return r;
                            }
                        }
                    }
                }
            };

            match controller.on_end(end, now(), fastrand::f64()) {
                Decision::Stop(r) => return r,
                Decision::RetryAfter { attempt: next, delay } => {
                    drop(out.send(SessionEvent::Reconnecting { attempt: next, delay }).await);
                    tokio::select! {
                        biased;
                        () = close.cancelled() => return StopReason::UserClosed,
                        () = tokio::time::sleep(delay) => {}
                        () = retry_now.0.notified() => {}
                        () = network.changed_since(attempt_baseline.unwrap_or_else(|| network.count())) => {}
                    }
                    attempt = next;
                }
            }
        }
    }
}

/// Counts one `FrameReady` from the engine, and logs the previous second's count under
/// `rmstsc_frames` when it is due.
fn record_forwarded(frames: &mut EverySecond<ForwardedFrames>, delivered: bool) {
    let now = std::time::Instant::now();
    if let Some((summary, window)) = frames.take_due(now) {
        tracing::debug!(
            target: FRAMES_TARGET,
            window_ms = window.as_millis(),
            frame_ready = summary.frame_ready,
            frame_ready_dropped = summary.frame_ready_dropped,
            "Frames forwarded"
        );
    }
    frames.record(now, |s| {
        s.frame_ready += 1;
        s.frame_ready_dropped += u64::from(!delivered);
    });
}

fn now() -> std::time::Instant {
    Instant::now().into_std()
}
