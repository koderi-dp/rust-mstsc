use rmstsc_resilience::SessionEnd;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u32>,
}

#[derive(Debug)]
pub enum EngineEvent {
    Connected,
    /// The engine can resume with a reconnect cookie. Answer `true` to let it.
    /// `attempt` is the engine's own one-based count of cookie attempts since the last
    /// successful connection; a high value means the previous cookie attempts failed.
    ReconnectPrompt { attempt: u32, respond: oneshot::Sender<bool> },
    Reconnected,
    Frame(Frame),
    /// Always the last event of one engine run.
    Ended(SessionEnd),
}

/// One call = one connection attempt (plus any cookie reconnects the engine
/// performs itself). The task ends after sending `Ended`. Cancelling `close`
/// must make it send `Ended(SessionEnd::UserClosed)` promptly.
pub trait Engine: Send + Sync + 'static {
    fn start(&self, events: mpsc::Sender<EngineEvent>, close: CancellationToken) -> JoinHandle<()>;
}
