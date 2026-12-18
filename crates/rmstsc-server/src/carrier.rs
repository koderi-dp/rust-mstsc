//! How an encoded frame reaches the client (plan 7, "A frame carrier"): behind one interface, so
//! the capture thread asks the carrier whether the client has room and hands it each frame,
//! whichever way the frame goes.
//!
//! - [`EgfxCarrier`]: RDP's graphics channel (MS-RDPEGFX), through IronRDP's pipeline: the frame
//!   is a StartFrame, a WireToSurface1 and an EndFrame on the channel, and the client's frame
//!   acknowledgements fill and empty the pipeline's window.
//!
//! - [`StreamCarrier`]: inside the own transport's QUIC connection, once both hellos agree on own
//!   frames: each frame on a unidirectional stream of its own (a header, then the access unit;
//!   `rmstsc-wire`), written on the QUIC thread. The client reports every frame on its feedback
//!   stream; a frame is awaited from its sending until its report, and the client has room while
//!   fewer than [`MAX_AWAITED`] are awaited. Frames are numbered from 1 on each connection, and
//!   each carries the graphics epoch: how many surfaces the connection's graphics channel has
//!   made, so the client draws it only onto the surface it was encoded for.
//!
//! Set-up commands (the reset of the output, a surface's creation and mapping) always travel in
//! RDP's graphics channel; only the frames themselves go through a carrier.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use ironrdp_egfx::pdu::Avc420Region;
use ironrdp_server::{EgfxServerMessage, GfxServerHandle, ServerEvent};
use rmstsc_wire::{Codec, FrameFlags, FrameHeader, FrameReport, MAX_REGIONS, Message, Region, StreamKind};
use tokio::sync::mpsc;

use crate::gfx::{EventSlot, SendError};

/// The most frames awaiting the client's report before the stream carrier has no room.
pub(crate) const MAX_AWAITED: usize = 4;
/// Reports kept for the capture thread at most (it takes them after every frame).
const MAX_REPORTS: usize = 4096;

/// One encoded frame, as the capture thread hands it to a carrier.
pub(crate) struct Frame<'a> {
    pub surface: u16,
    /// The access unit.
    pub data: &'a [u8],
    /// Where the client copies the decoded picture (exclusive right and bottom edges).
    pub regions: &'a [Avc420Region],
    /// Since the stream started.
    pub timestamp: Duration,
    pub key: bool,
    pub sharp: bool,
    /// When the picture was captured.
    pub captured: Instant,
}

/// Where frames go.
pub(crate) trait FrameCarrier: Send {
    /// Whether the client has room for another frame: none may be encoded while it has not.
    fn ready(&mut self) -> bool;

    /// Hands `frame` to the client; its number, on a carrier whose client reports each frame.
    fn send(&mut self, frame: Frame<'_>) -> Result<Option<u64>, SendError>;

    /// The round trip the client's frame acknowledgements show, on average and at least, in
    /// milliseconds, when it has any.
    fn ack_rtt_ms(&self) -> Option<(f32, f32)>;

    /// Whether the client asked for a key frame since the last call.
    fn take_key_request(&mut self) -> bool {
        false
    }

    /// What the client reported since the last call.
    fn take_reports(&mut self) -> Vec<FrameReport> {
        Vec::new()
    }

    /// Whether frames go on streams of their own.
    fn on_streams(&self) -> bool {
        false
    }
}

/// Frames in RDP's graphics channel: today's path through IronRDP.
pub(crate) struct EgfxCarrier {
    pipeline: GfxServerHandle,
    events: EventSlot,
}

impl EgfxCarrier {
    pub fn new(pipeline: GfxServerHandle, events: EventSlot) -> Self {
        Self { pipeline, events }
    }
}

impl FrameCarrier for EgfxCarrier {
    fn ready(&mut self) -> bool {
        !self.pipeline.lock().is_ok_and(|p| p.should_backpressure())
    }

    fn send(&mut self, frame: Frame<'_>) -> Result<Option<u64>, SendError> {
        let mut pipeline = self.pipeline.lock().map_err(|_| SendError::Pipeline("lock poisoned".into()))?;
        let millis = u32::try_from(frame.timestamp.as_millis() % u128::from(u32::MAX)).unwrap_or(0);
        pipeline
            .try_send_avc420_frame(frame.surface, frame.data, frame.regions, millis)
            .map_err(|e| SendError::Pipeline(e.to_string()))?;
        flush(&mut pipeline, &self.events).map(|()| None)
    }

    fn ack_rtt_ms(&self) -> Option<(f32, f32)> {
        let qoe = self.pipeline.lock().ok().and_then(|p| p.qoe_snapshot())?;
        (qoe.total_rtt_samples > 0).then_some((qoe.avg_rtt_ms, qoe.min_rtt_ms))
    }
}

/// Hands what the pipeline queued to the connection.
pub(crate) fn flush(pipeline: &mut ironrdp_egfx::server::GraphicsPipelineServer, events: &EventSlot) -> Result<(), SendError> {
    let messages = pipeline.drain_output();
    if messages.is_empty() {
        return Ok(());
    }
    let channel = pipeline.channel_id().ok_or_else(|| SendError::Pipeline("channel not open".into()))?;
    let messages = ironrdp_dvc::encode_dvc_messages(channel, messages, ironrdp_svc::ChannelFlags::empty())
        .map_err(|e| SendError::Pipeline(format!("encode: {e}")))?;
    let events = events.lock().map_err(|_| SendError::Pipeline("lock poisoned".into()))?;
    let sender = events.as_ref().ok_or_else(|| SendError::Pipeline("no connection to send to".into()))?;
    sender
        .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages { messages }))
        .map_err(|_| SendError::Pipeline("the connection ended".into()))
}

/// The server's clock for frame headers: microseconds since its first use.
fn clock_us(at: Instant) -> u64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    let base = *BASE.get_or_init(Instant::now);
    u64::try_from(at.saturating_duration_since(base).as_micros()).unwrap_or(u64::MAX)
}

/// What the client reported, for the capture thread.
#[derive(Debug, Default)]
pub(crate) struct Reports {
    /// Frames sent and not reported yet.
    awaited: BTreeSet<u64>,
    reports: Vec<FrameReport>,
    key_wanted: bool,
}

impl Reports {
    /// The client reported a frame.
    pub fn report(&mut self, report: FrameReport) {
        self.awaited.remove(&report.number);
        if self.reports.len() >= MAX_REPORTS {
            self.reports.remove(0);
        }
        self.reports.push(report);
    }

    /// The client asked for a key frame.
    pub fn key_wanted(&mut self) {
        self.key_wanted = true;
    }
}

/// A connection's frames on streams: where the QUIC thread takes them from, and what the client
/// reported. Made when both hellos agree on own frames.
#[derive(Clone)]
pub(crate) struct OwnFrames {
    /// Each frame stream's bytes, whole (kind, header, access unit).
    tx: mpsc::UnboundedSender<Bytes>,
    reports: Arc<Mutex<Reports>>,
}

impl OwnFrames {
    pub fn new(tx: mpsc::UnboundedSender<Bytes>) -> Self {
        Self { tx, reports: Arc::default() }
    }

    pub fn reports(&self) -> Arc<Mutex<Reports>> {
        self.reports.clone()
    }
}

/// What one connection's frame carriers share, whichever capture thread draws for it (a mode
/// change starts a new one): the graphics epoch, the frame numbers, and its frames on streams
/// once the hellos agree on them.
#[derive(Default)]
pub(crate) struct FrameLink {
    /// Surfaces made on the connection's graphics channel.
    epoch: AtomicU32,
    /// The last frame number given.
    numbers: AtomicU64,
    own: Mutex<Option<OwnFrames>>,
}

impl FrameLink {
    /// A surface was made: frames from now on belong to the next epoch.
    pub fn surface_made(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    pub fn epoch(&self) -> u32 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Both hellos agreed on own frames.
    pub fn set_own(&self, own: OwnFrames) {
        if let Ok(mut slot) = self.own.lock() {
            *slot = Some(own);
        }
    }

    /// The connection's frames on streams, once agreed.
    pub fn own(&self) -> Option<OwnFrames> {
        self.own.lock().ok().and_then(|o| o.clone())
    }

    fn next_number(&self) -> u64 {
        self.numbers.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// Frames on streams of their own: see the module's documentation.
pub(crate) struct StreamCarrier {
    link: Arc<FrameLink>,
    own: OwnFrames,
}

impl StreamCarrier {
    pub fn new(link: Arc<FrameLink>, own: OwnFrames) -> Self {
        Self { link, own }
    }
}

/// `regions` as the frame header names them (inclusive right and bottom edges); at most
/// [`MAX_REGIONS`], beyond that their bounding box.
fn wire_regions(regions: &[Avc420Region]) -> Vec<Region> {
    let inclusive = |r: &Avc420Region| Region {
        left: r.left,
        top: r.top,
        right: r.right.saturating_sub(1).max(r.left),
        bottom: r.bottom.saturating_sub(1).max(r.top),
        qp: r.quantization_parameter,
        quality: r.quality,
    };
    if regions.len() <= MAX_REGIONS {
        return regions.iter().map(inclusive).collect();
    }
    regions
        .iter()
        .map(inclusive)
        .reduce(|a, b| Region { left: a.left.min(b.left), top: a.top.min(b.top), right: a.right.max(b.right), bottom: a.bottom.max(b.bottom), ..a })
        .into_iter()
        .collect()
}

impl FrameCarrier for StreamCarrier {
    fn ready(&mut self) -> bool {
        self.own.reports.lock().is_ok_and(|r| r.awaited.len() < MAX_AWAITED)
    }

    fn send(&mut self, frame: Frame<'_>) -> Result<Option<u64>, SendError> {
        let length = u32::try_from(frame.data.len())
            .ok()
            .filter(|l| *l as usize <= rmstsc_wire::MAX_ACCESS_UNIT)
            .ok_or_else(|| SendError::Pipeline("an access unit too large for a frame stream".into()))?;
        let mut flags = FrameFlags::empty();
        if frame.key {
            flags = flags.with(FrameFlags::KEY);
        }
        if frame.sharp {
            flags = flags.with(FrameFlags::SHARP);
        }
        let number = self.link.next_number();
        let header = FrameHeader {
            number,
            epoch: self.link.epoch(),
            codec: Codec::Avc420,
            flags,
            capture_us: clock_us(frame.captured),
            surface: frame.surface,
            regions: wire_regions(frame.regions),
            length,
        };
        let mut bytes = BytesMut::with_capacity(1 + 64 + frame.data.len());
        bytes.extend_from_slice(&[StreamKind::Frame.byte()]);
        header.encode(&mut bytes);
        bytes.extend_from_slice(frame.data);
        if let Ok(mut reports) = self.own.reports.lock() {
            reports.awaited.insert(number);
        }
        self.own.tx.send(bytes.freeze()).map_err(|_| SendError::Pipeline("the QUIC connection is gone".into()))?;
        Ok(Some(number))
    }

    fn ack_rtt_ms(&self) -> Option<(f32, f32)> {
        None
    }

    fn take_key_request(&mut self) -> bool {
        self.own.reports.lock().is_ok_and(|mut r| std::mem::take(&mut r.key_wanted))
    }

    fn take_reports(&mut self) -> Vec<FrameReport> {
        self.own.reports.lock().map(|mut r| std::mem::take(&mut r.reports)).unwrap_or_default()
    }

    fn on_streams(&self) -> bool {
        true
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn frame(data: &[u8], regions: &[Avc420Region]) -> Frame<'static> {
        let data: &'static [u8] = Box::leak(data.to_vec().into_boxed_slice());
        let regions: &'static [Avc420Region] = Box::leak(regions.to_vec().into_boxed_slice());
        Frame { surface: 3, data, regions, timestamp: Duration::ZERO, key: true, sharp: false, captured: Instant::now() }
    }

    #[test]
    fn a_stream_frame_carries_its_number_epoch_regions_and_access_unit_and_room_follows_the_reports() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let link = Arc::new(FrameLink::default());
        link.surface_made();
        let own = OwnFrames::new(tx);
        let mut carrier = StreamCarrier::new(link.clone(), own.clone());
        let region = Avc420Region { left: 0, top: 8, right: 64, bottom: 16, quantization_parameter: 22, quality: 100 };
        for _ in 0..MAX_AWAITED {
            assert!(carrier.ready());
            carrier.send(frame(&[1, 2, 3], std::slice::from_ref(&region))).unwrap();
        }
        assert!(!carrier.ready(), "{MAX_AWAITED} frames awaited: no room");
        let first = rx.try_recv().unwrap();
        assert_eq!(StreamKind::from_byte(first[0]).unwrap(), StreamKind::Frame);
        let mut rest = BytesMut::from(&first[1..]);
        let header = FrameHeader::decode(&mut rest).unwrap().unwrap();
        assert_eq!((header.number, header.epoch, header.surface, header.length), (1, 1, 3, 3));
        assert!(header.flags.contains(FrameFlags::KEY));
        assert_eq!((header.regions[0].right, header.regions[0].bottom), (63, 15), "inclusive edges");
        assert_eq!(&rest[..], &[1, 2, 3]);
        own.reports().lock().unwrap().report(FrameReport { number: 2, arrived_us: 0, decode_us: 0, shown: true });
        assert!(carrier.ready(), "a report makes room");
        assert_eq!(carrier.take_reports().iter().map(|r| r.number).collect::<Vec<_>>(), vec![2]);
        assert!(carrier.take_reports().is_empty());
        own.reports().lock().unwrap().key_wanted();
        assert!(carrier.take_key_request());
        assert!(!carrier.take_key_request(), "asked once, taken once");
    }
}
