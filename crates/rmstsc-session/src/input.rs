use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use smallvec::SmallVec;
use tokio::sync::mpsc;

/// Input from the window to the remote session.
#[derive(Debug)]
pub enum SessionInput {
    /// Keyboard and mouse events, as produced by `ironrdp_input::Database::apply`.
    FastPath(SmallVec<[FastPathInputEvent; 2]>),
    /// Asks the server to change the desktop size (Display Control, or a reconnect if unavailable).
    Resize { width: u16, height: u16, scale_factor: u32 },
    /// A message from the local clipboard backend (formats copied, data for a paste) for the
    /// server's clipboard channel.
    Clipboard(ironrdp_cliprdr::backend::ClipboardMessage),
}

/// The window's end of the input path. Cloneable and never blocks. It outlives engine runs: the
/// supervisor forwards input to whichever connection is current, and discards input that arrives
/// while no connection is up, so stale keystrokes are never replayed into a new session (clipboard
/// messages are judged by the clipboard channel instead; see `Supervisor::with_input`).
#[derive(Clone, Debug)]
pub struct InputHandle(mpsc::Sender<SessionInput>);

impl InputHandle {
    /// Queues `input`. Returns `false` if the queue is full or the session has ended; the input is
    /// then dropped (the window keeps its own key state, so nothing sticks).
    pub fn send(&self, input: SessionInput) -> bool {
        self.0.try_send(input).is_ok()
    }
}

/// The supervisor's end of the input path; see [`crate::Supervisor::with_input`].
#[derive(Debug)]
pub struct InputSource(pub(crate) mpsc::Receiver<SessionInput>);

/// Creates the input path between the window and the supervisor.
pub fn input_channel(capacity: usize) -> (InputHandle, InputSource) {
    let (tx, rx) = mpsc::channel(capacity);
    (InputHandle(tx), InputSource(rx))
}
