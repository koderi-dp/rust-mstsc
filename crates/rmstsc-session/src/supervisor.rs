use std::time::Duration;

use rmstsc_resilience::{Decision, ReconnectController, SessionEnd, StopReason};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::engine::{Engine, EngineEvent, Frame, offer_frame};

/// IronRDP adds its own fixed one-second delay after we answer a reconnect prompt.
const IRONRDP_OWN_DELAY: Duration = Duration::from_secs(1);
/// One cookie reconnect is tried per outage; see the prompt handling in `run_inner`.
const MAX_COOKIE_ATTEMPTS: u32 = 1;
/// How long to wait for an engine to acknowledge a close request.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub enum SessionEvent {
    /// attempt 0 = first connect
    Connecting { attempt: u32 },
    Connected,
    Reconnecting { attempt: u32, delay: Duration },
    Frame(Frame),
    Stopped(StopReason),
}

pub struct Supervisor<E: Engine> {
    engine: E,
    controller: ReconnectController,
}

impl<E: Engine> Supervisor<E> {
    pub fn new(engine: E, controller: ReconnectController) -> Self {
        Self { engine, controller }
    }

    /// Runs until a stop decision. Always sends `Stopped` last.
    pub async fn run(mut self, out: mpsc::Sender<SessionEvent>, close: CancellationToken) -> StopReason {
        let reason = self.run_inner(&out, &close).await;
        drop(out.send(SessionEvent::Stopped(reason)).await);
        reason
    }

    async fn run_inner(&mut self, out: &mpsc::Sender<SessionEvent>, close: &CancellationToken) -> StopReason {
        let mut attempt = 0u32;
        loop {
            if close.is_cancelled() {
                return StopReason::UserClosed;
            }
            drop(out.send(SessionEvent::Connecting { attempt }).await);
            let (tx, mut rx) = mpsc::channel(64);
            let run_close = close.child_token();
            let handle = self.engine.start(tx, run_close.clone());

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
                };
                match event {
                    None => break SessionEnd::TransportLost,
                    Some(EngineEvent::Ended(end)) => break end,
                    Some(EngineEvent::Connected | EngineEvent::Reconnected) => {
                        self.controller.on_connected(now());
                        drop(out.send(SessionEvent::Connected).await);
                    }
                    Some(EngineEvent::Frame(f)) => {
                        // Droppable: never let a slow consumer delay control events.
                        offer_frame(out, SessionEvent::Frame(f));
                    }
                    Some(EngineEvent::ReconnectPrompt { attempt, respond }) => {
                        // IronRDP prompts again after every failed cookie reconnect and hides why it
                        // failed. A second prompt means the cookie did not work (possibly a wrong
                        // password, where more tries risk an account lockout). Declining makes IronRDP
                        // report the real error, which the normal fresh-run path then classifies.
                        if attempt > MAX_COOKIE_ATTEMPTS {
                            let _ = respond.send(false);
                            continue;
                        }
                        match self.controller.on_end(SessionEnd::TransportLost, now(), fastrand::f64()) {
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
                                }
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

            match self.controller.on_end(end, now(), fastrand::f64()) {
                Decision::Stop(r) => return r,
                Decision::RetryAfter { attempt: next, delay } => {
                    drop(out.send(SessionEvent::Reconnecting { attempt: next, delay }).await);
                    tokio::select! {
                        biased;
                        () = close.cancelled() => return StopReason::UserClosed,
                        () = tokio::time::sleep(delay) => {}
                    }
                    attempt = next;
                }
            }
        }
    }
}

fn now() -> std::time::Instant {
    Instant::now().into_std()
}
