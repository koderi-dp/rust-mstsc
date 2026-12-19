//! The hello: each side's version, features and codecs, sent once each way after the logon.

use bytes::{Buf, BufMut, BytesMut};

use crate::{Message, WireError};

/// The largest hello accepted (its length prefix included). A later version may add fields after
/// the ones read here; they are skipped.
pub const MAX_HELLO: usize = 256;

/// The fields this version reads: version, features, codecs.
const BODY: usize = 2 + 4 + 4;

/// What a side can do beside RDP. Bits this build does not know are dropped when read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Features(u32);

impl Features {
    /// Keyboard and mouse on the input stream.
    pub const OWN_INPUT: Self = Self(1);
    /// The picture on frame streams (from task 9).
    pub const OWN_FRAMES: Self = Self(2);
    const KNOWN: u32 = Self::OWN_INPUT.0 | Self::OWN_FRAMES.0;

    pub const fn empty() -> Self {
        Self(0)
    }

    /// From the wire: unknown bits are ignored.
    pub const fn from_wire(bits: u32) -> Self {
        Self(bits & Self::KNOWN)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

/// The codecs a client decodes on frame streams. Bits this build does not know are dropped when
/// read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Codecs(u32);

impl Codecs {
    /// H.264, AVC420.
    pub const AVC420: Self = Self(1);
    const KNOWN: u32 = Self::AVC420.0;

    pub const fn empty() -> Self {
        Self(0)
    }

    /// From the wire: unknown bits are ignored.
    pub const fn from_wire(bits: u32) -> Self {
        Self(bits & Self::KNOWN)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

/// One side's hello.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hello {
    /// The highest version the side speaks (1 or more).
    pub version: u16,
    pub features: Features,
    pub codecs: Codecs,
}

impl Hello {
    /// This build's hello with `features` and `codecs`.
    pub const fn ours(features: Features, codecs: Codecs) -> Self {
        Self { version: crate::VERSION, features, codecs }
    }
}

/// What two hellos agree on: the lower version, and what both sides offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Agreement {
    pub version: u16,
    pub features: Features,
    pub codecs: Codecs,
}

/// What `ours` and `theirs` agree on.
pub fn agree(ours: &Hello, theirs: &Hello) -> Agreement {
    Agreement {
        version: ours.version.min(theirs.version),
        features: ours.features.intersection(theirs.features),
        codecs: ours.codecs.intersection(theirs.codecs),
    }
}

impl Message for Hello {
    const NAME: &'static str = "a hello";

    fn encode(&self, dst: &mut BytesMut) {
        dst.reserve(2 + BODY);
        dst.put_u16(BODY as u16);
        dst.put_u16(self.version);
        dst.put_u32(self.features.bits());
        dst.put_u32(self.codecs.bits());
    }

    fn decode(src: &mut BytesMut) -> Result<Option<Self>, WireError> {
        if src.len() < 2 {
            return Ok(None);
        }
        let length = usize::from(u16::from_be_bytes([src[0], src[1]]));
        if 2 + length > MAX_HELLO {
            return Err(WireError::Oversized { what: Self::NAME, size: 2 + length, limit: MAX_HELLO });
        }
        if length < BODY {
            return Err(WireError::Malformed { what: Self::NAME });
        }
        if src.len() < 2 + length {
            return Ok(None);
        }
        src.advance(2);
        let mut body = src.split_to(length);
        let version = body.get_u16();
        if version == 0 {
            return Err(WireError::Malformed { what: "a hello's version" });
        }
        let features = Features::from_wire(body.get_u32());
        let codecs = Codecs::from_wire(body.get_u32());
        // Fields of a later version follow; this one does not read them.
        Ok(Some(Self { version, features, codecs }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::decode_all;

    #[test]
    fn a_hello_reads_back() {
        let hello = Hello::ours(Features::OWN_INPUT.with(Features::OWN_FRAMES), Codecs::AVC420);
        assert_eq!(decode_all::<Hello>(&hello.to_bytes()).unwrap(), vec![hello]);
        let bare = Hello::ours(Features::empty(), Codecs::empty());
        assert_eq!(decode_all::<Hello>(&bare.to_bytes()).unwrap(), vec![bare]);
    }

    #[test]
    fn a_hello_arrives_in_pieces() {
        let hello = Hello::ours(Features::OWN_INPUT, Codecs::AVC420);
        let bytes = hello.to_bytes();
        let mut src = BytesMut::new();
        for (i, byte) in bytes.iter().enumerate() {
            assert_eq!(Hello::decode(&mut src).unwrap(), None, "after {i} bytes");
            src.put_u8(*byte);
        }
        assert_eq!(Hello::decode(&mut src).unwrap(), Some(hello));
        assert!(src.is_empty());
    }

    #[test]
    fn an_unknown_feature_bit_is_ignored() {
        let mut src = BytesMut::new();
        src.put_u16(10);
        src.put_u16(1);
        src.put_u32(0x8000_0000 | Features::OWN_INPUT.bits() | 0x40);
        src.put_u32(0x10 | Codecs::AVC420.bits());
        let hello = Hello::decode(&mut src).unwrap().unwrap();
        assert_eq!(hello.features, Features::OWN_INPUT);
        assert_eq!(hello.codecs, Codecs::AVC420);
        let ours = Hello::ours(Features::OWN_INPUT.with(Features::OWN_FRAMES), Codecs::AVC420);
        assert_eq!(agree(&ours, &hello).features, Features::OWN_INPUT);
    }

    #[test]
    fn a_higher_version_falls_back_to_the_lower() {
        // A later version's hello, with a field this one does not know after the known ones.
        let mut src = BytesMut::new();
        src.put_u16(14);
        src.put_u16(7);
        src.put_u32(Features::OWN_INPUT.bits());
        src.put_u32(Codecs::AVC420.bits());
        src.put_u32(0xDEAD_BEEF);
        let theirs = Hello::decode(&mut src).unwrap().unwrap();
        assert!(src.is_empty(), "the unknown field is skipped");
        assert_eq!(theirs.version, 7);
        let ours = Hello::ours(Features::OWN_INPUT, Codecs::AVC420);
        let agreed = agree(&ours, &theirs);
        assert_eq!(agreed.version, crate::VERSION);
        assert_eq!(agree(&theirs, &ours).version, crate::VERSION, "either way round");
        assert!(agreed.features.contains(Features::OWN_INPUT));
    }

    #[test]
    fn only_what_both_offer_is_agreed() {
        let client = Hello::ours(Features::OWN_INPUT.with(Features::OWN_FRAMES), Codecs::AVC420);
        let server = Hello::ours(Features::OWN_INPUT, Codecs::empty());
        let agreed = agree(&client, &server);
        assert_eq!(agreed.features, Features::OWN_INPUT);
        assert_eq!(agreed.codecs, Codecs::empty());
        let without = Hello::ours(Features::empty(), Codecs::AVC420);
        assert!(!agree(&client, &without).features.contains(Features::OWN_INPUT));
    }

    #[test]
    fn an_oversized_short_or_versionless_hello_is_refused() {
        let mut big = BytesMut::new();
        big.put_u16(1000);
        assert!(matches!(Hello::decode(&mut big), Err(WireError::Oversized { .. })), "refused before its body arrives");
        let mut short = BytesMut::new();
        short.put_u16(4);
        short.put_u32(0);
        assert!(matches!(Hello::decode(&mut short), Err(WireError::Malformed { .. })));
        let mut zero = Hello::ours(Features::empty(), Codecs::empty()).to_bytes();
        zero[2] = 0;
        zero[3] = 0;
        assert!(matches!(Hello::decode(&mut zero), Err(WireError::Malformed { .. })));
        let bytes = Hello::ours(Features::OWN_INPUT, Codecs::AVC420).to_bytes();
        assert!(matches!(decode_all::<Hello>(&bytes[..bytes.len() - 1]), Err(WireError::Truncated { .. })));
    }
}
