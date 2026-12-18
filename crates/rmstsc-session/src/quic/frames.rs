//! The frames the server sends on streams of their own (plan 7, "A stream per frame"): each
//! frame stream carries a header ([`FrameHeader`]) and one H.264 access unit.
//!
//! The QUIC thread reads each stream whole and hands the frame, with the time its last byte
//! arrived, to a thread of this connection's own ("rmstsc-frames"), so decoding never holds up
//! the connection's acknowledgements. There the [`Reader`]:
//!
//! - shows frames in the order of their numbers, whatever order their streams finished in;
//! - keeps the graphics epoch rule: a frame belongs to the surface the server made as the
//!   `epoch`-th of the connection. Surfaces are made in RDP's graphics channel, which arrives on
//!   the session stream, so a frame of a newer epoch waits until that channel has made its
//!   surface, and one of an older epoch is dropped;
//! - decodes with a decoder from the same factory IronRDP's pipeline uses, and draws into the
//!   connection's sink as one whole frame, never between RDP's own start and end of a frame
//!   (`graphics_adapter::SharedAdapter`);
//! - reports each frame (shown or dropped, when it arrived, how long it took to decode) as
//!   feedback. A decode error asks for a key frame and shows nothing until one arrives.
//!
//! Nothing here logs a frame's content: only numbers, sizes and kinds.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use ironrdp_client::h264::H264DecoderFactory;
use ironrdp_egfx::decode::{DecodedPicture, H264Decoder};
use rmstsc_wire::{Feedback, FrameFlags, FrameHeader, FrameReport, MAX_ACCESS_UNIT, MAX_REGIONS, Message, WireError};

use crate::graphics_adapter::SharedAdapter;

/// The client's clock for feedback: microseconds since the first use.
pub(crate) fn clock_us(at: Instant) -> u64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    let base = *BASE.get_or_init(Instant::now);
    u64::try_from(at.saturating_duration_since(base).as_micros()).unwrap_or(u64::MAX)
}

/// One frame read whole from its stream.
pub(crate) struct Arrived {
    pub header: FrameHeader,
    pub data: Bytes,
    /// When its last byte arrived.
    pub arrived: Instant,
}

/// Where frames are drawn: the connection's sink, as far as the reader sees it.
pub(crate) trait FrameTarget {
    /// How many surfaces RDP's graphics channel has made on this connection.
    fn epoch(&self) -> u32;
    /// Draws `picture` as one whole frame with `header`'s regions; `false` when it could not.
    fn draw(&self, header: &FrameHeader, picture: &DecodedPicture) -> bool;
}

/// Makes the decoder, on the reader's thread.
pub(crate) type MakeDecoder = Box<dyn FnMut() -> Option<Box<dyn H264Decoder>> + Send>;

/// What a round of work gave.
#[derive(Debug, Default)]
pub(crate) struct Work {
    pub feedback: Vec<Feedback>,
    /// The next frame waits for RDP's graphics channel to make its surface.
    pub waiting: bool,
}

/// Orders, decodes and draws the frames of one connection. Pure apart from the decoder and the
/// target it is given.
pub(crate) struct Reader {
    make: MakeDecoder,
    decoder: Option<Box<dyn H264Decoder>>,
    /// The number of the next frame to show.
    next: u64,
    pending: BTreeMap<u64, Arrived>,
    /// A decode failed: nothing is shown until a key frame.
    awaiting_key: bool,
    /// The decoder could not be made (said once).
    no_decoder: bool,
}

impl Reader {
    /// Frames are numbered from 1 on each connection.
    pub(crate) fn new(make: MakeDecoder) -> Self {
        Self { make, decoder: None, next: 1, pending: BTreeMap::new(), awaiting_key: false, no_decoder: false }
    }

    /// A frame arrived; one already passed is ignored.
    pub(crate) fn arrive(&mut self, frame: Arrived) {
        if frame.header.number >= self.next {
            self.pending.insert(frame.header.number, frame);
        }
    }

    /// Shows what can be shown now, in order (with no target yet, nothing).
    pub(crate) fn work(&mut self, target: Option<&dyn FrameTarget>) -> Work {
        let mut work = Work::default();
        while let Some(frame) = self.pending.remove(&self.next) {
            let Some(target) = target else {
                self.pending.insert(frame.header.number, frame);
                work.waiting = true;
                break;
            };
            let epoch = target.epoch();
            if frame.header.epoch > epoch {
                self.pending.insert(frame.header.number, frame);
                work.waiting = true;
                break;
            }
            self.next += 1;
            let (shown, decode) = if frame.header.epoch < epoch {
                tracing::debug!(number = frame.header.number, epoch = frame.header.epoch, now = epoch, "a frame of an older graphics epoch is dropped");
                (false, Duration::ZERO)
            } else if self.awaiting_key && !frame.header.flags.contains(FrameFlags::KEY) {
                (false, Duration::ZERO)
            } else {
                let started = Instant::now();
                match self.decode(&frame.data) {
                    Some(picture) => {
                        self.awaiting_key = false;
                        let decode = started.elapsed();
                        (target.draw(&frame.header, &picture), decode)
                    }
                    None => {
                        if !self.awaiting_key {
                            work.feedback.push(Feedback::KeyFrameNeeded);
                        }
                        self.awaiting_key = true;
                        (false, started.elapsed())
                    }
                }
            };
            work.feedback.push(Feedback::Frame(FrameReport {
                number: frame.header.number,
                arrived_us: clock_us(frame.arrived),
                decode_us: u32::try_from(decode.as_micros()).unwrap_or(u32::MAX),
                shown,
            }));
        }
        work
    }

    /// The access unit's picture; `None` (the decoder reset) when it cannot be decoded.
    fn decode(&mut self, data: &[u8]) -> Option<DecodedPicture> {
        if self.decoder.is_none() && !self.no_decoder {
            self.decoder = (self.make)().and_then(|mut decoder| decoder.wait_until_ready().then_some(decoder));
            if self.decoder.is_none() {
                self.no_decoder = true;
                tracing::warn!("no H.264 decoder for the frame streams; their frames are not shown");
            }
        }
        let decoder = self.decoder.as_mut()?;
        let picture = if decoder.supports_opaque_pictures() {
            decoder.decode_picture(data)
        } else if decoder.supports_yuv420() {
            decoder.decode_yuv420(data).map(DecodedPicture::Yuv420)
        } else {
            decoder.decode(data).map(DecodedPicture::Rgba)
        };
        match picture {
            Ok(picture) => Some(picture),
            Err(error) => {
                tracing::debug!(%error, bytes = data.len(), "a frame could not be decoded; asking for a key frame");
                decoder.reset();
                None
            }
        }
    }
}

/// Each connection's shared sink adapter, as IronRDP's graphics pipeline makes them, numbered in
/// the order they were made.
#[derive(Clone, Default)]
pub(crate) struct SinkSlot(Arc<Mutex<(u64, Option<Arc<SharedAdapter>>)>>);

impl SinkSlot {
    /// IronRDP made the pipeline of a new connection.
    pub(crate) fn publish(&self, adapter: Arc<SharedAdapter>) {
        let mut slot = super::lock(&self.0);
        slot.0 += 1;
        slot.1 = Some(adapter);
    }

    /// How many adapters were made so far.
    pub(crate) fn generation(&self) -> u64 {
        super::lock(&self.0).0
    }

    /// The newest adapter, if it was made after the first `made` ones: a connection's adapter
    /// comes after its stream.
    fn made_after(&self, made: u64) -> Option<Arc<SharedAdapter>> {
        let slot = super::lock(&self.0);
        if slot.0 > made { slot.1.clone() } else { None }
    }
}

/// What the client needs to show frames from streams: the sinks IronRDP's pipeline makes, and
/// the decoders its pipeline uses.
#[derive(Clone)]
pub(crate) struct FrameSetup {
    pub decoders: H264DecoderFactory,
    pub sinks: SinkSlot,
}

/// How long the reader waits for more while a frame waits for its surface.
const EPOCH_POLL: Duration = Duration::from_millis(5);

/// The reader's thread for one connection: frames in from `frames`, feedback out to `feedback`,
/// until either side is gone. The connection's sink is the first adapter made after the first
/// `made` ones.
pub(crate) fn spawn_reader(
    setup: FrameSetup,
    made: u64,
    frames: std::sync::mpsc::Receiver<Arrived>,
    feedback: tokio::sync::mpsc::UnboundedSender<Feedback>,
) -> std::io::Result<()> {
    std::thread::Builder::new().name("rmstsc-frames".into()).spawn(move || {
        use std::sync::mpsc::RecvTimeoutError;
        let decoders = setup.decoders.clone();
        let mut reader = Reader::new(Box::new(move || decoders.create()));
        let mut waiting = false;
        loop {
            match frames.recv_timeout(if waiting { EPOCH_POLL } else { Duration::from_millis(200) }) {
                Ok(frame) => reader.arrive(frame),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            while let Ok(frame) = frames.try_recv() {
                reader.arrive(frame);
            }
            let target = setup.sinks.made_after(made);
            let work = reader.work(target.as_deref().map(|t| t as &dyn FrameTarget));
            waiting = work.waiting;
            if work.feedback.into_iter().any(|f| feedback.send(f).is_err()) {
                return;
            }
        }
    })?;
    Ok(())
}

/// The largest frame stream: a header with every region, and the largest access unit.
const MAX_FRAME_STREAM: usize = 64 + 16 * MAX_REGIONS + MAX_ACCESS_UNIT;

/// One frame stream (its kind byte already read), whole. `None`: the server gave it up (reset
/// the stream) or the connection went.
pub(crate) async fn read_frame(mut recv: quinn::RecvStream) -> Result<Option<Arrived>, WireError> {
    let body = match recv.read_to_end(MAX_FRAME_STREAM).await {
        Ok(body) => body,
        Err(quinn::ReadToEndError::TooLong) => {
            return Err(WireError::Oversized { what: "a frame stream", size: MAX_FRAME_STREAM + 1, limit: MAX_FRAME_STREAM });
        }
        Err(_) => return Ok(None),
    };
    let arrived = Instant::now();
    let mut buffer = BytesMut::from(&body[..]);
    let header = FrameHeader::decode(&mut buffer)?.ok_or(WireError::Truncated { what: "a frame header" })?;
    if buffer.len() != header.length as usize {
        return Err(WireError::Malformed { what: "a frame stream whose access unit is not its header's length" });
    }
    Ok(Some(Arrived { header, data: buffer.freeze(), arrived }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult};
    use rmstsc_wire::Codec;

    use super::*;

    /// A decoder whose picture is 4 x 4 pixels of the first byte; a first byte of 0xEE is an
    /// error. Counts its resets.
    struct Fake(Arc<Mutex<u32>>);

    impl H264Decoder for Fake {
        fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
            match data.first() {
                Some(0xEE) | None => Err(DecoderError::msg("broken")),
                Some(&tag) => Ok(DecodedFrame::new(vec![tag; 64], 4, 4)),
            }
        }
        fn reset(&mut self) {
            *self.0.lock().unwrap() += 1;
        }
    }

    /// Records the frames drawn by number; its epoch is set by the test.
    #[derive(Default)]
    struct Sink {
        epoch: Mutex<u32>,
        drawn: Mutex<Vec<u64>>,
    }

    impl FrameTarget for Sink {
        fn epoch(&self) -> u32 {
            *self.epoch.lock().unwrap()
        }
        fn draw(&self, header: &FrameHeader, _picture: &DecodedPicture) -> bool {
            self.drawn.lock().unwrap().push(header.number);
            true
        }
    }

    fn reader() -> (Reader, Arc<Mutex<u32>>) {
        let resets = Arc::new(Mutex::new(0));
        let r = resets.clone();
        (Reader::new(Box::new(move || Some(Box::new(Fake(r.clone())) as Box<dyn H264Decoder>))), resets)
    }

    fn frame(number: u64, epoch: u32, key: bool, tag: u8) -> Arrived {
        let header = FrameHeader {
            number,
            epoch,
            codec: Codec::Avc420,
            flags: if key { FrameFlags::KEY } else { FrameFlags::empty() },
            capture_us: 0,
            surface: 0,
            regions: Vec::new(),
            length: 1,
        };
        Arrived { header, data: Bytes::from(vec![tag]), arrived: Instant::now() }
    }

    fn shown(work: &Work) -> Vec<(u64, bool)> {
        work.feedback
            .iter()
            .filter_map(|f| match f {
                Feedback::Frame(r) => Some((r.number, r.shown)),
                Feedback::KeyFrameNeeded => None,
            })
            .collect()
    }

    #[test]
    fn frames_are_shown_in_order_when_streams_finish_out_of_order() {
        let (mut reader, _) = reader();
        let sink = Sink::default();
        reader.arrive(frame(3, 0, false, 3));
        reader.arrive(frame(2, 0, false, 2));
        assert!(shown(&reader.work(Some(&sink))).is_empty(), "frame 1 is not there yet");
        assert!(sink.drawn.lock().unwrap().is_empty());
        reader.arrive(frame(1, 0, true, 1));
        let work = reader.work(Some(&sink));
        assert_eq!(*sink.drawn.lock().unwrap(), vec![1, 2, 3]);
        assert_eq!(shown(&work), vec![(1, true), (2, true), (3, true)]);
        // A frame that comes again is not shown again.
        reader.arrive(frame(2, 0, false, 2));
        reader.arrive(frame(4, 0, false, 4));
        reader.work(Some(&sink));
        assert_eq!(*sink.drawn.lock().unwrap(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn nothing_is_shown_without_the_connections_sink() {
        let (mut reader, _) = reader();
        reader.arrive(frame(1, 0, true, 1));
        let work = reader.work(None);
        assert!(work.waiting && work.feedback.is_empty());
        let sink = Sink::default();
        assert_eq!(shown(&reader.work(Some(&sink))), vec![(1, true)]);
    }

    #[test]
    fn a_frame_of_an_older_epoch_is_dropped_and_one_of_a_newer_waits_for_the_reset() {
        let (mut reader, _) = reader();
        let sink = Sink::default();
        *sink.epoch.lock().unwrap() = 1;
        reader.arrive(frame(1, 1, true, 1));
        reader.arrive(frame(2, 0, false, 2));
        reader.arrive(frame(3, 2, true, 3));
        reader.arrive(frame(4, 2, false, 4));
        let work = reader.work(Some(&sink));
        assert_eq!(*sink.drawn.lock().unwrap(), vec![1], "the older epoch's frame is not drawn, the newer's waits");
        assert_eq!(shown(&work), vec![(1, true), (2, false)]);
        assert!(work.waiting);
        // RDP's channel made the new surface.
        *sink.epoch.lock().unwrap() = 2;
        let work = reader.work(Some(&sink));
        assert_eq!(*sink.drawn.lock().unwrap(), vec![1, 3, 4]);
        assert_eq!(shown(&work), vec![(3, true), (4, true)]);
        assert!(!work.waiting);
    }

    #[test]
    fn a_decode_error_asks_for_a_key_frame_and_nothing_wrong_is_shown() {
        let (mut reader, resets) = reader();
        let sink = Sink::default();
        reader.arrive(frame(1, 0, true, 1));
        reader.arrive(frame(2, 0, false, 0xEE));
        reader.arrive(frame(3, 0, false, 3));
        let work = reader.work(Some(&sink));
        assert_eq!(*sink.drawn.lock().unwrap(), vec![1], "nothing after the broken frame until a key frame");
        assert_eq!(shown(&work), vec![(1, true), (2, false), (3, false)]);
        assert_eq!(work.feedback.iter().filter(|f| matches!(f, Feedback::KeyFrameNeeded)).count(), 1, "asked once");
        assert_eq!(*resets.lock().unwrap(), 1, "the decoder starts over");
        reader.arrive(frame(4, 0, true, 4));
        reader.arrive(frame(5, 0, false, 5));
        let work = reader.work(Some(&sink));
        assert_eq!(*sink.drawn.lock().unwrap(), vec![1, 4, 5]);
        assert_eq!(shown(&work), vec![(4, true), (5, true)]);
    }
}
