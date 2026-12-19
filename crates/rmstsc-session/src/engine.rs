use rmstsc_resilience::SessionEnd;

use crate::certificate::ServerCertificate;
use crate::input::SessionInput;
use crate::pointer::PointerEvent;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub enum EngineEvent {
    Connected,
    /// The engine can resume with a reconnect cookie. Answer `true` to let it.
    /// `attempt` is the engine's own one-based count of cookie attempts since the last
    /// successful connection; a high value means the previous cookie attempts failed.
    ReconnectPrompt { attempt: u32, respond: oneshot::Sender<bool> },
    Reconnected,
    /// The connection went silent (the own transport: no packet for a few seconds). It is kept:
    /// nothing logs on and nothing counts against the reconnect limits. Input is dropped until
    /// `Resumed`; a connection that stays silent ends as a lost transport (a `ReconnectPrompt`).
    Paused,
    /// Packets arrive again on the paused connection.
    Resumed,
    /// The engine's framebuffer changed. Carries no pixels: they are in the framebuffer, so this
    /// notification can be dropped without losing anything.
    FrameReady,
    /// The server changed or moved the pointer.
    Pointer(PointerEvent),
    /// With `Target::ask_about_certificate`: the certificate validation rejected, right before the
    /// run ends with `ConnectFailure::Certificate`. Nothing was sent after the TLS handshake.
    CertificateRejected(ServerCertificate),
    /// Always the last event of one engine run.
    Ended(SessionEnd),
}

/// One call = one connection attempt (plus any cookie reconnects the engine
/// performs itself). The task ends after sending `Ended`. Cancelling `close`
/// must make it send `Ended(SessionEnd::UserClosed)` promptly. `input` carries the
/// window's input for this run only; the supervisor sends on it only while connected.
pub trait Engine: Send + Sync + 'static {
    fn start(
        &self,
        events: mpsc::Sender<EngineEvent>,
        input: mpsc::Receiver<SessionInput>,
        close: CancellationToken,
    ) -> JoinHandle<()>;

    /// Ends the current connection as a dropped link would, so the engine resumes it as after a
    /// network failure (a `ReconnectPrompt` when it holds a reconnect cookie). Does nothing when no
    /// connection is up. The default does nothing at all.
    fn break_connection(&self) {}
}

/// Slots kept free in a channel so control events always fit even when frames flood it.
const CONTROL_RESERVE: usize = 8;

/// Offers a droppable item (a frame notification) without waiting. Returns `false` and drops it when the
/// channel is nearly full or closed, so a slow consumer can never delay control events behind frames.
pub(crate) fn offer_frame<T>(tx: &mpsc::Sender<T>, item: T) -> bool {
    tx.capacity() > CONTROL_RESERVE && tx.try_send(item).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_stop_short_of_a_full_channel() {
        let (tx, mut rx) = mpsc::channel(16);
        let accepted = (0..100).filter(|n| offer_frame(&tx, *n)).count();
        assert_eq!(accepted, 16 - CONTROL_RESERVE);
        // Control events still fit.
        assert!(tx.try_send(1000).is_ok());
        assert_eq!(rx.try_recv().ok(), Some(0));
    }
}
