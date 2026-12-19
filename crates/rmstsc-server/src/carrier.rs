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
//!   stream; a frame is awaited from its sending until its report. The client has room while
//!   fewer than [`MAX_AWAITED`] are awaited and their bytes stay under three quarters of the
//!   connection's congestion window (plan 7, recommendation 7). Frames are numbered from 1 on
//!   each connection, and each carries the graphics epoch: how many surfaces the connection's
//!   graphics channel has made, so the client draws it only onto the surface it was encoded for.
//!
//!   **Stale frames.** When the oldest awaited frame is older than the larger of [`STALE_AFTER`]
//!   and four round trips, and nothing has come from the client for as long, the link has stopped
//!   moving: the awaited frames are given up (their streams reset) and nothing is taken until the
//!   client is heard again. A client that stalled (the connection's stall rule) gives its frames
//!   up the same way. Once it is heard, the whole picture follows as a key frame flagged
//!   "restart", and the client drops what it holds from before it. A slow link that still moves
//!   is not stale: it gets fewer frames through the window rule instead.
//!
//!   **For rate control** it reports before each frame ([`FrameCarrier::path_report`]): whether a
//!   capture was refused for lack of window in the last second, the bytes the client reported in
//!   that second, the bytes it has not reported, the round trip and the packets lost since the
//!   last report.
//!
//! Set-up commands (the reset of the output, a surface's creation and mapping) always travel in
//! RDP's graphics channel; only the frames themselves go through a carrier.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use ironrdp_egfx::pdu::Avc420Region;
use ironrdp_server::{EgfxServerMessage, GfxServerHandle, ServerEvent};
use rmstsc_wire::{Codec, FrameFlags, FrameHeader, FrameReport, MAX_REGIONS, Message, Region, StreamKind};
use tokio::sync::mpsc;
use tracing::debug;

use crate::gfx::{EventSlot, SendError};
use crate::rate::PathReport;
use crate::stats::ServerStats;

/// The most frames awaiting the client's report before the stream carrier has no room.
pub(crate) const MAX_AWAITED: usize = 4;
/// Reports kept for the capture thread at most (it takes them after every frame).
const MAX_REPORTS: usize = 4096;
/// The least age at which an unreported frame of a silent client is stale; four round trips when
/// that is more.
pub(crate) const STALE_AFTER: Duration = Duration::from_millis(250);
/// The share of the congestion window the unreported frames may fill before no frame is taken.
const WINDOW_SHARE: (u64, u64) = (3, 4);
/// How far back the path report looks for frames held back and bytes delivered.
const RATE_SPAN: Duration = crate::rate::HELD_BACK_SPAN;
/// The code a given-up frame stream is reset with.
pub(crate) const GIVEN_UP: u32 = 1;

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

    /// Whether the frames went stale and the client has been heard since: the whole picture must
    /// follow now as a key frame, which goes flagged "restart".
    fn restart_due(&mut self) -> bool {
        false
    }

    /// The client stalled: the frames it has not reported are given up now, and nothing is sent
    /// until it is heard again (then [`FrameCarrier::restart_due`]).
    fn give_up(&mut self) {}

    /// The connection's figures for rate control, read once before each frame, on a carrier that
    /// has its own (the own transport): see [`PathReport`].
    fn path_report(&mut self) -> Option<PathReport> {
        None
    }

    /// Whether the congestion window refused a capture in the last second.
    fn held_back(&self, _now: Instant) -> bool {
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
    /// Frames sent and not reported yet: their bytes and when they were handed over.
    awaited: BTreeMap<u64, (u64, Instant)>,
    /// The frames reported in the last second (or so): when, and their bytes.
    delivered: VecDeque<(Instant, u64)>,
    reports: Vec<FrameReport>,
    key_wanted: bool,
}

impl Reports {
    /// The client reported a frame.
    pub fn report(&mut self, report: FrameReport) {
        if let Some((bytes, _)) = self.awaited.remove(&report.number) {
            let now = Instant::now();
            self.forget_delivered(now);
            self.delivered.push_back((now, bytes));
        }
        if self.reports.len() >= MAX_REPORTS {
            self.reports.remove(0);
        }
        self.reports.push(report);
    }

    /// The client asked for a key frame.
    pub fn key_wanted(&mut self) {
        self.key_wanted = true;
    }

    /// The bytes of the frames not reported yet.
    fn unreported_bytes(&self) -> u64 {
        self.awaited.values().map(|(bytes, _)| bytes).sum()
    }

    /// The bytes of the frames reported in the second before `now`.
    fn delivered_bytes(&mut self, now: Instant) -> u64 {
        self.forget_delivered(now);
        self.delivered.iter().filter(|(at, _)| now.saturating_duration_since(*at) < RATE_SPAN).map(|(_, bytes)| bytes).sum()
    }

    fn forget_delivered(&mut self, now: Instant) {
        while self.delivered.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) >= RATE_SPAN) {
            self.delivered.pop_front();
        }
    }
}

/// What the QUIC side does with a connection's frames.
#[derive(Debug)]
pub(crate) enum Outgoing {
    /// A frame stream's bytes, whole (kind, header, access unit).
    Frame(Bytes),
    /// Reset every frame stream handed over before this that the client has not received whole.
    GiveUp,
}

/// The connection's figures as the QUIC side last read them, for the stream carrier.
#[derive(Debug, Default)]
pub(crate) struct PathFigures {
    /// The congestion window in bytes; 0 while not known.
    cwnd: AtomicU64,
    /// The smoothed round trip, microseconds.
    rtt_us: AtomicU64,
    /// When a packet from the client last arrived ([`clock_us`]); 0 while none.
    heard_us: AtomicU64,
    /// The lowest round trip, microseconds.
    min_rtt_us: AtomicU64,
    /// Packets lost so far.
    lost: AtomicU64,
}

impl PathFigures {
    /// The congestion window and the round trip now.
    pub fn update(&self, cwnd: u64, rtt: Duration) {
        self.cwnd.store(cwnd, Ordering::Relaxed);
        self.rtt_us.store(u64::try_from(rtt.as_micros()).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// The lowest round trip and the packets lost so far, as the connection counts them.
    pub fn update_loss(&self, min_rtt: Duration, lost_packets: u64) {
        self.min_rtt_us.store(u64::try_from(min_rtt.as_micros()).unwrap_or(u64::MAX), Ordering::Relaxed);
        self.lost.store(lost_packets, Ordering::Relaxed);
    }

    /// A packet from the client arrived at `at`.
    pub fn heard(&self, at: Instant) {
        self.heard_us.fetch_max(clock_us(at), Ordering::Relaxed);
    }

    /// How old an unreported frame of a silent client may get: the larger of [`STALE_AFTER`] and
    /// four round trips.
    fn stale_after(&self) -> Duration {
        STALE_AFTER.max(Duration::from_micros(self.rtt_us.load(Ordering::Relaxed)).saturating_mul(4))
    }
}

/// A connection's frames on streams: where the QUIC thread takes them from, and what the client
/// reported. Made when both hellos agree on own frames.
#[derive(Clone)]
pub(crate) struct OwnFrames {
    /// To the QUIC side: frame streams to write, and what to give up.
    tx: mpsc::UnboundedSender<Outgoing>,
    reports: Arc<Mutex<Reports>>,
    path: Arc<PathFigures>,
    stats: Arc<ServerStats>,
}

impl OwnFrames {
    pub fn new(tx: mpsc::UnboundedSender<Outgoing>, stats: Arc<ServerStats>) -> Self {
        Self { tx, reports: Arc::default(), path: Arc::default(), stats }
    }

    pub fn reports(&self) -> Arc<Mutex<Reports>> {
        self.reports.clone()
    }

    pub fn path(&self) -> Arc<PathFigures> {
        self.path.clone()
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

/// Where the stream carrier is after its frames went stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restart {
    /// Frames go as usual.
    No,
    /// The unreported frames were given up at this time ([`clock_us`]); nothing is sent until the
    /// client is heard after it.
    Stale(u64),
    /// The client was heard again: the next key frame is the restart.
    Due,
}

/// Frames on streams of their own: see the module's documentation.
pub(crate) struct StreamCarrier {
    link: Arc<FrameLink>,
    own: OwnFrames,
    restart: Restart,
    /// When a capture was last refused for lack of window, and whether the last look refused one.
    held_back: Option<Instant>,
    refusing: bool,
    /// A capture was refused for lack of window since the last path report.
    refused_now: bool,
    /// The connection's lost packets at the last path report.
    lost: u64,
}

impl StreamCarrier {
    pub fn new(link: Arc<FrameLink>, own: OwnFrames) -> Self {
        let lost = own.path.lost.load(Ordering::Relaxed);
        Self { link, own, restart: Restart::No, held_back: None, refusing: false, refused_now: false, lost }
    }

    /// Gives up the unreported frames at `now`: their streams are reset, and their bytes no
    /// longer count.
    fn go_stale(&mut self, now: Instant) {
        if let Ok(mut reports) = self.own.reports.lock() {
            reports.awaited.clear();
        }
        let _ = self.own.tx.send(Outgoing::GiveUp);
        ServerStats::bump(&self.own.stats.stream_stale);
        self.restart = Restart::Stale(clock_us(now));
    }

    /// [`FrameCarrier::ready`] at `now`.
    fn ready_at(&mut self, now: Instant) -> bool {
        if self.restart_pending() {
            return false;
        }
        let path = &self.own.path;
        let Ok(reports) = self.own.reports.lock() else { return false };
        if let Some(oldest) = reports.awaited.values().map(|(_, sent)| *sent).min() {
            let limit = path.stale_after();
            let silent = Duration::from_micros(clock_us(now).saturating_sub(path.heard_us.load(Ordering::Relaxed)));
            if now.saturating_duration_since(oldest) > limit && silent > limit {
                drop(reports);
                debug!(limit_ms = limit.as_millis(), "the frames in flight went stale: they are given up until the client is heard");
                self.go_stale(now);
                return false;
            }
        }
        let unreported = reports.unreported_bytes();
        let window = path.cwnd.load(Ordering::Relaxed);
        let fits = unreported == 0 || unreported * WINDOW_SHARE.1 < window * WINDOW_SHARE.0;
        let room = reports.awaited.len() < MAX_AWAITED;
        drop(reports);
        // Held back by the network only when the frames fill the whole window: between its three
        // quarters and the whole the connection still has room, and the sender waits for the
        // client's reports (which come after decoding, later than the connection's own
        // acknowledgements).
        let full = !fits && unreported >= window;
        if full {
            if !self.refusing {
                ServerStats::bump(&self.own.stats.stream_held_back);
            }
            self.held_back = Some(now);
            self.refused_now = true;
        }
        self.refusing = full;
        room && fits
    }

    /// [`FrameCarrier::path_report`] at `now`.
    fn path_report_at(&mut self, now: Instant) -> PathReport {
        let path = &self.own.path;
        let lost = path.lost.load(Ordering::Relaxed);
        let lost_packets = lost.saturating_sub(self.lost);
        self.lost = lost;
        let (delivered_bytes, unacknowledged_bytes) =
            self.own.reports.lock().map(|mut r| (r.delivered_bytes(now), r.unreported_bytes())).unwrap_or_default();
        PathReport {
            held_back: FrameCarrier::held_back(self, now),
            refused_now: std::mem::take(&mut self.refused_now),
            delivered_bytes,
            unacknowledged_bytes,
            rtt: Duration::from_micros(path.rtt_us.load(Ordering::Relaxed)),
            min_rtt: Duration::from_micros(path.min_rtt_us.load(Ordering::Relaxed)),
            lost_packets,
        }
    }

    /// Whether the carrier is stale and the client not heard since; a client heard makes the
    /// restart due.
    fn restart_pending(&mut self) -> bool {
        if let Restart::Stale(at) = self.restart {
            if self.own.path.heard_us.load(Ordering::Relaxed) > at {
                self.restart = Restart::Due;
                return false;
            }
            return true;
        }
        false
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
        self.ready_at(Instant::now())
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
        if frame.key && self.restart == Restart::Due {
            flags = flags.with(FrameFlags::RESTART);
            self.restart = Restart::No;
            ServerStats::bump(&self.own.stats.h264_restart_frames);
            if frame.sharp {
                ServerStats::bump(&self.own.stats.h264_restart_frames_sharp);
            }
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
            reports.awaited.insert(number, (bytes.len() as u64, Instant::now()));
        }
        self.own.tx.send(Outgoing::Frame(bytes.freeze())).map_err(|_| SendError::Pipeline("the QUIC connection is gone".into()))?;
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

    fn restart_due(&mut self) -> bool {
        !self.restart_pending() && self.restart == Restart::Due
    }

    fn give_up(&mut self) {
        if !matches!(self.restart, Restart::Stale(_)) {
            self.go_stale(Instant::now());
        }
    }

    fn path_report(&mut self) -> Option<PathReport> {
        Some(self.path_report_at(Instant::now()))
    }

    fn held_back(&self, now: Instant) -> bool {
        self.held_back.is_some_and(|at| now.saturating_duration_since(at) < RATE_SPAN)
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
        let own = OwnFrames::new(tx, Arc::default());
        own.path().update(1 << 20, Duration::from_millis(1));
        own.path().heard(Instant::now());
        let mut carrier = StreamCarrier::new(link.clone(), own.clone());
        let region = Avc420Region { left: 0, top: 8, right: 64, bottom: 16, quantization_parameter: 22, quality: 100 };
        for _ in 0..MAX_AWAITED {
            assert!(carrier.ready());
            carrier.send(frame(&[1, 2, 3], std::slice::from_ref(&region))).unwrap();
        }
        assert!(!carrier.ready(), "{MAX_AWAITED} frames awaited: no room");
        let Outgoing::Frame(first) = rx.try_recv().unwrap() else { panic!("a frame") };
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

    fn carrier() -> (StreamCarrier, OwnFrames, mpsc::UnboundedReceiver<Outgoing>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let own = OwnFrames::new(tx, Arc::default());
        (StreamCarrier::new(Arc::default(), own.clone()), own, rx)
    }

    fn sized(bytes: usize, key: bool) -> Frame<'static> {
        Frame { key, ..frame(&vec![7; bytes], &[]) }
    }

    fn report(own: &OwnFrames, number: u64) {
        own.reports().lock().unwrap().report(FrameReport { number, arrived_us: 0, decode_us: 0, shown: true });
    }

    #[test]
    fn room_needs_the_unreported_bytes_under_three_quarters_of_the_congestion_window() {
        let (mut carrier, own, _rx) = carrier();
        own.path().update(4000, Duration::from_millis(1));
        own.path().heard(Instant::now());
        assert!(carrier.ready());
        carrier.send(sized(1500, true)).unwrap();
        assert!(carrier.ready(), "about 1.5 kB of 3 kB");
        carrier.send(sized(1500, false)).unwrap();
        assert!(!carrier.ready(), "over 3 kB: over three quarters of 4 kB");
        report(&own, 1);
        assert!(carrier.ready(), "a report makes room");
        own.path().update(2000, Duration::from_millis(1));
        assert!(!carrier.ready(), "a window that shrank");
        report(&own, 2);
        carrier.send(sized(5000, true)).unwrap();
        assert!(!carrier.ready(), "a frame larger than the window goes alone");
    }

    #[test]
    fn a_stale_frame_of_a_silent_client_is_given_up_and_a_restart_follows_when_it_is_heard() {
        let (mut carrier, own, mut rx) = carrier();
        own.path().update(1 << 20, Duration::from_millis(1));
        let start = Instant::now();
        own.path().heard(start);
        carrier.send(sized(100, true)).unwrap();
        carrier.send(sized(100, false)).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Outgoing::Frame(_))));
        assert!(matches!(rx.try_recv(), Ok(Outgoing::Frame(_))));
        assert!(carrier.ready_at(start + Duration::from_millis(200)), "not stale yet");
        // A slow link: the frame is old but the client is heard.
        own.path().heard(start + Duration::from_millis(280));
        assert!(carrier.ready_at(start + Duration::from_millis(300)), "a client still heard is not stale");
        // Four round trips is longer than 250 ms.
        own.path().update(1 << 20, Duration::from_millis(100));
        assert!(carrier.ready_at(start + Duration::from_millis(600)), "the frame is older than 400 ms, the silence is not");
        assert!(rx.try_recv().is_err());
        // Silent for longer than four round trips.
        let stale_at = start + Duration::from_millis(700);
        assert!(!carrier.ready_at(stale_at), "stale: nothing more is taken");
        assert!(matches!(rx.try_recv(), Ok(Outgoing::GiveUp)), "the unreported frames are given up");
        assert_eq!(own.reports().lock().unwrap().unreported_bytes(), 0);
        assert!(!carrier.restart_due(), "the client is not heard yet");
        assert!(!carrier.ready_at(stale_at + Duration::from_secs(5)), "nothing while it stays silent");
        assert!(rx.try_recv().is_err(), "given up once");
        own.path().heard(stale_at + Duration::from_secs(5));
        assert!(carrier.restart_due(), "heard again: the restart is due");
        assert!(carrier.ready_at(stale_at + Duration::from_secs(5)));
        carrier.send(sized(100, true)).unwrap();
        let Ok(Outgoing::Frame(bytes)) = rx.try_recv() else { panic!("the restart frame") };
        let header = FrameHeader::decode(&mut BytesMut::from(&bytes[1..])).unwrap().unwrap();
        assert!(header.flags.contains(FrameFlags::KEY.with(FrameFlags::RESTART)), "a key frame flagged restart");
        assert_eq!(header.number, 3);
        assert!(!carrier.restart_due(), "one restart");
        carrier.send(sized(100, true)).unwrap();
        let Ok(Outgoing::Frame(bytes)) = rx.try_recv() else { panic!("a frame") };
        let header = FrameHeader::decode(&mut BytesMut::from(&bytes[1..])).unwrap().unwrap();
        assert!(!header.flags.contains(FrameFlags::RESTART), "the next key frame is no restart");
    }

    #[test]
    fn the_carrier_reports_holding_back_delivery_round_trip_and_loss_per_frame() {
        let (mut carrier, own, _rx) = carrier();
        let start = Instant::now();
        own.path().update(1 << 20, Duration::from_millis(20));
        own.path().update_loss(Duration::from_millis(10), 0);
        own.path().heard(start);
        // Four frames awaited with the window wide open: no room, but not for lack of window.
        for _ in 0..MAX_AWAITED {
            carrier.send(sized(100, true)).unwrap();
        }
        assert!(!carrier.ready_at(start));
        assert!(!carrier.path_report_at(start).held_back, "refused for the count of frames, not the window");
        assert!(!FrameCarrier::held_back(&carrier, start));
        for number in 1..=4 {
            report(&own, number);
        }
        // Two frames fill three quarters of 4 kB: no room, but the window itself is not full; the
        // sender waits for the client's reports, not for the network.
        own.path().update(4000, Duration::from_millis(20));
        carrier.send(sized(1500, true)).unwrap();
        let first = own.reports().lock().unwrap().unreported_bytes();
        carrier.send(sized(1500, false)).unwrap();
        let second = own.reports().lock().unwrap().unreported_bytes() - first;
        assert!(!carrier.ready_at(start));
        assert!(!carrier.path_report_at(start).held_back, "refused for the share, not for lack of window");
        // A window of 3 kB is full with them: held back.
        own.path().update(3000, Duration::from_millis(20));
        assert!(!carrier.ready_at(start));
        report(&own, 5);
        own.path().update_loss(Duration::from_millis(10), 3);
        assert_eq!(
            carrier.path_report_at(Instant::now()),
            PathReport {
                held_back: true,
                refused_now: true,
                delivered_bytes: 4 * (first - 1400) + first,
                unacknowledged_bytes: second,
                rtt: Duration::from_millis(20),
                min_rtt: Duration::from_millis(10),
                lost_packets: 3,
            }
        );
        let next = carrier.path_report_at(Instant::now());
        assert_eq!(next.lost_packets, 0, "the loss since the last frame");
        assert!(next.held_back && !next.refused_now, "held back in the last second, not since the last report");
        own.path().update_loss(Duration::from_millis(10), 7);
        assert_eq!(carrier.path_report_at(Instant::now()).lost_packets, 4);
        // A second later: nothing held back or delivered in the last second.
        assert!(FrameCarrier::held_back(&carrier, Instant::now()));
        assert!(!FrameCarrier::held_back(&carrier, Instant::now() + Duration::from_millis(1100)));
        let later = carrier.path_report_at(Instant::now() + Duration::from_millis(1100));
        assert!(!later.held_back);
        assert_eq!((later.delivered_bytes, later.unacknowledged_bytes), (0, second));
    }

    #[test]
    fn a_stalled_client_gives_up_its_frames_at_once() {
        let (mut carrier, own, mut rx) = carrier();
        own.path().update(1 << 20, Duration::from_millis(1));
        own.path().heard(Instant::now());
        carrier.send(sized(100, true)).unwrap();
        drop(rx.try_recv());
        carrier.give_up();
        assert!(matches!(rx.try_recv(), Ok(Outgoing::GiveUp)));
        assert!(!carrier.ready(), "nothing until it is heard");
        carrier.give_up();
        assert!(rx.try_recv().is_err(), "given up once while stale");
        own.path().heard(Instant::now() + Duration::from_millis(1));
        assert!(carrier.restart_due());
        assert!(carrier.ready());
    }
}
