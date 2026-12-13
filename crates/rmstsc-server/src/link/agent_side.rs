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

use std::any::Any;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmstsc_platform::capture::{GpuDevice, Rect};
use tracing::{debug, info, warn};

use super::Streams;
use super::protocol::{self, Answer, InputEvent, LinkError, Message, Request};
use crate::h264::{self, EncodeError, EncoderPreference, ScreenEncoder};
use crate::input::InputSink;
use crate::refine::Quality;
use crate::screen::{MAX_RECTS, ScreenAccess, ScreenSource, SourceEvent, merge_rects};

/// The longest wait for a frame the agent accepts in one request.
const MAX_FRAME_WAIT: Duration = Duration::from_secs(10);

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
}

impl AgentServer {
    /// Serves `screen`, with the encoder [`h264::open_encoder`] picks and no input.
    pub fn new(screen: Arc<dyn ScreenAccess>) -> Self {
        Self { screen, input: None, encoders: Box::new(h264::open_encoder), version: protocol::VERSION }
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
        let Self { screen, input, encoders, version } = self;
        let Streams { mut reader, mut writer } = streams;
        protocol::write_message(&mut *writer, &Message::Hello { version })?;
        let (requests, queue) = mpsc::channel::<(u32, Request)>();
        let (ended_tx, ended) = mpsc::channel();
        std::thread::Builder::new()
            .name("rmstsc-agent-reader".into())
            .spawn(move || {
                let result = read_link(&mut *reader, version, input.as_deref(), requests);
                if let Some(sink) = &input
                    && let Ok(mut sink) = sink.lock()
                    && let Err(error) = sink.release_all()
                {
                    warn!(%error, "letting go of the keys held when the link ended was refused");
                }
                let _ = ended_tx.send(result);
            })
            .map_err(LinkError::Io)?;
        let mut worker = Worker { screen, encoders, source: None, encoder: None, changed: Vec::new(), whole: true, holds: Vec::new() };
        for (id, request) in queue {
            let kind = request.kind();
            let answer = worker.handle(request);
            debug!(request = kind, answer = answer.kind(), "served a request");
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
    input: Option<&Mutex<dyn InputSink>>,
    requests: mpsc::Sender<(u32, Request)>,
) -> Result<(), LinkError> {
    let result = (|| {
        match protocol::read_message(reader)? {
            Message::Hello { version: theirs } if theirs == version => {}
            Message::Hello { version: theirs } => return Err(LinkError::Version { ours: version, theirs }),
            other => return Err(LinkError::Unexpected { kind: other.kind() }),
        }
        let mut refusing = false;
        loop {
            match protocol::read_message(reader)? {
                Message::Request { id, request } => {
                    if requests.send((id, request)).is_err() {
                        return Err(LinkError::Lost);
                    }
                }
                Message::Input(event) => deliver(input, event, &mut refusing),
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

/// Puts one input event into the sink. A refusal is logged once until input is accepted again,
/// and never says what was typed.
fn deliver(input: Option<&Mutex<dyn InputSink>>, event: InputEvent, refusing: &mut bool) {
    let Some(sink) = input else { return };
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
                match self.screen.open() {
                    Ok(source) => {
                        let output = source.output();
                        self.source = Some(source);
                        self.whole = true;
                        Answer::Output(output)
                    }
                    Err(error) => Answer::CaptureFailed(error),
                }
            }
            Request::NextEvent { timeout } => {
                let Some(source) = self.source.as_mut() else { return Answer::CaptureFailed(rmstsc_platform::capture::CaptureError::Lost) };
                match source.next_event(timeout.min(MAX_FRAME_WAIT)) {
                    Ok(event) => {
                        match &event {
                            SourceEvent::Frame(info) => {
                                self.changed.extend(info.moves.iter().map(|m| m.destination));
                                self.changed.extend(info.dirty.iter().copied());
                            }
                            SourceEvent::Restarted { .. } => self.whole = true,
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
        }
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
