//! A frame's header (server to client, one stream per frame, from task 9): its number, graphics
//! epoch, codec, flags, capture time, surface, regions, and the length of the access unit that
//! follows it on the stream.

use bytes::{Buf, BufMut, BytesMut};

use crate::{Message, WireError};

/// The largest access unit, as on the agent link.
pub const MAX_ACCESS_UNIT: usize = 32 * 1024 * 1024;
/// The most regions a frame names.
pub const MAX_REGIONS: usize = 256;

/// Number, epoch, codec, flags, capture time, surface, region count, length.
const FIXED: usize = 8 + 4 + 1 + 1 + 8 + 2 + 2 + 4;
/// Where the region count is.
const COUNT_AT: usize = 8 + 4 + 1 + 1 + 8 + 2;
const REGION: usize = 2 * 4 + 1 + 1;

/// The codec of an access unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Avc420,
}

impl Codec {
    fn byte(self) -> u8 {
        match self {
            Self::Avc420 => 1,
        }
    }

    fn from_byte(byte: u8) -> Result<Self, WireError> {
        match byte {
            1 => Ok(Self::Avc420),
            _ => Err(WireError::Malformed { what: "a frame's codec" }),
        }
    }
}

/// A frame's flags. Bits this build does not know are dropped when read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameFlags(u8);

impl FrameFlags {
    /// A key frame.
    pub const KEY: Self = Self(1);
    /// The sharp pass over still parts.
    pub const SHARP: Self = Self(2);
    /// The first frame after the picture restarted.
    pub const RESTART: Self = Self(4);
    const KNOWN: u8 = Self::KEY.0 | Self::SHARP.0 | Self::RESTART.0;

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn from_wire(bits: u8) -> Self {
        Self(bits & Self::KNOWN)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// A changed rectangle (inclusive) and how it was encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub left: u16,
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
    pub qp: u8,
    pub quality: u8,
}

/// The header that starts a frame stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    pub number: u64,
    /// How many graphics resets came before this frame.
    pub epoch: u32,
    pub codec: Codec,
    pub flags: FrameFlags,
    /// When the picture was captured, in microseconds of the server's clock.
    pub capture_us: u64,
    pub surface: u16,
    pub regions: Vec<Region>,
    /// The length of the access unit after the header.
    pub length: u32,
}

impl Message for FrameHeader {
    const NAME: &'static str = "a frame header";

    /// The caller keeps the regions within [`MAX_REGIONS`] and the length within
    /// [`MAX_ACCESS_UNIT`]; the receiver refuses more.
    fn encode(&self, dst: &mut BytesMut) {
        dst.reserve(FIXED + REGION * self.regions.len());
        dst.put_u64(self.number);
        dst.put_u32(self.epoch);
        dst.put_u8(self.codec.byte());
        dst.put_u8(self.flags.bits());
        dst.put_u64(self.capture_us);
        dst.put_u16(self.surface);
        dst.put_u16(u16::try_from(self.regions.len()).unwrap_or(u16::MAX));
        for r in &self.regions {
            dst.put_u16(r.left);
            dst.put_u16(r.top);
            dst.put_u16(r.right);
            dst.put_u16(r.bottom);
            dst.put_u8(r.qp);
            dst.put_u8(r.quality);
        }
        dst.put_u32(self.length);
    }

    fn decode(src: &mut BytesMut) -> Result<Option<Self>, WireError> {
        if src.len() < COUNT_AT + 2 {
            return Ok(None);
        }
        let count = usize::from(u16::from_be_bytes([src[COUNT_AT], src[COUNT_AT + 1]]));
        if count > MAX_REGIONS {
            return Err(WireError::Oversized { what: "a frame's regions", size: count, limit: MAX_REGIONS });
        }
        let total = FIXED + REGION * count;
        if src.len() < total {
            return Ok(None);
        }
        let mut b = src.split_to(total);
        let number = b.get_u64();
        let epoch = b.get_u32();
        let codec = Codec::from_byte(b.get_u8())?;
        let flags = FrameFlags::from_wire(b.get_u8());
        let capture_us = b.get_u64();
        let surface = b.get_u16();
        b.advance(2);
        let mut regions = Vec::with_capacity(count);
        for _ in 0..count {
            let region = Region { left: b.get_u16(), top: b.get_u16(), right: b.get_u16(), bottom: b.get_u16(), qp: b.get_u8(), quality: b.get_u8() };
            if region.right < region.left || region.bottom < region.top {
                return Err(WireError::Malformed { what: "a frame's region" });
            }
            regions.push(region);
        }
        let length = b.get_u32();
        if length == 0 {
            return Err(WireError::Malformed { what: "a frame without an access unit" });
        }
        if length as usize > MAX_ACCESS_UNIT {
            return Err(WireError::Oversized { what: "an access unit", size: length as usize, limit: MAX_ACCESS_UNIT });
        }
        Ok(Some(Self { number, epoch, codec, flags, capture_us, surface, regions, length }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::decode_all;

    fn header() -> FrameHeader {
        FrameHeader {
            number: 1 << 40,
            epoch: 3,
            codec: Codec::Avc420,
            flags: FrameFlags::KEY.with(FrameFlags::RESTART),
            capture_us: 123_456_789,
            surface: 2,
            regions: vec![
                Region { left: 0, top: 0, right: 2559, bottom: 1599, qp: 22, quality: 100 },
                Region { left: 10, top: 20, right: 10, bottom: 20, qp: 40, quality: 60 },
            ],
            length: 65_536,
        }
    }

    #[test]
    fn a_frame_header_reads_back() {
        let h = header();
        assert_eq!(decode_all::<FrameHeader>(&h.to_bytes()).unwrap(), vec![h]);
        let bare = FrameHeader { regions: Vec::new(), flags: FrameFlags::empty(), length: MAX_ACCESS_UNIT as u32, ..header() };
        assert_eq!(decode_all::<FrameHeader>(&bare.to_bytes()).unwrap(), vec![bare]);
    }

    #[test]
    fn an_oversized_or_truncated_message_is_refused() {
        let too_long = FrameHeader { length: MAX_ACCESS_UNIT as u32 + 1, ..header() };
        assert!(matches!(decode_all::<FrameHeader>(&too_long.to_bytes()), Err(WireError::Oversized { .. })));
        // Too many regions is refused as soon as their count is there.
        let many = FrameHeader { regions: vec![Region { left: 0, top: 0, right: 0, bottom: 0, qp: 0, quality: 0 }; MAX_REGIONS + 1], ..header() };
        let bytes = many.to_bytes();
        let mut start = BytesMut::from(&bytes[..COUNT_AT + 2]);
        assert!(matches!(FrameHeader::decode(&mut start), Err(WireError::Oversized { .. })));
        let bytes = header().to_bytes();
        for cut in [1, COUNT_AT + 2, bytes.len() - 1] {
            assert!(matches!(decode_all::<FrameHeader>(&bytes[..cut]), Err(WireError::Truncated { .. })), "cut at {cut}");
        }
    }

    #[test]
    fn a_bad_codec_region_or_empty_frame_is_malformed() {
        let mut bytes = header().to_bytes();
        bytes[12] = 9;
        assert!(matches!(FrameHeader::decode(&mut bytes), Err(WireError::Malformed { .. })));
        let backwards = FrameHeader { regions: vec![Region { left: 5, top: 0, right: 4, bottom: 0, qp: 0, quality: 0 }], ..header() };
        assert!(matches!(FrameHeader::decode(&mut backwards.to_bytes()), Err(WireError::Malformed { .. })));
        let empty = FrameHeader { length: 0, ..header() };
        assert!(matches!(FrameHeader::decode(&mut empty.to_bytes()), Err(WireError::Malformed { .. })));
    }

    #[test]
    fn an_unknown_flag_is_ignored() {
        let mut bytes = header().to_bytes();
        bytes[13] |= 0x80;
        assert_eq!(FrameHeader::decode(&mut bytes).unwrap().unwrap().flags, FrameFlags::KEY.with(FrameFlags::RESTART));
    }
}
