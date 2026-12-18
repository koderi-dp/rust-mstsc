//! Input: the client's keyboard and mouse, as the fast-path input events IronRDP already encodes
//! ([MS-RDPBCGR] 2.2.8.1.2.2), one or more back to back in a message with its length. This crate
//! does not look inside them; the server decodes them with `ironrdp-pdu`.

use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::{Message, WireError};

/// The largest message's events (a fast-path event is at most 7 bytes; a batch of the window's
/// input is a few of them).
pub const MAX_INPUT: usize = 1024;

/// One message of the input stream: encoded fast-path input events.
#[derive(Clone, PartialEq, Eq)]
pub struct InputMessage {
    pub events: Bytes,
}

/// Only the size: the events are key strokes.
impl std::fmt::Debug for InputMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputMessage").field("bytes", &self.events.len()).finish()
    }
}

impl Message for InputMessage {
    const NAME: &'static str = "an input message";

    /// The caller keeps `events` within [`MAX_INPUT`] (and not empty); the receiver refuses more.
    fn encode(&self, dst: &mut BytesMut) {
        dst.reserve(2 + self.events.len());
        dst.put_u16(u16::try_from(self.events.len()).unwrap_or(u16::MAX));
        dst.put_slice(&self.events);
    }

    fn decode(src: &mut BytesMut) -> Result<Option<Self>, WireError> {
        if src.len() < 2 {
            return Ok(None);
        }
        let length = usize::from(u16::from_be_bytes([src[0], src[1]]));
        if length > MAX_INPUT {
            return Err(WireError::Oversized { what: Self::NAME, size: length, limit: MAX_INPUT });
        }
        if length == 0 {
            return Err(WireError::Malformed { what: "an empty input message" });
        }
        if src.len() < 2 + length {
            return Ok(None);
        }
        src.advance(2);
        Ok(Some(Self { events: src.split_to(length).freeze() }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::decode_all;

    #[test]
    fn input_messages_read_back_in_order() {
        let messages = vec![
            InputMessage { events: Bytes::from_static(&[0x00, 0x1E]) },
            InputMessage { events: Bytes::from_static(&[0x01, 0x1E, 0x80, 0x08, 0x00, 0x10, 0x00, 0x20, 0x00]) },
            InputMessage { events: Bytes::from(vec![7; MAX_INPUT]) },
        ];
        let mut bytes = BytesMut::new();
        for m in &messages {
            m.encode(&mut bytes);
        }
        assert_eq!(decode_all::<InputMessage>(&bytes).unwrap(), messages);
    }

    #[test]
    fn an_oversized_or_truncated_message_is_refused() {
        let mut big = BytesMut::new();
        big.put_u16(u16::try_from(MAX_INPUT + 1).unwrap());
        assert!(matches!(InputMessage::decode(&mut big), Err(WireError::Oversized { .. })), "refused before its events arrive");
        let mut empty = BytesMut::new();
        empty.put_u16(0);
        assert!(matches!(InputMessage::decode(&mut empty), Err(WireError::Malformed { .. })));
        let bytes = InputMessage { events: Bytes::from_static(&[0x00, 0x1E]) }.to_bytes();
        for cut in 1..bytes.len() {
            assert!(matches!(decode_all::<InputMessage>(&bytes[..cut]), Err(WireError::Truncated { .. })), "cut at {cut}");
        }
    }

    #[test]
    fn the_debug_text_shows_no_content() {
        let message = InputMessage { events: Bytes::from_static(&[0x00, 0x2A, 0x01, 0x2A]) };
        let text = format!("{message:?}");
        assert_eq!(text, "InputMessage { bytes: 4 }");
    }
}
