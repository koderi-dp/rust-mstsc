//! Feedback (client to server, from task 9): per frame, when its last byte arrived, how long its
//! decode took and whether it was shown; and "I need a key frame".

use bytes::{Buf, BufMut, BytesMut};

use crate::{Message, WireError};

const FRAME: u8 = 1;
const KEY_FRAME_NEEDED: u8 = 2;
const REPORT: usize = 8 + 8 + 4 + 1;

/// What happened to one frame at the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameReport {
    pub number: u64,
    /// When its last byte arrived, in microseconds of the client's clock.
    pub arrived_us: u64,
    pub decode_us: u32,
    /// Shown, or dropped.
    pub shown: bool,
}

/// One feedback message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feedback {
    Frame(FrameReport),
    /// A decoder error, or a new decoder after a device loss.
    KeyFrameNeeded,
}

impl Message for Feedback {
    const NAME: &'static str = "a feedback message";

    fn encode(&self, dst: &mut BytesMut) {
        match self {
            Self::Frame(report) => {
                dst.reserve(1 + REPORT);
                dst.put_u8(FRAME);
                dst.put_u64(report.number);
                dst.put_u64(report.arrived_us);
                dst.put_u32(report.decode_us);
                dst.put_u8(u8::from(report.shown));
            }
            Self::KeyFrameNeeded => dst.put_u8(KEY_FRAME_NEEDED),
        }
    }

    fn decode(src: &mut BytesMut) -> Result<Option<Self>, WireError> {
        let Some(&tag) = src.first() else { return Ok(None) };
        match tag {
            KEY_FRAME_NEEDED => {
                src.advance(1);
                Ok(Some(Self::KeyFrameNeeded))
            }
            FRAME => {
                if src.len() < 1 + REPORT {
                    return Ok(None);
                }
                src.advance(1);
                let number = src.get_u64();
                let arrived_us = src.get_u64();
                let decode_us = src.get_u32();
                let shown = match src.get_u8() {
                    0 => false,
                    1 => true,
                    _ => return Err(WireError::Malformed { what: "a frame report's shown flag" }),
                };
                Ok(Some(Self::Frame(FrameReport { number, arrived_us, decode_us, shown })))
            }
            _ => Err(WireError::Malformed { what: "a feedback message's kind" }),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::decode_all;

    #[test]
    fn feedback_reads_back_in_order() {
        let messages = vec![
            Feedback::Frame(FrameReport { number: 7, arrived_us: 1_000_000, decode_us: 1500, shown: true }),
            Feedback::KeyFrameNeeded,
            Feedback::Frame(FrameReport { number: u64::MAX, arrived_us: 0, decode_us: u32::MAX, shown: false }),
        ];
        let mut bytes = BytesMut::new();
        for m in &messages {
            m.encode(&mut bytes);
        }
        assert_eq!(decode_all::<Feedback>(&bytes).unwrap(), messages);
    }

    #[test]
    fn a_truncated_or_unknown_message_is_refused() {
        let bytes = Feedback::Frame(FrameReport { number: 1, arrived_us: 2, decode_us: 3, shown: true }).to_bytes();
        assert!(matches!(decode_all::<Feedback>(&bytes[..bytes.len() - 1]), Err(WireError::Truncated { .. })));
        assert!(matches!(decode_all::<Feedback>(&[9]), Err(WireError::Malformed { .. })));
        let mut bad = bytes.clone();
        let last = bad.len() - 1;
        bad[last] = 2;
        assert!(matches!(decode_all::<Feedback>(&bad), Err(WireError::Malformed { .. })));
    }
}
