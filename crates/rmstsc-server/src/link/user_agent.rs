//! The user agent's end of the link (plan 6 task 8): runs as the user logged on in the served
//! session and serves the service's clipboard shares and sound captures from that user's
//! clipboard and sound ([`ClipboardAccess`] and [`SoundAccess`]: plan 5's machine clipboard and
//! loopback capture in the real agent, fakes in tests).
//!
//! The thread that calls [`UserAgentServer::serve`] reads the link: a share's start makes a share
//! of the clipboard (its own thread, in the real one) whose backend then takes the channel's calls
//! from this thread; what the clipboard has for the client goes back through the share's proxy.
//! Each sound capture runs on a thread of its own (a capture belongs to the thread that opened
//! it) and sends its packets as they come, dropping those that find the link's queue full. A
//! writer thread sends everything, in order.
//!
//! When the link ends (the service's goodbye, the service gone, a message that breaks the
//! protocol) every capture stops and every share is dropped, which stops listening to the
//! clipboard. Nothing is logged beyond kinds, sizes and numbers (the clipboard's own failures are
//! logged as plan 5 logs them).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::time::Duration;

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend};
use ironrdp_cliprdr::pdu::{ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId};
use rmstsc_platform::sound::LoopbackEvent;
use tracing::{debug, info, warn};

use super::Streams;
use super::protocol::{self, Answer, ClipCall, ClipNotice, LinkError, Message, Request, SoundNotice};
use crate::clipboard::{ClipboardAccess, ClipboardShare};
use crate::sound::SoundAccess;

/// Messages waiting for the writer thread.
const QUEUE: usize = 1024;
/// How long a capture waits for a packet before looking at its stop flag again.
const PACKET_WAIT: Duration = Duration::from_millis(20);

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
        let mut shares: BTreeMap<u32, AgentShare> = BTreeMap::new();
        let mut captures: HashMap<u32, Arc<AtomicBool>> = HashMap::new();
        let result = (|| {
            match protocol::read_message(&mut *reader)? {
                Message::Hello { version: theirs } if theirs == version => {}
                Message::Hello { version: theirs } => return Err(LinkError::Version { ours: version, theirs }),
                other => return Err(LinkError::Unexpected { kind: other.kind() }),
            }
            loop {
                match protocol::read_message(&mut *reader)? {
                    Message::ClipToAgent { share, call: ClipCall::Start } => {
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
                    Message::ClipToAgent { share, call: ClipCall::Stop } => {
                        if shares.remove(&share).is_some() {
                            info!(share, "stopped sharing the user's clipboard");
                        }
                    }
                    Message::ClipToAgent { share, call } => {
                        if let Some(entry) = shares.get_mut(&share) {
                            apply(&mut *entry.backend, call);
                        }
                    }
                    Message::Request { id, request: Request::SoundOpen { stream } } => {
                        let running = Arc::new(AtomicBool::new(true));
                        if let Some(earlier) = captures.insert(stream, running.clone()) {
                            earlier.store(false, Ordering::SeqCst);
                        }
                        let (sound, out) = (sound.clone(), out.clone());
                        std::thread::Builder::new()
                            .name("rmstsc-user-agent-sound".into())
                            .spawn(move || capture(&*sound, id, stream, &running, &out))
                            .map_err(LinkError::Io)?;
                    }
                    Message::Request { id, request: Request::SoundClose { stream } } => {
                        if let Some(running) = captures.remove(&stream) {
                            running.store(false, Ordering::SeqCst);
                        }
                        let _ = out.send(protocol::encode(&Message::Answer { id, answer: Answer::Done }));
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
        for running in captures.values() {
            running.store(false, Ordering::SeqCst);
        }
        drop(shares);
        result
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

/// One sound capture: opens the sound on this thread, answers request `id`, then sends what the
/// capture gives until `running` is cleared, the capture ends, or the link is gone.
fn capture(sound: &dyn SoundAccess, id: u32, stream: u32, running: &AtomicBool, out: &SyncSender<Vec<u8>>) {
    let mut source = match sound.open() {
        Ok(source) => source,
        Err(error) => {
            info!(stream, %error, "the sound cannot be captured");
            let _ = out.send(protocol::encode(&Message::Answer { id, answer: Answer::SoundFailed(error) }));
            return;
        }
    };
    let format = source.format();
    if out.send(protocol::encode(&Message::Answer { id, answer: Answer::SoundOpened(format) })).is_err() {
        return;
    }
    info!(stream, ?format, "capturing the sound");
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
