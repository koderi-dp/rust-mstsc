//! The graphics pipeline (MS-RDPEGFX) on the server side (plan 5 task 3): the screen as H.264
//! (AVC420) frames on a surface, instead of bitmap updates.
//!
//! IronRDP's `GraphicsPipelineServer` negotiates with the client, keeps the surfaces and counts the
//! frames the client has not acknowledged yet. This module adds what the embedder owns:
//!
//! - [`GfxFactory`]: one pipeline per connection, with a handler that accepts the pipeline only
//!   when the client decodes AVC420 and the desktop is small enough for the encoder. A client that
//!   declines, or never opens the pipeline, gets bitmap updates as before (task 2).
//! - [`H264Stream`], driven by the capture thread: the surface (made when the client is ready,
//!   made again after a resize or when the client resets its pipeline), the picture, the encoder
//!   and the quality policy (`refine::Policy`: small changes sharp at once, real motion at motion
//!   quality and sharpened once it stops), and the frames handed to the connection.
//!
//! Pacing lives in the capture thread: it takes no new frame while the client's acknowledgement
//! window is full ([`H264Stream::window_full`]), so the operating system keeps adding up what
//! changed and the next frame is the newest picture; nothing stale waits in a queue. Before each
//! frame, `rate::RateControl` looks at what the connection reports (the window, auto-detect's
//! round trip and bandwidth, the acknowledgements' round trip) and tells an encoder whose
//! quantiser is chosen per frame how much coarser motion frames must be. On frame streams (the own
//! transport) the carrier reports instead: whether the congestion window held the sender back,
//! how long a frame kept the next one waiting, the bytes the client reported in the last second,
//! the connection's round trip (in place of auto-detect's) and its loss (plan 7, recommendation
//! 7). A restart after the frames went stale
//! goes at motion quality with the offset at zero: the window is at its minimum then. Once a
//! second the rate, the offset and the waits for the window are logged at debug level.
//!
//! A window that stays full for `liveness::STALL_LIMIT` (no frame acknowledged) means the client's
//! pipeline is stuck or its graphics are lost (on the UDP side channel, say): the session is ended
//! through the connection's kill switch, and the client reconnects with a fresh pipeline.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_egfx::pdu::{
    Avc420Region, CapabilitiesAdvertisePdu, CapabilitiesV10Flags, CapabilitiesV103Flags, CapabilitiesV104Flags,
    CapabilitiesV107Flags, CapabilitiesV81Flags, CapabilitySet,
};
use ironrdp_egfx::server::GraphicsPipelineHandler;
use ironrdp_server::autodetect::AutoDetectHandles;
use ironrdp_server::{GfxContext, GfxServerFactory, GfxServerHandle, ServerEvent, ServerEventSender};
use rmstsc_platform::capture::{GpuFrame, Rect};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

use crate::carrier::{EgfxCarrier, Frame, FrameCarrier, FrameLink, StreamCarrier, flush};
use crate::h264::{self, EncodeError, MOTION_QP, SHARP_QP, ScreenEncoder};
use crate::liveness::{Ended, KillSwitch, STALL_LIMIT, Stall};
use crate::rate::{self, Network, RateControl, Waits};
use crate::refine::{Policy, Quality};
use crate::stats::ServerStats;

/// How soon the sharp pass is looked at again while the window holds captures back.
const HELD_BACK_RETRY: Duration = Duration::from_millis(50);

/// Where the connection's event sender is kept for the capture thread. The server hands it to the
/// factory once, when it is built.
pub(crate) type EventSlot = Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>;

/// Whether the capability set the server is about to confirm lets it send AVC420.
pub fn offers_avc420(caps: &CapabilitySet) -> bool {
    match caps {
        CapabilitySet::V8 { .. } => false,
        CapabilitySet::V8_1 { flags } => flags.contains(CapabilitiesV81Flags::AVC420_ENABLED),
        CapabilitySet::V10 { flags } | CapabilitySet::V10_2 { flags } => !flags.contains(CapabilitiesV10Flags::AVC_DISABLED),
        CapabilitySet::V10_1 => true,
        CapabilitySet::V10_3 { flags } => !flags.contains(CapabilitiesV103Flags::AVC_DISABLED),
        CapabilitySet::V10_4 { flags }
        | CapabilitySet::V10_5 { flags }
        | CapabilitySet::V10_6 { flags }
        | CapabilitySet::V10_6Err { flags } => !flags.contains(CapabilitiesV104Flags::AVC_DISABLED),
        CapabilitySet::V10_7 { flags } => !flags.contains(CapabilitiesV107Flags::AVC_DISABLED),
    }
}

/// Whether to confirm the pipeline: only when everything on it can be H.264. Confirming it and
/// then sending bitmaps is a protocol error for some clients, while a client whose pipeline is
/// never confirmed draws bitmap updates (see `GraphicsPipelineHandler::accept_capabilities`).
pub fn accept_pipeline(caps: &CapabilitySet, desktop_width: u32, desktop_height: u32) -> bool {
    offers_avc420(caps) && h264::encodable(desktop_width, desktop_height)
}

/// Builds each connection's graphics pipeline.
pub(crate) struct GfxFactory {
    pub events: EventSlot,
    pub stats: Arc<ServerStats>,
    /// The desktop's size as last seen (the display is asked for it before the pipeline opens).
    pub desktop: Arc<dyn Fn() -> (u32, u32) + Send + Sync>,
}

impl ServerEventSender for GfxFactory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        if let Ok(mut slot) = self.events.lock() {
            *slot = Some(sender);
        }
    }
}

impl GfxServerFactory for GfxFactory {
    fn build_gfx_handler(&self, _ctx: GfxContext) -> Box<dyn GraphicsPipelineHandler> {
        self.handler()
    }
}

impl GfxFactory {
    /// A connection's handler.
    pub(crate) fn handler(&self) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(Handler { stats: self.stats.clone(), desktop: self.desktop.clone() })
    }
}

struct Handler {
    stats: Arc<ServerStats>,
    desktop: Arc<dyn Fn() -> (u32, u32) + Send + Sync>,
}

impl GraphicsPipelineHandler for Handler {
    fn capabilities_advertise(&mut self, pdu: &CapabilitiesAdvertisePdu) {
        ServerStats::bump(&self.stats.gfx_capabilities_advertised);
        debug!(sets = pdu.0.len(), "the client advertised its graphics capabilities");
    }

    fn accept_capabilities(&mut self, negotiated: &CapabilitySet) -> bool {
        let (width, height) = (self.desktop)();
        let accept = accept_pipeline(negotiated, width, height);
        if accept {
            info!(?negotiated, "the client's graphics pipeline takes H.264; the screen goes as AVC420");
        } else if !offers_avc420(negotiated) {
            info!(?negotiated, "the client's graphics pipeline does not take AVC420; the screen goes as bitmaps");
        } else {
            info!(width, height, "the desktop is too large for the H.264 encoder; the screen goes as bitmaps");
        }
        accept
    }

    fn on_ready(&mut self, _negotiated: &CapabilitySet) {
        // The capture thread sees the pipeline ready and makes the surface.
    }

    fn on_frame_ack(&mut self, _frame_id: u32, _queue_depth: u32, _total_frames_decoded: u32) {
        ServerStats::bump(&self.stats.h264_frames_acknowledged);
    }
}

/// Why a frame could not be handed to the connection.
#[derive(Debug)]
pub(crate) enum SendError {
    Encode(EncodeError),
    /// The pipeline refused the frame (closed, surface gone) or the connection is gone.
    Pipeline(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encode(error) => error.fmt(f),
            Self::Pipeline(why) => write!(f, "graphics pipeline: {why}"),
        }
    }
}

/// What a session sent over the pipeline, for the log line at its end.
#[derive(Debug, Default)]
struct Summary {
    frames: u64,
    sharp: u64,
    keys: u64,
    bytes: u64,
    encoding: Duration,
    /// The longest encode and the largest frame.
    slowest: Duration,
    largest: u64,
}

/// One session's H.264 output: the connection's pipeline, its surface, the encoder (which keeps
/// the picture) and the quality policy. Lives on the capture thread.
pub(crate) struct H264Stream {
    pipeline: GfxServerHandle,
    /// Where frames go: RDP's graphics channel unless the connection has its own.
    carrier: Box<dyn FrameCarrier>,
    events: EventSlot,
    surface: Option<u16>,
    encoder: Box<dyn ScreenEncoder>,
    policy: Policy,
    started: Instant,
    stats: Arc<ServerStats>,
    /// Waiting for the acknowledgement window since the last frame (counted once per wait).
    waiting: bool,
    rate: RateControl,
    /// On frame streams: how long captures waited for the client's room since the last frame.
    waits: Waits,
    /// What the encoder is.
    description: h264::EncoderDescription,
    /// The connection's auto-detect measurements, when the server runs auto-detect.
    autodetect: Option<AutoDetectHandles>,
    summary: Summary,
    /// How long the window has stayed full.
    unacknowledged: Stall,
    /// Ends the connection when the window stays full too long.
    kill: Option<Arc<KillSwitch>>,
    /// The connection's frame epoch and numbers, and its frames on streams (QUIC only).
    link: Option<Arc<FrameLink>>,
    /// The next key frame is the carrier's restart.
    restart_next: bool,
    /// The once-a-second figures: when last logged, the waits for the window and the loss since.
    figures: Figures,
}

/// What the once-a-second debug line adds up between lines.
#[derive(Debug)]
struct Figures {
    since: Instant,
    waits: u64,
    lost_packets: u64,
    /// The carrier's last report, on frame streams.
    path: Option<rate::PathReport>,
}

impl H264Stream {
    pub fn new(
        pipeline: GfxServerHandle,
        events: EventSlot,
        encoder: Box<dyn ScreenEncoder>,
        stats: Arc<ServerStats>,
    ) -> Result<Self, EncodeError> {
        let (width, height) = encoder.size();
        let description = encoder.describe();
        Ok(Self {
            description,
            carrier: Box::new(EgfxCarrier::new(pipeline.clone(), events.clone())),
            pipeline,
            events,
            surface: None,
            encoder,
            policy: Policy::new(width, height),
            started: Instant::now(),
            stats,
            waiting: false,
            rate: RateControl::default(),
            waits: Waits::default(),
            autodetect: None,
            summary: Summary::default(),
            unacknowledged: Stall::new(STALL_LIMIT),
            kill: None,
            link: None,
            restart_next: false,
            figures: Figures { since: Instant::now(), waits: 0, lost_packets: 0, path: None },
        })
    }

    /// Ends the session through `kill` when the client stops acknowledging frames.
    pub fn with_kill_switch(mut self, kill: Option<Arc<KillSwitch>>) -> Self {
        self.kill = kill;
        self
    }

    /// Counts the surfaces it makes in `link`'s epoch, and may send frames on streams once the
    /// connection's hellos agree on them.
    pub fn with_frame_link(mut self, link: Option<Arc<FrameLink>>) -> Self {
        self.link = link;
        self
    }

    /// Moves the frames to streams of their own once the connection's hellos agree on them and
    /// every frame sent in RDP's graphics channel has been acknowledged (so none of them can be
    /// drawn after the first frame on a stream). `true` when it moved now: the whole picture must
    /// follow as a key frame.
    pub fn move_to_streams(&mut self) -> bool {
        if self.carrier.on_streams() || self.surface.is_none() {
            return false;
        }
        let Some((link, own)) = self.link.as_ref().and_then(|l| l.own().map(|own| (l.clone(), own))) else { return false };
        if self.pipeline.lock().map_or(true, |p| p.frames_in_flight() > 0) {
            return false;
        }
        self.carrier = Box::new(StreamCarrier::new(link, own));
        self.policy.wait_for_acknowledgements();
        self.waiting = false;
        info!("the screen's frames go on streams of their own from now on");
        true
    }

    /// Whether the frames are about to move to streams and only wait for the acknowledgement of
    /// those already sent in RDP's channel: no new one may be sent there meanwhile, or on a screen
    /// that keeps changing one would always be unacknowledged and the frames would never move.
    pub fn waiting_to_move(&self) -> bool {
        !self.carrier.on_streams() && self.surface.is_some() && self.link.as_ref().is_some_and(|l| l.own().is_some())
    }

    /// Takes in what the client reported since the last look (the sharp pass counts an area sharp
    /// once its frame is shown); whether the whole picture must follow as a key frame: the client
    /// asked for one, or it is heard again after its frames went stale (the restart).
    pub fn client_feedback(&mut self) -> bool {
        let now = Instant::now();
        for report in self.carrier.take_reports() {
            self.policy.reported(report.number, report.shown, now);
            self.waits.decoded(Duration::from_micros(u64::from(report.decode_us)));
        }
        let asked = self.carrier.take_key_request();
        let restart = self.carrier.restart_due();
        self.restart_next |= restart;
        asked || restart
    }

    /// The client stalled: on frame streams, the frames in flight are given up and the picture
    /// restarts when it is heard again (see [`H264Stream::client_feedback`]).
    pub fn give_up(&mut self) {
        self.carrier.give_up();
    }

    /// Whether frames go on streams of their own.
    pub fn on_streams(&self) -> bool {
        self.carrier.on_streams()
    }

    /// Stops counting a full window as stuck until the next look (the client shows nothing).
    pub fn pause_watch(&mut self) {
        self.unacknowledged.reset();
        self.waits.forget();
    }

    /// Reads the connection's auto-detect measurements for rate control.
    pub fn with_autodetect(mut self, autodetect: AutoDetectHandles) -> Self {
        self.autodetect = Some(autodetect);
        self
    }

    /// Whether the encoder takes the capture's picture on the GPU.
    pub fn wants_gpu_picture(&self) -> bool {
        self.encoder.wants_gpu_picture()
    }

    /// Whether the encoder reaches the picture itself (across the agent link): it takes neither
    /// changed areas from memory nor a picture from here.
    pub fn holds_its_picture(&self) -> bool {
        self.encoder.holds_its_picture()
    }

    /// Uses `encoder` from now on (the capture was recreated on a new device, or the old encoder
    /// failed); its first frame is a key frame.
    pub fn replace_encoder(&mut self, encoder: Box<dyn ScreenEncoder>) {
        self.encoder = encoder;
        self.encoder.request_key_frame();
        self.description = self.encoder.describe();
    }

    /// What the encoder is.
    pub fn describe(&self) -> &h264::EncoderDescription {
        &self.description
    }

    /// Whether the client's pipeline is confirmed and takes AVC420.
    pub fn pipeline_ready(pipeline: &GfxServerHandle) -> bool {
        pipeline.lock().is_ok_and(|p| p.is_ready() && p.supports_avc420())
    }

    /// Makes sure the surface exists at the desktop's size and is shown. `true` when it was made
    /// now: the client has nothing on it yet, so the whole picture must follow as a key frame.
    pub fn prepare(&mut self) -> Result<bool, SendError> {
        let (width, height) = self.encoder.size();
        let (width, height) = (to_u16(width)?, to_u16(height)?);
        let mut pipeline = self.pipeline.lock().map_err(|_| SendError::Pipeline("lock poisoned".into()))?;
        if let Some(id) = self.surface
            && pipeline.get_surface(id).is_some_and(|s| (s.width, s.height) == (width, height))
        {
            return Ok(false);
        }
        // A surface from an earlier session, or one of another size, goes with a reset of the
        // output. After the client reset its pipeline (it advertises its capabilities again), the
        // pipeline has already forgotten its surfaces and announces the output with the new one.
        let earlier = pipeline.surface_ids().next().is_some();
        let output = pipeline.output_dimensions();
        if earlier || (output != (0, 0) && output != (width, height)) {
            pipeline.resize(width, height);
        } else {
            pipeline.set_output_dimensions(width, height);
        }
        let id = pipeline.create_surface(width, height).ok_or_else(|| SendError::Pipeline("no surface".into()))?;
        if let Some(link) = &self.link {
            link.surface_made();
        }
        pipeline.map_surface_to_output(id, 0, 0);
        self.surface = Some(id);
        self.encoder.request_key_frame();
        self.policy = Policy::new(u32::from(width), u32::from(height));
        if self.carrier.on_streams() {
            self.policy.wait_for_acknowledgements();
        }
        flush(&mut pipeline, &self.events)?;
        ServerStats::bump(&self.stats.h264_surfaces_created);
        debug!(surface = id, width, height, "made the graphics surface");
        Ok(true)
    }

    /// Whether the client's acknowledgement window is full: no frame may be encoded now.
    /// A window that has stayed full for the stall limit ends the session.
    pub fn window_full(&mut self) -> bool {
        let full = !self.carrier.ready();
        // On frame streams the policy leaves out the time the screen is not looked at, whatever
        // the client has no room for (frames or bytes).
        if self.carrier.on_streams() {
            let now = Instant::now();
            if full { self.policy.not_looking(now) } else { self.policy.looking(now) }
            self.waits.look(now, !full);
        }
        if full && !self.waiting {
            self.waiting = true;
            self.figures.waits += 1;
            ServerStats::bump(&self.stats.h264_window_full);
        }
        self.log_figures(Instant::now());
        // Inside QUIC a silent client is the stall rule's (`quic`), not this one's.
        if self.unacknowledged.observe(Instant::now(), full)
            && let Some(kill) = &self.kill
            && !kill.is_quic()
            && kill.ended().is_none()
        {
            warn!(
                seconds = STALL_LIMIT.as_secs(),
                "the client acknowledged no graphics frame while its window was full; ending its session"
            );
            kill.kill(Ended::FramesUnacknowledged);
        }
        full
    }

    /// When the next sharp pass may run, if anything was sent coarse. Not while the congestion
    /// window holds captures back on frame streams: the screen is then not looked at, so it would
    /// seem still, and a large sharp frame would wait for a window that has no room.
    pub fn next_sharp(&self, now: Instant) -> Option<Instant> {
        let due = self.policy.sharp_at(now)?;
        Some(if self.carrier.held_back(now) { due.max(now + HELD_BACK_RETRY) } else { due })
    }

    /// Puts changed areas into the picture: `rects` from [`h264::even`], `data` one tight BGRA
    /// buffer per rectangle. Areas whose data does not fit are skipped (with a log line).
    pub fn write(&mut self, rects: &[Rect], data: Vec<Vec<u8>>) {
        for (rect, data) in rects.iter().zip(data) {
            if !self.encoder.update(*rect, &data) {
                debug!(?rect, len = data.len(), "a changed area did not fit the picture");
            }
        }
    }

    /// Encodes the picture and sends it with the changed areas `rects` as its regions, at the step
    /// the policy chooses; a key frame when `key` (the whole picture again), when the step changes
    /// or when the encoder needs one.
    pub fn send_changes(&mut self, rects: &[Rect], key: bool, picture: Option<GpuFrame<'_>>) -> Result<(), SendError> {
        let now = Instant::now();
        let mut quality = self.policy.frame(rects, key, now);
        if key {
            self.encoder.request_key_frame();
        }
        // After a pause the window is at its minimum: the restart goes at motion quality, and the
        // offset starts from zero whatever the figures said before.
        let restart = key && std::mem::take(&mut self.restart_next);
        if restart {
            quality = Quality::Motion;
            self.rate.restart();
        }
        let number = self.send(rects, quality, picture)?;
        if restart {
            // The whole picture through the smallest window: how long it takes says nothing about
            // the motion frames after it.
            self.waits.forget();
        }
        self.policy.sent_numbered(rects, quality, now, number);
        Ok(())
    }

    /// Sends the areas that have stayed still since they went coarse again at high quality.
    pub fn send_sharp(&mut self, now: Instant, picture: Option<GpuFrame<'_>>) -> Result<(), SendError> {
        let rects = self.policy.take_sharp(now);
        if rects.is_empty() {
            return Ok(());
        }
        match self.send(&rects, Quality::Sharp, picture) {
            Ok(number) => {
                self.policy.sharp_sent_numbered(number, now);
                Ok(())
            }
            // Still coarse: due again after the next wait.
            Err(error) => {
                self.policy.sharp_failed(&rects, now);
                Err(error)
            }
        }
    }

    /// What the connection reports now, for rate control: on frame streams the carrier's figures.
    fn network(&mut self) -> Network {
        if let Some(path) = self.carrier.path_report() {
            self.figures.lost_packets += path.lost_packets;
            self.figures.path = Some(path);
            return Network { waited: self.waits.waited(), ..Network::on_path(path) };
        }
        let known = |value: u32| (value != u32::MAX).then_some(value);
        let load = |handle: &std::sync::Arc<std::sync::atomic::AtomicU32>| known(handle.load(std::sync::atomic::Ordering::Acquire));
        let ack_rtt = self.carrier.ack_rtt_ms();
        Network {
            path: None,
            waited: None,
            window_was_full: self.waiting,
            rtt_ms: self.autodetect.as_ref().and_then(|a| load(&a.rtt)),
            baseline_rtt_ms: self.autodetect.as_ref().and_then(|a| load(&a.baseline_rtt)),
            // Only a measurement around one large write says what the link can carry; one over a
            // window of ordinary traffic counts our own frames (and nothing while they go over
            // UDP), so comparing them with it would always look like congestion.
            bandwidth_kbps: self.autodetect.as_ref().and_then(|a| load(&a.burst_bandwidth)),
            ack_rtt_ms: ack_rtt.map(|(avg, _)| avg),
            ack_rtt_min_ms: ack_rtt.map(|(_, min)| min),
        }
    }

    /// Encodes and sends a frame; its number on a carrier that numbers frames.
    fn send(&mut self, rects: &[Rect], quality: Quality, picture: Option<GpuFrame<'_>>) -> Result<Option<u64>, SendError> {
        let surface = self.surface.ok_or_else(|| SendError::Pipeline("no surface yet".into()))?;
        let captured = Instant::now();
        let timestamp = self.started.elapsed();
        let network = self.network();
        if let Some(rtt) = network.rtt_ms {
            ServerStats::bump(&self.stats.rate_rtt_looks);
            self.stats.rate_rtt_ms.store(u64::from(rtt), std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(kbps) = network.bandwidth_kbps {
            ServerStats::bump(&self.stats.rate_bandwidth_looks);
            self.stats.rate_bandwidth_kbps.store(u64::from(kbps), std::sync::atomic::Ordering::Relaxed);
        }
        let (offset, raised) = self.rate.update(Instant::now(), &network);
        if let Some(why) = raised {
            debug!(offset, why, "the link backs up: motion frames go coarser");
        }
        self.encoder.set_motion_offset(offset);
        self.stats.h264_motion_qp_offset.store(u64::from(offset), std::sync::atomic::Ordering::Relaxed);
        let frame = match (self.encoder.wants_gpu_picture(), picture) {
            // An encoder that holds its picture (across the agent link) needs none from here.
            _ if self.encoder.holds_its_picture() => self.encoder.encode(quality, timestamp),
            (true, Some(picture)) => self.encoder.encode_gpu(quality, timestamp, picture),
            (true, None) => Err(EncodeError("no picture on the GPU to encode".into())),
            (false, _) => self.encoder.encode(quality, timestamp),
        }
        .map_err(SendError::Encode)?;
        if frame.data.is_empty() {
            return Err(SendError::Pipeline("the encoder gave no frame".into()));
        }
        let regions = regions(rects, quality, self.encoder.size());
        let number = self.carrier.send(Frame {
            surface,
            data: &frame.data,
            regions: &regions,
            timestamp,
            key: frame.key,
            sharp: quality == Quality::Sharp,
            captured,
        })?;
        if !self.carrier.on_streams() {
            ServerStats::bump(&self.stats.h264_rdp_frames);
            self.stats.h264_rdp_bytes.fetch_add(u64::try_from(frame.data.len()).unwrap_or(u64::MAX), std::sync::atomic::Ordering::Relaxed);
        }

        self.waiting = false;
        self.waits.sent(quality == Quality::Motion);
        let bytes = u64::try_from(frame.data.len()).unwrap_or(u64::MAX);
        self.rate.sent(Instant::now(), bytes);
        ServerStats::bump(&self.stats.h264_frames);
        if self.description.hardware {
            ServerStats::bump(&self.stats.h264_hardware_frames);
        }
        if self.description.gpu_input {
            ServerStats::bump(&self.stats.h264_gpu_input_frames);
        }
        self.stats
            .h264_encode_micros
            .fetch_add(u64::try_from(frame.took.as_micros()).unwrap_or(u64::MAX), std::sync::atomic::Ordering::Relaxed);
        self.stats.h264_bytes.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
        self.summary.frames += 1;
        self.summary.bytes += bytes;
        self.summary.encoding += frame.took;
        self.summary.slowest = self.summary.slowest.max(frame.took);
        self.summary.largest = self.summary.largest.max(bytes);
        if frame.key {
            ServerStats::bump(&self.stats.h264_key_frames);
            self.summary.keys += 1;
        }
        if quality == Quality::Sharp {
            ServerStats::bump(&self.stats.h264_sharp_frames);
            self.summary.sharp += 1;
        }
        debug!(
            ?quality,
            key = frame.key,
            bytes,
            regions = regions.len(),
            encode_ms = frame.took.as_secs_f64() * 1000.0,
            number,
            "sent an H.264 frame"
        );
        Ok(number)
    }

    /// The once-a-second debug line: the rate sent, the offset, the waits for the window and, on
    /// frame streams, what the carrier last reported and the packets lost in that second.
    fn log_figures(&mut self, now: Instant) {
        if now.saturating_duration_since(self.figures.since) < Duration::from_secs(1) {
            return;
        }
        // Nothing on a still screen.
        if self.rate.bits_per_second(now) > 0 || self.figures.waits > 0 {
            let path = self.figures.path.filter(|_| self.carrier.on_streams());
            let lost = self.figures.lost_packets;
            debug!(
                sent_kbps = self.rate.bits_per_second(now) / 1000,
                offset = self.rate.offset(),
                waits = self.figures.waits,
                held_back = path.map(|p| p.held_back),
                delivered_kbps = path.map(|p| p.delivered_bytes * 8 / 1000),
                unacknowledged_bytes = path.map(|p| p.unacknowledged_bytes),
                rtt_ms = path.map(|p| p.rtt.as_secs_f64() * 1000.0),
                lost_packets = path.map(|_| lost),
                "H.264 in the last second"
            );
        }
        self.figures = Figures { since: now, waits: 0, lost_packets: 0, path: None };
    }
}

impl Drop for H264Stream {
    fn drop(&mut self) {
        let s = &self.summary;
        if s.frames > 0 {
            let frames = s.frames as f64;
            info!(
                encoder = %self.description.name,
                frames = s.frames,
                sharp = s.sharp,
                key_frames = s.keys,
                average_kib = s.bytes as f64 / frames / 1024.0,
                largest_kib = s.largest as f64 / 1024.0,
                average_encode_ms = s.encoding.as_secs_f64() * 1000.0 / frames,
                slowest_encode_ms = s.slowest.as_secs_f64() * 1000.0,
                "H.264 sent this session"
            );
        }
    }
}

fn to_u16(value: u32) -> Result<u16, SendError> {
    u16::try_from(value).map_err(|_| SendError::Pipeline("desktop too large".into()))
}

/// The frame's regions: where the client copies the decoded picture to the surface. The
/// quantiser and quality values only describe the step (the encoder picks the real quantiser
/// within the step's bounds).
fn regions(rects: &[Rect], quality: Quality, (width, height): (u32, u32)) -> Vec<Avc420Region> {
    let (quantization_parameter, level) = match quality {
        Quality::Motion => (MOTION_QP.1, 60),
        Quality::Sharp => (SHARP_QP.1, 100),
    };
    rects
        .iter()
        .map(|r| r.clip(width, height))
        .filter(|r| !r.is_empty())
        .filter_map(|r| {
            Some(Avc420Region {
                left: u16::try_from(r.x).ok()?,
                top: u16::try_from(r.y).ok()?,
                right: u16::try_from(r.right()).ok()?,
                bottom: u16::try_from(r.bottom()).ok()?,
                quantization_parameter,
                quality: level,
            })
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn avc420_is_offered_by_every_set_that_does_not_disable_it() {
        assert!(!offers_avc420(&CapabilitySet::V8 { flags: ironrdp_egfx::pdu::CapabilitiesV8Flags::SMALL_CACHE }));
        assert!(offers_avc420(&CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED }));
        assert!(!offers_avc420(&CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE }), "mstsc's 8.1");
        assert!(offers_avc420(&CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE }));
        assert!(!offers_avc420(&CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::AVC_DISABLED }));
        assert!(offers_avc420(&CapabilitySet::V10_1));
        assert!(offers_avc420(&CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_THIN_CLIENT }));
        assert!(!offers_avc420(&CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_DISABLED }));
        let thin = CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::AVC_THIN_CLIENT;
        assert!(offers_avc420(&CapabilitySet::V10_6 { flags: thin }), "what our client and mstsc advertise");
        assert!(!offers_avc420(&CapabilitySet::V10_6Err { flags: CapabilitiesV104Flags::AVC_DISABLED }));
        assert!(offers_avc420(&CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE }));
        assert!(!offers_avc420(&CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_DISABLED }));
    }

    #[test]
    fn the_pipeline_is_declined_without_avc420_or_for_a_desktop_the_encoder_cannot_take() {
        let avc = CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE };
        assert!(accept_pipeline(&avc, 2560, 1600));
        assert!(accept_pipeline(&avc, 2880, 1800));
        assert!(!accept_pipeline(&avc, 5120, 1440), "wider than OpenH264 encodes");
        let no_avc = CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::AVC_DISABLED };
        assert!(!accept_pipeline(&no_avc, 1920, 1080));
    }

    #[test]
    fn regions_lie_inside_the_desktop_and_carry_the_steps_bounds() {
        let rects = [Rect::new(0, 0, 64, 64), Rect::new(2860, 1790, 64, 64), Rect::new(4000, 0, 8, 8)];
        let motion = regions(&rects, Quality::Motion, (2880, 1800));
        assert_eq!(motion.len(), 2, "a rectangle outside the desktop is dropped");
        assert_eq!((motion[1].left, motion[1].top, motion[1].right, motion[1].bottom), (2860, 1790, 2880, 1800));
        assert_eq!(motion[0].quantization_parameter, MOTION_QP.1);
        let sharp = regions(&rects[..1], Quality::Sharp, (2880, 1800));
        assert_eq!((sharp[0].quantization_parameter, sharp[0].quality), (SHARP_QP.1, 100));
    }
}
