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
//! The user agent's link (plan 6 task 8) adds the clipboard and the sound, kinds 60 to 99:
//!
//! - [`Message::ClipToAgent`] (service to user agent, never answered): a share of the user's
//!   clipboard starts or stops, or a call the session's clipboard channel made on the share's
//!   backend. [`Message::ClipToService`] (user agent to service, never answered): what the share's
//!   clipboard has for the client. Both carry the share's number, chosen by the service.
//! - [`Request::SoundOpen`] and [`Request::SoundClose`] (answered like the screen's requests)
//!   start and stop a capture of what the session plays, numbered by the service;
//!   [`Message::Sound`] (user agent to service, never answered) carries what it gives.
//!
//! Clipboard data, file contents, file lists and format lists have limits of their own
//! ([`MAX_CLIP_DATA`], [`MAX_FILE_LIST_BYTES`], [`MAX_FORMATS`] and the name limits); a sender
//! checks what it is about to send with [`fits`] and sends a failure (or nothing) in its place.
//!
//! Nothing here is logged beyond kinds and sizes: input carries key strokes, the clipboard its
//! contents and file names. [`Message`]'s debug form says only its kind and number.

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

use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName, FileContentsFlags, FileContentsRequest,
    FileContentsResponse, FileDescriptor, FormatDataResponse,
};
use rmstsc_platform::sound::{LoopbackFormat, Packet, SampleType, SoundError};

use crate::h264::{EncoderDescription, EncoderPreference, Encoded};
use crate::refine::Quality;
use crate::screen::SourceEvent;

/// The first bytes of every hello: this is the agent link, not some other protocol on the pipe.
pub const MAGIC: [u8; 4] = *b"RMSL";
/// The protocol's version. Both ends must speak the same. Version 4 added the sound error "not
/// ready yet" (an open still under way).
pub const VERSION: u16 = 4;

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
/// The largest clipboard data (one format's data, one piece of a file).
pub const MAX_CLIP_DATA: usize = 64 * 1024 * 1024;
/// The most formats in one offer (what IronRDP's channel delivers at most).
pub const MAX_FORMATS: usize = 1024;
/// The longest format name, in bytes (IronRDP's channel stops at 1024 UTF-16 units).
pub const MAX_FORMAT_NAME: usize = 4096;
/// The most files in one file list (IronRDP's own limit).
pub const MAX_FILES: usize = 100_000;
/// The longest file name or relative path in a file list, in bytes (the wire has 260 UTF-16 units
/// for both together).
pub const MAX_FILE_NAME: usize = 1024;
/// The largest file list message.
pub const MAX_FILE_LIST_BYTES: usize = 32 * 1024 * 1024;
/// The most clipboard locks in one message.
pub const MAX_LOCKS: usize = 1024;
/// The largest sound packet.
pub const MAX_SOUND_PACKET: usize = 1024 * 1024;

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

    // The clipboard, service to user agent, never answered.
    pub const CLIP_START: u8 = 60;
    pub const CLIP_STOP: u8 = 61;
    pub const CLIP_READY: u8 = 62;
    pub const CLIP_REQUEST_FORMAT_LIST: u8 = 63;
    pub const CLIP_FORMAT_LIST_RESPONSE: u8 = 64;
    pub const CLIP_CAPABILITIES: u8 = 65;
    pub const CLIP_REMOTE_COPY: u8 = 66;
    pub const CLIP_DATA_REQUEST: u8 = 67;
    pub const CLIP_DATA_RESPONSE: u8 = 68;
    pub const CLIP_FILE_REQUEST: u8 = 69;
    pub const CLIP_FILE_RESPONSE: u8 = 70;
    pub const CLIP_LOCK: u8 = 71;
    pub const CLIP_UNLOCK: u8 = 72;
    pub const CLIP_REMOTE_FILES: u8 = 73;
    pub const CLIP_LOCKS_CLEARED: u8 = 74;
    pub const CLIP_LOCKS_EXPIRED: u8 = 75;

    // The clipboard, user agent to service, never answered.
    pub const CLIP_OFFER: u8 = 80;
    pub const CLIP_DATA: u8 = 81;
    pub const CLIP_PASTE: u8 = 82;
    pub const CLIP_FILE_REQUEST_TO_CLIENT: u8 = 83;
    pub const CLIP_FILE_RESPONSE_TO_CLIENT: u8 = 84;
    pub const CLIP_OFFER_FILES: u8 = 85;
    pub const CLIP_FAILED: u8 = 86;

    // The sound: requests (service to user agent), answers, and events (user agent to service).
    pub const SOUND_OPEN: u8 = 90;
    pub const SOUND_CLOSE: u8 = 91;
    pub const SOUND_OPENED: u8 = 92;
    pub const SOUND_FAILED: u8 = 93;
    pub const SOUND_PACKET: u8 = 94;
    pub const SOUND_DEVICE_CHANGED: u8 = 95;
    pub const SOUND_ENDED: u8 = 96;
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
        CLIP_START | CLIP_STOP | CLIP_READY | CLIP_REQUEST_FORMAT_LIST | CLIP_FAILED => ID,
        CLIP_FORMAT_LIST_RESPONSE => ID + 1,
        CLIP_CAPABILITIES | CLIP_DATA_REQUEST | CLIP_PASTE | CLIP_LOCK | CLIP_UNLOCK => ID + 4,
        CLIP_REMOTE_COPY | CLIP_OFFER => ID + 4 + MAX_FORMATS * (4 + 1 + 4 + MAX_FORMAT_NAME),
        CLIP_DATA_RESPONSE | CLIP_DATA => ID + 1 + 4 + MAX_CLIP_DATA,
        CLIP_FILE_REQUEST | CLIP_FILE_REQUEST_TO_CLIENT => ID + 4 + 4 + 4 + 8 + 4 + 1 + 4,
        CLIP_FILE_RESPONSE | CLIP_FILE_RESPONSE_TO_CLIENT => ID + 1 + 4 + 4 + MAX_CLIP_DATA,
        CLIP_REMOTE_FILES | CLIP_OFFER_FILES => MAX_FILE_LIST_BYTES,
        CLIP_LOCKS_CLEARED | CLIP_LOCKS_EXPIRED => ID + 4 + 4 * MAX_LOCKS,
        SOUND_OPEN | SOUND_CLOSE => ID + 4,
        SOUND_OPENED => ID + 4 + 2 + 1 + 4,
        SOUND_FAILED => ID + 1 + 4,
        SOUND_PACKET => ID + 1 + 1 + 8 + 4 + MAX_SOUND_PACKET,
        SOUND_DEVICE_CHANGED => ID,
        SOUND_ENDED => ID + 1 + 4,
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
    /// Start capturing what the session plays (user agent); what it gives carries `stream`.
    SoundOpen { stream: u32 },
    /// Stop the capture `stream` (user agent).
    SoundClose { stream: u32 },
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
    /// A sound capture is open, in this format.
    SoundOpened(LoopbackFormat),
    /// A sound capture could not be opened.
    SoundFailed(SoundError),
}

/// One-way input from the service to the agent.
pub enum InputEvent {
    Input(Input),
    /// Let go of every key and button held.
    ReleaseAll,
    /// The display moved or changed size.
    ScreenMap(ScreenMap),
}

/// A call the session's clipboard channel made on a share's backend, or the share's start and
/// stop: the service to the user agent.
pub enum ClipCall {
    /// Start sharing the user's clipboard under this number.
    Start,
    /// Stop sharing it.
    Stop,
    Ready,
    RequestFormatList,
    FormatListResponse(bool),
    /// The negotiated capabilities' flags.
    Capabilities(u32),
    /// The client's offer.
    RemoteCopy(Vec<ClipboardFormat>),
    /// The client asks for data in this format.
    FormatDataRequest(u32),
    FormatDataResponse(FormatDataResponse<'static>),
    FileContentsRequest(FileContentsRequest),
    FileContentsResponse(FileContentsResponse<'static>),
    Lock(u32),
    Unlock(u32),
    RemoteFileList { files: Vec<FileDescriptor>, clip_data_id: Option<u32> },
    LocksCleared(Vec<u32>),
    LocksExpired(Vec<u32>),
}

/// What a share's clipboard has for the client: the user agent to the service (the messages of
/// IronRDP's `ClipboardMessage`).
pub enum ClipNotice {
    /// The user's clipboard offers these formats.
    InitiateCopy(Vec<ClipboardFormat>),
    /// Data the client asked for.
    FormatData(FormatDataResponse<'static>),
    /// The user's clipboard asks for the client's data in this format.
    InitiatePaste(u32),
    FileContentsRequest(FileContentsRequest),
    FileContentsResponse(FileContentsResponse<'static>),
    /// The user's clipboard offers these files.
    InitiateFileCopy(Vec<FileDescriptor>),
    /// The user's clipboard failed (why stays in the agent's own log).
    Failed,
}

/// What a sound capture gives: the user agent to the service.
pub enum SoundNotice {
    Packet(Packet),
    /// The default output device changed; the capture ended (open another to follow it).
    DeviceChanged,
    /// The capture ended with this error.
    Ended(SoundError),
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
    /// The clipboard: a call on share `share` (service to user agent).
    ClipToAgent { share: u32, call: ClipCall },
    /// The clipboard: what share `share` has for the client (user agent to service).
    ClipToService { share: u32, notice: ClipNotice },
    /// The sound: what capture `stream` gives (user agent to service).
    Sound { stream: u32, notice: SoundNotice },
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
            Self::SoundOpen { .. } => kind::SOUND_OPEN,
            Self::SoundClose { .. } => kind::SOUND_CLOSE,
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
            Self::SoundOpened(_) => kind::SOUND_OPENED,
            Self::SoundFailed(_) => kind::SOUND_FAILED,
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
            Self::ClipToAgent { call, .. } => call.kind(),
            Self::ClipToService { notice, .. } => notice.kind(),
            Self::Sound { notice, .. } => match notice {
                SoundNotice::Packet(_) => kind::SOUND_PACKET,
                SoundNotice::DeviceChanged => kind::SOUND_DEVICE_CHANGED,
                SoundNotice::Ended(_) => kind::SOUND_ENDED,
            },
        }
    }
}

impl ClipCall {
    /// The call's kind number.
    pub fn kind(&self) -> u8 {
        match self {
            Self::Start => kind::CLIP_START,
            Self::Stop => kind::CLIP_STOP,
            Self::Ready => kind::CLIP_READY,
            Self::RequestFormatList => kind::CLIP_REQUEST_FORMAT_LIST,
            Self::FormatListResponse(_) => kind::CLIP_FORMAT_LIST_RESPONSE,
            Self::Capabilities(_) => kind::CLIP_CAPABILITIES,
            Self::RemoteCopy(_) => kind::CLIP_REMOTE_COPY,
            Self::FormatDataRequest(_) => kind::CLIP_DATA_REQUEST,
            Self::FormatDataResponse(_) => kind::CLIP_DATA_RESPONSE,
            Self::FileContentsRequest(_) => kind::CLIP_FILE_REQUEST,
            Self::FileContentsResponse(_) => kind::CLIP_FILE_RESPONSE,
            Self::Lock(_) => kind::CLIP_LOCK,
            Self::Unlock(_) => kind::CLIP_UNLOCK,
            Self::RemoteFileList { .. } => kind::CLIP_REMOTE_FILES,
            Self::LocksCleared(_) => kind::CLIP_LOCKS_CLEARED,
            Self::LocksExpired(_) => kind::CLIP_LOCKS_EXPIRED,
        }
    }
}

impl ClipNotice {
    /// The notice's kind number.
    pub fn kind(&self) -> u8 {
        match self {
            Self::InitiateCopy(_) => kind::CLIP_OFFER,
            Self::FormatData(_) => kind::CLIP_DATA,
            Self::InitiatePaste(_) => kind::CLIP_PASTE,
            Self::FileContentsRequest(_) => kind::CLIP_FILE_REQUEST_TO_CLIENT,
            Self::FileContentsResponse(_) => kind::CLIP_FILE_RESPONSE_TO_CLIENT,
            Self::InitiateFileCopy(_) => kind::CLIP_OFFER_FILES,
            Self::Failed => kind::CLIP_FAILED,
        }
    }
}

/// Only the kind and the number: a message may carry key strokes or pixels.
impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request { id, .. } | Self::Answer { id, .. } => write!(f, "Message(kind {}, number {id})", self.kind()),
            Self::ClipToAgent { share, .. } | Self::ClipToService { share, .. } => write!(f, "Message(kind {}, share {share})", self.kind()),
            Self::Sound { stream, .. } => write!(f, "Message(kind {}, stream {stream})", self.kind()),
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
    fn formats(&mut self, formats: &[ClipboardFormat]) {
        self.len(formats.len());
        for f in formats {
            self.u32(f.id.0);
            match &f.name {
                None => self.u8(0),
                Some(name) => {
                    self.u8(1);
                    self.bytes(name.value().as_bytes());
                }
            }
        }
    }
    fn opt_u32(&mut self, v: Option<u32>) {
        match v {
            None => self.u8(0),
            Some(v) => {
                self.u8(1);
                self.u32(v);
            }
        }
    }
    fn opt_u64(&mut self, v: Option<u64>) {
        match v {
            None => self.u8(0),
            Some(v) => {
                self.u8(1);
                self.u64(v);
            }
        }
    }
    fn files(&mut self, files: &[FileDescriptor]) {
        self.len(files.len());
        for f in files {
            self.opt_u32(f.attributes.map(|a| a.bits()));
            self.opt_u64(f.last_write_time);
            self.opt_u64(f.file_size);
            self.bytes(f.name.as_bytes());
            match &f.relative_path {
                None => self.u8(0),
                Some(path) => {
                    self.u8(1);
                    self.bytes(path.as_bytes());
                }
            }
        }
    }
    fn file_request(&mut self, r: &FileContentsRequest) {
        self.u32(r.stream_id);
        self.i32(r.index);
        self.u32(r.flags.bits());
        self.u64(r.position);
        self.u32(r.requested_size);
        self.opt_u32(r.data_id);
    }
    fn data_response(&mut self, r: &FormatDataResponse<'_>) {
        self.bool(r.is_error());
        self.bytes(r.data());
    }
    fn file_response(&mut self, r: &FileContentsResponse<'_>) {
        self.bool(r.is_error());
        self.u32(r.stream_id());
        self.bytes(r.data());
    }
    fn locks(&mut self, locks: &[u32]) {
        self.len(locks.len());
        for l in locks {
            self.u32(*l);
        }
    }
    fn sound_error(&mut self, e: &SoundError) {
        match e {
            SoundError::NoDevice => self.u8(0),
            SoundError::Lost => self.u8(1),
            SoundError::UnsupportedFormat => self.u8(2),
            SoundError::Unsupported => self.u8(3),
            SoundError::Os { code, .. } => {
                self.u8(4);
                self.i32(*code);
            }
            SoundError::NotReady => self.u8(5),
        }
    }
    fn sound_format(&mut self, f: &LoopbackFormat) {
        self.u32(f.sample_rate);
        self.u16(f.channels);
        self.u8(match f.sample {
            SampleType::F32 => 0,
            SampleType::I16 => 1,
            SampleType::I24 => 2,
            SampleType::I32 => 3,
        });
        self.u32(f.channel_mask);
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
                Request::SoundOpen { stream } | Request::SoundClose { stream } => out.u32(*stream),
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
                Answer::SoundOpened(format) => out.sound_format(format),
                Answer::SoundFailed(error) => out.sound_error(error),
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
        Message::ClipToAgent { share, call } => {
            out.u32(*share);
            match call {
                ClipCall::Start | ClipCall::Stop | ClipCall::Ready | ClipCall::RequestFormatList => {}
                ClipCall::FormatListResponse(ok) => out.bool(*ok),
                ClipCall::Capabilities(flags) => out.u32(*flags),
                ClipCall::RemoteCopy(formats) => out.formats(formats),
                ClipCall::FormatDataRequest(value) | ClipCall::Lock(value) | ClipCall::Unlock(value) => out.u32(*value),
                ClipCall::FormatDataResponse(r) => out.data_response(r),
                ClipCall::FileContentsRequest(r) => out.file_request(r),
                ClipCall::FileContentsResponse(r) => out.file_response(r),
                ClipCall::RemoteFileList { files, clip_data_id } => {
                    out.opt_u32(*clip_data_id);
                    out.files(files);
                }
                ClipCall::LocksCleared(locks) | ClipCall::LocksExpired(locks) => out.locks(locks),
            }
        }
        Message::ClipToService { share, notice } => {
            out.u32(*share);
            match notice {
                ClipNotice::InitiateCopy(formats) => out.formats(formats),
                ClipNotice::FormatData(r) => out.data_response(r),
                ClipNotice::InitiatePaste(format) => out.u32(*format),
                ClipNotice::FileContentsRequest(r) => out.file_request(r),
                ClipNotice::FileContentsResponse(r) => out.file_response(r),
                ClipNotice::InitiateFileCopy(files) => out.files(files),
                ClipNotice::Failed => {}
            }
        }
        Message::Sound { stream, notice } => {
            out.u32(*stream);
            match notice {
                SoundNotice::Packet(p) => {
                    out.u8(u8::from(p.silent) | (u8::from(p.discontinuity) << 1));
                    out.opt_u64(p.age.map(duration_micros));
                    out.bytes(&p.data);
                }
                SoundNotice::DeviceChanged => {}
                SoundNotice::Ended(error) => out.sound_error(error),
            }
        }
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

/// Whether an encoded message may go on the link: its body within its kind's limit and, for the
/// lists whose items have limits of their own (formats, files, locks), decoding as the other end
/// will. A sender sends a failure (or nothing) in place of a message that does not fit, so the
/// other end never ends the link over it.
pub fn fits(bytes: &[u8]) -> bool {
    use self::kind::*;
    if bytes.len() < HEADER {
        return false;
    }
    let (kind, body) = (bytes[4], &bytes[HEADER..]);
    match limit(kind) {
        Some(max) if body.len() <= max => {}
        _ => return false,
    }
    match kind {
        CLIP_REMOTE_COPY | CLIP_OFFER | CLIP_REMOTE_FILES | CLIP_OFFER_FILES | CLIP_LOCKS_CLEARED | CLIP_LOCKS_EXPIRED => decode(kind, body).is_ok(),
        _ => true,
    }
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
    /// A byte string read as UTF-8 text of at most `max` bytes.
    fn text_max(&mut self, max: usize) -> Decoded<String> {
        let len = self.count(1)?;
        if len > max {
            return Err(self.malformed("a text too long"));
        }
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| self.malformed("a text that is not UTF-8"))
    }
    fn formats(&mut self) -> Decoded<Vec<ClipboardFormat>> {
        let count = self.count(5)?;
        if count > MAX_FORMATS {
            return Err(self.malformed("too many formats"));
        }
        (0..count)
            .map(|_| {
                let format = ClipboardFormat::new(ClipboardFormatId(self.u32()?));
                Ok(if self.present()? { format.with_name(ClipboardFormatName::new(self.text_max(MAX_FORMAT_NAME)?)) } else { format })
            })
            .collect()
    }
    fn opt_u32(&mut self) -> Decoded<Option<u32>> {
        Ok(if self.present()? { Some(self.u32()?) } else { None })
    }
    fn opt_u64(&mut self) -> Decoded<Option<u64>> {
        Ok(if self.present()? { Some(self.u64()?) } else { None })
    }
    fn files(&mut self) -> Decoded<Vec<FileDescriptor>> {
        let count = self.count(3 + 4 + 1)?;
        if count > MAX_FILES {
            return Err(self.malformed("too many files"));
        }
        (0..count)
            .map(|_| {
                let attributes = self.opt_u32()?;
                let last_write_time = self.opt_u64()?;
                let file_size = self.opt_u64()?;
                let mut file = FileDescriptor::new(self.text_max(MAX_FILE_NAME)?);
                if let Some(a) = attributes {
                    file = file.with_attributes(ClipboardFileAttributes::from_bits_retain(a));
                }
                if let Some(t) = last_write_time {
                    file = file.with_last_write_time(t);
                }
                if let Some(s) = file_size {
                    file = file.with_file_size(s);
                }
                if self.present()? {
                    file = file.with_relative_path(self.text_max(MAX_FILE_NAME)?);
                }
                Ok(file)
            })
            .collect()
    }
    fn file_request(&mut self) -> Decoded<FileContentsRequest> {
        Ok(FileContentsRequest {
            stream_id: self.u32()?,
            index: self.i32()?,
            flags: FileContentsFlags::from_bits_retain(self.u32()?),
            position: self.u64()?,
            requested_size: self.u32()?,
            data_id: self.opt_u32()?,
        })
    }
    fn data_response(&mut self) -> Decoded<FormatDataResponse<'static>> {
        let error = self.bool()?;
        let data = self.bytes()?;
        if data.len() > MAX_CLIP_DATA {
            return Err(self.malformed("clipboard data too long"));
        }
        Ok(if error { FormatDataResponse::new_error() } else { FormatDataResponse::new_data(data) })
    }
    fn file_response(&mut self) -> Decoded<FileContentsResponse<'static>> {
        let error = self.bool()?;
        let stream = self.u32()?;
        let data = self.bytes()?;
        if data.len() > MAX_CLIP_DATA {
            return Err(self.malformed("file contents too long"));
        }
        Ok(if error { FileContentsResponse::new_error(stream) } else { FileContentsResponse::new_data_response(stream, data) })
    }
    fn locks(&mut self) -> Decoded<Vec<u32>> {
        let count = self.count(4)?;
        if count > MAX_LOCKS {
            return Err(self.malformed("too many locks"));
        }
        (0..count).map(|_| self.u32()).collect()
    }
    fn sound_error(&mut self) -> Decoded<SoundError> {
        Ok(match self.u8()? {
            0 => SoundError::NoDevice,
            1 => SoundError::Lost,
            2 => SoundError::UnsupportedFormat,
            3 => SoundError::Unsupported,
            4 => SoundError::Os { context: "the user agent's sound capture", code: self.i32()? },
            5 => SoundError::NotReady,
            _ => return Err(self.malformed("an unknown sound error")),
        })
    }
    fn sound_format(&mut self) -> Decoded<LoopbackFormat> {
        let sample_rate = self.u32()?;
        let channels = self.u16()?;
        let sample = match self.u8()? {
            0 => SampleType::F32,
            1 => SampleType::I16,
            2 => SampleType::I24,
            3 => SampleType::I32,
            _ => return Err(self.malformed("an unknown sample type")),
        };
        let channel_mask = self.u32()?;
        if channels == 0 || !(8_000..=384_000).contains(&sample_rate) {
            return Err(self.malformed("a sound format out of range"));
        }
        Ok(LoopbackFormat { sample_rate, channels, sample, channel_mask })
    }
    fn clip_call(&mut self, kind: u8) -> Decoded<ClipCall> {
        use self::kind::*;
        Ok(match kind {
            CLIP_START => ClipCall::Start,
            CLIP_STOP => ClipCall::Stop,
            CLIP_READY => ClipCall::Ready,
            CLIP_REQUEST_FORMAT_LIST => ClipCall::RequestFormatList,
            CLIP_FORMAT_LIST_RESPONSE => ClipCall::FormatListResponse(self.bool()?),
            CLIP_CAPABILITIES => ClipCall::Capabilities(self.u32()?),
            CLIP_REMOTE_COPY => ClipCall::RemoteCopy(self.formats()?),
            CLIP_DATA_REQUEST => ClipCall::FormatDataRequest(self.u32()?),
            CLIP_DATA_RESPONSE => ClipCall::FormatDataResponse(self.data_response()?),
            CLIP_FILE_REQUEST => ClipCall::FileContentsRequest(self.file_request()?),
            CLIP_FILE_RESPONSE => ClipCall::FileContentsResponse(self.file_response()?),
            CLIP_LOCK => ClipCall::Lock(self.u32()?),
            CLIP_UNLOCK => ClipCall::Unlock(self.u32()?),
            CLIP_REMOTE_FILES => {
                let clip_data_id = self.opt_u32()?;
                ClipCall::RemoteFileList { files: self.files()?, clip_data_id }
            }
            CLIP_LOCKS_CLEARED => ClipCall::LocksCleared(self.locks()?),
            CLIP_LOCKS_EXPIRED => ClipCall::LocksExpired(self.locks()?),
            _ => return Err(LinkError::UnknownKind(kind)),
        })
    }
    fn clip_notice(&mut self, kind: u8) -> Decoded<ClipNotice> {
        use self::kind::*;
        Ok(match kind {
            CLIP_OFFER => ClipNotice::InitiateCopy(self.formats()?),
            CLIP_DATA => ClipNotice::FormatData(self.data_response()?),
            CLIP_PASTE => ClipNotice::InitiatePaste(self.u32()?),
            CLIP_FILE_REQUEST_TO_CLIENT => ClipNotice::FileContentsRequest(self.file_request()?),
            CLIP_FILE_RESPONSE_TO_CLIENT => ClipNotice::FileContentsResponse(self.file_response()?),
            CLIP_OFFER_FILES => ClipNotice::InitiateFileCopy(self.files()?),
            CLIP_FAILED => ClipNotice::Failed,
            _ => return Err(LinkError::UnknownKind(kind)),
        })
    }
    fn sound_notice(&mut self, kind: u8) -> Decoded<SoundNotice> {
        use self::kind::*;
        Ok(match kind {
            SOUND_PACKET => {
                let flags = self.u8()?;
                if flags > 3 {
                    return Err(self.malformed("unknown sound packet flags"));
                }
                let age = self.opt_u64()?.map(Duration::from_micros);
                let data = self.bytes()?;
                if data.len() > MAX_SOUND_PACKET {
                    return Err(self.malformed("a sound packet too long"));
                }
                SoundNotice::Packet(Packet { data, silent: flags & 1 != 0, discontinuity: flags & 2 != 0, age })
            }
            SOUND_DEVICE_CHANGED => SoundNotice::DeviceChanged,
            SOUND_ENDED => SoundNotice::Ended(self.sound_error()?),
            _ => return Err(LinkError::UnknownKind(kind)),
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
            SOUND_OPEN => Request::SoundOpen { stream: self.u32()? },
            SOUND_CLOSE => Request::SoundClose { stream: self.u32()? },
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
            SOUND_OPENED => Answer::SoundOpened(self.sound_format()?),
            SOUND_FAILED => Answer::SoundFailed(self.sound_error()?),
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
        PRIMARY_OUTPUT..=CLOSE | SOUND_OPEN | SOUND_CLOSE => {
            let id = input.u32()?;
            Message::Request { id, request: input.request(kind)? }
        }
        OUTPUT..=IO_FAILED | SOUND_OPENED | SOUND_FAILED => {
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
        CLIP_START..=CLIP_LOCKS_EXPIRED => {
            let share = input.u32()?;
            Message::ClipToAgent { share, call: input.clip_call(kind)? }
        }
        CLIP_OFFER..=CLIP_FAILED => {
            let share = input.u32()?;
            Message::ClipToService { share, notice: input.clip_notice(kind)? }
        }
        SOUND_PACKET..=SOUND_ENDED => {
            let stream = input.u32()?;
            Message::Sound { stream, notice: input.sound_notice(kind)? }
        }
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
            request(31, Request::SoundOpen { stream: 3 }),
            request(32, Request::SoundClose { stream: 3 }),
            answer(33, Answer::SoundOpened(LoopbackFormat { sample_rate: 48_000, channels: 2, sample: SampleType::F32, channel_mask: 3 })),
            answer(34, Answer::SoundFailed(SoundError::Os { context: "x", code: -7 })),
            answer(35, Answer::SoundFailed(SoundError::NotReady)),
            Message::Sound {
                stream: 3,
                notice: SoundNotice::Packet(Packet { data: vec![1, 2, 3, 4], silent: false, discontinuity: true, age: Some(Duration::from_micros(1500)) }),
            },
            Message::Sound { stream: 3, notice: SoundNotice::DeviceChanged },
            Message::Sound { stream: 3, notice: SoundNotice::Ended(SoundError::Lost) },
        ];
        let formats = vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT), ClipboardFormat::new(ClipboardFormatId(0xC0F1)).with_name(ClipboardFormatName::FILE_LIST)];
        let files = || {
            vec![
                FileDescriptor::new("Grüße.txt").with_file_size(12).with_last_write_time(99).with_attributes(ClipboardFileAttributes::ARCHIVE),
                FileDescriptor::new("b.bin").with_relative_path("folder\\sub"),
            ]
        };
        let file_request = || FileContentsRequest {
            stream_id: 5,
            index: 1,
            flags: FileContentsFlags::RANGE,
            position: 1 << 33,
            requested_size: 65536,
            data_id: Some(2),
        };
        for call in [
            ClipCall::Start,
            ClipCall::Stop,
            ClipCall::Ready,
            ClipCall::RequestFormatList,
            ClipCall::FormatListResponse(true),
            ClipCall::Capabilities(0x3E),
            ClipCall::RemoteCopy(formats.clone()),
            ClipCall::FormatDataRequest(13),
            ClipCall::FormatDataResponse(FormatDataResponse::new_data(vec![1, 0, 0, 0])),
            ClipCall::FileContentsRequest(file_request()),
            ClipCall::FileContentsResponse(FileContentsResponse::new_data_response(5, vec![9; 10])),
            ClipCall::Lock(2),
            ClipCall::Unlock(2),
            ClipCall::RemoteFileList { files: files(), clip_data_id: Some(2) },
            ClipCall::LocksCleared(vec![1, 2]),
            ClipCall::LocksExpired(vec![3]),
        ] {
            all.push(Message::ClipToAgent { share: 7, call });
        }
        for notice in [
            ClipNotice::InitiateCopy(formats.clone()),
            ClipNotice::FormatData(FormatDataResponse::new_error()),
            ClipNotice::InitiatePaste(13),
            ClipNotice::FileContentsRequest(file_request()),
            ClipNotice::FileContentsResponse(FileContentsResponse::new_error(5)),
            ClipNotice::InitiateFileCopy(files()),
            ClipNotice::Failed,
        ] {
            all.push(Message::ClipToService { share: 7, notice });
        }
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
        // 60 and 79 were kept for the clipboard and the sound before version 3 used 60 to 96.
        for kind in [0u8, 3, 9, 24, 41, 53, 59, 76, 79, 87, 89, 97, 255] {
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
    fn clipboard_contents_and_file_names_survive_the_round_trip() {
        let files = vec![FileDescriptor::new("Grüße.txt").with_file_size(12).with_relative_path("a\\b")];
        let bytes = encode(&Message::ClipToService { share: 9, notice: ClipNotice::InitiateFileCopy(files.clone()) });
        let Message::ClipToService { share: 9, notice: ClipNotice::InitiateFileCopy(back) } = read_message(&mut &bytes[..]).unwrap() else {
            panic!("a file list")
        };
        assert_eq!(back, files);
        let request = FileContentsRequest { stream_id: 1, index: 0, flags: FileContentsFlags::SIZE, position: 0, requested_size: 8, data_id: None };
        let bytes = encode(&Message::ClipToAgent { share: 2, call: ClipCall::FileContentsRequest(request.clone()) });
        let Message::ClipToAgent { share: 2, call: ClipCall::FileContentsRequest(back) } = read_message(&mut &bytes[..]).unwrap() else {
            panic!("a file request")
        };
        assert_eq!(back, request);
        let bytes = encode(&Message::ClipToAgent { share: 2, call: ClipCall::FormatDataResponse(FormatDataResponse::new_data(vec![7; 3])) });
        let Message::ClipToAgent { call: ClipCall::FormatDataResponse(back), .. } = read_message(&mut &bytes[..]).unwrap() else { panic!("data") };
        assert_eq!((back.is_error(), back.data()), (false, &[7u8; 3][..]));
    }

    #[test]
    fn clipboard_lists_and_data_over_their_limits_are_refused_and_do_not_fit() {
        // A format name over its limit.
        let long = "x".repeat(MAX_FORMAT_NAME + 1);
        let bytes = encode(&Message::ClipToService {
            share: 1,
            notice: ClipNotice::InitiateCopy(vec![ClipboardFormat::new(ClipboardFormatId(0xC001)).with_name(ClipboardFormatName::new(long))]),
        });
        assert!(matches!(read_message(&mut &bytes[..]), Err(LinkError::Malformed { kind: kind::CLIP_OFFER, .. })));
        assert!(!fits(&bytes), "the sender sees that it would be refused");
        // A file name over its limit.
        let bytes = encode(&Message::ClipToAgent {
            share: 1,
            call: ClipCall::RemoteFileList { files: vec![FileDescriptor::new("n".repeat(MAX_FILE_NAME + 1))], clip_data_id: None },
        });
        assert!(matches!(read_message(&mut &bytes[..]), Err(LinkError::Malformed { kind: kind::CLIP_REMOTE_FILES, .. })));
        assert!(!fits(&bytes));
        // Data over its limit: refused from the header, before the body is read.
        let mut header = Vec::from(u32::try_from(MAX_CLIP_DATA + 64).unwrap().to_le_bytes());
        header.push(kind::CLIP_DATA);
        assert!(matches!(read_message(&mut &header[..]), Err(LinkError::Oversized { kind: kind::CLIP_DATA, .. })));
        let big = encode(&Message::ClipToService { share: 1, notice: ClipNotice::FormatData(FormatDataResponse::new_data(vec![0; MAX_CLIP_DATA + 1])) });
        assert!(!fits(&big));
        let small = encode(&Message::ClipToService { share: 1, notice: ClipNotice::FormatData(FormatDataResponse::new_data(vec![0; 16])) });
        assert!(fits(&small));
        // A sound packet with flags that do not exist.
        let mut bytes = encode(&Message::Sound { stream: 1, notice: SoundNotice::Packet(Packet { data: vec![0; 4], silent: true, discontinuity: false, age: None }) });
        bytes[HEADER + 4] = 4;
        assert!(matches!(read_message(&mut &bytes[..]), Err(LinkError::Malformed { kind: kind::SOUND_PACKET, .. })));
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
