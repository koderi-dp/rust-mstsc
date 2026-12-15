//! The agent's end of the link: serves the service's requests from the session's real screen and
//! encoder, and puts its input into the session.
//!
//! Two threads: the one that calls [`AgentServer::serve`] serves requests in order (it opens the
//! capture and the encoder, which stay on the thread that opened them) and writes the answers;
//! a reader thread reads the link, hands requests to it and puts input into the sink at once, so
//! input never waits behind a request (a wait for the next frame, an encode). When the link ends
//! (the service's goodbye, the service gone, a message that breaks the protocol) the reader lets
//! go of every key and button held, the serving thread finishes the request it is on and closes
//! the capture, the encoder and any request to keep the display on.
//!
//! The encoder keeps its own picture unless it takes the capture's on the GPU: the changed areas
//! of every frame the service was told about are copied into it before each encode (all of the
//! picture after a new capture or a new encoder), so no pixels cross the link for H.264.
//!
//! **Following the input desktop** (plan 6 task 7; only with [`AgentServer::following`], which the
//! real agent sets and plan 5's standalone server never uses). Capture and injection work only on
//! the desktop that takes the input, and the lock screen, a UAC prompt and Ctrl+Alt+Del's screen
//! are on another one (the secure desktop, which only SYSTEM may open). So:
//!
//! - At the start the serving thread attaches to the input desktop and reports it.
//! - When the capture says another desktop than the serving thread's takes the input (a refusal
//!   with `secure_desktop: Some(true)`, which the platform works out against the calling thread's
//!   own desktop), the serving thread attaches to the input desktop. If that is a different
//!   desktop from the one it was on, the switch is reported to the service
//!   ([`super::protocol::Message::Desktop`]), the capture and encoder are closed and the capture
//!   is opened again, once, on the new desktop; the service gets [`SourceEvent::Restarted`],
//!   which makes its capture loop open the encoder again and send the whole picture as a key
//!   frame. If it is the same desktop, the refusal had another cause (the display asleep) and
//!   nothing is reopened. A capture that cannot be opened after a switch is tried again at most
//!   once per [`REOPEN_INTERVAL`]; it never reattaches unless a refusal says the desktop moved
//!   again. That is what stops a loop: after attaching, the input desktop is the thread's own, so
//!   the platform no longer reports "another desktop" until a real switch.
//! - On the secure desktop only, if Desktop Duplication is refused there although the thread is
//!   on it (and the display is not asleep), the capture falls back to the source given with
//!   [`AgentServer::with_secure_fallback`] (GDI copies sent as bitmaps or encoded from memory);
//!   the log says which is in use. That source reports the same refusal when the user's desktop
//!   comes back, and the agent follows it back to Desktop Duplication.
//! - The reader thread, which injects input, attaches to the input desktop before the first input
//!   after each switch (and before its first input at all).

use std::any::Any;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmstsc_platform::capture::{CaptureError, GpuDevice, OutputInfo, Rect};
use rmstsc_platform::session::desktop::InputDesktop;
use tracing::{debug, info, warn};

use super::Streams;
use super::protocol::{self, Answer, InputEvent, LinkError, Message, Request};
use crate::h264::{self, EncodeError, EncoderPreference, ScreenEncoder};
use crate::input::InputSink;
use crate::refine::Quality;
use crate::screen::{MAX_RECTS, ScreenAccess, ScreenSource, SourceEvent, merge_rects};

/// The longest wait for a frame the agent accepts in one request.
const MAX_FRAME_WAIT: Duration = Duration::from_secs(10);
/// How often a capture that could not be opened after a desktop switch is tried again.
pub const REOPEN_INTERVAL: Duration = Duration::from_secs(1);

/// The desktops of the agent's session, as the agent follows the one that takes the input
/// (`rmstsc_platform::session::desktop` in the real agent; a fake in tests).
pub trait InputDesktops: Send + Sync + 'static {
    /// Attaches the calling thread to the desktop that takes the input now, and says which.
    fn attach(&self) -> io::Result<InputDesktop>;
}

/// The platform's input desktop: `rmstsc_platform::session::desktop::attach_to_input_desktop`.
pub struct PlatformDesktops;

impl InputDesktops for PlatformDesktops {
    fn attach(&self) -> io::Result<InputDesktop> {
        rmstsc_platform::session::desktop::attach_to_input_desktop()
    }
}

/// Opens the fallback capture of the secure desktop (on the calling thread's desktop).
pub type SecureFallback = Box<dyn Fn() -> Result<Box<dyn ScreenSource>, CaptureError> + Send>;

/// Opens an encoder: for a desktop of `width` x `height`, on the capture's GPU device if it has
/// one, as the service prefers. [`h264::open_encoder`] by default.
pub type EncoderFactory =
    Box<dyn Fn(u32, u32, Option<&GpuDevice>, EncoderPreference) -> Result<Box<dyn ScreenEncoder>, EncodeError> + Send>;

/// The agent's loop over one link.
pub struct AgentServer {
    screen: Arc<dyn ScreenAccess>,
    input: Option<Arc<Mutex<dyn InputSink>>>,
    encoders: EncoderFactory,
    version: u16,
    desktops: Option<Arc<dyn InputDesktops>>,
    fallback: Option<SecureFallback>,
}

impl AgentServer {
    /// Serves `screen`, with the encoder [`h264::open_encoder`] picks and no input.
    pub fn new(screen: Arc<dyn ScreenAccess>) -> Self {
        Self { screen, input: None, encoders: Box::new(h264::open_encoder), version: protocol::VERSION, desktops: None, fallback: None }
    }

    /// Follows the desktop that takes the input (see the module's documentation).
    pub fn following(mut self, desktops: Arc<dyn InputDesktops>) -> Self {
        self.desktops = Some(desktops);
        self
    }

    /// Captures the secure desktop with `fallback` where Desktop Duplication is refused there.
    /// Only used while following the input desktop.
    pub fn with_secure_fallback(mut self, fallback: SecureFallback) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// Puts the service's input into `sink`.
    pub fn with_input(mut self, sink: Arc<Mutex<dyn InputSink>>) -> Self {
        self.input = Some(sink);
        self
    }

    /// Opens encoders with `encoders` instead (tests).
    pub fn with_encoders(
        mut self,
        encoders: impl Fn(u32, u32, Option<&GpuDevice>, EncoderPreference) -> Result<Box<dyn ScreenEncoder>, EncodeError> + Send + 'static,
    ) -> Self {
        self.encoders = Box::new(encoders);
        self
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
        let Self { screen, input, encoders, version, desktops, fallback } = self;
        let Streams { mut reader, mut writer } = streams;
        protocol::write_message(&mut *writer, &Message::Hello { version })?;
        let mut follow = desktops.map(|desktops| Follow::new(desktops, fallback));
        // The serving thread starts on the desktop in front; the switch count it bumps tells the
        // reader when to follow.
        if let Some(follow) = follow.as_mut()
            && let Some(desktop) = follow.attach_at_start()
        {
            protocol::write_message(&mut *writer, &Message::Desktop(desktop))?;
        }
        let reader_follow = follow.as_ref().map(|f| (f.desktops.clone(), f.switches.clone()));
        let (requests, queue) = mpsc::channel::<(u32, Request)>();
        let (ended_tx, ended) = mpsc::channel();
        std::thread::Builder::new()
            .name("rmstsc-agent-reader".into())
            .spawn(move || {
                let mut injector = Injection { input: input.as_deref(), follow: reader_follow, seen: 0, refusing: false };
                let result = read_link(&mut *reader, version, &mut injector, requests);
                // The releases go to the desktop in front too.
                injector.follow_if_switched();
                if let Some(sink) = &input
                    && let Ok(mut sink) = sink.lock()
                    && let Err(error) = sink.release_all()
                {
                    warn!(%error, "letting go of the keys held when the link ended was refused");
                }
                let _ = ended_tx.send(result);
            })
            .map_err(LinkError::Io)?;
        let mut worker =
            Worker { screen, encoders, source: None, encoder: None, changed: Vec::new(), whole: true, holds: Vec::new(), follow, output: None };
        for (id, request) in queue {
            let kind = request.kind();
            let answer = worker.handle(request);
            debug!(request = kind, answer = answer.kind(), "served a request");
            for desktop in worker.follow.as_mut().map(|f| std::mem::take(&mut f.notices)).unwrap_or_default() {
                protocol::write_message(&mut *writer, &Message::Desktop(desktop))?;
            }
            protocol::write_message(&mut *writer, &Message::Answer { id, answer })?;
        }
        drop(worker);
        ended.recv().unwrap_or(Err(LinkError::Lost))
    }
}

/// Reads the link until it ends: requests to the serving thread, input into the sink.
fn read_link(
    reader: &mut dyn std::io::Read,
    version: u16,
    injector: &mut Injection<'_>,
    requests: mpsc::Sender<(u32, Request)>,
) -> Result<(), LinkError> {
    let result = (|| {
        match protocol::read_message(reader)? {
            Message::Hello { version: theirs } if theirs == version => {}
            Message::Hello { version: theirs } => return Err(LinkError::Version { ours: version, theirs }),
            other => return Err(LinkError::Unexpected { kind: other.kind() }),
        }
        loop {
            match protocol::read_message(reader)? {
                Message::Request { id, request } => {
                    if requests.send((id, request)).is_err() {
                        return Err(LinkError::Lost);
                    }
                }
                Message::Input(event) => injector.deliver(event),
                Message::Goodbye => return Ok(()),
                other => return Err(LinkError::Unexpected { kind: other.kind() }),
            }
        }
    })();
    match &result {
        Ok(()) => info!("the service ended the agent link"),
        Err(error) => warn!(%error, "the agent link ended"),
    }
    result
}

/// The reader thread's injection: the sink, and the desktop it follows.
struct Injection<'a> {
    input: Option<&'a Mutex<dyn InputSink>>,
    /// The desktops and the serving thread's count of switches, when following.
    follow: Option<(Arc<dyn InputDesktops>, Arc<AtomicU64>)>,
    /// The switch this thread last attached for (0: none yet).
    seen: u64,
    /// Whether the last injection was refused, so a refusal is logged once.
    refusing: bool,
}

impl Injection<'_> {
    /// Puts one input event into the sink, on the desktop that takes the input (attached first
    /// when the serving thread saw a switch since this thread last attached). A refusal is
    /// logged once until input is accepted again, and never says what was typed.
    fn deliver(&mut self, event: InputEvent) {
        let Some(sink) = self.input else { return };
        self.follow_if_switched();
        deliver(sink, event, &mut self.refusing);
    }

    /// Attaches this thread to the input desktop if the serving thread saw a switch since this
    /// thread last attached.
    fn follow_if_switched(&mut self) {
        if self.input.is_none() {
            return;
        }
        if let Some((desktops, switches)) = &self.follow {
            let now = switches.load(Ordering::SeqCst);
            if now != self.seen {
                self.seen = now;
                match desktops.attach() {
                    Ok(desktop) => debug!(?desktop, "the input thread follows the input desktop"),
                    Err(error) => warn!(%error, "the input thread could not attach to the input desktop"),
                }
            }
        }
    }
}

/// Puts one input event into the sink. A refusal is logged once until input is accepted again,
/// and never says what was typed.
fn deliver(sink: &Mutex<dyn InputSink>, event: InputEvent, refusing: &mut bool) {
    let Ok(mut sink) = sink.lock() else { return };
    let result = match event {
        InputEvent::Input(input) => sink.send(input),
        InputEvent::ReleaseAll => sink.release_all(),
        InputEvent::ScreenMap(map) => {
            sink.set_screen_map(map);
            Ok(())
        }
    };
    match result {
        Ok(()) if *refusing => {
            *refusing = false;
            info!("input is accepted again");
        }
        Ok(()) => {}
        Err(error) if !*refusing => {
            *refusing = true;
            warn!(%error, "the system refused injected input");
        }
        Err(_) => {}
    }
}

/// What the serving thread holds.
struct Worker {
    screen: Arc<dyn ScreenAccess>,
    encoders: EncoderFactory,
    source: Option<Box<dyn ScreenSource>>,
    encoder: Option<Box<dyn ScreenEncoder>>,
    /// What changed since the last encode, for an encoder that keeps its own picture.
    changed: Vec<Rect>,
    /// The encoder's picture must be refreshed whole (a new capture, a new encoder).
    whole: bool,
    /// Requests to keep the display on.
    holds: Vec<Box<dyn Any>>,
    /// Following the input desktop, when asked to.
    follow: Option<Follow>,
    /// The display as the last capture opened described it.
    output: Option<OutputInfo>,
}

/// What the serving thread keeps to follow the input desktop.
struct Follow {
    desktops: Arc<dyn InputDesktops>,
    fallback: Option<SecureFallback>,
    /// Counts the switches; the reader thread attaches again when it changes.
    switches: Arc<AtomicU64>,
    /// The desktop the serving thread is attached to; `None` before it attached.
    on: Option<InputDesktop>,
    /// Desktops to report to the service, in order.
    notices: Vec<InputDesktop>,
    /// After a switch whose capture could not be opened: when to try again.
    retry_at: Option<Instant>,
    /// Whether attaching failed last time, so it is logged once.
    attach_failing: bool,
}

/// Whether `error` says that a desktop other than the calling thread's takes the input.
fn another_desktop_in_front(error: &CaptureError) -> bool {
    matches!(error, CaptureError::Refused(refusal) if refusal.secure_desktop == Some(true))
}

impl Follow {
    fn new(desktops: Arc<dyn InputDesktops>, fallback: Option<SecureFallback>) -> Self {
        Self {
            desktops,
            fallback,
            switches: Arc::new(AtomicU64::new(0)),
            on: None,
            notices: Vec::new(),
            retry_at: None,
            attach_failing: false,
        }
    }

    /// Attaches the calling (serving) thread to the input desktop; `Some` when that is another
    /// desktop than the one it was on (a switch, counted for the reader thread).
    fn attach(&mut self) -> Option<InputDesktop> {
        match self.desktops.attach() {
            Ok(desktop) => {
                self.attach_failing = false;
                if self.on.as_ref() == Some(&desktop) {
                    return None;
                }
                self.on = Some(desktop.clone());
                self.switches.fetch_add(1, Ordering::SeqCst);
                Some(desktop)
            }
            Err(error) => {
                if !self.attach_failing {
                    self.attach_failing = true;
                    warn!(%error, "the agent could not attach to the desktop that takes the input");
                }
                None
            }
        }
    }

    fn attach_at_start(&mut self) -> Option<InputDesktop> {
        let desktop = self.attach()?;
        info!(?desktop, "the agent captures and injects on the desktop that takes the input");
        Some(desktop)
    }
}

fn io_failed(error: &std::io::Error) -> Answer {
    Answer::IoFailed { kind: error.kind(), message: error.to_string() }
}

impl Worker {
    fn close(&mut self) {
        // The encoder first: it may use the capture's device.
        self.encoder = None;
        self.source = None;
    }

    fn handle(&mut self, request: Request) -> Answer {
        match request {
            Request::PrimaryOutput => match self.screen.primary_output() {
                Ok(output) => Answer::Output(output),
                Err(error) => Answer::CaptureFailed(error),
            },
            Request::Open => {
                // A process may capture a display only once at a time.
                self.close();
                let opened = match self.screen.open() {
                    // Another desktop takes the input: follow it, and open there instead.
                    Err(error) if another_desktop_in_front(&error) && self.follow.is_some() => self.follow_desktop(error),
                    opened => opened,
                };
                match opened {
                    Ok(source) => {
                        let output = source.output();
                        self.output = Some(output.clone());
                        self.source = Some(source);
                        self.whole = true;
                        if let Some(follow) = self.follow.as_mut() {
                            follow.retry_at = None;
                        }
                        Answer::Output(output)
                    }
                    Err(error) => Answer::CaptureFailed(error),
                }
            }
            Request::NextEvent { timeout } => {
                let timeout = timeout.min(MAX_FRAME_WAIT);
                if self.source.is_none()
                    && let Some(retry_at) = self.follow.as_ref().and_then(|f| f.retry_at)
                {
                    return self.retry_after_switch(retry_at, timeout);
                }
                let Some(source) = self.source.as_mut() else { return Answer::CaptureFailed(rmstsc_platform::capture::CaptureError::Lost) };
                match source.next_event(timeout) {
                    Ok(SourceEvent::Unavailable(error)) if another_desktop_in_front(&error) && self.follow.is_some() => {
                        self.switch_desktop(error)
                    }
                    Ok(event) => {
                        match &event {
                            SourceEvent::Frame(info) => {
                                self.changed.extend(info.moves.iter().map(|m| m.destination));
                                self.changed.extend(info.dirty.iter().copied());
                            }
                            SourceEvent::Restarted { output, .. } => {
                                self.whole = true;
                                self.output = Some(output.clone());
                            }
                            SourceEvent::NoChange | SourceEvent::Unavailable(_) => {}
                        }
                        Answer::Event { has_image: source.has_image(), event }
                    }
                    Err(error) => {
                        self.close();
                        Answer::CaptureFailed(error)
                    }
                }
            }
            Request::OpenEncoder { width, height, preference } => {
                self.encoder = None;
                let device = self.source.as_ref().and_then(|s| s.gpu_device());
                match (self.encoders)(width, height, device.as_ref(), preference) {
                    Ok(encoder) => {
                        let description = encoder.describe();
                        let step_change_needs_key_frame = encoder.step_change_needs_key_frame();
                        info!(encoder = %description.name, "the agent's H.264 encoder");
                        self.encoder = Some(encoder);
                        self.whole = true;
                        Answer::EncoderOpened { description, step_change_needs_key_frame }
                    }
                    Err(error) => Answer::EncodeFailed(error.0),
                }
            }
            Request::Encode { quality, timestamp } => self.encode(quality, timestamp),
            Request::KeyFrame => {
                if let Some(encoder) = self.encoder.as_mut() {
                    encoder.request_key_frame();
                }
                Answer::Done
            }
            Request::MotionOffset(offset) => {
                if let Some(encoder) = self.encoder.as_mut() {
                    encoder.set_motion_offset(offset);
                }
                Answer::Done
            }
            Request::CopyToMemory(rects) => match self.source.as_mut() {
                Some(source) => match source.copy_to_memory(&rects) {
                    Ok(buffers) => Answer::Copied(buffers),
                    Err(error) => Answer::CaptureFailed(error),
                },
                None => Answer::CaptureFailed(rmstsc_platform::capture::CaptureError::Lost),
            },
            Request::CursorState => Answer::Cursor(self.source.as_ref().and_then(|s| s.cursor_state())),
            Request::DisplayState => Answer::Display(self.screen.display_state()),
            Request::WakeDisplay => match self.screen.wake_display() {
                Ok(()) => Answer::Done,
                Err(error) => io_failed(&error),
            },
            Request::KeepDisplayOn => match self.screen.keep_display_on() {
                Ok(hold) => {
                    self.holds.push(hold);
                    Answer::Done
                }
                Err(error) => io_failed(&error),
            },
            Request::LetDisplaySleep => {
                self.holds.pop();
                Answer::Done
            }
            Request::Close => {
                self.close();
                Answer::Done
            }
            // The user agent's; a screen agent has no sound.
            Request::SoundOpen { .. } | Request::SoundClose { .. } => Answer::SoundFailed(rmstsc_platform::sound::SoundError::Unsupported),
        }
    }

    /// After a capture or open refused because another desktop takes the input: attaches to the
    /// input desktop and, if that is a switch, opens the capture there (Desktop Duplication, or
    /// on the secure desktop the fallback if duplication is refused). Without a switch, `error`
    /// stands.
    fn follow_desktop(&mut self, error: CaptureError) -> Result<Box<dyn ScreenSource>, CaptureError> {
        let Some(follow) = self.follow.as_mut() else { return Err(error) };
        let Some(desktop) = follow.attach() else { return Err(error) };
        info!(?desktop, "another desktop takes the input: the agent follows it and opens the capture there");
        follow.notices.push(desktop);
        self.open_on_desktop()
    }

    /// Opens the capture on the desktop the serving thread is on now.
    fn open_on_desktop(&mut self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        let error = match self.screen.open() {
            Ok(source) => {
                info!("capturing with Desktop Duplication");
                return Ok(source);
            }
            Err(error) => error,
        };
        let Some(follow) = self.follow.as_ref() else { return Err(error) };
        let display_asleep = matches!(&error, CaptureError::Refused(refusal) if refusal.display_off == Some(true));
        let secure = follow.on == Some(InputDesktop::Secure);
        match (&follow.fallback, &error) {
            (Some(fallback), CaptureError::Refused(_)) if secure && !display_asleep && !another_desktop_in_front(&error) => match fallback() {
                Ok(source) => {
                    warn!(%error, "Desktop Duplication is refused on the secure desktop; capturing it with GDI copies instead (slower)");
                    Ok(source)
                }
                Err(fallback_error) => {
                    warn!(%error, %fallback_error, "neither Desktop Duplication nor GDI copies work on the secure desktop");
                    Err(error)
                }
            },
            _ => Err(error),
        }
    }

    /// The serving thread's capture said another desktop takes the input.
    fn switch_desktop(&mut self, error: CaptureError) -> Answer {
        let switched = self.follow.as_mut().and_then(Follow::attach);
        let Some(desktop) = switched else {
            // The same desktop: the refusal has another cause; the source keeps retrying.
            let has_image = self.source.as_ref().is_some_and(|s| s.has_image());
            return Answer::Event { has_image, event: SourceEvent::Unavailable(error) };
        };
        info!(?desktop, "another desktop takes the input: the agent follows it and opens the capture again");
        if let Some(follow) = self.follow.as_mut() {
            follow.notices.push(desktop);
        }
        self.close();
        self.reopen()
    }

    /// Opens the capture again after a switch: [`SourceEvent::Restarted`] when it opens, else
    /// unavailable (tried again after [`REOPEN_INTERVAL`]).
    fn reopen(&mut self) -> Answer {
        let previous = self.output.clone();
        // The desktop may have moved again meanwhile: followed once more, only if it did.
        let opened = match self.open_on_desktop() {
            Err(error) if another_desktop_in_front(&error) => self.follow_desktop(error),
            opened => opened,
        };
        match opened {
            Ok(source) => {
                let output = source.output();
                let size_changed = previous.is_none_or(|p| (p.width, p.height) != (output.width, output.height));
                self.output = Some(output.clone());
                self.source = Some(source);
                self.whole = true;
                if let Some(follow) = self.follow.as_mut() {
                    follow.retry_at = None;
                }
                Answer::Event { has_image: false, event: SourceEvent::Restarted { output, size_changed } }
            }
            Err(error) => {
                if let Some(follow) = self.follow.as_mut() {
                    follow.retry_at = Some(Instant::now() + REOPEN_INTERVAL);
                }
                Answer::Event { has_image: false, event: SourceEvent::Unavailable(error) }
            }
        }
    }

    /// No capture since a switch: waits (at most `timeout`) until `retry_at`, then opens again.
    fn retry_after_switch(&mut self, retry_at: Instant, timeout: Duration) -> Answer {
        let now = Instant::now();
        if now < retry_at {
            std::thread::sleep(timeout.min(retry_at - now));
            return Answer::Event { has_image: false, event: SourceEvent::NoChange };
        }
        self.reopen()
    }

    fn encode(&mut self, quality: Quality, timestamp: Duration) -> Answer {
        let (Some(source), Some(encoder)) = (self.source.as_mut(), self.encoder.as_mut()) else {
            return Answer::EncodeFailed("the agent has no capture or no encoder open".into());
        };
        let frame = if encoder.wants_gpu_picture() {
            self.changed.clear();
            self.whole = false;
            match source.gpu_picture() {
                Some(picture) => encoder.encode_gpu(quality, timestamp, picture),
                None => Err(EncodeError("no picture on the GPU to encode".into())),
            }
        } else {
            let (width, height) = encoder.size();
            let rects = if self.whole { vec![Rect::new(0, 0, width, height)] } else { merge_rects(self.changed.drain(..), width, height, MAX_RECTS) };
            let rects: Vec<Rect> = rects.into_iter().map(|r| h264::even(r, width, height)).filter(|r| !r.is_empty()).collect();
            if !rects.is_empty() {
                match source.copy_to_memory(&rects) {
                    Ok(data) => {
                        for (rect, data) in rects.iter().zip(data) {
                            if !encoder.update(*rect, &data) {
                                debug!(?rect, len = data.len(), "a changed area did not fit the picture");
                            }
                        }
                    }
                    Err(error) => {
                        self.whole = true;
                        return Answer::EncodeFailed(format!("copying the picture failed: {error}"));
                    }
                }
            }
            self.whole = false;
            self.changed.clear();
            encoder.encode(quality, timestamp)
        };
        match frame {
            Ok(frame) => Answer::Frame(frame),
            Err(error) => Answer::EncodeFailed(error.0),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.close();
        self.holds.clear();
    }
}
