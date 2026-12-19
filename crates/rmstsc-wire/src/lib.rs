//! The protocol beside RDP inside the own transport's QUIC connection (plan 7, "The protocol
//! beside RDP"): the message types, their encoding, their size limits and the version. Both the
//! client and the server use it. No I/O: a side reads a stream's bytes into a buffer and asks
//! [`Message::decode`] for the next message.
//!
//! Every unidirectional stream starts with one byte that names its kind ([`StreamKind`]), then
//! carries its messages back to back:
//!
//! | Stream | Direction | Messages |
//! |---|---|---|
//! | Hello | each way, once | one [`Hello`] |
//! | Input | client to server | [`InputMessage`]s, in order |
//! | Feedback | client to server | [`Feedback`] messages |
//! | Frame | server to client, one per frame | one [`FrameHeader`], then its access unit |
//!
//! All numbers are big-endian. A malformed or oversized message is an error ([`WireError`]); the
//! side that meets one ends the connection. A stream that ends inside a message is
//! [`WireError::Truncated`] ([`end_of_stream`]).
//!
//! The input stream carries key strokes: nothing here formats a message's content. The `Debug`
//! of an [`InputMessage`] shows only its size.

mod feedback;
mod frame;
mod hello;
mod input;

use bytes::BytesMut;

pub use feedback::{Feedback, FrameReport};
pub use frame::{Codec, FrameFlags, FrameHeader, MAX_ACCESS_UNIT, MAX_REGIONS, Region};
pub use hello::{Agreement, Codecs, Features, Hello, MAX_HELLO, agree};
pub use input::{InputMessage, MAX_INPUT};

/// The version of this protocol this build speaks. Two sides use the lower of their versions.
pub const VERSION: u16 = 1;

/// The kind of a unidirectional stream: its first byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Hello,
    Input,
    Feedback,
    Frame,
}

impl StreamKind {
    /// The byte on the wire.
    pub fn byte(self) -> u8 {
        match self {
            Self::Hello => 1,
            Self::Input => 2,
            Self::Feedback => 3,
            Self::Frame => 4,
        }
    }

    /// The kind a stream's first byte names.
    pub fn from_byte(byte: u8) -> Result<Self, WireError> {
        Ok(match byte {
            1 => Self::Hello,
            2 => Self::Input,
            3 => Self::Feedback,
            4 => Self::Frame,
            other => return Err(WireError::UnknownStream(other)),
        })
    }
}

/// Why bytes are not a message. Carries no content of the message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireError {
    /// A stream whose first byte names no kind.
    UnknownStream(u8),
    /// A message larger than its limit.
    Oversized { what: &'static str, size: usize, limit: usize },
    /// A stream that ended inside a message.
    Truncated { what: &'static str },
    /// A field with a value the protocol does not allow.
    Malformed { what: &'static str },
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownStream(byte) => write!(f, "a stream of unknown kind {byte}"),
            Self::Oversized { what, size, limit } => write!(f, "{what} of {size} bytes, more than {limit}"),
            Self::Truncated { what } => write!(f, "the stream ended inside {what}"),
            Self::Malformed { what } => write!(f, "malformed {what}"),
        }
    }
}

impl std::error::Error for WireError {}

/// A message of this protocol.
pub trait Message: Sized {
    /// What it is called in errors.
    const NAME: &'static str;

    /// Appends the encoded message to `dst`.
    fn encode(&self, dst: &mut BytesMut);

    /// The next message from the front of `src`, which is consumed; `None` while `src` holds only
    /// part of it (more of the stream must be read). A size over the limit is refused as soon as
    /// the size is known.
    fn decode(src: &mut BytesMut) -> Result<Option<Self>, WireError>;

    /// The message encoded on its own.
    fn to_bytes(&self) -> BytesMut {
        let mut out = BytesMut::new();
        self.encode(&mut out);
        out
    }
}

/// The stream ended: what is left of `src` must be nothing, or the last message was cut off.
pub fn end_of_stream<M: Message>(src: &BytesMut) -> Result<(), WireError> {
    if src.is_empty() { Ok(()) } else { Err(WireError::Truncated { what: M::NAME }) }
}

/// Every message of a whole stream's bytes (after its kind byte).
pub fn decode_all<M: Message>(bytes: &[u8]) -> Result<Vec<M>, WireError> {
    let mut src = BytesMut::from(bytes);
    let mut messages = Vec::new();
    while let Some(message) = M::decode(&mut src)? {
        messages.push(message);
    }
    end_of_stream::<M>(&src)?;
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_stream_kind_reads_back_and_others_are_refused() {
        for kind in [StreamKind::Hello, StreamKind::Input, StreamKind::Feedback, StreamKind::Frame] {
            assert_eq!(StreamKind::from_byte(kind.byte()), Ok(kind));
        }
        assert_eq!(StreamKind::from_byte(0), Err(WireError::UnknownStream(0)));
        assert_eq!(StreamKind::from_byte(200), Err(WireError::UnknownStream(200)));
    }
}
