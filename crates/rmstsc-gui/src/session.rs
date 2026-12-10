//! Runs the plan 1 supervisor on its own thread and forwards its events to the window's event loop.

use std::thread::JoinHandle;

use rmstsc_resilience::{Backoff, Limits, ReconnectController};
use rmstsc_session::{
    InputHandle, IronRdpEngine, RetryNow, SessionEvent, SharedFramebuffer, Supervisor, Target, input_channel,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use winit::event_loop::EventLoopProxy;

/// Events the session sends to the window.
#[derive(Debug)]
pub enum UserEvent {
    Session(SessionEvent),
}

/// The window's handle on a running session.
pub struct SessionHandle {
    pub input: InputHandle,
    pub framebuffer: SharedFramebuffer,
    /// Ends the wait before the next reconnect attempt (the reconnect card's "Try now").
    pub retry_now: RetryNow,
    close: CancellationToken,
    thread: Option<JoinHandle<()>>,
}

impl SessionHandle {
    /// Asks the session to close. It ends with `SessionEvent::Stopped` within the supervisor's grace
    /// period (5 s).
    pub fn close(&self) {
        self.close.cancel();
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.close.cancel();
        if let Some(thread) = self.thread.take() {
            drop(thread.join());
        }
    }
}

/// Starts the session. `target` (and with it the password) is dropped as soon as the engine holds
/// its configuration.
pub fn start(target: Target, proxy: EventLoopProxy<UserEvent>) -> anyhow::Result<SessionHandle> {
    let engine = IronRdpEngine::new(&target)?;
    drop(target);
    let framebuffer = engine.framebuffer();
    let (input, source) = input_channel(256);
    let close = CancellationToken::new();
    let supervisor =
        Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default())).with_input(source);
    let retry_now = supervisor.retry_now();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let run_close = close.clone();
    let thread = std::thread::Builder::new().name("rmstsc-session".into()).spawn(move || {
        runtime.block_on(async move {
            let (tx, mut rx) = mpsc::channel(256);
            let supervisor = tokio::spawn(supervisor.run(tx, run_close));
            while let Some(event) = rx.recv().await {
                if proxy.send_event(UserEvent::Session(event)).is_err() {
                    // The window is gone; nothing reads events any more.
                    break;
                }
            }
            drop(supervisor.await);
        });
    })?;
    Ok(SessionHandle { input, framebuffer, retry_now, close, thread: Some(thread) })
}
