//! The user agent's end of the link (plan 6 task 8): runs as the user logged on in the served
//! session and serves the service's clipboard shares and sound captures from that user's
//! clipboard and sound ([`ClipboardAccess`] and [`SoundAccess`]: plan 5's machine clipboard and
//! loopback capture in the real agent, fakes in tests).
//!
//! The thread that calls [`UserAgentServer::serve`] reads the link and never waits on the
//! clipboard or the sound, so the service's requests are always answered within its limit (an
//! agent that does not answer in time is taken for dead and replaced). Right after a logon both
//! can be slow to start: the session's sound device is only just appearing.
//!
//! - The clipboard's thread: a share's start makes a share of the clipboard (its own thread, in
//!   the real one) whose backend then takes the channel's calls, in order, from this thread; what
//!   the clipboard has for the client goes back through the share's proxy.
//! - The sound's thread answers the requests to open and close a capture. Each capture is opened
//!   on a thread of its own, which then runs it (a capture belongs to the thread that opened it)
//!   and sends its packets as they come, dropping those that find the link's queue full. An open
//!   that takes longer than [`OPEN_WAIT`] is answered [`SoundError::NotReady`] and goes on; the
//!   service asks again (about once a second) and gets the capture once it is open. At most one
//!   open is under way at a time: a request made meanwhile waits for that one. An open that fails
//!   is not remembered: the next request opens again.
//! - A writer thread sends everything, in order.
//!
//! When the link ends (the service's goodbye, the service gone, a message that breaks the
//! protocol) every capture stops and every share is dropped, which stops listening to the
//! clipboard. Nothing is logged beyond kinds, sizes and numbers (the clipboard's own failures are
//! logged as plan 5 logs them).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend};
use ironrdp_cliprdr::pdu::{ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId};
use rmstsc_platform::sound::{LoopbackEvent, LoopbackFormat, SoundError};
use tracing::{debug, info, warn};

use super::Streams;
use super::protocol::{self, Answer, ClipCall, ClipNotice, LinkError, Message, Request, SoundNotice};
use super::service_side::REQUEST_TIMEOUT;
use crate::clipboard::{ClipboardAccess, ClipboardShare};
use crate::outage::{Outage, Report, seconds};
use crate::sound::{SoundAccess, SoundSource};

/// Messages waiting for the writer thread.
const QUEUE: usize = 1024;
/// How long a capture waits for a packet before looking at its stop flag again.
const PACKET_WAIT: Duration = Duration::from_millis(20);
/// How long a request to open the sound waits for an open under way before it is answered
/// [`SoundError::NotReady`]: well within the service's limit for an answer.
pub const OPEN_WAIT: Duration = Duration::from_secs(1);
const _: () = assert!(OPEN_WAIT.as_millis() * 2 <= REQUEST_TIMEOUT.as_millis(), "the agent answers well within the service's limit");
/// How long the end of the link waits for the clipboard's thread to drop its shares.
const CLIPBOARD_END_WAIT: Duration = Duration::from_secs(2);

/// The user agent's loop over one link.
pub struct UserAgentServer {
    clipboard: Arc<dyn ClipboardAccess>,
    sound: Arc<dyn SoundAccess>,
    version: u16,
}

/// One share: its backend (dropped first) and the share that keeps the clipboard listening.
struct AgentShare {
    backend: Box<dyn CliprdrBackend>,
    _share: Box<dyn ClipboardShare>,
}

impl UserAgentServer {
    /// Serves `clipboard` and `sound`.
    pub fn new(clipboard: Arc<dyn ClipboardAccess>, sound: Arc<dyn SoundAccess>) -> Self {
        Self { clipboard, sound, version: protocol::VERSION }
    }

    /// Speaks another version of the protocol (tests).
    #[cfg(test)]
    pub(crate) fn with_version(mut self, version: u16) -> Self {
        self.version = version;
        self
    }

    /// Serves the link until the service says goodbye (`Ok`) or the link ends otherwise (the
    /// error says why).
    pub fn serve(self, streams: Streams) -> Result<(), LinkError> {
        let Self { clipboard, sound, version } = self;
        let Streams { mut reader, mut writer } = streams;
        let (out, queue) = mpsc::sync_channel::<Vec<u8>>(QUEUE);
        std::thread::Builder::new()
            .name("rmstsc-user-agent-writer".into())
            .spawn(move || {
                for bytes in queue {
                    if writer.write_all(&bytes).and_then(|()| writer.flush()).is_err() {
                        break;
                    }
                }
            })
            .map_err(LinkError::Io)?;
        out.send(protocol::encode(&Message::Hello { version })).map_err(|_| LinkError::Lost)?;
        let (clip_calls, clip_queue) = mpsc::channel::<(u32, ClipCall)>();
        let (clip_done_tx, clip_done) = mpsc::sync_channel::<()>(1);
        {
            let out = out.clone();
            std::thread::Builder::new()
                .name("rmstsc-user-agent-clipboard".into())
                .spawn(move || {
                    serve_clipboard(&*clipboard, &out, clip_queue);
                    let _ = clip_done_tx.send(());
                })
                .map_err(LinkError::Io)?;
        }
        let (sound_events, sound_queue) = mpsc::channel::<SoundEvent>();
        {
            let (sound_events, out) = (sound_events.clone(), out.clone());
            std::thread::Builder::new()
                .name("rmstsc-user-agent-sound".into())
                .spawn(move || SoundServer::new(sound, out, sound_events).run(&sound_queue))
                .map_err(LinkError::Io)?;
        }
        let result = (|| {
            match protocol::read_message(&mut *reader)? {
                Message::Hello { version: theirs } if theirs == version => {}
                Message::Hello { version: theirs } => return Err(LinkError::Version { ours: version, theirs }),
                other => return Err(LinkError::Unexpected { kind: other.kind() }),
            }
            loop {
                match protocol::read_message(&mut *reader)? {
                    // The clipboard's thread is gone only once this one let go of its queue.
                    Message::ClipToAgent { share, call } => {
                        let _ = clip_calls.send((share, call));
                    }
                    Message::Request { id, request: Request::SoundOpen { stream } } => {
                        let _ = sound_events.send(SoundEvent::Open { id, stream });
                    }
                    Message::Request { id, request: Request::SoundClose { stream } } => {
                        let _ = sound_events.send(SoundEvent::Close { id, stream });
                    }
                    Message::Goodbye => return Ok(()),
                    other => return Err(LinkError::Unexpected { kind: other.kind() }),
                }
            }
        })();
        match &result {
            Ok(()) => info!("the service ended the user agent's link"),
            Err(error) => warn!(%error, "the user agent's link ended"),
        }
        let _ = sound_events.send(SoundEvent::End);
        drop(clip_calls);
        // Not waited for beyond a bound: a clipboard still starting a share may take a while.
        if clip_done.recv_timeout(CLIPBOARD_END_WAIT).is_err() {
            debug!("the clipboard's thread is still busy at the link's end; not waited for");
        }
        result
    }
}

/// The clipboard's thread: starts and stops the shares and puts the channel's calls into them, in
/// order, until the link ends (then every share is dropped).
fn serve_clipboard(clipboard: &dyn ClipboardAccess, out: &SyncSender<Vec<u8>>, calls: Receiver<(u32, ClipCall)>) {
    let mut shares: BTreeMap<u32, AgentShare> = BTreeMap::new();
    for (share, call) in calls {
        match call {
            ClipCall::Start => {
                let proxy = AgentProxy { share, out: out.clone() };
                match clipboard.share(Box::new(proxy)) {
                    Ok(started) => {
                        info!(share, "sharing the user's clipboard");
                        shares.insert(share, AgentShare { backend: started.backend(), _share: started });
                    }
                    Err(error) => {
                        warn!(share, error = format_args!("{error:#}"), "the user's clipboard cannot be shared");
                        let _ = out.send(protocol::encode(&Message::ClipToService { share, notice: ClipNotice::Failed }));
                    }
                }
            }
            ClipCall::Stop => {
                if shares.remove(&share).is_some() {
                    info!(share, "stopped sharing the user's clipboard");
                }
            }
            call => {
                if let Some(entry) = shares.get_mut(&share) {
                    apply(&mut *entry.backend, call);
                }
            }
        }
    }
}

/// What the sound's thread is told.
enum SoundEvent {
    /// The service's request `id` to open a capture for `stream`.
    Open { id: u32, stream: u32 },
    /// The service's request `id` to close `stream`'s capture.
    Close { id: u32, stream: u32 },
    /// Opener `opener` finished opening: the capture's format, or why it cannot be opened.
    Opened { opener: u64, result: Result<LoopbackFormat, SoundError> },
    /// The link ended.
    End,
}

/// The capture an opener runs once it is open: `stream`'s, until `running` is cleared.
struct Assignment {
    stream: u32,
    running: Arc<AtomicBool>,
}

/// The open under way, at most one: its thread waits for an [`Assignment`] once it is open.
struct Opener {
    number: u64,
    assign: Sender<Assignment>,
    /// The capture's format once it is open.
    open: Option<LoopbackFormat>,
}

/// A request to open waiting for the open under way, until `deadline`.
struct Waiting {
    id: u32,
    stream: u32,
    deadline: Instant,
}

/// The sound's thread: answers the requests to open and close captures at once or within
/// [`OPEN_WAIT`], and never opens anything itself.
struct SoundServer {
    sound: Arc<dyn SoundAccess>,
    out: SyncSender<Vec<u8>>,
    /// For the openers' reports.
    events: Sender<SoundEvent>,
    opener: Option<Opener>,
    openers: u64,
    waiting: VecDeque<Waiting>,
    /// The running captures' stop flags, by stream.
    captures: HashMap<u32, Arc<AtomicBool>>,
    /// While the sound cannot be captured: logged when that starts and ends, not each request.
    outage: Outage,
}

impl SoundServer {
    fn new(sound: Arc<dyn SoundAccess>, out: SyncSender<Vec<u8>>, events: Sender<SoundEvent>) -> Self {
        Self { sound, out, events, opener: None, openers: 0, waiting: VecDeque::new(), captures: HashMap::new(), outage: Outage::default() }
    }

    fn answer(&self, id: u32, answer: Answer) {
        let _ = self.out.send(protocol::encode(&Message::Answer { id, answer }));
    }

    fn run(mut self, events: &Receiver<SoundEvent>) {
        loop {
            let event = match self.waiting.front().map(|w| w.deadline) {
                Some(deadline) => match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(event) => Some(event),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => Some(SoundEvent::End),
                },
                None => Some(events.recv().unwrap_or(SoundEvent::End)),
            };
            match event {
                None => self.not_ready_yet(),
                Some(SoundEvent::Open { id, stream }) => self.open(id, stream),
                Some(SoundEvent::Close { id, stream }) => {
                    if let Some(running) = self.captures.remove(&stream) {
                        running.store(false, Ordering::SeqCst);
                    }
                    self.answer(id, Answer::Done);
                }
                Some(SoundEvent::Opened { opener, result }) => self.opened(opener, result),
                Some(SoundEvent::End) => break,
            }
        }
        // Every capture stops; an opener still opening finds no one to capture for and ends.
        for running in self.captures.values() {
            running.store(false, Ordering::SeqCst);
        }
    }

    fn open(&mut self, id: u32, stream: u32) {
        if let Some(earlier) = self.captures.remove(&stream) {
            earlier.store(false, Ordering::SeqCst);
        }
        if let Some(format) = self.opener.as_ref().and_then(|o| o.open) {
            // Opened since the last request was answered "not yet".
            self.assign(id, stream, format);
            return;
        }
        if self.opener.is_none() {
            self.start_opener();
        }
        self.waiting.push_back(Waiting { id, stream, deadline: Instant::now() + OPEN_WAIT });
    }

    /// Opens the sound on a thread of its own, which then runs the capture it is assigned.
    fn start_opener(&mut self) {
        self.openers += 1;
        let number = self.openers;
        let (assign, assignments) = mpsc::channel::<Assignment>();
        let (sound, events, out) = (self.sound.clone(), self.events.clone(), self.out.clone());
        let spawned = std::thread::Builder::new().name("rmstsc-user-agent-capture".into()).spawn(move || {
            let mut source = match sound.open() {
                Ok(source) => source,
                Err(error) => {
                    let _ = events.send(SoundEvent::Opened { opener: number, result: Err(error) });
                    return;
                }
            };
            let _ = events.send(SoundEvent::Opened { opener: number, result: Ok(source.format()) });
            drop(events);
            // Nothing to capture for once the link ended (the sender is dropped).
            if let Ok(Assignment { stream, running }) = assignments.recv() {
                capture(&mut *source, stream, &running, &out);
            }
        });
        match spawned {
            Ok(_) => self.opener = Some(Opener { number, assign, open: None }),
            Err(error) => {
                warn!(%error, "cannot start a thread to open the sound");
                // Answered as a failed open, at once.
                let _ = self.events.send(SoundEvent::Opened { opener: number, result: Err(SoundError::Lost) });
                self.opener = Some(Opener { number, assign, open: None });
            }
        }
    }

    /// Answers request `id` with the open capture and hands that capture to `stream`.
    fn assign(&mut self, id: u32, stream: u32, format: LoopbackFormat) {
        let Some(opener) = self.opener.take() else { return };
        if let Some(lasted) = self.outage.ended(Instant::now()) {
            info!(lasted_s = seconds(lasted), "the sound can be captured now");
        }
        let running = Arc::new(AtomicBool::new(true));
        // The answer goes out before the capture's first packet: the capture starts only now.
        self.answer(id, Answer::SoundOpened(format));
        if opener.assign.send(Assignment { stream, running: running.clone() }).is_ok() {
            self.captures.insert(stream, running);
        }
    }

    fn opened(&mut self, number: u64, result: Result<LoopbackFormat, SoundError>) {
        if self.opener.as_ref().is_none_or(|o| o.number != number) {
            return;
        }
        match result {
            Ok(format) => {
                if let Some(opener) = self.opener.as_mut() {
                    opener.open = Some(format);
                }
                if let Some(first) = self.waiting.pop_front() {
                    self.assign(first.id, first.stream, format);
                }
                // Others waiting (another stream asked meanwhile) need an open of their own.
                if !self.waiting.is_empty() {
                    self.start_opener();
                }
            }
            Err(error) => {
                // Not remembered: the next request opens again.
                self.opener = None;
                self.cannot_capture(&error);
                for waiting in std::mem::take(&mut self.waiting) {
                    self.answer(waiting.id, Answer::SoundFailed(error.clone()));
                }
            }
        }
    }

    /// The requests whose time ran out are answered "not yet"; the open goes on.
    fn not_ready_yet(&mut self) {
        let now = Instant::now();
        while self.waiting.front().is_some_and(|w| w.deadline <= now) {
            if let Some(waiting) = self.waiting.pop_front() {
                self.cannot_capture(&SoundError::NotReady);
                self.answer(waiting.id, Answer::SoundFailed(SoundError::NotReady));
            }
        }
    }

    fn cannot_capture(&mut self, error: &SoundError) {
        match self.outage.failed(Instant::now()) {
            Some(Report::Started) => info!(%error, "the sound cannot be captured yet"),
            Some(Report::Still(lasted)) => info!(%error, lasted_s = seconds(lasted), "the sound still cannot be captured"),
            None => debug!(%error, "the sound cannot be captured"),
        }
    }
}

/// Puts one of the channel's calls into a share's backend.
fn apply(backend: &mut dyn CliprdrBackend, call: ClipCall) {
    match call {
        ClipCall::Start | ClipCall::Stop => {}
        ClipCall::Ready => backend.on_ready(),
        ClipCall::RequestFormatList => backend.on_request_format_list(),
        ClipCall::FormatListResponse(ok) => backend.on_format_list_response(ok),
        ClipCall::Capabilities(flags) => backend.on_process_negotiated_capabilities(ClipboardGeneralCapabilityFlags::from_bits_retain(flags)),
        ClipCall::RemoteCopy(formats) => backend.on_remote_copy(&formats),
        ClipCall::FormatDataRequest(format) => backend.on_format_data_request(FormatDataRequest { format: ClipboardFormatId(format) }),
        ClipCall::FormatDataResponse(response) => backend.on_format_data_response(response),
        ClipCall::FileContentsRequest(request) => backend.on_file_contents_request(request),
        ClipCall::FileContentsResponse(response) => backend.on_file_contents_response(response),
        ClipCall::Lock(id) => backend.on_lock(LockDataId(id)),
        ClipCall::Unlock(id) => backend.on_unlock(LockDataId(id)),
        ClipCall::RemoteFileList { files, clip_data_id } => backend.on_remote_file_list(&files, clip_data_id),
        ClipCall::LocksCleared(ids) => backend.on_outgoing_locks_cleared(&ids.into_iter().map(LockDataId).collect::<Vec<_>>()),
        ClipCall::LocksExpired(ids) => backend.on_outgoing_locks_expired(&ids.into_iter().map(LockDataId).collect::<Vec<_>>()),
    }
}

/// What a share's clipboard has for the client, onto the link.
struct AgentProxy {
    share: u32,
    out: SyncSender<Vec<u8>>,
}

impl std::fmt::Debug for AgentProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentProxy").field("share", &self.share).finish()
    }
}

impl ClipboardMessageProxy for AgentProxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        // What goes in place of a message too large for the link.
        let mut instead = None;
        let notice = match message {
            ClipboardMessage::SendInitiateCopy(mut formats) => {
                formats.truncate(protocol::MAX_FORMATS);
                ClipNotice::InitiateCopy(formats)
            }
            ClipboardMessage::SendFormatData(response) => {
                instead = Some(ClipNotice::FormatData(FormatDataResponse::new_error()));
                ClipNotice::FormatData(response)
            }
            ClipboardMessage::SendInitiatePaste(format) => ClipNotice::InitiatePaste(format.0),
            ClipboardMessage::SendFileContentsRequest(request) => ClipNotice::FileContentsRequest(request),
            ClipboardMessage::SendFileContentsResponse(response) => {
                instead = Some(ClipNotice::FileContentsResponse(FileContentsResponse::new_error(response.stream_id())));
                ClipNotice::FileContentsResponse(response)
            }
            ClipboardMessage::SendInitiateFileCopy(files) => ClipNotice::InitiateFileCopy(files),
            ClipboardMessage::Error(error) => {
                // As plan 5 logs it; the service hears only that it failed.
                warn!(%error, "the clipboard failed");
                ClipNotice::Failed
            }
        };
        let kind = notice.kind();
        let mut bytes = protocol::encode(&Message::ClipToService { share: self.share, notice });
        if !protocol::fits(&bytes) {
            warn!(kind, len = bytes.len(), "a clipboard message is too large for the link; a failure (or nothing) goes in its place");
            let Some(notice) = instead else { return };
            bytes = protocol::encode(&Message::ClipToService { share: self.share, notice });
        }
        let _ = self.out.send(bytes);
    }
}

/// One sound capture, on the thread that opened `source`: sends what it gives for `stream` until
/// `running` is cleared, the capture ends, or the link is gone.
fn capture(source: &mut dyn SoundSource, stream: u32, running: &AtomicBool, out: &SyncSender<Vec<u8>>) {
    info!(stream, format = ?source.format(), "capturing the sound");
    let mut lost = false;
    while running.load(Ordering::SeqCst) {
        match source.next(PACKET_WAIT) {
            Ok(LoopbackEvent::Audio(mut packet)) => {
                if packet.data.len() > protocol::MAX_SOUND_PACKET {
                    lost = true;
                    continue;
                }
                packet.discontinuity |= lost;
                match out.try_send(protocol::encode(&Message::Sound { stream, notice: SoundNotice::Packet(packet) })) {
                    Ok(()) => lost = false,
                    Err(TrySendError::Full(_)) => {
                        debug!(stream, "a sound packet found the link's queue full; dropped");
                        lost = true;
                    }
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
            Ok(LoopbackEvent::Nothing) => {}
            Ok(LoopbackEvent::DeviceChanged) => {
                let _ = out.send(protocol::encode(&Message::Sound { stream, notice: SoundNotice::DeviceChanged }));
                return;
            }
            Err(error) => {
                let _ = out.send(protocol::encode(&Message::Sound { stream, notice: SoundNotice::Ended(error) }));
                return;
            }
        }
    }
    info!(stream, "the sound capture stopped");
}
