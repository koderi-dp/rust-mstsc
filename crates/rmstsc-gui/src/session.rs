//! Runs the plan 1 supervisor on its own thread and forwards its events to the window's event loop.

use std::thread::JoinHandle;

use rmstsc_resilience::{Backoff, Limits, ReconnectController};
use rmstsc_session::{
    DisplayReset, InputHandle, IronRdpEngine, NetworkChanges, RetryNow, SessionEvent, SharedFramebuffer, SharedLink, SharedMedia, SharedUdp, Supervisor, Target, input_channel, watch_route,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use winit::event_loop::EventLoopProxy;

/// Events the session sends to the window.
#[derive(Debug)]
pub enum UserEvent {
    Session(SessionEvent),
    /// A system key (Windows key, Alt+Tab, ...) captured in full screen, for the session.
    SystemKey(winit::keyboard::KeyCode, bool),
    /// The window's graphics device number `device` was lost, for this reason (wgpu's).
    DeviceLost { device: u64, reason: String },
}

/// Carries the clipboard backend's messages straight into the running session's input queue.
///
/// Not through the window's event loop: when another program pastes, the Windows clipboard backend
/// asks the server for the data and then blocks the window's thread until it arrives, so a message
/// queued on that thread would only leave after the wait had timed out. The window points this at
/// each new session (`set`) and clears it when the session stops.
#[derive(Clone, Debug, Default)]
pub struct ClipboardToSession(std::sync::Arc<std::sync::Mutex<Option<InputHandle>>>);

impl ClipboardToSession {
    pub fn set(&self, input: Option<InputHandle>) {
        *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = input;
    }
}

impl ironrdp_cliprdr::backend::ClipboardMessageProxy for ClipboardToSession {
    fn send_clipboard_message(&self, message: ironrdp_cliprdr::backend::ClipboardMessage) {
        let input = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Without a session, or while it reconnects (input is then discarded), there is no
        // clipboard channel to send to; the backend re-announces the clipboard when one opens.
        if let Some(input) = input.as_ref() {
            input.send(rmstsc_session::SessionInput::Clipboard(message));
        }
    }
}

/// The window's handle on a running session.
pub struct SessionHandle {
    pub input: InputHandle,
    pub framebuffer: SharedFramebuffer,
    /// The desktop composed on the GPU (the default), `None` when the framebuffer composes.
    pub composed: Option<crate::compose::ComposedOutput>,
    /// The current connection's round-trip time and traffic, for the connection-info panel.
    pub link: SharedLink,
    /// The recent graphics frames and H.264 pictures, for the connection-info panel.
    pub media: SharedMedia,
    /// The UDP side channel of the current connection, for the connection-info panel.
    pub udp: SharedUdp,
    /// The own transport's choices and its QUIC connection's figures, with `--own-transport`.
    pub own: Option<rmstsc_session::OwnTransportState>,
    /// Ends the wait before the next reconnect attempt (the reconnect card's "Try now").
    pub retry_now: RetryNow,
    /// Resumes the connection after the window lost its graphics device (GPU composition), or with
    /// H.264 decoded on the CPU after the GPU decoder's pictures failed.
    pub display_reset: DisplayReset,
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
/// its configuration. `composed` is where the GPU composition of `target.graphics` shows up, if
/// any.
pub fn start(
    target: Target,
    composed: Option<crate::compose::ComposedOutput>,
    proxy: EventLoopProxy<UserEvent>,
) -> anyhow::Result<SessionHandle> {
    let network = NetworkChanges::default();
    let engine = IronRdpEngine::new(&target)?.with_network_changes(network.clone());
    let (host, port) = (target.host.clone(), target.port);
    drop(target);
    let framebuffer = engine.framebuffer();
    let link = engine.link();
    let media = engine.media();
    let udp = engine.udp();
    let own = engine.own_transport();
    let (input, source) = input_channel(256);
    let close = CancellationToken::new();
    let supervisor = Supervisor::new(engine, ReconnectController::new(Backoff::default(), Limits::default()))
        .with_input(source)
        .with_network_changes(network.clone());
    let retry_now = supervisor.retry_now();
    let display_reset = supervisor.display_reset();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let run_close = close.clone();
    let thread = std::thread::Builder::new().name("rmstsc-session".into()).spawn(move || {
        runtime.block_on(async move {
            // Ends with the runtime, when this thread is done.
            let _route_watch = watch_route(host, port, network);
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
    Ok(SessionHandle { input, framebuffer, composed, link, media, udp, own, retry_now, display_reset, close, thread: Some(thread) })
}
