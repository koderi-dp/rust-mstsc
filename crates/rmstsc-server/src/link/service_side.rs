//! The service's end of the agent link: the screen, the encoder and the input of a session, as
//! the service's core uses them, forwarded to an agent in that session.
//!
//! Each link has two threads: a reader, which matches answers to the requests waiting for them
//! by number, and a writer, which takes whole messages from a bounded queue. Nobody else blocks
//! on the link: a request waits for its answer at most its time limit, and sending never waits
//! (a queue that stays full means the agent no longer reads, and the link counts as broken).
//! A request that gets no answer in time breaks the link too: an agent that does not answer is
//! replaced, never waited for again.
//!
//! What the service's core asks without waiting comes from what the link last reported: the
//! display's description (so the RDP server's thread never waits on the agent), whether the
//! capture has a picture, what is held down.
//!
//! A broken link surfaces as [`CaptureError::Lost`] from the capture (whose loop keeps trying,
//! about once a second: [`Agent`]'s connector is asked for a new agent, which then starts with
//! the whole picture and a key frame), as an encode error, and as an input error.

use std::any::Any;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rmstsc_platform::capture::{CaptureError, CursorState, OutputInfo, Rect};
use rmstsc_platform::inject::{Held, Input, ScreenMap};
use rmstsc_platform::power::DisplayState;
use rmstsc_platform::session::desktop::InputDesktop;
use tracing::{debug, info, warn};

use super::protocol::{self, Answer, InputEvent, LinkError, Message, Request};
use super::{Streams, io_error};
use crate::h264::{EncodeError, Encoded, EncoderDescription, EncoderPreference, ScreenEncoder};
use crate::input::InputSink;
use crate::refine::Quality;
use crate::screen::{ScreenAccess, ScreenSource, SourceEvent};

/// How long a request waits for its answer (beyond the time it asks the agent to wait, for the
/// next frame), and how long the hello may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// A broken link is replaced at most this often.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);
/// Messages waiting for the writer thread; more means the agent does not read.
const QUEUE: usize = 1024;

/// What hands out connections to an agent: in the service, starting an agent in the session and
/// accepting its pipe; in tests, an agent on a thread.
pub trait AgentConnector: Send + Sync + 'static {
    /// A connection to a (new) agent.
    fn connect(&self) -> io::Result<Streams>;
}

impl<F: Fn() -> io::Result<Streams> + Send + Sync + 'static> AgentConnector for F {
    fn connect(&self) -> io::Result<Streams> {
        self()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What the reader and writer threads share with the link.
#[derive(Default)]
struct Shared {
    /// Requests waiting for their answers, by number.
    pending: Mutex<HashMap<u32, SyncSender<Answer>>>,
    broken: AtomicBool,
    /// The desktop that takes the input, as the agent last reported it; `None` until it does (an
    /// agent that does not follow the input desktop never does).
    desktop: Mutex<Option<InputDesktop>>,
    /// Told of each change of the desktop that takes the input, on the reader thread.
    on_desktop: Option<DesktopHook>,
}

/// Told of each change of the desktop that takes the input, as an agent reports it.
pub(crate) type DesktopHook = Arc<dyn Fn(&InputDesktop) + Send + Sync>;

impl Shared {
    /// The link is broken: every waiting request ends at once.
    fn fail(&self, why: &LinkError) {
        if !self.broken.swap(true, Ordering::SeqCst) {
            match why {
                LinkError::Closed => info!("the agent closed its link"),
                _ => warn!(error = %why, "the agent link broke"),
            }
        }
        lock(&self.pending).clear();
    }
}

/// What the reader thread does with the messages an agent sends besides answers and desktop
/// reports (the user agent's clipboard and sound); an error ends the link.
pub(crate) type Notices = Box<dyn FnMut(Message) -> Result<(), LinkError> + Send>;

/// One connection to one agent.
pub(crate) struct AgentLink {
    shared: Arc<Shared>,
    /// To the writer thread; dropped (with a goodbye first) when the link is.
    outgoing: Mutex<Option<SyncSender<Vec<u8>>>>,
    next_id: AtomicU32,
    timeout: Duration,
}

impl AgentLink {
    /// Starts the link's threads and exchanges hellos, waiting at most `timeout`.
    pub(crate) fn connect(streams: Streams, timeout: Duration, version: u16) -> Result<Arc<Self>, LinkError> {
        Self::connect_with(streams, timeout, version, None)
    }

    /// As [`AgentLink::connect`]; the clipboard and sound messages the agent sends go to
    /// `notices` (without it they end the link, as messages that do not belong).
    pub(crate) fn connect_with(streams: Streams, timeout: Duration, version: u16, notices: Option<Notices>) -> Result<Arc<Self>, LinkError> {
        Self::connect_hooked(streams, timeout, version, notices, None)
    }

    /// As [`AgentLink::connect_with`]; each change of the desktop the agent reports goes to
    /// `on_desktop` as well.
    fn connect_hooked(streams: Streams, timeout: Duration, version: u16, notices: Option<Notices>, on_desktop: Option<DesktopHook>) -> Result<Arc<Self>, LinkError> {
        let mut notices = notices;
        let Streams { mut reader, mut writer } = streams;
        let shared = Arc::new(Shared { on_desktop, ..Shared::default() });
        let (outgoing, queue) = mpsc::sync_channel::<Vec<u8>>(QUEUE);
        outgoing.try_send(protocol::encode(&Message::Hello { version })).map_err(|_| LinkError::Lost)?;
        let thread_error = |e: io::Error| LinkError::Io(e);
        {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("rmstsc-link-writer".into())
                .spawn(move || {
                    for bytes in queue {
                        if let Err(error) = writer.write_all(&bytes).and_then(|()| writer.flush()) {
                            shared.fail(&LinkError::from(error));
                            break;
                        }
                    }
                })
                .map_err(thread_error)?;
        }
        let (hello_tx, hello_rx) = mpsc::sync_channel(1);
        {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("rmstsc-link-reader".into())
                .spawn(move || {
                    let hello = match protocol::read_message(&mut *reader) {
                        Ok(Message::Hello { version: theirs }) if theirs == version => Ok(()),
                        Ok(Message::Hello { version: theirs }) => Err(LinkError::Version { ours: version, theirs }),
                        Ok(other) => Err(LinkError::Unexpected { kind: other.kind() }),
                        Err(error) => Err(error),
                    };
                    if let Err(error) = hello {
                        shared.fail(&error);
                        let _ = hello_tx.send(Err(error));
                        return;
                    }
                    let _ = hello_tx.send(Ok(()));
                    loop {
                        match protocol::read_message(&mut *reader) {
                            Ok(Message::Answer { id, answer }) => {
                                // No one waits for a late answer, nor for those of notices.
                                if let Some(waiting) = lock(&shared.pending).remove(&id) {
                                    let _ = waiting.try_send(answer);
                                }
                            }
                            Ok(Message::Desktop(desktop)) => {
                                let changed = {
                                    let mut known = lock(&shared.desktop);
                                    let changed = known.as_ref() != Some(&desktop);
                                    if changed {
                                        info!(?desktop, "the agent reports the desktop that takes the input");
                                        *known = Some(desktop.clone());
                                    }
                                    changed
                                };
                                if changed && let Some(hook) = &shared.on_desktop {
                                    hook(&desktop);
                                }
                            }
                            Ok(message @ (Message::ClipToService { .. } | Message::Sound { .. })) => {
                                let handled = match notices.as_mut() {
                                    Some(notices) => notices(message),
                                    None => Err(LinkError::Unexpected { kind: message.kind() }),
                                };
                                if let Err(error) = handled {
                                    shared.fail(&error);
                                    break;
                                }
                            }
                            Ok(other) => {
                                shared.fail(&LinkError::Unexpected { kind: other.kind() });
                                break;
                            }
                            Err(error) => {
                                shared.fail(&error);
                                break;
                            }
                        }
                    }
                })
                .map_err(thread_error)?;
        }
        let link = Arc::new(Self { shared: shared.clone(), outgoing: Mutex::new(Some(outgoing)), next_id: AtomicU32::new(1), timeout });
        match hello_rx.recv_timeout(timeout) {
            Ok(Ok(())) => Ok(link),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                shared.fail(&LinkError::TimedOut);
                Err(LinkError::TimedOut)
            }
        }
    }

    pub(crate) fn is_alive(&self) -> bool {
        !self.shared.broken.load(Ordering::SeqCst)
    }

    /// The desktop that takes the input, as the agent last reported it.
    pub(crate) fn desktop(&self) -> Option<InputDesktop> {
        lock(&self.shared.desktop).clone()
    }

    pub(crate) fn fail(&self, why: &LinkError) {
        self.shared.fail(why);
    }

    /// Ends the link from this side with a goodbye, after what is queued: the agent lets go of
    /// what its sink holds and ends. Every request waiting for an answer ends at once.
    pub(crate) fn close(&self) {
        if !self.shared.broken.swap(true, Ordering::SeqCst) {
            info!("ending the agent link");
        }
        lock(&self.shared.pending).clear();
        if let Some(outgoing) = lock(&self.outgoing).take() {
            let _ = outgoing.try_send(protocol::encode(&Message::Goodbye));
        }
    }

    fn send(&self, message: &Message) -> Result<(), LinkError> {
        self.send_encoded(protocol::encode(message))
    }

    /// Queues an encoded message for the writer thread; never waits.
    pub(crate) fn send_encoded(&self, bytes: Vec<u8>) -> Result<(), LinkError> {
        if !self.is_alive() {
            return Err(LinkError::Lost);
        }
        let outgoing = lock(&self.outgoing);
        let Some(outgoing) = outgoing.as_ref() else { return Err(LinkError::Lost) };
        match outgoing.try_send(bytes) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.fail(&LinkError::Io(io::Error::new(io::ErrorKind::WouldBlock, "the agent does not read its link")));
                Err(LinkError::Lost)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.fail(&LinkError::Lost);
                Err(LinkError::Lost)
            }
        }
    }

    /// Sends `request` and waits at most the link's time limit for its answer.
    pub(crate) fn request(&self, request: Request) -> Result<Answer, LinkError> {
        self.request_within(request, self.timeout)
    }

    /// Sends `request` and waits at most `timeout` for its answer. No answer in time breaks the
    /// link.
    pub(crate) fn request_within(&self, request: Request, timeout: Duration) -> Result<Answer, LinkError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (answer_tx, answer_rx) = mpsc::sync_channel(1);
        lock(&self.shared.pending).insert(id, answer_tx);
        if let Err(error) = self.send(&Message::Request { id, request }) {
            lock(&self.shared.pending).remove(&id);
            return Err(error);
        }
        match answer_rx.recv_timeout(timeout) {
            Ok(answer) => Ok(answer),
            Err(RecvTimeoutError::Timeout) => {
                lock(&self.shared.pending).remove(&id);
                self.fail(&LinkError::TimedOut);
                Err(LinkError::TimedOut)
            }
            Err(RecvTimeoutError::Disconnected) => Err(LinkError::Lost),
        }
    }

    /// Sends `request` without waiting for its answer (the agent serves requests in order, so a
    /// later request finds it done).
    pub(crate) fn notify(&self, request: Request) -> Result<(), LinkError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.send(&Message::Request { id, request })
    }

    /// Sends input, never answered.
    pub(crate) fn input(&self, event: InputEvent) -> Result<(), LinkError> {
        self.send(&Message::Input(event))
    }
}

impl Drop for AgentLink {
    fn drop(&mut self) {
        // The writer sends the goodbye, then ends and drops its stream.
        if let Some(outgoing) = lock(&self.outgoing).take() {
            let _ = outgoing.try_send(protocol::encode(&Message::Goodbye));
        }
    }
}

/// The link to the agent of one session, replaced when it breaks.
struct AgentSlot {
    connector: Box<dyn AgentConnector>,
    timeout: Duration,
    state: Mutex<SlotState>,
    /// The display as the agent last described it.
    output: Mutex<Result<OutputInfo, CaptureError>>,
    /// Given to each link made after it is set ([`Agent::on_desktop`]).
    on_desktop: Mutex<Option<DesktopHook>>,
}

struct SlotState {
    link: Option<Arc<AgentLink>>,
    /// Counts the links: a new one is a new agent, holding nothing.
    generation: u64,
    last_attempt: Option<Instant>,
}

impl AgentSlot {
    /// The current link, if it works.
    fn alive(&self) -> Option<(Arc<AgentLink>, u64)> {
        let state = lock(&self.state);
        state.link.as_ref().filter(|l| l.is_alive()).map(|l| (l.clone(), state.generation))
    }

    /// The current link, or one to a new agent in place of a broken one (tried at most once per
    /// [`RECONNECT_INTERVAL`]; meanwhile [`LinkError::Lost`]).
    fn alive_or_new(&self) -> Result<(Arc<AgentLink>, u64), LinkError> {
        self.alive_or_connect(true)
    }

    /// As [`AgentSlot::alive_or_new`]; without `limited`, a new agent is asked for whenever there
    /// is no working link (an explicit request, not a retry).
    fn alive_or_connect(&self, limited: bool) -> Result<(Arc<AgentLink>, u64), LinkError> {
        {
            let mut state = lock(&self.state);
            if let Some(link) = state.link.as_ref().filter(|l| l.is_alive()) {
                return Ok((link.clone(), state.generation));
            }
            let now = Instant::now();
            if limited && state.last_attempt.is_some_and(|at| now.saturating_duration_since(at) < RECONNECT_INTERVAL) {
                return Err(LinkError::Lost);
            }
            state.last_attempt = Some(now);
        }
        // Not under the lock: input asks for the current link meanwhile and must not wait.
        let on_desktop = lock(&self.on_desktop).clone();
        let link = self
            .connector
            .connect()
            .map_err(LinkError::Io)
            .and_then(|streams| AgentLink::connect_hooked(streams, self.timeout, protocol::VERSION, None, on_desktop));
        let link = match link {
            Ok(link) => link,
            Err(error) => {
                debug!(%error, "no new agent yet");
                return Err(error);
            }
        };
        let mut state = lock(&self.state);
        state.link = Some(link.clone());
        state.generation += 1;
        info!(generation = state.generation, "linked to a new agent");
        Ok((link, state.generation))
    }

    fn set_output(&self, output: &OutputInfo) {
        *lock(&self.output) = Ok(output.clone());
    }
}

/// The agent of one session, as the service holds it: hands out the screen and the input that go
/// through it.
#[derive(Clone)]
pub struct Agent {
    slot: Arc<AgentSlot>,
}

impl Agent {
    /// Links to the agent `connector` gives, and asks it about its display.
    pub fn connect(connector: impl AgentConnector) -> Result<Self, LinkError> {
        Self::connect_with_timeout(connector, REQUEST_TIMEOUT)
    }

    /// As [`Agent::connect`], with another time limit for each request.
    pub fn connect_with_timeout(connector: impl AgentConnector, timeout: Duration) -> Result<Self, LinkError> {
        Self::connect_version(connector, timeout, protocol::VERSION)
    }

    pub(crate) fn connect_version(connector: impl AgentConnector, timeout: Duration, version: u16) -> Result<Self, LinkError> {
        let link = AgentLink::connect(connector.connect()?, timeout, version)?;
        let output = match link.request(Request::PrimaryOutput)? {
            Answer::Output(output) => Ok(output),
            Answer::CaptureFailed(error) => Err(error),
            other => return Err(LinkError::WrongAnswer { kind: other.kind() }),
        };
        let slot = AgentSlot {
            connector: Box::new(connector),
            timeout,
            state: Mutex::new(SlotState { link: Some(link), generation: 1, last_attempt: None }),
            output: Mutex::new(output),
            on_desktop: Mutex::new(None),
        };
        Ok(Self { slot: Arc::new(slot) })
    }

    /// An agent that is not linked yet: the first use of its screen (or [`Agent::link_now`]) asks
    /// `connector` for one. Until then the display is unknown ([`CaptureError::Lost`]).
    pub fn unlinked(connector: impl AgentConnector) -> Self {
        let slot = AgentSlot {
            connector: Box::new(connector),
            timeout: REQUEST_TIMEOUT,
            state: Mutex::new(SlotState { link: None, generation: 0, last_attempt: None }),
            output: Mutex::new(Err(CaptureError::Lost)),
            on_desktop: Mutex::new(None),
        };
        Self { slot: Arc::new(slot) }
    }

    /// Links to an agent now if there is no working link (without waiting for the screen's
    /// reconnect interval), and asks it about its display, so the display's size is known before
    /// a client's session asks for it.
    pub fn link_now(&self) -> Result<(), LinkError> {
        let (link, _) = self.slot.alive_or_connect(false)?;
        match link.request(Request::PrimaryOutput)? {
            Answer::Output(output) => self.slot.set_output(&output),
            Answer::CaptureFailed(error) => *lock(&self.slot.output) = Err(error),
            other => {
                let error = LinkError::WrongAnswer { kind: other.kind() };
                link.fail(&error);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Ends the link to the current agent with a goodbye (the agent lets go of the keys it holds
    /// and ends). The display's last description is kept; the next use of the screen links to a
    /// new agent through the connector.
    pub fn disconnect(&self) {
        let link = lock(&self.slot.state).link.take();
        if let Some(link) = link {
            link.close();
        }
    }

    /// The session's screen through the agent.
    pub fn screen(&self) -> LinkedScreen {
        LinkedScreen { slot: self.slot.clone() }
    }

    /// The session's input through the agent.
    pub fn input(&self) -> LinkedInput {
        LinkedInput { slot: self.slot.clone(), held: Held::default(), generation: 0 }
    }

    /// Whether the current link works.
    pub fn is_linked(&self) -> bool {
        self.slot.alive().is_some()
    }

    /// `hook` is told of each change of the desktop that takes the input, as the agents linked
    /// from now on report it (on the link's reader thread; it must not wait).
    pub fn on_desktop(&self, hook: impl Fn(&InputDesktop) + Send + Sync + 'static) {
        *lock(&self.slot.on_desktop) = Some(Arc::new(hook));
    }

    /// The desktop that takes the input in the agent's session, as the current agent last
    /// reported it; `None` without a working link or before the agent reported one.
    pub fn desktop_in_front(&self) -> Option<InputDesktop> {
        self.slot.alive().and_then(|(link, _)| link.desktop())
    }
}

fn answer_kind(answer: Answer) -> u8 {
    answer.kind()
}

/// The screen of the agent's session.
pub struct LinkedScreen {
    slot: Arc<AgentSlot>,
}

/// Starts capturing on `link`'s agent; its display becomes the one described.
fn open_on(link: &AgentLink, slot: &AgentSlot) -> Result<OutputInfo, CaptureError> {
    match link.request(Request::Open) {
        Ok(Answer::Output(output)) => {
            slot.set_output(&output);
            Ok(output)
        }
        Ok(Answer::CaptureFailed(error)) => Err(error),
        Ok(other) => {
            link.fail(&LinkError::WrongAnswer { kind: answer_kind(other) });
            Err(CaptureError::Lost)
        }
        Err(_) => Err(CaptureError::Lost),
    }
}

impl ScreenAccess for LinkedScreen {
    /// The display as the agent last described it: never waits on the link.
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        lock(&self.slot.output).clone()
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        let (link, _) = self.slot.alive_or_new().map_err(|_| CaptureError::Lost)?;
        let output = open_on(&link, &self.slot)?;
        Ok(Box::new(LinkedSource { slot: self.slot.clone(), link, output, has_image: false }))
    }

    fn display_state(&self) -> Option<DisplayState> {
        let (link, _) = self.slot.alive()?;
        match link.request(Request::DisplayState) {
            Ok(Answer::Display(state)) => state,
            _ => None,
        }
    }

    fn wake_display(&self) -> io::Result<()> {
        let (link, _) = self.slot.alive().ok_or_else(|| io_error(&LinkError::Lost))?;
        done(link.request(Request::WakeDisplay))
    }

    /// Fails with [`io::ErrorKind::NotConnected`] while there is no agent.
    fn keep_display_on(&self) -> io::Result<Box<dyn Any>> {
        let (link, _) = self.slot.alive_or_new().map_err(|_| not_linked())?;
        done(link.request(Request::KeepDisplayOn))?;
        Ok(Box::new(DisplayHold { link }))
    }
}

/// No agent is linked (yet, or any more): [`io::ErrorKind::NotConnected`], which callers tell
/// apart from a refusal by the agent's system.
fn not_linked() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "no agent is linked")
}

/// An answer that says only "done" or why not.
fn done(answer: Result<Answer, LinkError>) -> io::Result<()> {
    match answer {
        Ok(Answer::Done) => Ok(()),
        Ok(Answer::IoFailed { kind, message }) => Err(io::Error::new(kind, message)),
        Ok(other) => Err(io_error(&LinkError::WrongAnswer { kind: answer_kind(other) })),
        Err(error) => Err(io_error(&error)),
    }
}

/// Keeps the agent's display on until dropped (or until the agent's link ends, when the agent
/// lets go of it itself).
struct DisplayHold {
    link: Arc<AgentLink>,
}

impl Drop for DisplayHold {
    fn drop(&mut self) {
        let _ = self.link.notify(Request::LetDisplaySleep);
    }
}

/// A capture on the agent. Its pictures stay there; only descriptions come here.
struct LinkedSource {
    slot: Arc<AgentSlot>,
    link: Arc<AgentLink>,
    output: OutputInfo,
    has_image: bool,
}

impl LinkedSource {
    /// The link broke: capture through a new agent once there is one. Until then the screen is
    /// unavailable, after waiting `timeout` (the capture loop asks again at once).
    fn replace_agent(&mut self, timeout: Duration) -> SourceEvent {
        let opened = self.slot.alive_or_new().map_err(|_| CaptureError::Lost).and_then(|(link, _)| Ok((open_on(&link, &self.slot)?, link)));
        match opened {
            Ok((output, link)) => {
                let size_changed = (output.width, output.height) != (self.output.width, self.output.height);
                info!(width = output.width, height = output.height, "capturing through a new agent");
                self.link = link;
                self.output = output.clone();
                self.has_image = false;
                SourceEvent::Restarted { output, size_changed }
            }
            Err(error) => {
                std::thread::sleep(timeout);
                SourceEvent::Unavailable(error)
            }
        }
    }
}

impl ScreenSource for LinkedSource {
    fn output(&self) -> OutputInfo {
        self.output.clone()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        if !self.link.is_alive() {
            return Ok(self.replace_agent(timeout));
        }
        match self.link.request_within(Request::NextEvent { timeout }, timeout + self.slot.timeout) {
            Ok(Answer::Event { has_image, event }) => {
                self.has_image = has_image;
                if let SourceEvent::Restarted { output, .. } = &event {
                    self.output = output.clone();
                    self.slot.set_output(output);
                }
                Ok(event)
            }
            Ok(Answer::CaptureFailed(error)) => Err(error),
            Ok(other) => {
                self.link.fail(&LinkError::WrongAnswer { kind: answer_kind(other) });
                self.has_image = false;
                Ok(SourceEvent::Unavailable(CaptureError::Lost))
            }
            Err(error) => {
                debug!(%error, "no frame from the agent");
                self.has_image = false;
                Ok(SourceEvent::Unavailable(CaptureError::Lost))
            }
        }
    }

    fn has_image(&self) -> bool {
        self.has_image
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        let wrong = |message: &str| CaptureError::Os { what: "copying over the agent link", code: 0, message: message.to_owned() };
        if rects.len() > protocol::MAX_COPY_RECTS {
            return Err(wrong("too many rectangles"));
        }
        match self.link.request(Request::CopyToMemory(rects.to_vec())) {
            Ok(Answer::Copied(buffers)) => {
                let fits = buffers.len() == rects.len()
                    && rects.iter().zip(&buffers).all(|(r, b)| {
                        let r = r.clip(self.output.width, self.output.height);
                        u64::try_from(b.len()).is_ok_and(|len| len == u64::from(r.width) * u64::from(r.height) * 4)
                    });
                if fits { Ok(buffers) } else { Err(wrong("the agent's buffers do not fit the rectangles")) }
            }
            Ok(Answer::CaptureFailed(error)) => Err(error),
            Ok(other) => {
                self.link.fail(&LinkError::WrongAnswer { kind: answer_kind(other) });
                Err(CaptureError::Lost)
            }
            Err(_) => Err(CaptureError::Lost),
        }
    }

    fn cursor_state(&self) -> Option<CursorState> {
        match self.link.request(Request::CursorState) {
            Ok(Answer::Cursor(state)) => state,
            _ => None,
        }
    }

    /// The agent's encoder, next to its capture.
    fn source_encoder(&self, width: u32, height: u32, preference: EncoderPreference) -> Option<Result<Box<dyn ScreenEncoder>, EncodeError>> {
        Some(LinkedEncoder::open(self.link.clone(), width, height, preference).map(|e| Box::new(e) as Box<dyn ScreenEncoder>))
    }

    fn agent_gone(&self) -> bool {
        !self.link.is_alive()
    }
}

impl Drop for LinkedSource {
    fn drop(&mut self) {
        let _ = self.link.notify(Request::Close);
    }
}

/// The agent's encoder. It takes the picture where the agent captures it; only the encoded
/// frames come here.
pub struct LinkedEncoder {
    link: Arc<AgentLink>,
    size: (u32, u32),
    description: EncoderDescription,
    step_change_needs_key_frame: bool,
    motion_offset: Option<u8>,
}

impl LinkedEncoder {
    /// Opens the encoder the agent picks for its capture (one it had is closed).
    pub(crate) fn open(link: Arc<AgentLink>, width: u32, height: u32, preference: EncoderPreference) -> Result<Self, EncodeError> {
        match link.request(Request::OpenEncoder { width, height, preference }) {
            Ok(Answer::EncoderOpened { description, step_change_needs_key_frame }) => {
                Ok(Self { link, size: (width, height), description, step_change_needs_key_frame, motion_offset: None })
            }
            Ok(Answer::EncodeFailed(why)) => Err(EncodeError(why)),
            Ok(other) => {
                let error = LinkError::WrongAnswer { kind: answer_kind(other) };
                link.fail(&error);
                Err(EncodeError(error.to_string()))
            }
            Err(error) => Err(EncodeError(error.to_string())),
        }
    }
}

impl ScreenEncoder for LinkedEncoder {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn describe(&self) -> EncoderDescription {
        self.description.clone()
    }

    /// Never: the agent copies what changed into its encoder itself.
    fn update(&mut self, _rect: Rect, _bgra: &[u8]) -> bool {
        false
    }

    fn holds_its_picture(&self) -> bool {
        true
    }

    fn request_key_frame(&mut self) {
        let _ = self.link.notify(Request::KeyFrame);
    }

    fn step_change_needs_key_frame(&self) -> bool {
        self.step_change_needs_key_frame
    }

    fn set_motion_offset(&mut self, offset: u8) {
        if self.motion_offset != Some(offset) && self.link.notify(Request::MotionOffset(offset)).is_ok() {
            self.motion_offset = Some(offset);
        }
    }

    fn encode(&mut self, quality: Quality, timestamp: Duration) -> Result<Encoded, EncodeError> {
        match self.link.request(Request::Encode { quality, timestamp }) {
            Ok(Answer::Frame(frame)) => Ok(frame),
            Ok(Answer::EncodeFailed(why)) => Err(EncodeError(why)),
            Ok(other) => {
                let error = LinkError::WrongAnswer { kind: answer_kind(other) };
                self.link.fail(&error);
                Err(EncodeError(error.to_string()))
            }
            Err(error) => Err(EncodeError(error.to_string())),
        }
    }
}

/// The input of the agent's session. Events go one way and are never answered, so they never
/// wait behind a request. What is held down is tracked here, so the service's core can ask
/// without waiting; an agent that is replaced starts with nothing held (one whose link ends lets
/// go of everything itself).
pub struct LinkedInput {
    slot: Arc<AgentSlot>,
    held: Held,
    /// The link the held keys went through.
    generation: u64,
}

impl InputSink for LinkedInput {
    /// Fails with [`io::ErrorKind::NotConnected`] while there is no agent.
    fn send(&mut self, input: Input) -> io::Result<()> {
        let (link, generation) = self.slot.alive().ok_or_else(not_linked)?;
        if generation != self.generation {
            self.held = Held::default();
            self.generation = generation;
        }
        link.input(InputEvent::Input(input)).map_err(|e| io_error(&e))?;
        self.held.note(&input);
        Ok(())
    }

    fn holds_any(&self) -> bool {
        !self.held.is_empty()
    }

    fn release_all(&mut self) -> io::Result<()> {
        let _ = self.held.take_releases();
        match self.slot.alive() {
            Some((link, generation)) if generation == self.generation => link.input(InputEvent::ReleaseAll).map_err(|e| io_error(&e)),
            // A new agent holds nothing; a broken link's agent let go when it ended.
            _ => Ok(()),
        }
    }

    fn set_screen_map(&mut self, map: ScreenMap) {
        if let Some((link, _)) = self.slot.alive() {
            let _ = link.input(InputEvent::ScreenMap(map));
        }
    }
}
