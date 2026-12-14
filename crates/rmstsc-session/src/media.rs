//! What the session's graphics brought recently, for the window's connection-info panel: the
//! codecs of the last graphics frames, where their H.264 pictures were (GPU or memory), and the
//! H.264 decoder's bytes and time.
//!
//! Plain accounting, kept outside IronRDP: the graphics sink adapter records each completed frame
//! and the H.264 decoder wrapper ([`TimedDecoder`]) each picture it decoded. IronRDP's own per-frame
//! record (its `Frame done` debug line) is private to it; these numbers are measured the same way
//! (bytes passed to the decoder, time inside the decoder's calls) without changing it.
//!
//! "Recent" means the last [`RECENT`] frames and pictures, not a time span: an idle desktop sends
//! nothing, and its last frames still say what the server sends.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ironrdp_egfx::decode::{DecodeStatus, DecodedFrame, DecodedPicture, DecoderResult, H264Decoder, Yuv420Frame};

/// How many recent frames and decoded pictures are kept.
pub const RECENT: usize = 30;

/// A codec a graphics frame used ([MS-RDPEGFX] 2.2.2.1 codec ids, and RemoteFX Progressive).
/// Commands that paint without a codec (fills, copies, the cache) are not codecs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Avc420,
    Avc444,
    Avc444v2,
    Progressive,
    ClearCodec,
    RemoteFx,
    Planar,
    Uncompressed,
    Alpha,
}

impl Codec {
    /// In the order a label lists them: H.264 first.
    pub const ALL: [Codec; 9] = [
        Codec::Avc420,
        Codec::Avc444,
        Codec::Avc444v2,
        Codec::Progressive,
        Codec::ClearCodec,
        Codec::RemoteFx,
        Codec::Planar,
        Codec::Uncompressed,
        Codec::Alpha,
    ];

    pub fn is_h264(self) -> bool {
        matches!(self, Codec::Avc420 | Codec::Avc444 | Codec::Avc444v2)
    }

    fn bit(self) -> u16 {
        1 << (self as u16)
    }
}

/// A set of codecs.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct CodecSet(u16);

impl CodecSet {
    pub fn insert(&mut self, codec: Codec) {
        self.0 |= codec.bit();
    }

    pub fn remove(&mut self, codec: Codec) {
        self.0 &= !codec.bit();
    }

    pub fn contains(self, codec: Codec) -> bool {
        self.0 & codec.bit() != 0
    }

    pub fn union(self, other: CodecSet) -> CodecSet {
        CodecSet(self.0 | other.0)
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The codecs in the set, H.264 first.
    pub fn iter(self) -> impl Iterator<Item = Codec> {
        Codec::ALL.into_iter().filter(move |c| self.contains(*c))
    }

    pub fn has_h264(self) -> bool {
        self.iter().any(Codec::is_h264)
    }
}

impl fmt::Debug for CodecSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

impl FromIterator<Codec> for CodecSet {
    fn from_iter<I: IntoIterator<Item = Codec>>(iter: I) -> Self {
        let mut set = CodecSet::default();
        iter.into_iter().for_each(|c| set.insert(c));
        set
    }
}

/// One completed graphics frame of a connection composed by a graphics sink.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameRecord {
    pub codecs: CodecSet,
    /// H.264 pictures the sink got on the GPU, and as planes in memory.
    pub gpu_pictures: u32,
    pub plane_pictures: u32,
    /// H.264 pictures the decoder was given during the frame, their bytes and the time in the
    /// decoder's calls.
    pub decoded: u32,
    pub h264_bytes: u64,
    pub decode: Duration,
}

impl FrameRecord {
    /// The frame carried H.264.
    pub fn has_h264(&self) -> bool {
        self.codecs.has_h264() || self.decoded > 0
    }
}

/// One H.264 picture the decoder was given: its bytes and the time in the decoder's call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PictureRecord {
    pub bytes: u64,
    pub decode: Duration,
}

/// The recent frames and pictures, oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaSnapshot {
    /// Only with a graphics sink (GPU composition); IronRDP's own compositor reports no frames.
    pub frames: Vec<FrameRecord>,
    pub pictures: Vec<PictureRecord>,
}

/// Running totals of the decoder's work since the session started, kept across reconnects and
/// never trimmed, so a reader can take the difference over any span (the window's history takes
/// one per second).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeTotals {
    /// H.264 pictures the decoder was given, and the time in those calls.
    pub pictures: u64,
    pub picture_time: Duration,
    /// Completed graphics frames that carried H.264 (with a graphics sink), and the decoder time
    /// each was given (as [`FrameRecord::decode`]).
    pub h264_frames: u64,
    pub h264_frame_time: Duration,
}

#[derive(Debug, Default)]
struct Inner {
    frames: VecDeque<FrameRecord>,
    pictures: VecDeque<PictureRecord>,
    /// Decoded since the last completed frame.
    pending: (u32, u64, Duration),
    totals: DecodeTotals,
}

fn push<T>(ring: &mut VecDeque<T>, item: T) {
    if ring.len() == RECENT {
        ring.pop_front();
    }
    ring.push_back(item);
}

/// The session's recent graphics, shared with the window. Kept across reconnects.
#[derive(Clone, Default)]
pub struct SharedMedia(Arc<Mutex<Inner>>);

impl fmt::Debug for SharedMedia {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SharedMedia")
    }
}

impl SharedMedia {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The decoder was given a picture of `bytes` and spent `spent` on it.
    pub(crate) fn decoded(&self, bytes: usize, spent: Duration) {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        let mut inner = self.inner();
        push(&mut inner.pictures, PictureRecord { bytes, decode: spent });
        inner.totals.pictures = inner.totals.pictures.saturating_add(1);
        inner.totals.picture_time = inner.totals.picture_time.saturating_add(spent);
        let (count, total, time) = &mut inner.pending;
        *count = count.saturating_add(1);
        *total = total.saturating_add(bytes);
        *time = time.saturating_add(spent);
    }

    /// Decoder time that belongs to no new picture (a picture decoded asynchronously came out).
    pub(crate) fn spent(&self, spent: Duration) {
        let mut inner = self.inner();
        inner.pending.2 = inner.pending.2.saturating_add(spent);
    }

    /// A graphics frame completed; what was decoded since the last one is its own.
    pub(crate) fn frame_done(&self, mut frame: FrameRecord) {
        let mut inner = self.inner();
        let (decoded, bytes, decode) = std::mem::take(&mut inner.pending);
        frame.decoded = decoded;
        frame.h264_bytes = bytes;
        frame.decode = decode;
        if frame.has_h264() {
            inner.totals.h264_frames = inner.totals.h264_frames.saturating_add(1);
            inner.totals.h264_frame_time = inner.totals.h264_frame_time.saturating_add(decode);
        }
        push(&mut inner.frames, frame);
    }

    /// The running totals (see [`DecodeTotals`]).
    pub fn totals(&self) -> DecodeTotals {
        self.inner().totals
    }

    pub fn snapshot(&self) -> MediaSnapshot {
        let inner = self.inner();
        MediaSnapshot { frames: inner.frames.iter().copied().collect(), pictures: inner.pictures.iter().copied().collect() }
    }
}

/// An H.264 decoder that records into [`SharedMedia`] the bytes it is given and the time its calls
/// take, and otherwise does exactly what the decoder it wraps does.
///
/// Every method of [`H264Decoder`] is forwarded: one left to its default would change what the
/// pipeline does (YUV output, GPU pictures). When the pin of IronRDP moves, check the trait for
/// new methods.
pub(crate) struct TimedDecoder {
    inner: Box<dyn H264Decoder>,
    media: SharedMedia,
}

impl TimedDecoder {
    pub(crate) fn new(inner: Box<dyn H264Decoder>, media: SharedMedia) -> Self {
        Self { inner, media }
    }

    fn timed<T>(&mut self, bytes: usize, call: impl FnOnce(&mut dyn H264Decoder) -> T) -> T {
        let started = Instant::now();
        let result = call(self.inner.as_mut());
        self.media.decoded(bytes, started.elapsed());
        result
    }
}

impl H264Decoder for TimedDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        self.timed(data.len(), |d| d.decode(data))
    }

    fn submit(&mut self, data: &[u8]) -> DecoderResult<DecodeStatus> {
        self.timed(data.len(), |d| d.submit(data))
    }

    fn poll_decoded(&mut self) -> Option<DecoderResult<DecodedPicture>> {
        let started = Instant::now();
        let polled = self.inner.poll_decoded();
        if polled.is_some() {
            self.media.spent(started.elapsed());
        }
        polled
    }

    fn flush(&mut self) {
        self.inner.flush();
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        self.timed(data.len(), |d| d.decode_yuv420(data))
    }

    fn decode_yuv420_into(&mut self, data: &[u8], out: &mut Yuv420Frame) -> DecoderResult<()> {
        self.timed(data.len(), |d| d.decode_yuv420_into(data, out))
    }

    fn supports_yuv420(&self) -> bool {
        self.inner.supports_yuv420()
    }

    fn decode_picture(&mut self, data: &[u8]) -> DecoderResult<DecodedPicture> {
        self.timed(data.len(), |d| d.decode_picture(data))
    }

    fn supports_opaque_pictures(&self) -> bool {
        self.inner.supports_opaque_pictures()
    }

    fn wait_until_ready(&mut self) -> bool {
        self.inner.wait_until_ready()
    }

    fn reset(&mut self) {
        self.inner.reset();
    }

    fn discard_pending(&mut self) {
        self.inner.discard_pending();
    }
}

/// `factory`'s decoders, each wrapped in a [`TimedDecoder`] recording into `media`.
pub(crate) fn timed_factory(factory: ironrdp_client::h264::H264DecoderFactory, media: SharedMedia) -> ironrdp_client::h264::H264DecoderFactory {
    ironrdp_client::h264::H264DecoderFactory::new(move || {
        factory.create().map(|decoder| Box::new(TimedDecoder::new(decoder, media.clone())) as Box<dyn H264Decoder>)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_codec_set_lists_h264_first() {
        let set: CodecSet = [Codec::ClearCodec, Codec::Avc444v2, Codec::Avc420].into_iter().collect();
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![Codec::Avc420, Codec::Avc444v2, Codec::ClearCodec]);
        assert!(set.has_h264());
        let mut other: CodecSet = [Codec::Progressive, Codec::Uncompressed].into_iter().collect();
        assert!(!other.has_h264());
        other.remove(Codec::Uncompressed);
        assert_eq!(other.iter().collect::<Vec<_>>(), vec![Codec::Progressive]);
        assert!(CodecSet::default().is_empty());
        assert_eq!(set.union(other).iter().count(), 4);
    }

    #[test]
    fn a_frame_takes_what_was_decoded_since_the_last_one() {
        let media = SharedMedia::default();
        media.decoded(1_000, Duration::from_micros(300));
        media.decoded(500, Duration::from_micros(200));
        media.spent(Duration::from_micros(50));
        media.frame_done(FrameRecord { codecs: [Codec::Avc444v2].into_iter().collect(), gpu_pictures: 2, ..FrameRecord::default() });
        // A frame without H.264 gets nothing of the earlier frame's.
        media.frame_done(FrameRecord { codecs: [Codec::ClearCodec].into_iter().collect(), ..FrameRecord::default() });
        let snapshot = media.snapshot();
        assert_eq!(snapshot.frames.len(), 2);
        let first = snapshot.frames[0];
        assert_eq!((first.decoded, first.h264_bytes, first.decode, first.gpu_pictures), (2, 1_500, Duration::from_micros(550), 2));
        assert!(first.has_h264());
        assert_eq!((snapshot.frames[1].decoded, snapshot.frames[1].h264_bytes), (0, 0));
        assert!(!snapshot.frames[1].has_h264());
        assert_eq!(snapshot.pictures, vec![
            PictureRecord { bytes: 1_000, decode: Duration::from_micros(300) },
            PictureRecord { bytes: 500, decode: Duration::from_micros(200) },
        ]);
    }

    #[test]
    fn the_totals_grow_with_every_picture_and_h264_frame_and_are_never_trimmed() {
        let media = SharedMedia::default();
        assert_eq!(media.totals(), DecodeTotals::default());
        media.decoded(1_000, Duration::from_micros(300));
        media.decoded(500, Duration::from_micros(200));
        media.spent(Duration::from_micros(50));
        media.frame_done(FrameRecord { codecs: [Codec::Avc444v2].into_iter().collect(), gpu_pictures: 2, ..FrameRecord::default() });
        // Not H.264: not an H.264 frame.
        media.frame_done(FrameRecord { codecs: [Codec::ClearCodec].into_iter().collect(), ..FrameRecord::default() });
        assert_eq!(
            media.totals(),
            DecodeTotals {
                pictures: 2,
                picture_time: Duration::from_micros(500),
                h264_frames: 1,
                h264_frame_time: Duration::from_micros(550),
            }
        );
        // Unlike the recent frames, the totals keep everything.
        for _ in 0..(RECENT + 5) {
            media.decoded(10, Duration::from_micros(100));
            media.frame_done(FrameRecord::default());
        }
        let totals = media.totals();
        assert_eq!((totals.pictures, totals.h264_frames), (RECENT as u64 + 7, RECENT as u64 + 6));
        assert_eq!(totals.picture_time, Duration::from_micros(500 + 100 * (RECENT as u64 + 5)));
    }

    #[test]
    fn only_the_most_recent_frames_and_pictures_are_kept() {
        let media = SharedMedia::default();
        for i in 0..(RECENT as u64 + 5) {
            media.decoded(usize::try_from(i).unwrap(), Duration::ZERO);
            media.frame_done(FrameRecord::default());
        }
        let snapshot = media.snapshot();
        assert_eq!((snapshot.frames.len(), snapshot.pictures.len()), (RECENT, RECENT));
        // Oldest first: the first five are gone.
        assert_eq!(snapshot.pictures[0].bytes, 5);
        assert_eq!(snapshot.frames[RECENT - 1].h264_bytes, RECENT as u64 + 4);
    }

    /// A decoder that answers every question differently from the trait's defaults, so a method
    /// the wrapper does not forward shows.
    struct Fake {
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Fake {
        fn log(&self, call: &'static str) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl H264Decoder for Fake {
        fn decode(&mut self, _: &[u8]) -> DecoderResult<DecodedFrame> {
            self.log("decode");
            Err(ironrdp_egfx::decode::DecoderError::msg("fake"))
        }
        fn submit(&mut self, _: &[u8]) -> DecoderResult<DecodeStatus> {
            self.log("submit");
            Ok(DecodeStatus::Pending)
        }
        fn poll_decoded(&mut self) -> Option<DecoderResult<DecodedPicture>> {
            self.log("poll_decoded");
            Some(Err(ironrdp_egfx::decode::DecoderError::msg("fake")))
        }
        fn flush(&mut self) {
            self.log("flush");
        }
        fn decode_yuv420(&mut self, _: &[u8]) -> DecoderResult<Yuv420Frame> {
            self.log("decode_yuv420");
            Err(ironrdp_egfx::decode::DecoderError::msg("fake"))
        }
        fn decode_yuv420_into(&mut self, _: &[u8], _: &mut Yuv420Frame) -> DecoderResult<()> {
            self.log("decode_yuv420_into");
            Ok(())
        }
        fn supports_yuv420(&self) -> bool {
            true
        }
        fn decode_picture(&mut self, _: &[u8]) -> DecoderResult<DecodedPicture> {
            self.log("decode_picture");
            Err(ironrdp_egfx::decode::DecoderError::msg("fake"))
        }
        fn supports_opaque_pictures(&self) -> bool {
            true
        }
        fn wait_until_ready(&mut self) -> bool {
            self.log("wait_until_ready");
            false
        }
        fn reset(&mut self) {
            self.log("reset");
        }
        fn discard_pending(&mut self) {
            self.log("discard_pending");
        }
    }

    #[test]
    fn the_timed_decoder_forwards_every_call_and_records_the_bytes_it_is_given() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let media = SharedMedia::default();
        let mut d = TimedDecoder::new(Box::new(Fake { calls: calls.clone() }), media.clone());
        assert!(!d.wait_until_ready());
        assert!(d.supports_yuv420() && d.supports_opaque_pictures());
        assert!(d.decode(&[0; 10]).is_err());
        assert!(matches!(d.submit(&[0; 20]), Ok(DecodeStatus::Pending)));
        assert!(d.poll_decoded().is_some());
        d.flush();
        assert!(d.decode_yuv420(&[0; 30]).is_err());
        let mut out = Yuv420Frame::default();
        assert!(d.decode_yuv420_into(&[0; 40], &mut out).is_ok());
        assert!(d.decode_picture(&[0; 50]).is_err());
        d.reset();
        d.discard_pending();
        assert_eq!(*calls.lock().unwrap(), vec![
            "wait_until_ready",
            "decode",
            "submit",
            "poll_decoded",
            "flush",
            "decode_yuv420",
            "decode_yuv420_into",
            "decode_picture",
            "reset",
            "discard_pending",
        ]);
        let bytes: Vec<u64> = media.snapshot().pictures.iter().map(|p| p.bytes).collect();
        assert_eq!(bytes, vec![10, 20, 30, 40, 50]);
    }
}
