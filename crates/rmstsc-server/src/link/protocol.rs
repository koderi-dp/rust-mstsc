//! The agent link's messages and their encoding (plan 6 task 4).
//!
//! Every message is a header of five bytes, the length of its body (`u32`, little-endian) and its
//! kind (`u8`), followed by the body. Each kind has a size limit ([`limit`]); the length is checked
//! against it before anything is allocated, and a message of an unknown kind, longer than its
//! kind's limit, or whose body does not decode to exactly its length ends the link with an error.
//! Numbers are little-endian; a byte string or text is its length (`u32`) and its bytes; a list is
//! its count (`u32`) and its items, the count checked against the bytes left before anything is
//! allocated; an optional value is a byte (0 none, 1 some) and the value.
//!
//! Both ends start with [`Message::Hello`], which carries [`MAGIC`] and the protocol's version;
//! versions that differ are refused by both ends. Then:
//!
//! - **Requests** (service to agent) and **answers** (agent to service) carry a number chosen by
//!   the service; an answer carries its request's number, so several requests can be outstanding
//!   and an answer that comes late is recognised.
//! - **Input** (service to agent) is one way and never answered.
//! - [`Message::Goodbye`] (service to agent) ends the link in order.
//! - [`Message::Desktop`] (agent to service, never answered) says which desktop takes the input
//!   whenever the agent's threads follow it there (plan 6 task 7): the user's, the secure one, or
//!   another. Only an agent that follows the input desktop sends it.
//!
//! Kinds 60 to 79 are kept for the clipboard and the sound (plan 6 task 8).
//!
//! Nothing here is logged beyond kinds and sizes: input carries key strokes. [`Message`]'s debug
//! form says only its kind and number.

use std::fmt;
use std::io::{self, Read, Write};
use std::time::Duration;

use rmstsc_platform::LockKeyState;
use rmstsc_platform::capture::{
    CaptureError, CursorState, CursorVisibility, FrameInfo, MoveRect, OutputInfo, PointerPosition, PointerShape, PointerShapeKind, Rect,
    Refusal,
};
use rmstsc_platform::inject::{Button, Input, LockKey, ScreenMap};
use rmstsc_platform::power::DisplayState;
use rmstsc_platform::session::desktop::InputDesktop;

use crate::h264::{EncoderDescription, EncoderPreference, Encoded};
use crate::refine::Quality;
use crate::screen::SourceEvent;

/// The first bytes of every hello: this is the agent link, not some other protocol on the pipe.
pub const MAGIC: [u8; 4] = *b"RMSL";
/// The protocol's version. Both ends must speak the same.
pub const VERSION: u16 = 2;

/// The header: the body's length (`u32`) and the kind (`u8`).
pub const HEADER: usize = 5;

/// The longest text in a message (a display's name, an error's message).
pub const MAX_TEXT: usize = 16 * 1024;
/// The most rectangles in one copy request.
pub const MAX_COPY_RECTS: usize = 1024;
/// The largest copy answer: an 8K desktop in BGRA, with room for the framing.
pub const MAX_COPY_BYTES: usize = 7680 * 4320 * 4 + 64 * 1024;
/// The largest encoded frame.
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// The largest frame description (rectangles and a pointer shape).
pub const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

/// The kinds of message, by number.
pub mod kind {
    pub const HELLO: u8 = 1;
    pub const GOODBYE: u8 = 2;

    // Requests, service to agent.
    pub const PRIMARY_OUTPUT: u8 = 10;
    pub const OPEN: u8 = 11;
    pub const NEXT_EVENT: u8 = 12;
    pub const OPEN_ENCODER: u8 = 13;
    pub const ENCODE: u8 = 14;
    pub const KEY_FRAME: u8 = 15;
    pub const MOTION_OFFSET: u8 = 16;
    pub const COPY: u8 = 17;
    pub const CURSOR: u8 = 18;
    pub const DISPLAY_STATE: u8 = 19;
    pub const WAKE_DISPLAY: u8 = 20;
    pub const KEEP_DISPLAY_ON: u8 = 21;
    pub const LET_DISPLAY_SLEEP: u8 = 22;
    pub const CLOSE: u8 = 23;

    // Answers, agent to service.
    pub const OUTPUT: u8 = 30;
    pub const EVENT: u8 = 31;
    pub const ENCODER_OPENED: u8 = 32;
    pub const FRAME: u8 = 33;
    pub const COPIED: u8 = 34;
    pub const CURSOR_STATE: u8 = 35;
    pub const DISPLAY: u8 = 36;
    pub const DONE: u8 = 37;
    pub const CAPTURE_FAILED: u8 = 38;
    pub const ENCODE_FAILED: u8 = 39;
    pub const IO_FAILED: u8 = 40;

    // Input, service to agent, never answered.
    pub const INPUT: u8 = 50;
    pub const RELEASE_ALL: u8 = 51;
    pub const SCREEN_MAP: u8 = 52;

    // Events, agent to service, never answered.
    pub const DESKTOP: u8 = 45;

    // 60..=79: kept for the clipboard and the sound (plan 6 task 8).
}

/// The longest body a message of `kind` may have; `None` for a kind that does not exist.
pub fn limit(kind: u8) -> Option<usize> {
    use kind::*;
    const ID: usize = 4;
    Some(match kind {
        HELLO => 6,
        GOODBYE | RELEASE_ALL => 0,
        PRIMARY_OUTPUT | OPEN | KEY_FRAME | CURSOR | DISPLAY_STATE | WAKE_DISPLAY | KEEP_DISPLAY_ON | LET_DISPLAY_SLEEP | CLOSE | DONE => ID,
        NEXT_EVENT => ID + 4,
        OPEN_ENCODER => ID + 9,
        ENCODE => ID + 9,
        MOTION_OFFSET => ID + 1,
        COPY => ID + 4 + 16 * MAX_COPY_RECTS,
        OUTPUT => ID + 4 + MAX_TEXT + 32,
        EVENT => MAX_EVENT_BYTES,
        ENCODER_OPENED => ID + 4 + MAX_TEXT + 3,
        FRAME => MAX_FRAME_BYTES,
        COPIED => MAX_COPY_BYTES,
        CURSOR_STATE => ID + 4,
        DISPLAY => ID + 2,
        CAPTURE_FAILED | ENCODE_FAILED | IO_FAILED => ID + 16 + 2 * MAX_TEXT,
        INPUT => 16,
        SCREEN_MAP => 32,
        DESKTOP => 1 + 4 + MAX_TEXT,
        _ => return None,
    })
}

/// A request from the service to the agent.
pub enum Request {
    /// The display, without capturing it.
    PrimaryOutput,
    /// Start capturing (a capture already open is closed first).
    Open,
    /// Wait up to the time given for the next frame.
    NextEvent { timeout: Duration },
    /// Open the encoder the agent picks for the capture (an encoder already open is closed first).
    OpenEncoder { width: u32, height: u32, preference: EncoderPreference },
    /// Encode the latest picture at a quality step. `timestamp` is the time since the stream began.
    Encode { quality: Quality, timestamp: Duration },
    /// The next frame is a key frame.
    KeyFrame,
    /// How much coarser than its step's quantiser motion frames are to be.
    MotionOffset(u8),
    /// Copy rectangles of the latest picture to memory (the bitmap path).
    CopyToMemory(Vec<Rect>),
    /// What the system says about its pointer.
    CursorState,
    /// Whether the display is on.
    DisplayState,
    /// Wake the display.
    WakeDisplay,
    /// Keep the display on until a matching [`Request::LetDisplaySleep`].
    KeepDisplayOn,
    LetDisplaySleep,
    /// Close the capture and the encoder (the session ended).
    Close,
}

/// An answer from the agent to one request.
pub enum Answer {
    Output(OutputInfo),
    /// What waiting for the next frame gave, and whether the capture has a picture now.
    Event { has_image: bool, event: SourceEvent },
    /// The encoder is open: what it is, and whether a change of quality step costs it a key frame.
    EncoderOpened { description: EncoderDescription, step_change_needs_key_frame: bool },
    Frame(Encoded),
    /// One tight BGRA buffer per rectangle asked for.
    Copied(Vec<Vec<u8>>),
    Cursor(Option<CursorState>),
    Display(Option<DisplayState>),
    Done,
    CaptureFailed(CaptureError),
    EncodeFailed(String),
    IoFailed { kind: io::ErrorKind, message: String },
}

/// One-way input from the service to the agent.
pub enum InputEvent {
    Input(Input),
    /// Let go of every key and button held.
    ReleaseAll,
    /// The display moved or changed size.
    ScreenMap(ScreenMap),
}

/// A message on the link.
pub enum Message {
    Hello { version: u16 },
    Goodbye,
    Request { id: u32, request: Request },
    Answer { id: u32, answer: Answer },
    Input(InputEvent),
    /// The desktop that takes the input, after the agent's threads followed it there.
    Desktop(InputDesktop),
}

impl Request {
    /// The request's kind number.
    pub fn kind(&self) -> u8 {
        match self {
            Self::PrimaryOutput => kind::PRIMARY_OUTPUT,
            Self::Open => kind::OPEN,
            Self::NextEvent { .. } => kind::NEXT_EVENT,
            Self::OpenEncoder { .. } => kind::OPEN_ENCODER,
            Self::Encode { .. } => kind::ENCODE,
            Self::KeyFrame => kind::KEY_FRAME,
            Self::MotionOffset(_) => kind::MOTION_OFFSET,
            Self::CopyToMemory(_) => kind::COPY,
            Self::CursorState => kind::CURSOR,
            Self::DisplayState => kind::DISPLAY_STATE,
            Self::WakeDisplay => kind::WAKE_DISPLAY,
            Self::KeepDisplayOn => kind::KEEP_DISPLAY_ON,
            Self::LetDisplaySleep => kind::LET_DISPLAY_SLEEP,
            Self::Close => kind::CLOSE,
        }
    }
}

impl Answer {
    /// The answer's kind number.
    pub fn kind(&self) -> u8 {
        match self {
            Self::Output(_) => kind::OUTPUT,
            Self::Event { .. } => kind::EVENT,
            Self::EncoderOpened { .. } => kind::ENCODER_OPENED,
            Self::Frame(_) => kind::FRAME,
            Self::Copied(_) => kind::COPIED,
            Self::Cursor(_) => kind::CURSOR_STATE,
            Self::Display(_) => kind::DISPLAY,
            Self::Done => kind::DONE,
            Self::CaptureFailed(_) => kind::CAPTURE_FAILED,
            Self::EncodeFailed(_) => kind::ENCODE_FAILED,
            Self::IoFailed { .. } => kind::IO_FAILED,
        }
    }
}

impl Message {
    /// The message's kind number.
    pub fn kind(&self) -> u8 {
        match self {
            Self::Hello { .. } => kind::HELLO,
            Self::Goodbye => kind::GOODBYE,
            Self::Request { request, .. } => request.kind(),
            Self::Answer { answer, .. } => answer.kind(),
            Self::Input(InputEvent::Input(_)) => kind::INPUT,
            Self::Input(InputEvent::ReleaseAll) => kind::RELEASE_ALL,
            Self::Input(InputEvent::ScreenMap(_)) => kind::SCREEN_MAP,
            Self::Desktop(_) => kind::DESKTOP,
        }
    }
}

/// Only the kind and the number: a message may carry key strokes or pixels.
impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request { id, .. } | Self::Answer { id, .. } => write!(f, "Message(kind {}, number {id})", self.kind()),
            _ => write!(f, "Message(kind {})", self.kind()),
        }
    }
}

/// Why the link ended or a request failed. Says kinds and sizes, never content.
#[derive(Debug)]
pub enum LinkError {
    /// The other end closed the link.
    Closed,
    /// Reading or writing the link failed.
    Io(io::Error),
    /// A message longer than its kind allows.
    Oversized { kind: u8, len: usize, limit: usize },
    /// A kind of message that does not exist.
    UnknownKind(u8),
    /// A message whose body does not decode.
    Malformed { kind: u8, why: &'static str },
    /// A message that does not belong at this end or at this point (a request sent to the
    /// service, a second hello).
    Unexpected { kind: u8 },
    /// The other end's first message is not this protocol's hello.
    NotALink,
    /// The ends speak different versions.
    Version { ours: u16, theirs: u16 },
    /// No answer within the request's time limit.
    TimedOut,
    /// The link broke earlier.
    Lost,
    /// The answer is not one this request can have.
    WrongAnswer { kind: u8 },
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(f, "the other end closed the agent link"),
            Self::Io(error) => write!(f, "the agent link failed: {error}"),
            Self::Oversized { kind, len, limit } => {
                write!(f, "a message of kind {kind} has {len} bytes, more than the {limit} its kind allows")
            }
            Self::UnknownKind(kind) => write!(f, "a message of unknown kind {kind}"),
            Self::Malformed { kind, why } => write!(f, "a malformed message of kind {kind}: {why}"),
            Self::Unexpected { kind } => write!(f, "a message of kind {kind} that does not belong here"),
            Self::NotALink => write!(f, "the other end does not speak the agent link's protocol"),
            Self::Version { ours, theirs } => write!(f, "the agent link's versions differ: ours is {ours}, the other end's {theirs}"),
            Self::TimedOut => write!(f, "the agent did not answer in time"),
            Self::Lost => write!(f, "the agent link is lost"),
            Self::WrongAnswer { kind } => write!(f, "an answer of kind {kind} does not fit the request"),
        }
    }
}

impl std::error::Error for LinkError {}

impl From<io::Error> for LinkError {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::UnexpectedEof { Self::Closed } else { Self::Io(error) }
    }
}

// ---- Writing --------------------------------------------------------------------------------------

/// A body being written.
struct Out(Vec<u8>);

impl Out {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn bool(&mut self, v: bool) {
        self.0.push(u8::from(v));
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn len(&mut self, len: usize) {
        self.u32(u32::try_from(len).unwrap_or(u32::MAX));
    }
    fn bytes(&mut self, v: &[u8]) {
        self.len(v.len());
        self.0.extend_from_slice(v);
    }
    /// Text, cut to [`MAX_TEXT`] bytes at a character boundary.
    fn text(&mut self, v: &str) {
        let mut end = v.len().min(MAX_TEXT);
        while !v.is_char_boundary(end) {
            end -= 1;
        }
        self.bytes(&v.as_bytes()[..end]);
    }
    fn rect(&mut self, r: &Rect) {
        for v in [r.x, r.y, r.width, r.height] {
            self.u32(v);
        }
    }
    fn output(&mut self, o: &OutputInfo) {
        self.text(&o.name);
        self.u32(o.width);
        self.u32(o.height);
        self.i32(o.left);
        self.i32(o.top);
        self.i32(o.desktop.0);
        self.i32(o.desktop.1);
        self.u32(o.desktop.2);
        self.u32(o.desktop.3);
    }
    fn opt_bool(&mut self, v: Option<bool>) {
        self.u8(match v {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        });
    }
    fn capture_error(&mut self, e: &CaptureError) {
        match e {
            CaptureError::NotSupported => self.u8(0),
            CaptureError::NoDisplay => self.u8(1),
            CaptureError::NotInteractive => self.u8(2),
            CaptureError::SessionInactive => self.u8(3),
            CaptureError::Refused(r) => {
                self.u8(4);
                self.opt_bool(r.display_off);
                self.opt_bool(r.secure_desktop);
            }
            CaptureError::ModeNotCapturable => self.u8(5),
            CaptureError::Busy => self.u8(6),
            CaptureError::Rotated => self.u8(7),
            CaptureError::Lost => self.u8(8),
            CaptureError::Os { what, code, message } => {
                self.u8(9);
                self.text(what);
                self.i32(*code);
                self.text(message);
            }
        }
    }
    fn frame_info(&mut self, info: &FrameInfo) {
        self.bool(info.desktop_updated);
        self.len(info.dirty.len());
        for r in &info.dirty {
            self.rect(r);
        }
        self.len(info.moves.len());
        for m in &info.moves {
            self.u32(m.source_x);
            self.u32(m.source_y);
            self.rect(&m.destination);
        }
        match &info.pointer_position {
            None => self.u8(0),
            Some(p) => {
                self.u8(1);
                self.i32(p.x);
                self.i32(p.y);
                self.bool(p.visible);
            }
        }
        match &info.pointer_shape {
            None => self.u8(0),
            Some(s) => {
                self.u8(1);
                self.u8(match s.kind {
                    PointerShapeKind::Monochrome => 0,
                    PointerShapeKind::Color => 1,
                    PointerShapeKind::MaskedColor => 2,
                });
                for v in [s.width, s.height, s.pitch, s.hot_x, s.hot_y] {
                    self.u32(v);
                }
                self.bytes(&s.data);
            }
        }
    }
    fn event(&mut self, event: &SourceEvent) {
        match event {
            SourceEvent::NoChange => self.u8(0),
            SourceEvent::Frame(info) => {
                self.u8(1);
                self.frame_info(info);
            }
            SourceEvent::Unavailable(e) => {
                self.u8(2);
                self.capture_error(e);
            }
            SourceEvent::Restarted { output, size_changed } => {
                self.u8(3);
                self.output(output);
                self.bool(*size_changed);
            }
        }
    }
    fn input(&mut self, input: &Input) {
        match *input {
            Input::Key { scancode, extended, down } => {
                self.u8(0);
                self.u8(scancode);
                self.bool(extended);
                self.bool(down);
            }
            Input::Unicode { unit, down } => {
                self.u8(1);
                self.u16(unit);
                self.bool(down);
            }
            Input::MoveTo { x, y } => {
                self.u8(2);
                self.u32(x);
                self.u32(y);
            }
            Input::MoveBy { dx, dy } => {
                self.u8(3);
                self.i32(dx);
                self.i32(dy);
            }
            Input::Button { button, down, at } => {
                self.u8(4);
                self.u8(match button {
                    Button::Left => 0,
                    Button::Right => 1,
                    Button::Middle => 2,
                    Button::X1 => 3,
                    Button::X2 => 4,
                });
                self.bool(down);
                match at {
                    None => self.u8(0),
                    Some((x, y)) => {
                        self.u8(1);
                        self.u32(x);
                        self.u32(y);
                    }
                }
            }
            Input::Wheel { delta, horizontal } => {
                self.u8(5);
                self.0.extend_from_slice(&delta.to_le_bytes());
                self.bool(horizontal);
            }
            Input::SyncLocks(state) => {
                self.u8(6);
                self.bool(state.caps);
                self.bool(state.num);
                self.bool(state.scroll);
            }
            Input::ToggleLock(key) => {
                self.u8(7);
                self.u8(match key {
                    LockKey::Caps => 0,
                    LockKey::Num => 1,
                    LockKey::Scroll => 2,
                });
            }
        }
    }
}

fn duration_micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

fn quality_code(q: Quality) -> u8 {
    match q {
        Quality::Motion => 0,
        Quality::Sharp => 1,
    }
}

fn preference_code(p: EncoderPreference) -> u8 {
    match p {
        EncoderPreference::Auto => 0,
        EncoderPreference::HardwareOnly => 1,
        EncoderPreference::Cpu => 2,
    }
}

fn io_kind_code(kind: io::ErrorKind) -> u8 {
    match kind {
        io::ErrorKind::NotFound => 1,
        io::ErrorKind::PermissionDenied => 2,
        io::ErrorKind::TimedOut => 3,
        io::ErrorKind::Unsupported => 4,
        io::ErrorKind::BrokenPipe => 5,
        _ => 0,
    }
}

/// The message as it goes on the link, header included.
pub fn encode(message: &Message) -> Vec<u8> {
    let mut out = Out(vec![0; HEADER]);
    match message {
        Message::Hello { version } => {
            out.0.extend_from_slice(&MAGIC);
            out.u16(*version);
        }
        Message::Goodbye | Message::Input(InputEvent::ReleaseAll) => {}
        Message::Request { id, request } => {
            out.u32(*id);
            match request {
                Request::NextEvent { timeout } => out.u32(u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX)),
                Request::OpenEncoder { width, height, preference } => {
                    out.u32(*width);
                    out.u32(*height);
                    out.u8(preference_code(*preference));
                }
                Request::Encode { quality, timestamp } => {
                    out.u8(quality_code(*quality));
                    out.u64(duration_micros(*timestamp));
                }
                Request::MotionOffset(offset) => out.u8(*offset),
                Request::CopyToMemory(rects) => {
                    out.len(rects.len());
                    for r in rects {
                        out.rect(r);
                    }
                }
                Request::PrimaryOutput
                | Request::Open
                | Request::KeyFrame
                | Request::CursorState
                | Request::DisplayState
                | Request::WakeDisplay
                | Request::KeepDisplayOn
                | Request::LetDisplaySleep
                | Request::Close => {}
            }
        }
        Message::Answer { id, answer } => {
            out.u32(*id);
            match answer {
                Answer::Output(o) => out.output(o),
                Answer::Event { has_image, event } => {
                    out.bool(*has_image);
                    out.event(event);
                }
                Answer::EncoderOpened { description, step_change_needs_key_frame } => {
                    out.text(&description.name);
                    out.bool(description.hardware);
                    out.bool(description.gpu_input);
                    out.bool(*step_change_needs_key_frame);
                }
                Answer::Frame(frame) => {
                    out.bool(frame.key);
                    out.u64(duration_micros(frame.took));
                    out.bytes(&frame.data);
                }
                Answer::Copied(buffers) => {
                    out.len(buffers.len());
                    for b in buffers {
                        out.bytes(b);
                    }
                }
                Answer::Cursor(state) => match state {
                    None => out.u8(0),
                    Some(s) => {
                        out.u8(1);
                        out.u8(match s.visibility {
                            CursorVisibility::Showing => 0,
                            CursorVisibility::Suppressed => 1,
                            CursorVisibility::Hidden => 2,
                        });
                        out.bool(s.has_shape);
                        out.bool(s.mouse_present);
                    }
                },
                Answer::Display(state) => match state {
                    None => out.u8(0),
                    Some(s) => {
                        out.u8(1);
                        out.u8(match s {
                            DisplayState::Off => 0,
                            DisplayState::On => 1,
                            DisplayState::Dimmed => 2,
                        });
                    }
                },
                Answer::Done => {}
                Answer::CaptureFailed(e) => out.capture_error(e),
                Answer::EncodeFailed(why) => out.text(why),
                Answer::IoFailed { kind, message } => {
                    out.u8(io_kind_code(*kind));
                    out.text(message);
                }
            }
        }
        Message::Input(InputEvent::Input(input)) => out.input(input),
        Message::Desktop(desktop) => match desktop {
            InputDesktop::User => out.u8(0),
            InputDesktop::Secure => out.u8(1),
            InputDesktop::Other(name) => {
                out.u8(2);
                out.text(name);
            }
        },
        Message::Input(InputEvent::ScreenMap(map)) => {
            out.i32(map.output.0);
            out.i32(map.output.1);
            out.u32(map.output.2);
            out.u32(map.output.3);
            out.i32(map.desktop.0);
            out.i32(map.desktop.1);
            out.u32(map.desktop.2);
            out.u32(map.desktop.3);
        }
    }
    let len = u32::try_from(out.0.len() - HEADER).unwrap_or(u32::MAX);
    out.0[..4].copy_from_slice(&len.to_le_bytes());
    out.0[4] = message.kind();
    out.0
}

/// Writes one message.
pub fn write_message(writer: &mut dyn Write, message: &Message) -> io::Result<()> {
    writer.write_all(&encode(message))?;
    writer.flush()
}

// ---- Reading --------------------------------------------------------------------------------------

/// A body being read.
struct In<'a> {
    kind: u8,
    data: &'a [u8],
}

type Decoded<T> = Result<T, LinkError>;

impl<'a> In<'a> {
    fn malformed(&self, why: &'static str) -> LinkError {
        LinkError::Malformed { kind: self.kind, why }
    }
    fn take(&mut self, n: usize) -> Decoded<&'a [u8]> {
        if self.data.len() < n {
            return Err(self.malformed("truncated"));
        }
        let (head, rest) = self.data.split_at(n);
        self.data = rest;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Decoded<[u8; N]> {
        let bytes = self.take(N)?;
        let mut out = [0; N];
        out.copy_from_slice(bytes);
        Ok(out)
    }
    fn u8(&mut self) -> Decoded<u8> {
        Ok(self.array::<1>()?[0])
    }
    fn bool(&mut self) -> Decoded<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(self.malformed("a flag that is neither 0 nor 1")),
        }
    }
    fn u16(&mut self) -> Decoded<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Decoded<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn i32(&mut self) -> Decoded<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Decoded<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    /// A list's count, refused when `min_item` bytes per item would not fit in what is left.
    fn count(&mut self, min_item: usize) -> Decoded<usize> {
        let count = usize::try_from(self.u32()?).map_err(|_| self.malformed("a count too large"))?;
        if count.saturating_mul(min_item.max(1)) > self.data.len() {
            return Err(self.malformed("a count larger than the message"));
        }
        Ok(count)
    }
    fn bytes(&mut self) -> Decoded<Vec<u8>> {
        let len = self.count(1)?;
        Ok(self.take(len)?.to_vec())
    }
    fn text(&mut self) -> Decoded<String> {
        let len = self.count(1)?;
        if len > MAX_TEXT {
            return Err(self.malformed("a text too long"));
        }
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| self.malformed("a text that is not UTF-8"))
    }
    fn rect(&mut self) -> Decoded<Rect> {
        Ok(Rect::new(self.u32()?, self.u32()?, self.u32()?, self.u32()?))
    }
    fn output(&mut self) -> Decoded<OutputInfo> {
        Ok(OutputInfo {
            name: self.text()?,
            width: self.u32()?,
            height: self.u32()?,
            left: self.i32()?,
            top: self.i32()?,
            desktop: (self.i32()?, self.i32()?, self.u32()?, self.u32()?),
        })
    }
    fn opt_bool(&mut self) -> Decoded<Option<bool>> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(false)),
            2 => Ok(Some(true)),
            _ => Err(self.malformed("an optional flag out of range")),
        }
    }
    fn present(&mut self) -> Decoded<bool> {
        self.bool().map_err(|_| self.malformed("an optional value's marker out of range"))
    }
    fn capture_error(&mut self) -> Decoded<CaptureError> {
        Ok(match self.u8()? {
            0 => CaptureError::NotSupported,
            1 => CaptureError::NoDisplay,
            2 => CaptureError::NotInteractive,
            3 => CaptureError::SessionInactive,
            4 => CaptureError::Refused(Refusal { display_off: self.opt_bool()?, secure_desktop: self.opt_bool()? }),
            5 => CaptureError::ModeNotCapturable,
            6 => CaptureError::Busy,
            7 => CaptureError::Rotated,
            8 => CaptureError::Lost,
            9 => {
                // What failed is a fixed text in the OS error; the agent's goes into the message.
                let what = self.text()?;
                let code = self.i32()?;
                let message = self.text()?;
                CaptureError::Os { what: "the agent's capture", code, message: format!("{what}: {message}") }
            }
            _ => return Err(self.malformed("an unknown capture error")),
        })
    }
    fn frame_info(&mut self) -> Decoded<FrameInfo> {
        let desktop_updated = self.bool()?;
        let dirty = (0..self.count(16)?).map(|_| self.rect()).collect::<Decoded<Vec<_>>>()?;
        let moves = (0..self.count(24)?)
            .map(|_| Ok(MoveRect { source_x: self.u32()?, source_y: self.u32()?, destination: self.rect()? }))
            .collect::<Decoded<Vec<_>>>()?;
        let pointer_position =
            if self.present()? { Some(PointerPosition { x: self.i32()?, y: self.i32()?, visible: self.bool()? }) } else { None };
        let pointer_shape = if self.present()? {
            let kind = match self.u8()? {
                0 => PointerShapeKind::Monochrome,
                1 => PointerShapeKind::Color,
                2 => PointerShapeKind::MaskedColor,
                _ => return Err(self.malformed("an unknown pointer shape kind")),
            };
            Some(PointerShape {
                kind,
                width: self.u32()?,
                height: self.u32()?,
                pitch: self.u32()?,
                hot_x: self.u32()?,
                hot_y: self.u32()?,
                data: self.bytes()?,
            })
        } else {
            None
        };
        Ok(FrameInfo { desktop_updated, dirty, moves, pointer_position, pointer_shape })
    }
    fn event(&mut self) -> Decoded<SourceEvent> {
        Ok(match self.u8()? {
            0 => SourceEvent::NoChange,
            1 => SourceEvent::Frame(self.frame_info()?),
            2 => SourceEvent::Unavailable(self.capture_error()?),
            3 => SourceEvent::Restarted { output: self.output()?, size_changed: self.bool()? },
            _ => return Err(self.malformed("an unknown frame event")),
        })
    }
    fn input(&mut self) -> Decoded<Input> {
        Ok(match self.u8()? {
            0 => Input::Key { scancode: self.u8()?, extended: self.bool()?, down: self.bool()? },
            1 => Input::Unicode { unit: self.u16()?, down: self.bool()? },
            2 => Input::MoveTo { x: self.u32()?, y: self.u32()? },
            3 => Input::MoveBy { dx: self.i32()?, dy: self.i32()? },
            4 => {
                let button = match self.u8()? {
                    0 => Button::Left,
                    1 => Button::Right,
                    2 => Button::Middle,
                    3 => Button::X1,
                    4 => Button::X2,
                    _ => return Err(self.malformed("an unknown button")),
                };
                let down = self.bool()?;
                let at = if self.present()? { Some((self.u32()?, self.u32()?)) } else { None };
                Input::Button { button, down, at }
            }
            5 => Input::Wheel { delta: i16::from_le_bytes(self.array()?), horizontal: self.bool()? },
            6 => Input::SyncLocks(LockKeyState { caps: self.bool()?, num: self.bool()?, scroll: self.bool()? }),
            7 => Input::ToggleLock(match self.u8()? {
                0 => LockKey::Caps,
                1 => LockKey::Num,
                2 => LockKey::Scroll,
                _ => return Err(self.malformed("an unknown lock key")),
            }),
            _ => return Err(self.malformed("an unknown input event")),
        })
    }
    fn request(&mut self, kind: u8) -> Decoded<Request> {
        use self::kind::*;
        Ok(match kind {
            PRIMARY_OUTPUT => Request::PrimaryOutput,
            OPEN => Request::Open,
            NEXT_EVENT => Request::NextEvent { timeout: Duration::from_millis(u64::from(self.u32()?)) },
            OPEN_ENCODER => Request::OpenEncoder {
                width: self.u32()?,
                height: self.u32()?,
                preference: match self.u8()? {
                    0 => EncoderPreference::Auto,
                    1 => EncoderPreference::HardwareOnly,
                    2 => EncoderPreference::Cpu,
                    _ => return Err(self.malformed("an unknown encoder preference")),
                },
            },
            ENCODE => Request::Encode {
                quality: match self.u8()? {
                    0 => Quality::Motion,
                    1 => Quality::Sharp,
                    _ => return Err(self.malformed("an unknown quality step")),
                },
                timestamp: Duration::from_micros(self.u64()?),
            },
            KEY_FRAME => Request::KeyFrame,
            MOTION_OFFSET => Request::MotionOffset(self.u8()?),
            COPY => {
                let count = self.count(16)?;
                if count > MAX_COPY_RECTS {
                    return Err(self.malformed("too many rectangles"));
                }
                Request::CopyToMemory((0..count).map(|_| self.rect()).collect::<Decoded<Vec<_>>>()?)
            }
            CURSOR => Request::CursorState,
            DISPLAY_STATE => Request::DisplayState,
            WAKE_DISPLAY => Request::WakeDisplay,
            KEEP_DISPLAY_ON => Request::KeepDisplayOn,
            LET_DISPLAY_SLEEP => Request::LetDisplaySleep,
            CLOSE => Request::Close,
            _ => return Err(LinkError::UnknownKind(kind)),
        })
    }
    fn answer(&mut self, kind: u8) -> Decoded<Answer> {
        use self::kind::*;
        Ok(match kind {
            OUTPUT => Answer::Output(self.output()?),
            EVENT => Answer::Event { has_image: self.bool()?, event: self.event()? },
            ENCODER_OPENED => Answer::EncoderOpened {
                description: EncoderDescription { name: self.text()?, hardware: self.bool()?, gpu_input: self.bool()? },
                step_change_needs_key_frame: self.bool()?,
            },
            FRAME => {
                let key = self.bool()?;
                let took = Duration::from_micros(self.u64()?);
                Answer::Frame(Encoded { data: self.bytes()?, key, took })
            }
            COPIED => Answer::Copied((0..self.count(4)?).map(|_| self.bytes()).collect::<Decoded<Vec<_>>>()?),
            CURSOR_STATE => Answer::Cursor(if self.present()? {
                Some(CursorState {
                    visibility: match self.u8()? {
                        0 => CursorVisibility::Showing,
                        1 => CursorVisibility::Suppressed,
                        2 => CursorVisibility::Hidden,
                        _ => return Err(self.malformed("an unknown pointer visibility")),
                    },
                    has_shape: self.bool()?,
                    mouse_present: self.bool()?,
                })
            } else {
                None
            }),
            DISPLAY => Answer::Display(if self.present()? {
                Some(match self.u8()? {
                    0 => DisplayState::Off,
                    1 => DisplayState::On,
                    2 => DisplayState::Dimmed,
                    _ => return Err(self.malformed("an unknown display state")),
                })
            } else {
                None
            }),
            DONE => Answer::Done,
            CAPTURE_FAILED => Answer::CaptureFailed(self.capture_error()?),
            ENCODE_FAILED => Answer::EncodeFailed(self.text()?),
            IO_FAILED => {
                let kind = match self.u8()? {
                    1 => io::ErrorKind::NotFound,
                    2 => io::ErrorKind::PermissionDenied,
                    3 => io::ErrorKind::TimedOut,
                    4 => io::ErrorKind::Unsupported,
                    5 => io::ErrorKind::BrokenPipe,
                    _ => io::ErrorKind::Other,
                };
                Answer::IoFailed { kind, message: self.text()? }
            }
            _ => return Err(LinkError::UnknownKind(kind)),
        })
    }
}

/// Decodes a body of `kind`. The body must be exactly one message.
pub fn decode(kind: u8, body: &[u8]) -> Result<Message, LinkError> {
    use self::kind::*;
    let max = limit(kind).ok_or(LinkError::UnknownKind(kind))?;
    if body.len() > max {
        return Err(LinkError::Oversized { kind, len: body.len(), limit: max });
    }
    let mut input = In { kind, data: body };
    let message = match kind {
        HELLO => {
            if input.array::<4>()? != MAGIC {
                return Err(LinkError::NotALink);
            }
            Message::Hello { version: input.u16()? }
        }
        GOODBYE => Message::Goodbye,
        PRIMARY_OUTPUT..=CLOSE => {
            let id = input.u32()?;
            Message::Request { id, request: input.request(kind)? }
        }
        OUTPUT..=IO_FAILED => {
            let id = input.u32()?;
            Message::Answer { id, answer: input.answer(kind)? }
        }
        INPUT => Message::Input(InputEvent::Input(input.input()?)),
        RELEASE_ALL => Message::Input(InputEvent::ReleaseAll),
        DESKTOP => Message::Desktop(match input.u8()? {
            0 => InputDesktop::User,
            1 => InputDesktop::Secure,
            2 => InputDesktop::Other(input.text()?),
            _ => return Err(input.malformed("an unknown desktop")),
        }),
        SCREEN_MAP => Message::Input(InputEvent::ScreenMap(ScreenMap {
            output: (input.i32()?, input.i32()?, input.u32()?, input.u32()?),
            desktop: (input.i32()?, input.i32()?, input.u32()?, input.u32()?),
        })),
        _ => return Err(LinkError::UnknownKind(kind)),
    };
    if !input.data.is_empty() {
        return Err(input.malformed("bytes after the end"));
    }
    Ok(message)
}

/// Reads one message: the header, the length checked against the kind's limit, then the body.
/// [`LinkError::Closed`] when the other end closed the link between two messages.
pub fn read_message(reader: &mut dyn Read) -> Result<Message, LinkError> {
    let mut header = [0u8; HEADER];
    let mut got = 0;
    while got < HEADER {
        match reader.read(&mut header[got..]) {
            Ok(0) => return Err(LinkError::Closed),
            Ok(n) => got += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    let len = usize::try_from(u32::from_le_bytes([header[0], header[1], header[2], header[3]])).unwrap_or(usize::MAX);
    let kind = header[4];
    let max = limit(kind).ok_or(LinkError::UnknownKind(kind))?;
    if len > max {
        return Err(LinkError::Oversized { kind, len, limit: max });
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    decode(kind, &body)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn output() -> OutputInfo {
        OutputInfo { name: "\\\\.\\DISPLAY1".into(), width: 2560, height: 1600, left: -10, top: 5, desktop: (-10, 0, 4480, 1600) }
    }

    fn every_message() -> Vec<Message> {
        let request = |id, request| Message::Request { id, request };
        let answer = |id, answer| Message::Answer { id, answer };
        let shape = PointerShape { kind: PointerShapeKind::MaskedColor, width: 2, height: 2, pitch: 8, hot_x: 1, hot_y: 0, data: vec![1; 16] };
        let info = FrameInfo {
            desktop_updated: true,
            dirty: vec![Rect::new(1, 2, 3, 4), Rect::new(5, 6, 7, 8)],
            moves: vec![MoveRect { source_x: 9, source_y: 10, destination: Rect::new(11, 12, 13, 14) }],
            pointer_position: Some(PointerPosition { x: -3, y: 4, visible: true }),
            pointer_shape: Some(shape),
        };
        let mut all = vec![
            Message::Hello { version: VERSION },
            Message::Goodbye,
            request(1, Request::PrimaryOutput),
            request(2, Request::Open),
            request(3, Request::NextEvent { timeout: Duration::from_millis(100) }),
            request(4, Request::OpenEncoder { width: 1920, height: 1080, preference: EncoderPreference::HardwareOnly }),
            request(5, Request::Encode { quality: Quality::Sharp, timestamp: Duration::from_micros(123_456) }),
            request(6, Request::KeyFrame),
            request(7, Request::MotionOffset(6)),
            request(8, Request::CopyToMemory(vec![Rect::new(0, 0, 4, 4), Rect::new(8, 8, 2, 2)])),
            request(9, Request::CursorState),
            request(10, Request::DisplayState),
            request(11, Request::WakeDisplay),
            request(12, Request::KeepDisplayOn),
            request(13, Request::LetDisplaySleep),
            request(14, Request::Close),
            answer(15, Answer::Output(output())),
            answer(16, Answer::Event { has_image: true, event: SourceEvent::Frame(info) }),
            answer(17, Answer::Event { has_image: false, event: SourceEvent::NoChange }),
            answer(18, Answer::Event { has_image: false, event: SourceEvent::Unavailable(CaptureError::Lost) }),
            answer(19, Answer::Event { has_image: true, event: SourceEvent::Restarted { output: output(), size_changed: true } }),
            answer(
                20,
                Answer::EncoderOpened {
                    description: EncoderDescription { name: "OpenH264 (CPU)".into(), hardware: false, gpu_input: true },
                    step_change_needs_key_frame: true,
                },
            ),
            answer(21, Answer::Frame(Encoded { data: vec![0, 0, 0, 1, 0x67], key: true, took: Duration::from_micros(4500) })),
            answer(22, Answer::Copied(vec![vec![1, 2, 3, 4], Vec::new()])),
            answer(
                23,
                Answer::Cursor(Some(CursorState { visibility: CursorVisibility::Suppressed, has_shape: true, mouse_present: false })),
            ),
            answer(24, Answer::Cursor(None)),
            answer(25, Answer::Display(Some(DisplayState::Dimmed))),
            answer(26, Answer::Display(None)),
            answer(27, Answer::Done),
            answer(28, Answer::EncodeFailed("the device was removed".into())),
            answer(29, Answer::IoFailed { kind: io::ErrorKind::PermissionDenied, message: "refused".into() }),
            Message::Input(InputEvent::ReleaseAll),
            Message::Input(InputEvent::ScreenMap(ScreenMap { output: (-1920, 0, 1920, 1080), desktop: (-1920, 0, 4480, 1600) })),
            Message::Desktop(InputDesktop::User),
            Message::Desktop(InputDesktop::Secure),
            Message::Desktop(InputDesktop::Other("Screen-saver".into())),
        ];
        for error in [
            CaptureError::NotSupported,
            CaptureError::NoDisplay,
            CaptureError::NotInteractive,
            CaptureError::SessionInactive,
            CaptureError::Refused(Refusal { display_off: Some(true), secure_desktop: None }),
            CaptureError::ModeNotCapturable,
            CaptureError::Busy,
            CaptureError::Rotated,
            CaptureError::Lost,
        ] {
            all.push(answer(30, Answer::CaptureFailed(error)));
        }
        for input in [
            Input::Key { scancode: 0x1D, extended: true, down: true },
            Input::Unicode { unit: 0xE9, down: false },
            Input::MoveTo { x: 10, y: 20 },
            Input::MoveBy { dx: -5, dy: 7 },
            Input::Button { button: Button::X2, down: true, at: Some((3, 4)) },
            Input::Button { button: Button::Left, down: false, at: None },
            Input::Wheel { delta: -120, horizontal: true },
            Input::SyncLocks(LockKeyState { caps: true, num: false, scroll: true }),
            Input::ToggleLock(LockKey::Num),
        ] {
            all.push(Message::Input(InputEvent::Input(input)));
        }
        all
    }

    #[test]
    fn every_kind_of_message_comes_back_as_it_went() {
        let mut kinds = std::collections::BTreeSet::new();
        for message in every_message() {
            let bytes = encode(&message);
            assert!(bytes.len() - HEADER <= limit(message.kind()).unwrap(), "{message:?} fits its kind's limit");
            let back = read_message(&mut &bytes[..]).unwrap();
            assert_eq!(back.kind(), message.kind());
            assert_eq!(encode(&back), bytes, "{message:?} comes back unchanged");
            kinds.insert(message.kind());
        }
        let all: std::collections::BTreeSet<u8> = (0..=u8::MAX).filter(|k| limit(*k).is_some()).collect();
        assert_eq!(kinds, all, "every kind is covered");
    }

    #[test]
    fn fields_survive_the_round_trip() {
        let bytes = encode(&Message::Answer { id: 7, answer: Answer::Event { has_image: true, event: SourceEvent::Restarted { output: output(), size_changed: true } } });
        let Message::Answer { id: 7, answer: Answer::Event { has_image: true, event: SourceEvent::Restarted { output: o, size_changed: true } } } =
            read_message(&mut &bytes[..]).unwrap()
        else {
            panic!("the same answer")
        };
        assert_eq!(o, output());
        let input = Input::Button { button: Button::Middle, down: true, at: Some((640, 480)) };
        let bytes = encode(&Message::Input(InputEvent::Input(input)));
        let Message::Input(InputEvent::Input(back)) = read_message(&mut &bytes[..]).unwrap() else { panic!("input") };
        assert_eq!(back, input);
    }

    #[test]
    fn an_os_error_keeps_its_code_and_says_what_failed_in_its_message() {
        let error = CaptureError::Os { what: "AcquireNextFrame", code: -5, message: "device removed".into() };
        let bytes = encode(&Message::Answer { id: 1, answer: Answer::CaptureFailed(error) });
        let Message::Answer { answer: Answer::CaptureFailed(CaptureError::Os { code, message, .. }), .. } = read_message(&mut &bytes[..]).unwrap()
        else {
            panic!("an OS error")
        };
        assert_eq!((code, message.as_str()), (-5, "AcquireNextFrame: device removed"));
    }

    #[test]
    fn a_truncated_message_is_refused() {
        let bytes = encode(&Message::Request { id: 3, request: Request::CopyToMemory(vec![Rect::new(0, 0, 4, 4)]) });
        for cut in 1..bytes.len() {
            let error = read_message(&mut &bytes[..cut]).unwrap_err();
            assert!(matches!(error, LinkError::Closed), "cut at {cut}: {error}");
        }
        // A body that says less than its fields need.
        let mut short = bytes.clone();
        short.truncate(bytes.len() - 4);
        let len = u32::try_from(short.len() - HEADER).unwrap();
        short[..4].copy_from_slice(&len.to_le_bytes());
        assert!(matches!(read_message(&mut &short[..]), Err(LinkError::Malformed { kind: kind::COPY, .. })));
        // Bytes after the end.
        let mut long = encode(&Message::Answer { id: 3, answer: Answer::EncodeFailed("x".into()) });
        long.push(0);
        let len = u32::try_from(long.len() - HEADER).unwrap();
        long[..4].copy_from_slice(&len.to_le_bytes());
        assert!(matches!(read_message(&mut &long[..]), Err(LinkError::Malformed { .. })));
    }

    #[test]
    fn a_length_over_the_kinds_limit_is_refused_before_anything_is_read_or_allocated() {
        let mut header = Vec::from(u32::MAX.to_le_bytes());
        header.push(kind::INPUT);
        // Nothing follows the header: had the body been read, the error would be `Closed`.
        let error = read_message(&mut &header[..]).unwrap_err();
        assert!(matches!(error, LinkError::Oversized { kind: kind::INPUT, limit: 16, .. }), "{error}");
        let mut header = Vec::from(u32::try_from(MAX_FRAME_BYTES + 1).unwrap().to_le_bytes());
        header.push(kind::FRAME);
        assert!(matches!(read_message(&mut &header[..]), Err(LinkError::Oversized { kind: kind::FRAME, .. })));
    }

    #[test]
    fn a_count_larger_than_the_message_is_refused_before_anything_is_allocated() {
        let mut bytes = encode(&Message::Answer { id: 1, answer: Answer::Copied(vec![vec![1, 2]]) });
        // The count of buffers: right after the number.
        bytes[HEADER + 4..HEADER + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(read_message(&mut &bytes[..]), Err(LinkError::Malformed { kind: kind::COPIED, .. })));
    }

    #[test]
    fn an_unknown_kind_is_refused() {
        for kind in [0u8, 3, 9, 24, 41, 53, 60, 79, 255] {
            let bytes = [0, 0, 0, 0, kind];
            assert!(matches!(read_message(&mut &bytes[..]), Err(LinkError::UnknownKind(k)) if k == kind), "kind {kind}");
        }
    }

    #[test]
    fn the_desktop_in_front_keeps_its_name_and_an_unknown_one_is_refused() {
        let bytes = encode(&Message::Desktop(InputDesktop::Other("Screen-saver".into())));
        let Message::Desktop(InputDesktop::Other(name)) = read_message(&mut &bytes[..]).unwrap() else { panic!("another desktop") };
        assert_eq!(name, "Screen-saver");
        let mut bytes = encode(&Message::Desktop(InputDesktop::Secure));
        bytes[HEADER] = 3;
        assert!(matches!(read_message(&mut &bytes[..]), Err(LinkError::Malformed { kind: kind::DESKTOP, .. })));
    }

    #[test]
    fn a_hello_without_the_magic_is_not_the_link() {
        let mut bytes = encode(&Message::Hello { version: VERSION });
        bytes[HEADER] = b'X';
        assert!(matches!(read_message(&mut &bytes[..]), Err(LinkError::NotALink)));
    }

    #[test]
    fn a_flag_out_of_range_is_refused() {
        let mut bytes = encode(&Message::Input(InputEvent::Input(Input::Key { scancode: 1, extended: false, down: true })));
        let last = bytes.len() - 1;
        bytes[last] = 2;
        assert!(matches!(read_message(&mut &bytes[..]), Err(LinkError::Malformed { kind: kind::INPUT, .. })));
    }

    #[test]
    fn debug_output_names_only_the_kind() {
        let message = Message::Input(InputEvent::Input(Input::Unicode { unit: u16::from(b'p'), down: true }));
        assert_eq!(format!("{message:?}"), "Message(kind 50)");
        let message = Message::Answer { id: 4, answer: Answer::Copied(vec![vec![0xAB; 8]]) };
        assert_eq!(format!("{message:?}"), "Message(kind 34, number 4)");
    }
}
