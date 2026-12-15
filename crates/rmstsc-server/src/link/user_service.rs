//! The service's end of the user agent's link (plan 6 task 8): the clipboard and the sound of the
//! user logged on in the served session, as the service's core uses them ([`LinkedClipboard`] is a
//! [`ClipboardAccess`], [`LinkedSound`] a [`SoundAccess`]), forwarded to a user agent that runs as
//! that user and holds plan 5's machine clipboard and loopback capture.
//!
//! [`UserAgentLink`] holds the link to the current user agent, if there is one, and outlives it:
//! the clipboard shares the server hands out (one per client connection) stay while user agents
//! come and go. The service attaches a new agent's link ([`UserAgentLink::attach`]) and detaches it
//! at logoff, when the client goes, or when the agent died ([`UserAgentLink::detach`]).
//!
//! Nothing here blocks the RDP server's thread: the clipboard's calls only queue messages for the
//! link's writer thread. Opening the sound waits for the agent's answer, on the sound's own
//! capture thread.
//!
//! **A clipboard share never outlives its user's session.** Each attached link is a generation;
//! what an agent sends is delivered only while its generation is the current one, and the
//! client's answers go only to the generation that asked:
//!
//! - when a link is detached, the client is told that the server's clipboard is empty again (the
//!   previous user's offer is withdrawn), its requests still waiting for that agent are answered
//!   with failures, and the locks it took are forgotten;
//! - a new agent's share starts empty: it is told the channel's state (capabilities, ready) and
//!   the client's last offer only if that offer was made while the last agent was the same user's
//!   (or before any agent ran); the client's data, file contents and lock releases meant for an
//!   earlier agent are dropped, and its requests about an earlier agent's offer fail;
//! - plan 5's validity flag still applies: what an agent sends goes to the client through the
//!   connection's own proxy, which drops it once that connection's session ended.
//!
//! **While the secure desktop is in front** (the lock or logon screen, a UAC prompt, Ctrl+Alt+Del's
//! screen, as the screen agent reports it) the link is paused ([`UserAgentLink::set_paused`]):
//!
//! - at the start the client is told that the server's clipboard is empty, its requests still
//!   waiting for the agent fail (the agent's late answers to them are dropped), and the agent's
//!   requests still waiting for the client fail on the agent;
//! - meanwhile the agent's offers are held back, the client's offers and locks are not passed on,
//!   requests either way fail at once, and sound packets are dropped;
//! - at the end the newest copy is offered again: the agent's (if it is still the current
//!   generation's) to the client, or the client's (made during the pause) to the agent.
//!
//! The generations still apply: a pause that ends after another user's agent was attached offers
//! nothing of the earlier user's. Without a report of the secure desktop nothing is paused.
//!
//! What the user agent sends is checked as untrusted input: a message for a share or a capture
//! that was never started, or of a kind that does not belong here, ends its link (and nothing
//! else); a late message for one that has ended is dropped. Nothing is logged beyond kinds, sizes
//! and numbers.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FileDescriptor,
    FormatDataRequest, FormatDataResponse, LockDataId,
};
use rmstsc_platform::session::Sid;
use rmstsc_platform::sound::{LoopbackEvent, LoopbackFormat, SoundError};
use tracing::{debug, info, warn};

use super::Streams;
use super::protocol::{self, Answer, ClipCall, ClipNotice, LinkError, Message, Request, SoundNotice};
use super::service_side::{AgentLink, REQUEST_TIMEOUT};
use crate::clipboard::{ClipboardAccess, ClipboardShare};
use crate::sound::{SoundAccess, SoundSource};

/// What the service's clipboard channel announces for a user agent's clipboard: what plan 5's
/// machine clipboard (IronRDP's `WinClipboard` with file transfer) announces. The channel asks
/// for it when it is built, before any agent may be linked.
pub const CLIPBOARD_CAPABILITIES: ClipboardGeneralCapabilityFlags = ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
    .union(ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS)
    .union(ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA)
    .union(ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED);

/// Sound events waiting for the capture thread; more are dropped.
const SOUND_QUEUE: usize = 64;
/// Requests of an agent to the client (pastes, file contents) waiting for their answers; more
/// are failed at once.
const MAX_WAITING: usize = 1024;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The user agent of the served session, as the service holds it. Clones share it.
#[derive(Clone, Default)]
pub struct UserAgentLink {
    shared: Arc<UserShared>,
}

#[derive(Default)]
struct UserShared {
    state: Mutex<UserState>,
    /// [`UserState::paused`], for the sound's capture thread.
    paused: AtomicBool,
    /// Told whenever a client connection's share starts or stops.
    on_clients: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Numbers the links; a link's notices are delivered only while it is the current one.
    generations: AtomicU64,
}

#[derive(Default)]
struct UserState {
    link: Option<Arc<AgentLink>>,
    /// The current link's generation; `None` while detached.
    current: Option<u64>,
    /// Whose agent the current link is to.
    user: Option<Sid>,
    shares: BTreeMap<u32, ShareState>,
    /// The last share number given out (0: none yet).
    last_share: u32,
    streams: HashMap<u32, SyncSender<SoundNotice>>,
    /// The last capture number given out (0: none yet).
    last_stream: u32,
    /// The secure desktop is in front: nothing of the clipboard passes either way.
    paused: bool,
}

/// One client connection's share, as the service tracks it across user agents.
struct ShareState {
    to_client: Box<dyn ClipboardMessageProxy>,
    /// What the channel told the backend, for a new agent.
    capabilities: Option<u32>,
    ready: bool,
    /// The client's last offer, and who was logged on when it was made.
    client_offer: Option<(Option<Sid>, Vec<ClipboardFormat>)>,
    /// The generation whose offer the client holds.
    offer_from: Option<u64>,
    /// The generations that asked the client for data, oldest first (one answer each).
    agent_asked: VecDeque<u64>,
    /// File contents an agent asked the client for, by stream, and which generation asked.
    agent_streams: HashMap<u32, u64>,
    /// Data requests of the client that the current agent has not answered yet.
    client_asked: usize,
    /// File contents requests of the client that the current agent has not answered yet.
    client_streams: HashSet<u32>,
    /// Locks the client took on the current agent's offer.
    locks: HashSet<u32>,
    /// The agent's last offer and its generation, to offer again when a pause ends.
    session_offer: Option<(u64, SessionOffer)>,
    /// The agent copied after the client did.
    session_newer: bool,
    /// The client copied during a pause: its offer goes to the agent when the pause ends.
    client_offer_held: bool,
    /// Answers of the current agent to client data requests that were failed at a pause: dropped
    /// when they come (the agent answers in order).
    stale_data: usize,
    /// File contents streams failed at a pause: the agent's late answer is dropped.
    stale_streams: HashSet<u32>,
}

/// What an agent offered.
enum SessionOffer {
    Formats(Vec<ClipboardFormat>),
    Files(Vec<FileDescriptor>),
}

impl SessionOffer {
    fn message(&self) -> ClipboardMessage {
        match self {
            Self::Formats(formats) => ClipboardMessage::SendInitiateCopy(formats.clone()),
            Self::Files(files) => ClipboardMessage::SendInitiateFileCopy(files.clone()),
        }
    }
}

/// The generation of requests that were failed at a pause: matches no agent.
const FAILED: u64 = 0;

impl ShareState {
    fn new(to_client: Box<dyn ClipboardMessageProxy>) -> Self {
        Self {
            to_client,
            capabilities: None,
            ready: false,
            client_offer: None,
            offer_from: None,
            agent_asked: VecDeque::new(),
            agent_streams: HashMap::new(),
            client_asked: 0,
            client_streams: HashSet::new(),
            locks: HashSet::new(),
            session_offer: None,
            session_newer: false,
            client_offer_held: false,
            stale_data: 0,
            stale_streams: HashSet::new(),
        }
    }

    /// The agent of generation `generation` offers its clipboard: to the client, or held back
    /// while paused (offered when the pause ends).
    fn offered(&mut self, generation: u64, paused: bool, offer: SessionOffer) {
        self.session_newer = true;
        self.client_offer_held = false;
        if !paused {
            self.offer_from = Some(generation);
            self.to_client.send_clipboard_message(offer.message());
        }
        self.session_offer = Some((generation, offer));
    }

    /// The client's requests waiting for the agent fail; the agent's late answers will be dropped.
    fn fail_client_requests(&mut self) {
        let asked = std::mem::take(&mut self.client_asked);
        for _ in 0..asked {
            self.to_client.send_clipboard_message(ClipboardMessage::SendFormatData(FormatDataResponse::new_error()));
        }
        self.stale_data += asked;
        for stream in std::mem::take(&mut self.client_streams) {
            self.to_client.send_clipboard_message(ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_error(stream)));
            self.stale_streams.insert(stream);
        }
    }

    /// A pause starts (share `number`, the agent `attached`): the client loses the agent's offer
    /// (if the client copied since, its own copy is left alone), requests waiting either way fail.
    fn pause(&mut self, number: u32, attached: Option<&(Arc<AgentLink>, u64)>) {
        if self.offer_from.take().is_some() && self.session_newer {
            self.to_client.send_clipboard_message(ClipboardMessage::SendInitiateCopy(Vec::new()));
        }
        self.fail_client_requests();
        let Some((link, generation)) = attached else { return };
        for asked in &mut self.agent_asked {
            if *asked == *generation {
                send_call(link, number, ClipCall::FormatDataResponse(FormatDataResponse::new_error()));
                *asked = FAILED;
            }
        }
        for (&stream, asked) in &mut self.agent_streams {
            if *asked == *generation {
                send_call(link, number, ClipCall::FileContentsResponse(FileContentsResponse::new_error(stream)));
                *asked = FAILED;
            }
        }
    }

    /// A pause ends: the newest copy is offered again, the agent's to the client or the client's
    /// (made during the pause) to the agent.
    fn resume(&mut self, number: u32, attached: Option<&(Arc<AgentLink>, u64)>) {
        let client_held = std::mem::take(&mut self.client_offer_held);
        let Some((link, generation)) = attached else { return };
        if self.session_newer {
            if let Some((made_by, offer)) = &self.session_offer
                && made_by == generation
            {
                self.offer_from = Some(*generation);
                self.to_client.send_clipboard_message(offer.message());
            }
        } else if client_held && let Some((_, formats)) = &self.client_offer {
            send_call(link, number, ClipCall::RemoteCopy(formats.clone()));
        }
    }

    /// The agent of generation `generation` went: the client loses its offer, its waiting
    /// requests fail, its locks are forgotten.
    fn agent_gone(&mut self, generation: u64) {
        if self.offer_from == Some(generation) {
            self.to_client.send_clipboard_message(ClipboardMessage::SendInitiateCopy(Vec::new()));
        }
        self.offer_from = None;
        for _ in 0..std::mem::take(&mut self.client_asked) {
            self.to_client.send_clipboard_message(ClipboardMessage::SendFormatData(FormatDataResponse::new_error()));
        }
        for stream in std::mem::take(&mut self.client_streams) {
            self.to_client.send_clipboard_message(ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_error(stream)));
        }
        self.locks.clear();
        self.session_offer = None;
        self.session_newer = false;
        self.stale_data = 0;
        self.stale_streams.clear();
    }
}

/// Queues a clipboard call for share `share` on `link`; `false` when it does not fit the link (a
/// limit) or the link is gone.
fn send_call(link: &AgentLink, share: u32, call: ClipCall) -> bool {
    let kind = call.kind();
    let bytes = protocol::encode(&Message::ClipToAgent { share, call });
    if !protocol::fits(&bytes) {
        warn!(kind, len = bytes.len(), "a clipboard message is too large for the user agent's link; it is not sent");
        return false;
    }
    link.send_encoded(bytes).is_ok()
}

impl UserState {
    /// The link and generation while attached and working.
    fn attached(&self) -> Option<(Arc<AgentLink>, u64)> {
        match (&self.link, self.current) {
            (Some(link), Some(generation)) if link.is_alive() => Some((link.clone(), generation)),
            _ => None,
        }
    }

    /// A message from the agent of generation `generation`.
    fn notice(&mut self, generation: u64, message: Message) -> Result<(), LinkError> {
        if self.current != Some(generation) {
            // A link that is no longer (or not yet) the current one: nothing it says is used.
            return Ok(());
        }
        let kind = message.kind();
        match message {
            Message::ClipToService { share, notice } => self.clip_notice(generation, kind, share, notice),
            Message::Sound { stream, notice } => self.sound_notice(kind, stream, notice),
            _ => Err(LinkError::Unexpected { kind }),
        }
    }

    fn clip_notice(&mut self, generation: u64, kind: u8, share: u32, notice: ClipNotice) -> Result<(), LinkError> {
        let link = self.link.clone();
        let paused = self.paused;
        let Some(state) = self.shares.get_mut(&share) else {
            // A share that ended: late, dropped. One never started: out of order.
            return if share != 0 && share <= self.last_share { Ok(()) } else { Err(LinkError::Unexpected { kind }) };
        };
        let to_client = |message| state.to_client.send_clipboard_message(message);
        match notice {
            ClipNotice::InitiateCopy(formats) => state.offered(generation, paused, SessionOffer::Formats(formats)),
            ClipNotice::InitiateFileCopy(files) => state.offered(generation, paused, SessionOffer::Files(files)),
            ClipNotice::FormatData(response) => {
                if state.stale_data > 0 {
                    state.stale_data -= 1;
                    debug!(share, "the user agent answered a request failed at a pause; dropped");
                } else if state.client_asked > 0 {
                    state.client_asked -= 1;
                    to_client(ClipboardMessage::SendFormatData(response));
                } else {
                    debug!(share, "the user agent sent clipboard data nobody asked for; dropped");
                }
            }
            ClipNotice::InitiatePaste(format) => {
                if paused || state.agent_asked.len() >= MAX_WAITING {
                    if let Some(link) = &link {
                        send_call(link, share, ClipCall::FormatDataResponse(FormatDataResponse::new_error()));
                    }
                } else {
                    state.agent_asked.push_back(generation);
                    to_client(ClipboardMessage::SendInitiatePaste(ClipboardFormatId(format)));
                }
            }
            ClipNotice::FileContentsRequest(request) => {
                if paused || state.agent_streams.len() >= MAX_WAITING {
                    if let Some(link) = &link {
                        send_call(link, share, ClipCall::FileContentsResponse(FileContentsResponse::new_error(request.stream_id)));
                    }
                } else {
                    state.agent_streams.insert(request.stream_id, generation);
                    to_client(ClipboardMessage::SendFileContentsRequest(request));
                }
            }
            ClipNotice::FileContentsResponse(response) => {
                if state.stale_streams.remove(&response.stream_id()) {
                    debug!(share, "the user agent answered a file request failed at a pause; dropped");
                } else if state.client_streams.remove(&response.stream_id()) {
                    to_client(ClipboardMessage::SendFileContentsResponse(response));
                } else {
                    debug!(share, "the user agent sent file contents nobody asked for; dropped");
                }
            }
            ClipNotice::Failed => warn!(share, "the user agent's clipboard failed (its own log says why)"),
        }
        Ok(())
    }

    fn sound_notice(&mut self, kind: u8, stream: u32, notice: SoundNotice) -> Result<(), LinkError> {
        let Some(events) = self.streams.get(&stream) else {
            return if stream != 0 && stream <= self.last_stream { Ok(()) } else { Err(LinkError::Unexpected { kind }) };
        };
        let ends = !matches!(notice, SoundNotice::Packet(_));
        match events.try_send(notice) {
            Ok(()) => {}
            // A packet that finds no room is lost; an end that finds none ends the capture all
            // the same (its events stop).
            Err(TrySendError::Full(SoundNotice::Packet(_))) => debug!(stream, "a sound packet from the user agent was dropped"),
            Err(_) => {
                self.streams.remove(&stream);
            }
        }
        if ends {
            self.streams.remove(&stream);
        }
        Ok(())
    }
}

impl UserShared {
    fn clients_changed(&self) {
        let notify = lock(&self.on_clients).clone();
        if let Some(notify) = notify {
            notify();
        }
    }
}

impl UserAgentLink {
    pub fn new() -> Self {
        Self::default()
    }

    /// `notify` is called whenever a client connection's share starts or stops.
    pub fn on_clients(&self, notify: impl Fn() + Send + Sync + 'static) {
        *lock(&self.shared.on_clients) = Some(Arc::new(notify));
    }

    /// How many client connections share the clipboard now. The server builds a share for every
    /// connection that authenticated (whether its client takes the clipboard or not) and drops it
    /// when the connection ends, so this counts the clients connected.
    pub fn clients(&self) -> usize {
        lock(&self.shared.state).shares.len()
    }

    /// Whether a working link to a user agent is attached.
    pub fn is_linked(&self) -> bool {
        lock(&self.shared.state).attached().is_some()
    }

    /// Links to a new user agent of `user` over `streams` (a link attached before is detached
    /// first), and starts every client connection's share on it.
    pub fn attach(&self, streams: Streams, user: Sid) -> Result<(), LinkError> {
        self.detach();
        let generation = self.shared.generations.fetch_add(1, Ordering::SeqCst) + 1;
        let weak: Weak<UserShared> = Arc::downgrade(&self.shared);
        let notices: super::service_side::Notices = Box::new(move |message| match weak.upgrade() {
            Some(shared) => lock(&shared.state).notice(generation, message),
            None => Err(LinkError::Lost),
        });
        let link = AgentLink::connect_with(streams, REQUEST_TIMEOUT, protocol::VERSION, Some(notices))?;
        let mut state = lock(&self.shared.state);
        state.link = Some(link.clone());
        state.current = Some(generation);
        state.user = Some(user.clone());
        let state_paused = state.paused;
        for (&number, share) in &mut state.shares {
            // The client's offer made while another user was logged on (or since that user's
            // agent went) is not this user's to see.
            share.client_offer = share.client_offer.take().filter(|(made_for, _)| made_for.as_ref().is_none_or(|u| *u == user));
            send_call(&link, number, ClipCall::Start);
            if let Some(flags) = share.capabilities {
                send_call(&link, number, ClipCall::Capabilities(flags));
            }
            if share.ready {
                send_call(&link, number, ClipCall::Ready);
            }
            if let Some((_, formats)) = &share.client_offer {
                if state_paused {
                    share.client_offer_held = true;
                } else {
                    send_call(&link, number, ClipCall::RemoteCopy(formats.clone()));
                }
            }
        }
        info!(generation, shares = state.shares.len(), "linked to a user agent");
        Ok(())
    }

    /// Ends the link to the current user agent with a goodbye (the agent stops its clipboard and
    /// sound and ends). The client loses what that agent offered and its waiting requests fail;
    /// open sound captures end. Whether a link was attached.
    pub fn detach(&self) -> bool {
        let mut state = lock(&self.shared.state);
        let Some(generation) = state.current.take() else { return false };
        if let Some(link) = state.link.take() {
            link.close();
        }
        for share in state.shares.values_mut() {
            share.agent_gone(generation);
        }
        state.streams.clear();
        info!(generation, "unlinked from the user agent");
        true
    }

    /// Pauses the clipboard and the sound while the secure desktop is in front, and ends the pause
    /// (see the module's documentation). Never waits.
    pub fn set_paused(&self, paused: bool) {
        let mut state = lock(&self.shared.state);
        if state.paused == paused {
            return;
        }
        state.paused = paused;
        self.shared.paused.store(paused, Ordering::SeqCst);
        let attached = state.attached();
        for (&number, share) in &mut state.shares {
            if paused {
                share.pause(number, attached.as_ref());
            } else {
                share.resume(number, attached.as_ref());
            }
        }
        if paused {
            info!("the secure desktop is in front: the user's clipboard and sound are paused");
        } else {
            info!("the user's desktop is back: the user's clipboard and sound go on");
        }
    }

    /// Whether the clipboard and the sound are paused.
    pub fn is_paused(&self) -> bool {
        lock(&self.shared.state).paused
    }

    /// The user's clipboard, through the agent.
    pub fn clipboard(&self) -> LinkedClipboard {
        LinkedClipboard { shared: self.shared.clone() }
    }

    /// The user's sound, through the agent.
    pub fn sound(&self) -> LinkedSound {
        LinkedSound { shared: self.shared.clone() }
    }
}

/// The clipboard of the user logged on in the served session, through the user agent. A share
/// exists from its client connection's start to its end, with or without an agent.
#[derive(Clone)]
pub struct LinkedClipboard {
    shared: Arc<UserShared>,
}

impl ClipboardAccess for LinkedClipboard {
    /// Never waits: called on the RDP server's thread when a connection's channel is built.
    fn share(&self, to_client: Box<dyn ClipboardMessageProxy>) -> anyhow::Result<Box<dyn ClipboardShare>> {
        let number = {
            let mut state = lock(&self.shared.state);
            state.last_share += 1;
            let number = state.last_share;
            state.shares.insert(number, ShareState::new(to_client));
            if let Some((link, _)) = state.attached() {
                send_call(&link, number, ClipCall::Start);
            }
            number
        };
        self.shared.clients_changed();
        Ok(Box::new(LinkedShare { shared: self.shared.clone(), number }))
    }
}

/// One client connection's share; dropping it stops it on the agent.
struct LinkedShare {
    shared: Arc<UserShared>,
    number: u32,
}

impl ClipboardShare for LinkedShare {
    fn backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(LinkedBackend { shared: self.shared.clone(), number: self.number })
    }
}

impl Drop for LinkedShare {
    fn drop(&mut self) {
        {
            let mut state = lock(&self.shared.state);
            state.shares.remove(&self.number);
            if let Some((link, _)) = state.attached() {
                send_call(&link, self.number, ClipCall::Stop);
            }
        }
        self.shared.clients_changed();
    }
}

/// The backend the connection's clipboard channel drives: each call goes to the current agent's
/// share (or, without one, is remembered or answered with a failure).
struct LinkedBackend {
    shared: Arc<UserShared>,
    number: u32,
}

ironrdp_svc::impl_as_any!(LinkedBackend);

impl std::fmt::Debug for LinkedBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkedBackend").field("share", &self.number).finish()
    }
}

/// What a call sees: the share, the current link and generation, and whose agent it is.
struct Call<'a> {
    share: &'a mut ShareState,
    attached: Option<(Arc<AgentLink>, u64)>,
    user: Option<Sid>,
    number: u32,
    paused: bool,
}

impl Call<'_> {
    /// Sends `call` to the current agent; `false` without one or when it does not fit.
    fn forward(&self, call: ClipCall) -> bool {
        self.attached.as_ref().is_some_and(|(link, _)| send_call(link, self.number, call))
    }

    fn generation(&self) -> Option<u64> {
        self.attached.as_ref().map(|(_, generation)| *generation)
    }

    /// Whether the client's request is about what the current agent offered.
    fn about_current_offer(&self) -> bool {
        self.generation().is_some() && self.share.offer_from == self.generation()
    }

    /// Takes the oldest of the agents' requests to the client; whether it was the current agent's.
    fn answer_for_current(&mut self) -> bool {
        let asked = self.share.agent_asked.pop_front();
        asked.is_some() && asked == self.generation()
    }
}

impl LinkedBackend {
    fn with<R>(&self, f: impl FnOnce(&mut Call<'_>) -> R) -> Option<R> {
        let mut state = lock(&self.shared.state);
        let attached = state.attached();
        let user = state.user.clone();
        let paused = state.paused;
        let share = state.shares.get_mut(&self.number)?;
        Some(f(&mut Call { share, attached, user, number: self.number, paused }))
    }
}

impl CliprdrBackend for LinkedBackend {
    fn temporary_directory(&self) -> &str {
        ""
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        CLIPBOARD_CAPABILITIES
    }

    fn on_ready(&mut self) {
        self.with(|call| {
            call.share.ready = true;
            call.forward(ClipCall::Ready);
        });
    }

    fn on_request_format_list(&mut self) {
        self.with(|call| call.forward(ClipCall::RequestFormatList));
    }

    fn on_format_list_response(&mut self, ok: bool) {
        self.with(|call| call.forward(ClipCall::FormatListResponse(ok)));
    }

    fn on_process_negotiated_capabilities(&mut self, capabilities: ClipboardGeneralCapabilityFlags) {
        self.with(|call| {
            call.share.capabilities = Some(capabilities.bits());
            call.forward(ClipCall::Capabilities(capabilities.bits()));
        });
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.with(|call| {
            // Made for the user logged on now (`None` before an agent ever ran).
            call.share.client_offer = Some((call.user.clone(), available_formats.to_vec()));
            call.share.session_newer = false;
            // Held back while paused, passed on when the pause ends.
            call.share.client_offer_held = call.paused;
            if !call.paused {
                call.forward(ClipCall::RemoteCopy(available_formats.to_vec()));
            }
        });
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.with(|call| {
            if !call.paused && call.about_current_offer() && call.forward(ClipCall::FormatDataRequest(request.format.0)) {
                call.share.client_asked += 1;
            } else {
                call.share.to_client.send_clipboard_message(ClipboardMessage::SendFormatData(FormatDataResponse::new_error()));
            }
        });
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.with(|call| {
            if !call.answer_for_current() {
                return;
            }
            let owned = if response.is_error() { FormatDataResponse::new_error() } else { FormatDataResponse::new_data(response.data().to_vec()) };
            if !call.forward(ClipCall::FormatDataResponse(owned)) {
                call.forward(ClipCall::FormatDataResponse(FormatDataResponse::new_error()));
            }
        });
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.with(|call| {
            let stream = request.stream_id;
            if !call.paused && call.about_current_offer() && call.forward(ClipCall::FileContentsRequest(request)) {
                call.share.client_streams.insert(stream);
            } else {
                call.share.to_client.send_clipboard_message(ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_error(stream)));
            }
        });
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.with(|call| {
            let stream = response.stream_id();
            let asked = call.share.agent_streams.remove(&stream);
            if asked.is_none() || asked != call.generation() {
                return;
            }
            let owned = if response.is_error() {
                FileContentsResponse::new_error(stream)
            } else {
                FileContentsResponse::new_data_response(stream, response.data().to_vec())
            };
            if !call.forward(ClipCall::FileContentsResponse(owned)) {
                call.forward(ClipCall::FileContentsResponse(FileContentsResponse::new_error(stream)));
            }
        });
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        self.with(|call| {
            if !call.paused && call.forward(ClipCall::Lock(data_id.0)) {
                call.share.locks.insert(data_id.0);
            }
        });
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        self.with(|call| {
            if call.share.locks.remove(&data_id.0) {
                call.forward(ClipCall::Unlock(data_id.0));
            }
        });
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        self.with(|call| {
            // The client's answer to an agent's paste of its file list.
            if !call.answer_for_current() {
                return;
            }
            if !call.forward(ClipCall::RemoteFileList { files: files.to_vec(), clip_data_id }) {
                call.forward(ClipCall::FormatDataResponse(FormatDataResponse::new_error()));
            }
        });
    }

    fn on_outgoing_locks_cleared(&mut self, clip_data_ids: &[LockDataId]) {
        let ids: Vec<u32> = clip_data_ids.iter().map(|id| id.0).take(protocol::MAX_LOCKS).collect();
        self.with(|call| call.forward(ClipCall::LocksCleared(ids)));
    }

    fn on_outgoing_locks_expired(&mut self, clip_data_ids: &[LockDataId]) {
        let ids: Vec<u32> = clip_data_ids.iter().map(|id| id.0).take(protocol::MAX_LOCKS).collect();
        self.with(|call| call.forward(ClipCall::LocksExpired(ids)));
    }
}

/// What the session plays, captured by the user agent. Without one (nobody logged on, or no
/// client) there is nothing to capture: [`SoundError::Lost`], which the sound's capture thread
/// tries again every second.
#[derive(Clone)]
pub struct LinkedSound {
    shared: Arc<UserShared>,
}

impl SoundAccess for LinkedSound {
    /// Waits for the agent's answer (on the sound's capture thread).
    fn open(&self) -> Result<Box<dyn SoundSource>, SoundError> {
        let (link, stream, events) = {
            let mut state = lock(&self.shared.state);
            let Some((link, _)) = state.attached() else { return Err(SoundError::Lost) };
            state.last_stream += 1;
            let stream = state.last_stream;
            let (tx, rx) = mpsc::sync_channel(SOUND_QUEUE);
            state.streams.insert(stream, tx);
            (link, stream, rx)
        };
        let forget = || {
            lock(&self.shared.state).streams.remove(&stream);
        };
        match link.request(Request::SoundOpen { stream }) {
            Ok(Answer::SoundOpened(format)) => {
                info!(stream, "the user agent captures the sound");
                Ok(Box::new(LinkedSoundSource { shared: self.shared.clone(), link, stream, format, events, skipped: false }))
            }
            Ok(Answer::SoundFailed(error)) => {
                forget();
                Err(error)
            }
            Ok(other) => {
                forget();
                link.fail(&LinkError::WrongAnswer { kind: other.kind() });
                Err(SoundError::Lost)
            }
            Err(error) => {
                forget();
                debug!(%error, "no sound from the user agent");
                Err(SoundError::Lost)
            }
        }
    }
}

/// A capture on the user agent; its packets are dropped while the link is paused. Its events stop
/// when the agent's link is detached (logoff, the client gone, the agent dead):
/// [`SoundError::Lost`].
struct LinkedSoundSource {
    shared: Arc<UserShared>,
    link: Arc<AgentLink>,
    stream: u32,
    format: LoopbackFormat,
    events: Receiver<SoundNotice>,
    /// Packets were dropped during a pause: the next one starts afresh.
    skipped: bool,
}

impl SoundSource for LinkedSoundSource {
    fn format(&self) -> LoopbackFormat {
        self.format
    }

    fn next(&mut self, timeout: Duration) -> Result<LoopbackEvent, SoundError> {
        match self.events.recv_timeout(timeout) {
            Ok(SoundNotice::Packet(_)) if self.shared.paused.load(Ordering::SeqCst) => {
                // The secure desktop is in front: dropped, without a word.
                self.skipped = true;
                Ok(LoopbackEvent::Nothing)
            }
            Ok(SoundNotice::Packet(mut packet)) => {
                if std::mem::take(&mut self.skipped) {
                    packet.discontinuity = true;
                }
                Ok(LoopbackEvent::Audio(packet))
            }
            Ok(SoundNotice::DeviceChanged) => Ok(LoopbackEvent::DeviceChanged),
            Ok(SoundNotice::Ended(error)) => Err(error),
            Err(RecvTimeoutError::Timeout) => Ok(LoopbackEvent::Nothing),
            Err(RecvTimeoutError::Disconnected) => Err(SoundError::Lost),
        }
    }
}

impl Drop for LinkedSoundSource {
    fn drop(&mut self) {
        lock(&self.shared.state).streams.remove(&self.stream);
        let _ = self.link.notify(Request::SoundClose { stream: self.stream });
    }
}
