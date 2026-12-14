//! The agent link (plan 6 task 4): the service, in session 0, reaches the screen, the encoder and
//! the input of a Windows session through an agent that runs in that session.
//!
//! - [`protocol`]: the messages, length-prefixed and bounded per kind, with a version handshake.
//! - [`service_side`]: [`Agent`] and the implementations the service's core plugs in where plan 5
//!   used the machine's own: [`LinkedScreen`] ([`crate::ScreenAccess`], whose captures are
//!   [`crate::ScreenSource`]s), [`LinkedEncoder`] ([`crate::h264::ScreenEncoder`]) and
//!   [`LinkedInput`] ([`crate::InputSink`]).
//! - [`agent_side`]: [`AgentServer`], the loop in the agent that serves the protocol from a real
//!   [`crate::ScreenAccess`], the encoder `h264::open_encoder` picks, and an [`crate::InputSink`].
//! - [`user_service`] and [`user_agent`] (plan 6 task 8): the same for the user agent, which runs
//!   as the user logged on in the session and holds the clipboard and the sound.
//!   [`UserAgentLink`] gives the service [`LinkedClipboard`] ([`crate::ClipboardAccess`]) and
//!   [`LinkedSound`] ([`crate::SoundAccess`]); [`UserAgentServer`] serves them in the agent from
//!   plan 5's machine clipboard and loopback capture.
//!
//! The link runs over any pair of blocking byte streams ([`Streams`]): named pipes between the
//! processes (`rmstsc_platform::pipe`), or [`memory`] pipes in tests. Nothing here names an OS.
//!
//! The picture stays with the agent: what crosses the link is each frame's description, the
//! encoded H.264 the service asks for, and pixels only for the bitmap path. Input travels on its
//! own, never answered, so a key stroke does not wait behind a request for the next frame.

pub mod agent_side;
pub mod memory;
pub mod protocol;
pub mod service_side;
pub mod user_agent;
pub mod user_service;

#[cfg(test)]
pub(crate) mod tests;

use std::io::{self, Read, Write};

pub use agent_side::{AgentServer, EncoderFactory};
pub use protocol::LinkError;
pub use service_side::{Agent, AgentConnector, LinkedEncoder, LinkedInput, LinkedScreen, REQUEST_TIMEOUT};
pub use user_agent::UserAgentServer;
pub use user_service::{CLIPBOARD_CAPABILITIES, LinkedClipboard, LinkedSound, UserAgentLink};

/// The two directions of one connection: a reader and a writer that may be used on two threads at
/// once (a pipe end and its clone, or the two halves of an in-memory pipe).
pub struct Streams {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
}

impl Streams {
    pub fn new(reader: impl Read + Send + 'static, writer: impl Write + Send + 'static) -> Self {
        Self { reader: Box::new(reader), writer: Box::new(writer) }
    }
}

/// A link's error as an I/O error, for the interfaces that report those.
pub(crate) fn io_error(error: &LinkError) -> io::Error {
    let kind = match error {
        LinkError::TimedOut => io::ErrorKind::TimedOut,
        _ => io::ErrorKind::BrokenPipe,
    };
    io::Error::new(kind, error.to_string())
}
