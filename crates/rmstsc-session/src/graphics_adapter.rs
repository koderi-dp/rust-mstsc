//! The IronRDP side of [`crate::graphics`]: a graphics pipeline handler for IronRDP's external
//! composition that translates every command into plain data for a [`GraphicsSink`].
//!
//! IronRDP hands over the commands as its built-in compositor would apply them, with the region
//! rectangles of H.264 views as the server sent them; the paint rules are in the doc comments of
//! `ironrdp_egfx::client` (`Avc420Update`, `Avc444Update`, `AlphaUpdate`) and are restated on
//! [`GraphicsSink`]. What the sink cannot take as it comes (RGBA pictures from a decoder without
//! YUV output, pixel data shorter than its rectangle) is put into that shape here, the way
//! IronRDP's CPU compositor would paint it. A picture the decoder kept on the GPU (Windows: the
//! Media Foundation decoder's `SharedNv12Picture`) becomes a plain-data [`GpuPicture`].

use std::borrow::Cow;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ironrdp_client::config::{
    AlphaUpdate, Avc420Update, Avc444Layout, Avc444Update, BitmapUpdate, CacheToSurfacePdu, CapabilitySet, DecodedFrame,
    DecodedPicture, EvictCacheEntryPdu, ExclusiveRectangle, GfxPdu, GraphicsPipelineHandler, H264View,
    MapSurfaceToScaledOutputPdu, MapSurfaceToScaledWindowPdu, MapSurfaceToWindowPdu, OpaquePicture, QuantQuality, SolidFillPdu, Surface,
    SurfaceToCachePdu, SurfaceToSurfacePdu, Timestamp,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::graphics::{Avc444Variant, Avc444View, Color, GpuPicture, GraphicsSink, Picture, Point, Quality, Rect, Region, YuvPicture};
use crate::media::{Codec, CodecSet, FrameRecord, SharedMedia};
use crate::quant_stats::{QuantStats, RectQuant};

/// One graphics frame the sink completed, for the session's frame notifications and statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GraphicsFrame {
    /// Time spent in the sink's methods for this frame, `end_frame` included: the composition's
    /// cost on the session thread.
    pub compose: Duration,
    /// H.264 pictures the sink got on the GPU in this frame.
    pub gpu_pictures: u32,
    /// H.264 pictures the sink got as planes in memory in this frame.
    pub plane_pictures: u32,
    /// The codecs the frame's commands used, whether or not the sink could take their pictures.
    pub codecs: CodecSet,
}

/// The codec of a `WireToSurface1` command or bitmap update.
fn codec(id: ironrdp_client::config::Codec1Type) -> Codec {
    use ironrdp_client::config::Codec1Type;
    match id {
        Codec1Type::Uncompressed => Codec::Uncompressed,
        Codec1Type::RemoteFx => Codec::RemoteFx,
        Codec1Type::ClearCodec => Codec::ClearCodec,
        Codec1Type::Planar => Codec::Planar,
        Codec1Type::Avc420 => Codec::Avc420,
        Codec1Type::Alpha => Codec::Alpha,
        Codec1Type::Avc444 => Codec::Avc444,
        Codec1Type::Avc444v2 => Codec::Avc444v2,
    }
}

/// A decoder's GPU picture as plain data, or `None` for a kind of picture this session does not
/// know.
fn gpu_picture(picture: &OpaquePicture) -> Option<GpuPicture> {
    #[cfg(windows)]
    if let Some(shared) = picture.downcast_ref::<ironrdp_client::h264::SharedNv12Picture>() {
        return shared_picture(shared);
    }
    let _ = picture;
    None
}

/// The Media Foundation decoder's shared texture. The handles' values stay valid while the
/// `GpuPicture` holds the decoder's picture.
#[cfg(windows)]
fn shared_picture(shared: &ironrdp_client::h264::SharedNv12Picture) -> Option<GpuPicture> {
    use std::os::windows::io::AsRawHandle as _;

    use crate::graphics::{AdapterLuid, SharedFenceValue, SharedNv12Texture};

    let texture = SharedNv12Texture {
        handle: shared.texture_handle().as_raw_handle().addr(),
        id: shared.texture_id(),
        width: shared.width(),
        height: shared.height(),
    };
    let fence = SharedFenceValue { handle: shared.fence_handle().as_raw_handle().addr(), id: shared.fence_id(), value: shared.fence_value() };
    let luid = shared.adapter_luid();
    GpuPicture::new(texture, fence, AdapterLuid { low_part: luid.low_part, high_part: luid.high_part }, shared.clone())
}

/// A decoded picture the adapter passes on: planes borrowed from IronRDP, or a GPU picture made
/// here.
enum Passed<'a> {
    Planes(YuvPicture<'a>),
    Gpu(GpuPicture),
}

impl Passed<'_> {
    fn picture(&self) -> Picture<'_> {
        match self {
            Passed::Planes(planes) => Picture::Planes(*planes),
            Passed::Gpu(gpu) => Picture::Gpu(gpu),
        }
    }
}

/// Why a decoded picture is not passed on.
enum NotPassed {
    /// A GPU picture of a kind this session does not know.
    UnknownGpuPicture,
    /// RGBA, which AVC444 cannot use.
    NotYuv,
}

fn passed(picture: &DecodedPicture) -> Result<Passed<'_>, NotPassed> {
    match picture {
        DecodedPicture::Yuv420(frame) => Ok(Passed::Planes(YuvPicture::new(frame))),
        DecodedPicture::Opaque(opaque) => gpu_picture(opaque).map(Passed::Gpu).ok_or(NotPassed::UnknownGpuPicture),
        _ => Err(NotPassed::NotYuv),
    }
}

fn rect(r: &ExclusiveRectangle) -> Rect {
    Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

fn rects(rs: &[ExclusiveRectangle]) -> Vec<Rect> {
    rs.iter().map(rect).collect()
}

fn points(ps: &[ironrdp_client::config::Point]) -> Vec<Point> {
    ps.iter().map(|p| Point { x: p.x, y: p.y }).collect()
}

/// What IronRDP's `blit_region` paints of `rgba` into `dest` on a `surface`-sized surface: every
/// row whose visible part the data holds. Data at least as long as the rectangle is passed on as
/// it is; shorter data is cut to the rows it covers and padded to whole rows (the padding falls
/// outside the surface). `None` when no row would be painted.
pub(crate) fn fit_rgba(dest: Rect, surface: (u16, u16), rgba: &[u8]) -> Option<(Rect, Cow<'_, [u8]>)> {
    let w = usize::from(dest.right.saturating_sub(dest.left));
    let h = usize::from(dest.bottom.saturating_sub(dest.top));
    let row = w * 4;
    if rgba.len() >= row * h {
        return Some((dest, Cow::Borrowed(rgba)));
    }
    let cols = w.min(usize::from(surface.0.saturating_sub(dest.left)));
    let visible = h.min(usize::from(surface.1.saturating_sub(dest.top)));
    if cols == 0 || rgba.len() < cols * 4 {
        return None;
    }
    // Row r is painted when r * row + cols * 4 <= len.
    let rows = ((rgba.len() - cols * 4) / row + 1).min(visible);
    if rows == 0 {
        return None;
    }
    let mut padded = vec![0; row * rows];
    let have = rgba.len().min(padded.len());
    padded[..have].copy_from_slice(&rgba[..have]);
    let rows = u16::try_from(rows).unwrap_or(u16::MAX);
    Some((Rect { bottom: dest.top + rows, ..dest }, Cow::Owned(padded)))
}

/// IronRDP's `copy_frame_region`: `region` (within the frame) of an RGBA frame, row by row; rows
/// past the end of the frame's data are left out.
fn copy_frame_region(frame: &DecodedFrame, region: Rect) -> Vec<u8> {
    let stride = usize::try_from(frame.width()).unwrap_or(usize::MAX).saturating_mul(4);
    let row_bytes = usize::from(region.right.saturating_sub(region.left)) * 4;
    let left = usize::from(region.left) * 4;
    let data = frame.data();
    let mut out = Vec::with_capacity(row_bytes * usize::from(region.bottom.saturating_sub(region.top)));
    for row in region.top..region.bottom {
        let start = usize::from(row).saturating_mul(stride).saturating_add(left);
        match data.get(start..start.saturating_add(row_bytes)) {
            Some(bytes) => out.extend_from_slice(bytes),
            None => break,
        }
    }
    out
}

/// IronRDP's graphics pipeline handler in external composition, feeding a [`GraphicsSink`].
pub(crate) struct SinkAdapter {
    sink: Box<dyn GraphicsSink>,
    /// Where completed frames are announced; `None` in tests that only look at the sink.
    frames: Option<UnboundedSender<GraphicsFrame>>,
    /// Surface sizes, for the pictures clipped here.
    surfaces: std::collections::BTreeMap<u16, (u16, u16)>,
    /// Time spent in the sink and pictures passed since the last completed frame.
    frame: GraphicsFrame,
    /// An opaque (GPU) picture of an unknown kind was reported once already.
    warned_opaque: bool,
    /// The H.264 pictures' quantization and quality values, collected only while they are logged.
    quant: QuantStats,
    /// Where completed frames are recorded for the connection-info panel.
    media: Option<SharedMedia>,
}

impl SinkAdapter {
    pub(crate) fn new(sink: Box<dyn GraphicsSink>, frames: Option<UnboundedSender<GraphicsFrame>>) -> Self {
        Self {
            sink,
            frames,
            surfaces: std::collections::BTreeMap::new(),
            frame: GraphicsFrame::default(),
            warned_opaque: false,
            quant: QuantStats::default(),
            media: None,
        }
    }

    /// Also records each completed frame in `media`.
    pub(crate) fn with_media(mut self, media: SharedMedia) -> Self {
        self.media = Some(media);
        self
    }

    /// Calls the sink and adds the time it took to the frame's composition time.
    fn timed(&mut self, call: impl FnOnce(&mut dyn GraphicsSink)) {
        let started = Instant::now();
        call(self.sink.as_mut());
        self.frame.compose += started.elapsed();
    }

    /// Counts a picture passed to the sink.
    fn count(&mut self, picture: &Passed<'_>) {
        match picture {
            Passed::Planes(_) => self.frame.plane_pictures += 1,
            Passed::Gpu(_) => self.frame.gpu_pictures += 1,
        }
    }

    fn surface_size(&self, surface: u16) -> Option<(u16, u16)> {
        self.surfaces.get(&surface).copied()
    }

    /// Passes RGBA pixels on, cut the way IronRDP paints data shorter than its rectangle. IronRDP
    /// still counts the whole rectangle as changed, so the sink is told that first: the painted part
    /// it then records falls inside it and adds nothing.
    fn upload(&mut self, surface: u16, dest: Rect, rgba: &[u8]) {
        let size = self.surface_size(surface).unwrap_or((u16::MAX, u16::MAX));
        let fitted = fit_rgba(dest, size, rgba);
        if !matches!(&fitted, Some((_, Cow::Borrowed(_)))) {
            tracing::debug!(surface, ?dest, bytes = rgba.len(), "pixel data shorter than its rectangle; painting the rows it covers");
            self.timed(|sink| sink.invalidate(surface, dest));
        }
        if let Some((painted, data)) = fitted {
            self.timed(|sink| sink.upload_rgba(surface, painted, &data));
        }
    }

    fn skip_opaque(&mut self) {
        if !self.warned_opaque {
            self.warned_opaque = true;
            tracing::warn!("the H.264 decoder returned a GPU picture of a kind this client does not know; such updates are skipped");
        }
    }

    /// An AVC420 picture from a decoder that converts to RGBA itself, painted as IronRDP's
    /// `paint_avc420` paints it: each region clipped to the surface and the picture, from the same
    /// coordinates; without regions the destination from the picture's corner.
    fn avc420_rgba(&mut self, surface: u16, dest: &ExclusiveRectangle, regions: &[ExclusiveRectangle], frame: &DecodedFrame) {
        let dest = rect(dest);
        if regions.is_empty() {
            let (w, h) = (dest.right.saturating_sub(dest.left), dest.bottom.saturating_sub(dest.top));
            let data = copy_frame_region(frame, Rect { left: 0, top: 0, right: w, bottom: h });
            self.upload(surface, dest, &data);
            return;
        }
        let (sw, sh) = self.surface_size(surface).unwrap_or((dest.right, dest.bottom));
        let fw = u16::try_from(frame.width()).unwrap_or(u16::MAX);
        let fh = u16::try_from(frame.height()).unwrap_or(u16::MAX);
        for region in regions.iter().map(rect) {
            let right = region.right.min(sw).min(fw);
            let bottom = region.bottom.min(sh).min(fh);
            if region.left >= right || region.top >= bottom {
                tracing::debug!(surface, ?region, "AVC420 region empty after clipping to the surface and picture; skipped");
                continue;
            }
            let clipped = Rect { right, bottom, ..region };
            let data = copy_frame_region(frame, clipped);
            self.upload(surface, clipped, &data);
        }
    }
}

impl SinkAdapter {
    /// An AVC420 picture for `surface`: `rects` (with their `quant` values) of the picture, or
    /// without rectangles `dest` from its corner. RDP's graphics channel and the frame streams
    /// both paint through here.
    pub(crate) fn paint_avc420(
        &mut self,
        surface: u16,
        dest: &ExclusiveRectangle,
        rects: &[ExclusiveRectangle],
        quant: &[QuantQuality],
        picture: &DecodedPicture,
    ) {
        self.frame.codecs.insert(Codec::Avc420);
        if QuantStats::enabled() {
            self.quant.avc420(Instant::now(), rect_quants(rects, quant));
        }
        let passed = match (picture, passed(picture)) {
            (_, Ok(picture)) => picture,
            (DecodedPicture::Rgba(frame), _) => return self.avc420_rgba(surface, dest, rects, frame),
            (_, Err(NotPassed::UnknownGpuPicture)) => return self.skip_opaque(),
            (_, Err(NotPassed::NotYuv)) => return tracing::debug!(surface, "AVC420 picture of an unknown kind; skipped"),
        };
        self.count(&passed);
        if rects.is_empty() {
            let dest = rect(dest);
            self.timed(|sink| sink.avc420_at(surface, passed.picture(), dest));
        } else {
            let regions = regions(rects, quant);
            self.timed(|sink| sink.avc420(surface, passed.picture(), &regions));
        }
    }

    /// A frame starts.
    pub(crate) fn begin_frame(&mut self) {
        self.timed(|sink| sink.start_frame());
    }

    /// The frame is complete: the sink ends it, and it is recorded and announced.
    pub(crate) fn finish_frame(&mut self) {
        self.timed(|sink| sink.end_frame());
        let mut frame = std::mem::take(&mut self.frame);
        // Progressive tiles arrive as uncompressed bitmap updates: a frame with Progressive counts
        // its uncompressed updates as Progressive (a real uncompressed update beside it is not told).
        if frame.codecs.contains(Codec::Progressive) {
            frame.codecs.remove(Codec::Uncompressed);
        }
        if let Some(media) = &self.media {
            media.frame_done(FrameRecord {
                codecs: frame.codecs,
                gpu_pictures: frame.gpu_pictures,
                plane_pictures: frame.plane_pictures,
                ..FrameRecord::default()
            });
        }
        if QuantStats::enabled() {
            self.quant.end_frame_and_log(Instant::now());
        }
        if let Some(frames) = &self.frames {
            // The session loop may have ended; the frame then has nobody to tell.
            let _ = frames.send(frame);
        }
    }
}

impl GraphicsPipelineHandler for SinkAdapter {
    // `capabilities` stays IronRDP's default; the session's own sets take precedence over it.

    fn on_capabilities_confirmed(&mut self, _caps: &CapabilitySet) {
        // A capability exchange starts the channel over (IronRDP's `restart_channel_state`).
        self.surfaces.clear();
        self.timed(|sink| sink.restart());
    }

    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        // IronRDP calls this only for sizes its output allows (at most 32766 on an edge).
        let (Ok(w), Ok(h)) = (u16::try_from(width), u16::try_from(height)) else {
            tracing::debug!(width, height, "graphics reset larger than an output can be; ignored");
            return;
        };
        self.surfaces.clear();
        self.timed(|sink| sink.reset(w, h));
    }

    fn on_reset_graphics_rejected(&mut self, width: u32, height: u32) {
        // IronRDP drops every surface even so, and keeps the output it had.
        tracing::debug!(width, height, "graphics reset rejected; surfaces dropped");
        let surfaces: Vec<u16> = std::mem::take(&mut self.surfaces).into_keys().collect();
        self.timed(|sink| surfaces.iter().for_each(|&id| sink.delete_surface(id)));
    }

    fn on_surface_created(&mut self, surface: &Surface) {
        let (id, w, h) = (surface.id, surface.width, surface.height);
        self.surfaces.insert(id, (w, h));
        self.timed(|sink| sink.create_surface(id, w, h));
    }

    fn on_surface_deleted(&mut self, surface_id: u16) {
        self.surfaces.remove(&surface_id);
        self.timed(|sink| sink.delete_surface(surface_id));
    }

    fn on_surface_mapped(&mut self, surface_id: u16, origin_x: u32, origin_y: u32) {
        self.timed(|sink| sink.map_surface(surface_id, origin_x, origin_y));
    }

    fn on_map_surface_to_scaled_output(&mut self, pdu: &MapSurfaceToScaledOutputPdu) {
        // Called for unknown surfaces too, which IronRDP ignores.
        if self.surfaces.contains_key(&pdu.surface_id) {
            let p = pdu;
            self.timed(|sink| sink.map_surface_scaled(p.surface_id, p.output_origin_x, p.output_origin_y, p.target_width, p.target_height));
        }
    }

    fn on_map_surface_to_window(&mut self, pdu: &MapSurfaceToWindowPdu) {
        tracing::debug!(surface = pdu.surface_id, "surface mapped to a RemoteApp window, which this client does not show");
    }

    fn on_map_surface_to_scaled_window(&mut self, pdu: &MapSurfaceToScaledWindowPdu) {
        tracing::debug!(surface = pdu.surface_id, "surface mapped to a RemoteApp window, which this client does not show");
    }

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        // RemoteFX Progressive tiles come as uncompressed updates; see `on_frame_complete`.
        self.frame.codecs.insert(codec(update.codec_id));
        self.upload(update.surface_id, rect(&update.destination_rectangle), &update.data);
    }

    fn on_alpha_updated(&mut self, update: &AlphaUpdate) {
        self.frame.codecs.insert(Codec::Alpha);
        let dest = rect(&update.destination_rectangle);
        self.timed(|sink| sink.write_alpha(update.surface_id, dest, &update.data));
    }

    fn on_solid_fill(&mut self, pdu: &SolidFillPdu) {
        let color = Color { r: pdu.fill_pixel.r, g: pdu.fill_pixel.g, b: pdu.fill_pixel.b };
        let rs = rects(&pdu.rectangles);
        self.timed(|sink| sink.solid_fill(pdu.surface_id, color, &rs));
    }

    fn on_surface_to_surface(&mut self, pdu: &SurfaceToSurfacePdu) {
        let ps = points(&pdu.destination_points);
        let r = rect(&pdu.source_rectangle);
        self.timed(|sink| sink.surface_to_surface(pdu.source_surface_id, r, pdu.destination_surface_id, &ps));
    }

    fn on_surface_to_cache(&mut self, pdu: &SurfaceToCachePdu) {
        let r = rect(&pdu.source_rectangle);
        self.timed(|sink| sink.surface_to_cache(pdu.surface_id, r, pdu.cache_slot));
    }

    fn on_cache_to_surface(&mut self, pdu: &CacheToSurfacePdu) {
        let ps = points(&pdu.destination_points);
        self.timed(|sink| sink.cache_to_surface(pdu.cache_slot, pdu.surface_id, &ps));
    }

    fn on_evict_cache_entry(&mut self, pdu: &EvictCacheEntryPdu) {
        self.timed(|sink| sink.evict(pdu.cache_slot));
    }

    fn on_avc420_picture(&mut self, update: &Avc420Update<'_>) {
        let view = &update.view;
        self.paint_avc420(update.surface_id, update.destination_rectangle, view.region_rectangles, view.quant_quality, view.picture);
    }

    fn on_avc444_picture(&mut self, update: &Avc444Update<'_>) {
        let surface = update.surface_id;
        if QuantStats::enabled() {
            self.quant.avc444(
                Instant::now(),
                update.main.as_ref().map(|v| rect_quants(v.region_rectangles, v.quant_quality)),
                update.auxiliary.as_ref().map(|v| rect_quants(v.region_rectangles, v.quant_quality)),
            );
        }
        let variant = match update.layout {
            Avc444Layout::V1 => Avc444Variant::V1,
            Avc444Layout::V2 => Avc444Variant::V2,
            #[allow(unreachable_patterns)]
            _ => {
                tracing::debug!(surface, "AVC444 layout unknown; skipped");
                return;
            }
        };
        self.frame.codecs.insert(match variant {
            Avc444Variant::V1 => Codec::Avc444,
            Avc444Variant::V2 => Codec::Avc444v2,
        });
        // Both views must be YUV pictures, planes or on the GPU: the merge works on the planes.
        let (main, aux) = match (view_picture(update.main.as_ref()), view_picture(update.auxiliary.as_ref())) {
            (Ok(main), Ok(aux)) => (main, aux),
            (Err(NotPassed::UnknownGpuPicture), _) | (_, Err(NotPassed::UnknownGpuPicture)) => return self.skip_opaque(),
            _ => {
                tracing::debug!(surface, "AVC444 view without YUV planes; skipped");
                return;
            }
        };
        for (picture, _) in main.iter().chain(&aux) {
            self.count(picture);
        }
        let main = main.as_ref().map(|(picture, regions)| Avc444View { picture: picture.picture(), regions });
        let aux = aux.as_ref().map(|(picture, regions)| Avc444View { picture: picture.picture(), regions });
        self.timed(|sink| sink.avc444(surface, variant, main, aux));
    }

    fn on_start_frame(&mut self, _frame_id: u32, _timestamp: Timestamp) {
        self.begin_frame();
    }

    fn on_frame_complete(&mut self, _frame_id: u32) {
        self.finish_frame();
    }

    fn on_close(&mut self) {
        self.surfaces.clear();
        self.timed(|sink| sink.restart());
    }

    fn on_wire_to_surface2(&mut self, _pdu: &ironrdp_client::config::WireToSurface2Pdu) {
        self.frame.codecs.insert(Codec::Progressive);
    }

    fn on_unhandled_pdu(&mut self, pdu: &GfxPdu) {
        if let GfxPdu::WireToSurface1(wire) = pdu {
            self.frame.codecs.insert(codec(wire.codec_id));
        }
        tracing::debug!(pdu = pdu_name(pdu), "graphics command not composed");
    }
}

/// How long the frame streams' reader waits for RDP's own frame to end before it draws anyway
/// (a connection that ended inside a frame never ends it).
const RDP_FRAME_WAIT: Duration = Duration::from_secs(1);

/// One connection's sink adapter, shared between IronRDP's graphics pipeline ([`RdpSide`]) and
/// the reader of the frame streams (`quic::frames`). Whichever side draws a frame holds the sink
/// from its start to its end: the reader draws a whole frame under the lock, and while RDP's
/// channel is inside a frame (between its start and its end, which can come in separate
/// messages) the reader waits. Also counts the surfaces RDP's channel made: the graphics epoch
/// a frame stream's frame names.
pub(crate) struct SharedAdapter {
    state: Mutex<SharedState>,
    turn: Condvar,
}

struct SharedState {
    adapter: SinkAdapter,
    /// RDP's channel is between a frame's start and its end.
    rdp_in_frame: bool,
    /// Surfaces RDP's channel made on this connection.
    epoch: u32,
}

impl SharedAdapter {
    pub(crate) fn new(adapter: SinkAdapter) -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(SharedState { adapter, rdp_in_frame: false, epoch: 0 }), turn: Condvar::new() })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A call from RDP's channel.
    fn rdp(&self, call: impl FnOnce(&mut SharedState)) {
        let mut state = self.lock();
        call(&mut state);
        drop(state);
        self.turn.notify_all();
    }
}

impl crate::quic::frames::FrameTarget for SharedAdapter {
    fn epoch(&self) -> u32 {
        self.lock().epoch
    }

    fn draw(&self, header: &rmstsc_wire::FrameHeader, picture: &DecodedPicture) -> bool {
        let rects: Vec<ExclusiveRectangle> = header
            .regions
            .iter()
            .map(|r| ExclusiveRectangle { left: r.left, top: r.top, right: r.right.saturating_add(1), bottom: r.bottom.saturating_add(1) })
            .collect();
        let quant: Vec<QuantQuality> =
            header.regions.iter().map(|r| QuantQuality { quantization_parameter: r.qp, progressive: false, quality: r.quality }).collect();
        let Some(dest) = rects.iter().cloned().reduce(|a, b| ExclusiveRectangle {
            left: a.left.min(b.left),
            top: a.top.min(b.top),
            right: a.right.max(b.right),
            bottom: a.bottom.max(b.bottom),
        }) else {
            return false;
        };
        let mut state = self.lock();
        let deadline = Instant::now() + RDP_FRAME_WAIT;
        while state.rdp_in_frame {
            let now = Instant::now();
            if now >= deadline {
                tracing::debug!("RDP's graphics frame did not end; drawing a frame stream's frame anyway");
                break;
            }
            state = self.turn.wait_timeout(state, deadline - now).unwrap_or_else(PoisonError::into_inner).0;
        }
        let adapter = &mut state.adapter;
        adapter.begin_frame();
        adapter.paint_avc420(header.surface, &dest, &rects, &quant, picture);
        adapter.finish_frame();
        true
    }
}

/// IronRDP's side of a [`SharedAdapter`]: its graphics pipeline handler.
pub(crate) struct RdpSide(pub(crate) Arc<SharedAdapter>);

impl GraphicsPipelineHandler for RdpSide {
    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        self.0.rdp(|s| {
            s.rdp_in_frame = false;
            s.adapter.on_capabilities_confirmed(caps);
        });
    }

    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        self.0.rdp(|s| s.adapter.on_reset_graphics(width, height));
    }

    fn on_reset_graphics_rejected(&mut self, width: u32, height: u32) {
        self.0.rdp(|s| s.adapter.on_reset_graphics_rejected(width, height));
    }

    fn on_surface_created(&mut self, surface: &Surface) {
        self.0.rdp(|s| {
            s.epoch = s.epoch.wrapping_add(1);
            s.adapter.on_surface_created(surface);
        });
    }

    fn on_surface_deleted(&mut self, surface_id: u16) {
        self.0.rdp(|s| s.adapter.on_surface_deleted(surface_id));
    }

    fn on_surface_mapped(&mut self, surface_id: u16, origin_x: u32, origin_y: u32) {
        self.0.rdp(|s| s.adapter.on_surface_mapped(surface_id, origin_x, origin_y));
    }

    fn on_map_surface_to_scaled_output(&mut self, pdu: &MapSurfaceToScaledOutputPdu) {
        self.0.rdp(|s| s.adapter.on_map_surface_to_scaled_output(pdu));
    }

    fn on_map_surface_to_window(&mut self, pdu: &MapSurfaceToWindowPdu) {
        self.0.rdp(|s| s.adapter.on_map_surface_to_window(pdu));
    }

    fn on_map_surface_to_scaled_window(&mut self, pdu: &MapSurfaceToScaledWindowPdu) {
        self.0.rdp(|s| s.adapter.on_map_surface_to_scaled_window(pdu));
    }

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        self.0.rdp(|s| s.adapter.on_bitmap_updated(update));
    }

    fn on_alpha_updated(&mut self, update: &AlphaUpdate) {
        self.0.rdp(|s| s.adapter.on_alpha_updated(update));
    }

    fn on_solid_fill(&mut self, pdu: &SolidFillPdu) {
        self.0.rdp(|s| s.adapter.on_solid_fill(pdu));
    }

    fn on_surface_to_surface(&mut self, pdu: &SurfaceToSurfacePdu) {
        self.0.rdp(|s| s.adapter.on_surface_to_surface(pdu));
    }

    fn on_surface_to_cache(&mut self, pdu: &SurfaceToCachePdu) {
        self.0.rdp(|s| s.adapter.on_surface_to_cache(pdu));
    }

    fn on_cache_to_surface(&mut self, pdu: &CacheToSurfacePdu) {
        self.0.rdp(|s| s.adapter.on_cache_to_surface(pdu));
    }

    fn on_evict_cache_entry(&mut self, pdu: &EvictCacheEntryPdu) {
        self.0.rdp(|s| s.adapter.on_evict_cache_entry(pdu));
    }

    fn on_avc420_picture(&mut self, update: &Avc420Update<'_>) {
        self.0.rdp(|s| s.adapter.on_avc420_picture(update));
    }

    fn on_avc444_picture(&mut self, update: &Avc444Update<'_>) {
        self.0.rdp(|s| s.adapter.on_avc444_picture(update));
    }

    fn on_start_frame(&mut self, frame_id: u32, timestamp: Timestamp) {
        self.0.rdp(|s| {
            s.rdp_in_frame = true;
            s.adapter.on_start_frame(frame_id, timestamp);
        });
    }

    fn on_frame_complete(&mut self, frame_id: u32) {
        self.0.rdp(|s| {
            s.adapter.on_frame_complete(frame_id);
            s.rdp_in_frame = false;
        });
    }

    fn on_close(&mut self) {
        self.0.rdp(|s| {
            s.rdp_in_frame = false;
            s.adapter.on_close();
        });
    }

    fn on_wire_to_surface2(&mut self, pdu: &ironrdp_client::config::WireToSurface2Pdu) {
        self.0.rdp(|s| s.adapter.on_wire_to_surface2(pdu));
    }

    fn on_unhandled_pdu(&mut self, pdu: &GfxPdu) {
        self.0.rdp(|s| s.adapter.on_unhandled_pdu(pdu));
    }
}

/// A view's region rectangles with their quantization and quality values, paired in order.
fn rect_quants<'a>(rects: &'a [ExclusiveRectangle], quant: &'a [QuantQuality]) -> impl Iterator<Item = RectQuant> + 'a {
    rects.iter().zip(quant).map(|(r, q)| RectQuant {
        width: r.right.saturating_sub(r.left),
        height: r.bottom.saturating_sub(r.top),
        qp: q.quantization_parameter,
        progressive: q.progressive,
        quality: q.quality,
    })
}

/// A view's region rectangles with their quantization and quality values, paired in order; a
/// rectangle without a value (the server sent fewer) gets `None`.
fn regions(rects: &[ExclusiveRectangle], quant: &[QuantQuality]) -> Vec<Region> {
    let quality = |q: &QuantQuality| Quality { qp: q.quantization_parameter, progressive: q.progressive, quality: q.quality };
    rects.iter().enumerate().map(|(i, r)| Region { rect: rect(r), quality: quant.get(i).map(quality) }).collect()
}

/// An AVC444 view's picture and regions, if it is present.
fn view_picture<'a>(view: Option<&H264View<'a>>) -> Result<Option<(Passed<'a>, Vec<Region>)>, NotPassed> {
    let Some(view) = view else { return Ok(None) };
    Ok(Some((passed(view.picture)?, regions(view.region_rectangles, view.quant_quality))))
}

fn pdu_name(pdu: &GfxPdu) -> &'static str {
    match pdu {
        GfxPdu::WireToSurface1(_) => "WireToSurface1",
        _ => "other",
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    //! The adapter driven by IronRDP's real graphics pipeline in external composition, with fake
    //! H.264 decoders, recording what reaches the sink.

    use std::sync::{Arc, Mutex};

    use ironrdp_client::config::{Codec1Type, Encoding, MapSurfaceToScaledOutputPdu};
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
    use ironrdp_egfx::decode::{DecodedFrame, DecodedPicture, DecoderError, DecoderResult, H264Decoder, OpaquePicture, Yuv420Frame};
    use ironrdp_egfx::pdu::{
        Avc420BitmapStream, Avc420Region, Avc444BitmapStream, CacheToSurfacePdu, CapabilitiesConfirmPdu, CapabilitiesV107Flags,
        CapabilitySet, Color as PduColor, CreateSurfacePdu, DeleteSurfacePdu, EndFramePdu, EvictCacheEntryPdu, GfxPdu, MapSurfaceToOutputPdu,
        PixelFormat, Point as PduPoint, QuantQuality, ResetGraphicsPdu, SolidFillPdu, StartFramePdu, SurfaceToCachePdu, SurfaceToSurfacePdu,
        Timestamp, WireToSurface1Pdu, encode_avc420_bitmap_stream,
    };
    use ironrdp_graphics::zgfx::wrap_uncompressed;
    use ironrdp_pdu::geometry::ExclusiveRectangle;
    use ironrdp_pdu::ironrdp_core::encode_vec;
    use tokio::sync::mpsc;

    use super::*;

    const SURFACE: u16 = 1;
    const SURFACE_W: u16 = 40;
    const SURFACE_H: u16 = 30;
    /// Decoded pictures are padded to whole macroblocks, as decoders deliver them.
    const PICTURE_W: u16 = 48;
    const PICTURE_H: u16 = 32;

    // -----------------------------------------------------------------------------------------
    // Recording sink

    /// A picture as far as a test can tell: planes by size and first luma sample, a GPU picture by
    /// its plain data.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Pic {
        Yuv(u16, u16, u8),
        Gpu(u16, u16, crate::graphics::SharedNv12Texture, crate::graphics::SharedFenceValue, crate::graphics::AdapterLuid),
    }

    fn pic(p: &Picture<'_>) -> Pic {
        match p {
            Picture::Planes(p) => Pic::Yuv(p.width(), p.height(), p.luma_row(0).unwrap()[0]),
            Picture::Gpu(p) => Pic::Gpu(p.width(), p.height(), p.texture(), p.fence(), p.adapter()),
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Call {
        Reset(u16, u16),
        Restart,
        Create(u16, u16, u16),
        Delete(u16),
        Map(u16, u32, u32),
        MapScaled(u16, u32, u32, u32, u32),
        Upload(u16, Rect, Vec<u8>),
        Invalidate(u16, Rect),
        Alpha(u16, Rect, Vec<u8>),
        Fill(u16, Color, Vec<Rect>),
        SurfaceToSurface(u16, Rect, u16, Vec<Point>),
        SurfaceToCache(u16, Rect, u16),
        CacheToSurface(u16, u16, Vec<Point>),
        Evict(u16),
        Avc420(u16, Pic, Vec<Region>),
        Avc420At(u16, Pic, Rect),
        Avc444(u16, Avc444Variant, Option<(Pic, Vec<Region>)>, Option<(Pic, Vec<Region>)>),
        Start,
        End,
    }

    #[derive(Clone, Default)]
    struct Recording(Arc<Mutex<Vec<Call>>>);

    impl Recording {
        fn push(&self, call: Call) {
            self.0.lock().unwrap().push(call);
        }
        fn take(&self) -> Vec<Call> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    fn view(v: Option<Avc444View<'_>>) -> Option<(Pic, Vec<Region>)> {
        v.map(|v| (pic(&v.picture), v.regions.to_vec()))
    }

    impl GraphicsSink for Recording {
        fn reset(&mut self, width: u16, height: u16) {
            self.push(Call::Reset(width, height));
        }
        fn restart(&mut self) {
            self.push(Call::Restart);
        }
        fn create_surface(&mut self, surface: u16, width: u16, height: u16) {
            self.push(Call::Create(surface, width, height));
        }
        fn delete_surface(&mut self, surface: u16) {
            self.push(Call::Delete(surface));
        }
        fn map_surface(&mut self, surface: u16, x: u32, y: u32) {
            self.push(Call::Map(surface, x, y));
        }
        fn map_surface_scaled(&mut self, surface: u16, x: u32, y: u32, width: u32, height: u32) {
            self.push(Call::MapScaled(surface, x, y, width, height));
        }
        fn upload_rgba(&mut self, surface: u16, dest: Rect, rgba: &[u8]) {
            self.push(Call::Upload(surface, dest, rgba.to_vec()));
        }
        fn invalidate(&mut self, surface: u16, rect: Rect) {
            self.push(Call::Invalidate(surface, rect));
        }
        fn write_alpha(&mut self, surface: u16, dest: Rect, alpha: &[u8]) {
            self.push(Call::Alpha(surface, dest, alpha.to_vec()));
        }
        fn solid_fill(&mut self, surface: u16, color: Color, rects: &[Rect]) {
            self.push(Call::Fill(surface, color, rects.to_vec()));
        }
        fn surface_to_surface(&mut self, source: u16, rect: Rect, destination: u16, points: &[Point]) {
            self.push(Call::SurfaceToSurface(source, rect, destination, points.to_vec()));
        }
        fn surface_to_cache(&mut self, surface: u16, rect: Rect, slot: u16) {
            self.push(Call::SurfaceToCache(surface, rect, slot));
        }
        fn cache_to_surface(&mut self, slot: u16, surface: u16, points: &[Point]) {
            self.push(Call::CacheToSurface(slot, surface, points.to_vec()));
        }
        fn evict(&mut self, slot: u16) {
            self.push(Call::Evict(slot));
        }
        fn avc420(&mut self, surface: u16, picture: Picture<'_>, regions: &[Region]) {
            self.push(Call::Avc420(surface, pic(&picture), regions.to_vec()));
        }
        fn avc420_at(&mut self, surface: u16, picture: Picture<'_>, dest: Rect) {
            self.push(Call::Avc420At(surface, pic(&picture), dest));
        }
        fn avc444(&mut self, surface: u16, variant: Avc444Variant, main: Option<Avc444View<'_>>, aux: Option<Avc444View<'_>>) {
            self.push(Call::Avc444(surface, variant, view(main), view(aux)));
        }
        fn start_frame(&mut self) {
            self.push(Call::Start);
        }
        fn end_frame(&mut self) {
            self.push(Call::End);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Decoders

    /// A `PICTURE_W` x `PICTURE_H` YUV picture whose luma is the first byte of the H.264 data.
    struct YuvDecoder;

    fn tagged(data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let tag = *data.first().ok_or_else(|| DecoderError::msg("no data"))?;
        let (w, h) = (usize::from(PICTURE_W), usize::from(PICTURE_H));
        Yuv420Frame::new(PICTURE_W, PICTURE_H, vec![tag; w * h], w, vec![128; w * h / 4], vec![128; w * h / 4], w / 2)
    }

    impl H264Decoder for YuvDecoder {
        fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
            Ok(tagged(data)?.to_rgba())
        }
        fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
            tagged(data)
        }
        fn supports_yuv420(&self) -> bool {
            true
        }
    }

    /// A decoder converting to RGBA itself: every pixel's bytes are (x, y, tag, 255).
    struct RgbaDecoder;

    impl H264Decoder for RgbaDecoder {
        fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
            let tag = *data.first().ok_or_else(|| DecoderError::msg("no data"))?;
            let mut rgba = Vec::new();
            for y in 0..PICTURE_H {
                for x in 0..PICTURE_W {
                    rgba.extend_from_slice(&[x as u8, y as u8, tag, 255]);
                }
            }
            Ok(DecodedFrame::new(rgba, u32::from(PICTURE_W), u32::from(PICTURE_H)))
        }
    }

    /// A decoder keeping its pictures on the GPU.
    struct GpuDecoder;

    impl H264Decoder for GpuDecoder {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Err(DecoderError::msg("GPU pictures only"))
        }
        fn decode_picture(&mut self, _data: &[u8]) -> DecoderResult<DecodedPicture> {
            Ok(OpaquePicture::new(Box::new(()), u32::from(PICTURE_W), u32::from(PICTURE_H)).into())
        }
        fn supports_opaque_pictures(&self) -> bool {
            true
        }
    }

    // -----------------------------------------------------------------------------------------
    // PDUs

    fn send(client: &mut GraphicsPipelineClient, pdus: &[GfxPdu]) {
        let mut payload = Vec::new();
        for pdu in pdus {
            payload.extend(encode_vec(pdu).unwrap());
        }
        client.process(0, &wrap_uncompressed(&payload)).expect("the pipeline takes the PDUs");
    }

    fn r(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
        ExclusiveRectangle { left, top, right, bottom }
    }

    fn rr(left: u16, top: u16, right: u16, bottom: u16) -> Rect {
        Rect { left, top, right, bottom }
    }

    /// Regions with the quality the test PDUs give unless they say otherwise: QP 22, quality 100.
    fn finals(rects: &[Rect]) -> Vec<Region> {
        rects.iter().map(|&rect| Region { rect, quality: Some(Quality { qp: 22, progressive: false, quality: 100 }) }).collect()
    }

    fn start(id: u32) -> GfxPdu {
        GfxPdu::StartFrame(StartFramePdu { timestamp: Timestamp { milliseconds: 0, seconds: 0, minutes: 0, hours: 0 }, frame_id: id })
    }

    fn end(id: u32) -> GfxPdu {
        GfxPdu::EndFrame(EndFramePdu { frame_id: id })
    }

    fn confirm() -> GfxPdu {
        GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() }))
    }

    fn reset(width: u32, height: u32) -> GfxPdu {
        GfxPdu::ResetGraphics(ResetGraphicsPdu { width, height, monitors: vec![] })
    }

    fn create(surface_id: u16, width: u16, height: u16) -> GfxPdu {
        GfxPdu::CreateSurface(CreateSurfacePdu { surface_id, width, height, pixel_format: PixelFormat::XRgb })
    }

    fn wire(codec_id: Codec1Type, destination_rectangle: ExclusiveRectangle, bitmap_data: Vec<u8>) -> GfxPdu {
        wire_to(SURFACE, codec_id, destination_rectangle, bitmap_data)
    }

    fn wire_to(surface_id: u16, codec_id: Codec1Type, destination_rectangle: ExclusiveRectangle, bitmap_data: Vec<u8>) -> GfxPdu {
        GfxPdu::WireToSurface1(WireToSurface1Pdu {
            surface_id,
            codec_id,
            pixel_format: PixelFormat::XRgb,
            destination_rectangle,
            bitmap_data,
        })
    }

    fn region(rect: &ExclusiveRectangle) -> Avc420Region {
        Avc420Region { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom, quantization_parameter: 22, quality: 100 }
    }

    fn avc420(dest: ExclusiveRectangle, regions: &[ExclusiveRectangle], tag: u8) -> GfxPdu {
        let regions: Vec<_> = regions.iter().map(region).collect();
        wire(Codec1Type::Avc420, dest, encode_avc420_bitmap_stream(&regions, &[tag]))
    }

    fn avc444(codec: Codec1Type, encoding: Encoding, main: (&[ExclusiveRectangle], u8), aux: Option<(&[ExclusiveRectangle], u8)>) -> GfxPdu {
        let quality = |n: usize| vec![QuantQuality { quantization_parameter: 22, progressive: false, quality: 100 }; n];
        let data1 = [main.1];
        let data2 = aux.map(|a| [a.1]);
        let stream = Avc444BitmapStream {
            encoding,
            stream1: Avc420BitmapStream { rectangles: main.0.to_vec(), quant_qual_vals: quality(main.0.len()), data: &data1 },
            stream2: aux.zip(data2.as_ref()).map(|(a, data)| Avc420BitmapStream {
                rectangles: a.0.to_vec(),
                quant_qual_vals: quality(a.0.len()),
                data,
            }),
        };
        wire(codec, r(0, 0, SURFACE_W, SURFACE_H), encode_vec(&stream).unwrap())
    }

    /// A pipeline composing through the adapter into a recording sink, confirmed, with the output
    /// reset to 64 x 48 and `SURFACE` created and mapped; returns the setup's calls too.
    fn pipeline(
        decoder: Option<Box<dyn H264Decoder>>,
    ) -> (GraphicsPipelineClient, Recording, mpsc::UnboundedReceiver<GraphicsFrame>, Vec<Call>) {
        let recording = Recording::default();
        let (tx, rx) = mpsc::unbounded_channel();
        let adapter = SinkAdapter::new(Box::new(recording.clone()), Some(tx));
        let mut client = GraphicsPipelineClient::new(Box::new(adapter), decoder).with_external_composition();
        client.start(0).unwrap();
        send(
            &mut client,
            &[
                confirm(),
                reset(64, 48),
                create(SURFACE, SURFACE_W, SURFACE_H),
                GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu { surface_id: SURFACE, output_origin_x: 0, output_origin_y: 0 }),
            ],
        );
        let setup = recording.take();
        (client, recording, rx, setup)
    }

    // -----------------------------------------------------------------------------------------
    // Tests

    #[test]
    fn setup_restarts_resets_creates_and_maps() {
        let (_client, _recording, _rx, setup) = pipeline(None);
        assert_eq!(setup, vec![Call::Restart, Call::Reset(64, 48), Call::Create(SURFACE, SURFACE_W, SURFACE_H), Call::Map(SURFACE, 0, 0)]);
    }

    #[test]
    fn every_command_reaches_the_sink_as_plain_data_and_each_frame_is_announced() {
        let (mut client, recording, mut rx, _) = pipeline(None);
        // Uncompressed pixels are 32-bit 0xAARRGGBB, little-endian; IronRDP makes them opaque RGBA.
        let bgrx = vec![10, 20, 30, 0, 40, 50, 60, 0];
        send(
            &mut client,
            &[
                start(7),
                wire(Codec1Type::Uncompressed, r(1, 1, 3, 2), bgrx),
                GfxPdu::SolidFill(SolidFillPdu { surface_id: SURFACE, fill_pixel: PduColor { b: 1, g: 2, r: 3, xa: 0 }, rectangles: vec![r(4, 4, 8, 8), r(38, 28, 50, 50)] }),
                GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu {
                    source_surface_id: SURFACE,
                    destination_surface_id: SURFACE,
                    source_rectangle: r(0, 0, 4, 4),
                    destination_points: vec![PduPoint { x: 8, y: 8 }, PduPoint { x: 39, y: 29 }],
                }),
                GfxPdu::SurfaceToCache(SurfaceToCachePdu { surface_id: SURFACE, cache_key: 0xABCD, cache_slot: 3, source_rectangle: r(0, 0, 4, 4) }),
                GfxPdu::CacheToSurface(CacheToSurfacePdu { cache_slot: 3, surface_id: SURFACE, destination_points: vec![PduPoint { x: 16, y: 16 }] }),
                GfxPdu::EvictCacheEntry(EvictCacheEntryPdu { cache_slot: 3 }),
                end(7),
            ],
        );
        assert_eq!(
            recording.take(),
            vec![
                Call::Start,
                Call::Upload(SURFACE, rr(1, 1, 3, 2), vec![30, 20, 10, 255, 60, 50, 40, 255]),
                // Rectangles and points as the server sent them; the sink clips.
                Call::Fill(SURFACE, Color { r: 3, g: 2, b: 1 }, vec![rr(4, 4, 8, 8), rr(38, 28, 50, 50)]),
                Call::SurfaceToSurface(SURFACE, rr(0, 0, 4, 4), SURFACE, vec![Point { x: 8, y: 8 }, Point { x: 39, y: 29 }]),
                Call::SurfaceToCache(SURFACE, rr(0, 0, 4, 4), 3),
                Call::CacheToSurface(3, SURFACE, vec![Point { x: 16, y: 16 }]),
                Call::Evict(3),
                Call::End,
            ]
        );
        assert!(rx.try_recv().is_ok(), "the completed frame is announced");
        assert!(rx.try_recv().is_err(), "once");
        send(&mut client, &[start(8), end(8)]);
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn a_scaled_mapping_follows_the_plain_one_and_unknown_surfaces_are_left_out() {
        let (mut client, recording, _rx, _) = pipeline(None);
        let scaled = |surface_id| {
            GfxPdu::MapSurfaceToScaledOutput(MapSurfaceToScaledOutputPdu {
                surface_id,
                output_origin_x: 5,
                output_origin_y: 6,
                target_width: 20,
                target_height: 15,
            })
        };
        send(&mut client, &[scaled(SURFACE), scaled(9)]);
        assert_eq!(recording.take(), vec![Call::Map(SURFACE, 5, 6), Call::MapScaled(SURFACE, 5, 6, 20, 15)]);
    }

    #[test]
    fn avc420_regions_arrive_as_sent_and_without_regions_the_destination_is_painted_from_the_corner() {
        let (mut client, recording, _rx, _) = pipeline(Some(Box::new(YuvDecoder)));
        // One region inside, one crossing the surface's edges and the picture's: raw, unclipped.
        let regions = [r(2, 2, 10, 6), r(30, 20, 50, 40)];
        send(&mut client, &[start(1), avc420(r(2, 2, 40, 30), &regions, 41), avc420(r(8, 4, 24, 20), &[], 42), end(1)]);
        assert_eq!(
            recording.take(),
            vec![
                Call::Start,
                Call::Avc420(SURFACE, Pic::Yuv(PICTURE_W, PICTURE_H, 41), finals(&[rr(2, 2, 10, 6), rr(30, 20, 50, 40)])),
                Call::Avc420At(SURFACE, Pic::Yuv(PICTURE_W, PICTURE_H, 42), rr(8, 4, 24, 20)),
                Call::End,
            ]
        );
    }

    #[test]
    fn avc444_lc_values_select_the_main_and_auxiliary_views() {
        let (mut client, recording, _rx, _) = pipeline(Some(Box::new(YuvDecoder)));
        let main = [r(0, 0, 16, 16)];
        let aux = [r(8, 8, 40, 30), r(0, 0, 2, 2)];
        send(
            &mut client,
            &[
                // LC 0: both views (V1 layout).
                avc444(Codec1Type::Avc444, Encoding::LUMA_AND_CHROMA, (&main, 50), Some((&aux, 51))),
                // LC 1: the main view alone (V2 layout).
                avc444(Codec1Type::Avc444v2, Encoding::LUMA, (&main, 52), None),
                // LC 2: the auxiliary view alone; its stream is the first one.
                avc444(Codec1Type::Avc444v2, Encoding::CHROMA, (&aux, 53), None),
            ],
        );
        let p = |tag| Pic::Yuv(PICTURE_W, PICTURE_H, tag);
        let main_rects = finals(&[rr(0, 0, 16, 16)]);
        let aux_rects = finals(&[rr(8, 8, 40, 30), rr(0, 0, 2, 2)]);
        assert_eq!(
            recording.take(),
            vec![
                Call::Avc444(SURFACE, Avc444Variant::V1, Some((p(50), main_rects.clone())), Some((p(51), aux_rects.clone()))),
                Call::Avc444(SURFACE, Avc444Variant::V2, Some((p(52), main_rects)), None),
                Call::Avc444(SURFACE, Avc444Variant::V2, None, Some((p(53), aux_rects))),
            ]
        );
    }

    #[test]
    fn each_region_reaches_the_sink_with_its_own_quality() {
        let (mut client, recording, _rx, _) = pipeline(Some(Box::new(YuvDecoder)));
        let quality = |qp, progressive, quality| Quality { qp, progressive, quality };
        let region = |rect: ExclusiveRectangle, q: Quality| Region { rect: super::rect(&rect), quality: Some(q) };
        // AVC420: the host's three steps of refinement in one picture.
        let avc420_regions = [(r(0, 0, 8, 8), 38, 44), (r(8, 0, 16, 8), 30, 72), (r(16, 0, 24, 8), 22, 100)];
        let encoded: Vec<_> = avc420_regions
            .iter()
            .map(|(rect, qp, quality)| Avc420Region { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom, quantization_parameter: *qp, quality: *quality })
            .collect();
        let avc420_pdu = wire(Codec1Type::Avc420, r(0, 0, SURFACE_W, SURFACE_H), encode_avc420_bitmap_stream(&encoded, &[60]));
        // AVC444v2 with both views, and the auxiliary view alone (its stream is the first one).
        let main = [(r(0, 0, 16, 16), quality(38, true, 44)), (r(16, 0, 32, 16), quality(22, false, 100))];
        let aux = [(r(0, 16, 40, 30), quality(26, true, 86))];
        let stream = |views: &[(ExclusiveRectangle, Quality)], data| Avc420BitmapStream {
            rectangles: views.iter().map(|v| v.0.clone()).collect(),
            quant_qual_vals: views
                .iter()
                .map(|v| QuantQuality { quantization_parameter: v.1.qp, progressive: v.1.progressive, quality: v.1.quality })
                .collect(),
            data,
        };
        let both = Avc444BitmapStream { encoding: Encoding::LUMA_AND_CHROMA, stream1: stream(&main, &[61]), stream2: Some(stream(&aux, &[62])) };
        let chroma = Avc444BitmapStream { encoding: Encoding::CHROMA, stream1: stream(&aux, &[63]), stream2: None };
        let avc444_pdu = |s: &Avc444BitmapStream<'_>| wire(Codec1Type::Avc444v2, r(0, 0, SURFACE_W, SURFACE_H), encode_vec(s).unwrap());
        send(&mut client, &[avc420_pdu, avc444_pdu(&both), avc444_pdu(&chroma)]);
        let p = |tag| Pic::Yuv(PICTURE_W, PICTURE_H, tag);
        let regions = |views: &[(ExclusiveRectangle, Quality)]| -> Vec<Region> { views.iter().map(|v| region(v.0.clone(), v.1)).collect() };
        let avc420_want: Vec<_> = avc420_regions.iter().map(|(rect, qp, q)| region(rect.clone(), quality(*qp, false, *q))).collect();
        assert_eq!(
            recording.take(),
            vec![
                Call::Avc420(SURFACE, p(60), avc420_want),
                Call::Avc444(SURFACE, Avc444Variant::V2, Some((p(61), regions(&main))), Some((p(62), regions(&aux)))),
                Call::Avc444(SURFACE, Avc444Variant::V2, None, Some((p(63), regions(&aux)))),
            ]
        );
    }

    #[test]
    fn alpha_arrives_clipped_to_the_surface() {
        let (mut client, recording, _rx, _) = pipeline(None);
        // A 4 x 4 destination of which the top left 2 x 2 lies on the surface.
        let values: Vec<u8> = (0..16).collect();
        send(&mut client, &[wire(Codec1Type::Alpha, r(SURFACE_W - 2, SURFACE_H - 2, SURFACE_W + 2, SURFACE_H + 2), ironrdp_graphics::alpha::encode(&values))]);
        assert_eq!(recording.take(), vec![Call::Alpha(SURFACE, rr(SURFACE_W - 2, SURFACE_H - 2, SURFACE_W, SURFACE_H), vec![0, 1, 4, 5])]);
    }

    #[test]
    fn resets_restarts_and_deletions_reach_the_sink() {
        let (mut client, recording, _rx, _) = pipeline(None);
        send(&mut client, &[GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: SURFACE }), reset(32, 16), create(2, 8, 8)]);
        // A new capability exchange starts the channel over.
        send(&mut client, &[confirm()]);
        assert_eq!(recording.take(), vec![Call::Delete(SURFACE), Call::Reset(32, 16), Call::Create(2, 8, 8), Call::Restart]);
        client.close(0);
        assert_eq!(recording.take(), vec![Call::Restart]);
    }

    /// What IronRDP's built-in compositor hands its handler for AVC420 from an RGBA decoder.
    #[derive(Clone, Default)]
    struct Painted(Arc<Mutex<Vec<Call>>>);

    impl GraphicsPipelineHandler for Painted {
        fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
            self.0.lock().unwrap().push(Call::Upload(update.surface_id, rect(&update.destination_rectangle), update.data.clone()));
        }
    }

    /// `RgbaDecoder`'s pixels for these columns and rows.
    fn want_rows(cols: std::ops::Range<u8>, rows: std::ops::Range<u8>, tag: u8) -> Vec<u8> {
        rows.flat_map(|y| cols.clone().flat_map(move |x| [x, y, tag, 255])).collect()
    }

    #[test]
    fn rgba_pictures_are_painted_as_the_built_in_compositor_paints_them() {
        let big = |regions: &[ExclusiveRectangle]| {
            let regions: Vec<_> = regions.iter().map(region).collect();
            // The destination must fit the picture; the regions need not.
            wire_to(2, Codec1Type::Avc420, r(40, 28, 60, 40), encode_avc420_bitmap_stream(&regions, &[9]))
        };
        let pdus = [
            // Regions inside, crossing the surface, and empty after clipping.
            avc420(r(0, 0, SURFACE_W, SURFACE_H), &[r(2, 3, 9, 7), r(35, 25, 45, 31), r(39, 0, 60, 40), r(41, 0, 50, 5)], 7),
            // No regions: the destination from the picture's corner.
            avc420(r(5, 6, 21, 18), &[], 8),
            // A surface larger than the picture: regions crossing the picture's edges.
            create(2, 60, 40),
            big(&[r(40, 28, 56, 40), r(50, 0, 60, 10)]),
        ];
        let painted = Painted::default();
        let mut builtin = GraphicsPipelineClient::new(Box::new(painted.clone()), Some(Box::new(RgbaDecoder)));
        builtin.start(0).unwrap();
        send(&mut builtin, &[confirm(), reset(64, 48), create(SURFACE, SURFACE_W, SURFACE_H)]);
        send(&mut builtin, &pdus);
        let want = std::mem::take(&mut *painted.0.lock().unwrap());
        assert_eq!(want.len(), 5, "IronRDP paints four regions and the destination: {want:?}");
        assert!(want.contains(&Call::Upload(2, rr(40, 28, PICTURE_W, PICTURE_H), want_rows(40..48, 28..32, 9))));

        let (mut client, recording, _rx, _) = pipeline(Some(Box::new(RgbaDecoder)));
        send(&mut client, &pdus);
        let uploads: Vec<_> = recording.take().into_iter().filter(|c| matches!(c, Call::Upload(..))).collect();
        assert_eq!(uploads, want);
    }

    #[test]
    fn gpu_pictures_of_an_unknown_kind_are_skipped_and_the_frame_still_completes() {
        let (mut client, recording, mut rx, _) = pipeline(Some(Box::new(GpuDecoder)));
        let main = [r(0, 0, 16, 16)];
        send(
            &mut client,
            &[start(1), avc420(r(0, 0, 16, 16), &main, 1), avc444(Codec1Type::Avc444v2, Encoding::LUMA, (&main, 2), None), end(1)],
        );
        assert_eq!(recording.take(), vec![Call::Start, Call::End]);
        let frame = rx.try_recv().unwrap();
        assert_eq!((frame.gpu_pictures, frame.plane_pictures), (0, 0), "nothing reached the sink");
    }

    #[test]
    fn each_frame_counts_the_pictures_passed_as_planes() {
        let (mut client, _recording, mut rx, _) = pipeline(Some(Box::new(YuvDecoder)));
        let main = [r(0, 0, 16, 16)];
        send(
            &mut client,
            &[
                start(1),
                avc420(r(0, 0, 16, 16), &main, 1),
                avc444(Codec1Type::Avc444v2, Encoding::LUMA_AND_CHROMA, (&main, 2), Some((&main, 3))),
                end(1),
                start(2),
                end(2),
            ],
        );
        let first = rx.try_recv().unwrap();
        assert_eq!((first.gpu_pictures, first.plane_pictures), (0, 3));
        let second = rx.try_recv().unwrap();
        assert_eq!((second.gpu_pictures, second.plane_pictures), (0, 0), "counts start over each frame");
    }

    #[test]
    fn each_frame_is_recorded_with_its_codecs_pictures_and_decoded_bytes() {
        let media = SharedMedia::default();
        let decoder = crate::media::TimedDecoder::new(Box::new(YuvDecoder), media.clone());
        let adapter = SinkAdapter::new(Box::new(Recording::default()), None).with_media(media.clone());
        let mut client = GraphicsPipelineClient::new(Box::new(adapter), Some(Box::new(decoder))).with_external_composition();
        client.start(0).unwrap();
        send(&mut client, &[confirm(), reset(64, 48), create(SURFACE, SURFACE_W, SURFACE_H)]);
        let main = [r(0, 0, 16, 16)];
        let bgrx = vec![10, 20, 30, 0, 40, 50, 60, 0];
        send(
            &mut client,
            &[
                start(1),
                avc420(r(0, 0, 16, 16), &main, 1),
                end(1),
                start(2),
                avc444(Codec1Type::Avc444v2, Encoding::LUMA_AND_CHROMA, (&main, 2), Some((&main, 3))),
                wire(Codec1Type::Uncompressed, r(1, 1, 3, 2), bgrx),
                end(2),
                // Fills only: a frame without a codec.
                start(3),
                GfxPdu::SolidFill(SolidFillPdu { surface_id: SURFACE, fill_pixel: PduColor { b: 1, g: 2, r: 3, xa: 0 }, rectangles: vec![r(0, 0, 4, 4)] }),
                end(3),
                start(4),
                wire(Codec1Type::Alpha, r(0, 0, 2, 1), ironrdp_graphics::alpha::encode(&[7, 8])),
                end(4),
                // RemoteFX Progressive (data the decoder rejects, which does not matter here): its
                // tiles would come as uncompressed updates, so the frame's uncompressed one is not
                // listed apart.
                start(5),
                GfxPdu::WireToSurface2(ironrdp_egfx::pdu::WireToSurface2Pdu {
                    surface_id: SURFACE,
                    codec_id: ironrdp_egfx::pdu::Codec2Type::RemoteFxProgressive,
                    codec_context_id: 1,
                    pixel_format: PixelFormat::XRgb,
                    bitmap_data: vec![0; 8],
                }),
                wire(Codec1Type::Uncompressed, r(1, 1, 3, 2), vec![10, 20, 30, 0, 40, 50, 60, 0]),
                end(5),
            ],
        );
        let frames = media.snapshot().frames;
        let codecs: Vec<Vec<Codec>> = frames.iter().map(|f| f.codecs.iter().collect()).collect();
        assert_eq!(
            codecs,
            vec![vec![Codec::Avc420], vec![Codec::Avc444v2, Codec::Uncompressed], vec![], vec![Codec::Alpha], vec![Codec::Progressive]]
        );
        // Each H.264 view hands the decoder one byte (the test's tag).
        let decoded: Vec<_> = frames.iter().map(|f| (f.decoded, f.h264_bytes, f.plane_pictures, f.gpu_pictures)).collect();
        assert_eq!(decoded, vec![(1, 1, 1, 0), (2, 2, 2, 0), (0, 0, 0, 0), (0, 0, 0, 0), (0, 0, 0, 0)]);
        assert!(frames[0].has_h264() && frames[1].has_h264() && !frames[2].has_h264());
    }

    #[test]
    fn short_pixel_data_paints_the_rows_it_covers_and_counts_its_whole_rectangle_as_changed() {
        let (mut client, recording, _rx, _) = pipeline(None);
        // A 3 x 3 rectangle with data for one row and a half: one row is painted.
        let bgrx: Vec<u8> = (0..18).collect();
        send(&mut client, &[wire(Codec1Type::Uncompressed, r(4, 5, 7, 8), bgrx), wire(Codec1Type::Uncompressed, r(4, 5, 7, 8), vec![])]);
        assert_eq!(
            recording.take(),
            vec![
                // First the whole rectangle, as IronRDP records it; then the painted row, which that covers.
                Call::Invalidate(SURFACE, rr(4, 5, 7, 8)),
                Call::Upload(SURFACE, rr(4, 5, 7, 6), vec![2, 1, 0, 255, 6, 5, 4, 255, 10, 9, 8, 255]),
                // No data: nothing painted, the rectangle still counts.
                Call::Invalidate(SURFACE, rr(4, 5, 7, 8)),
            ]
        );
    }

    /// IronRDP's `blit_region`, as the reference for short pixel data.
    fn blit(canvas: &mut [u8], (cw, ch): (u16, u16), dest: Rect, src: &[u8]) {
        let (w, h) = (usize::from(dest.right.saturating_sub(dest.left)), usize::from(dest.bottom.saturating_sub(dest.top)));
        let cols = w.min(usize::from(cw).saturating_sub(usize::from(dest.left)));
        let rows = h.min(usize::from(ch).saturating_sub(usize::from(dest.top)));
        if cols == 0 {
            return;
        }
        for row in 0..rows {
            let d = ((usize::from(dest.top) + row) * usize::from(cw) + usize::from(dest.left)) * 4;
            let s = row * w * 4;
            if s + cols * 4 <= src.len() {
                canvas[d..d + cols * 4].copy_from_slice(&src[s..s + cols * 4]);
            }
        }
    }

    #[test]
    fn short_pixel_data_paints_the_rows_ironrdp_paints() {
        let surface = (12u16, 9u16);
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(n)) as u16
        };
        for _ in 0..2000 {
            let (left, top) = (next(14), next(11));
            let dest = Rect { left, top, right: left + next(9), bottom: top + next(7) };
            let full = usize::from(dest.right - dest.left) * usize::from(dest.bottom - dest.top) * 4;
            let len = usize::from(next(u32::try_from(full).unwrap() + 2));
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8 + 1).collect();
            let mut want = vec![0u8; usize::from(surface.0) * usize::from(surface.1) * 4];
            blit(&mut want, surface, dest, &data);
            let mut got = vec![0u8; want.len()];
            if let Some((fitted, fitted_data)) = fit_rgba(dest, surface, &data) {
                // What the sink gets is whole: at least its rectangle's bytes.
                let need = usize::from(fitted.right - fitted.left) * usize::from(fitted.bottom - fitted.top) * 4;
                assert!(fitted_data.len() >= need, "{dest:?} {len}: {fitted:?} with {} bytes", fitted_data.len());
                assert!(fitted.left == dest.left && fitted.top == dest.top && fitted.right == dest.right && fitted.bottom <= dest.bottom);
                blit(&mut got, surface, fitted, &fitted_data);
            }
            assert_eq!(got, want, "dest {dest:?}, {len} bytes");
        }
        // Enough data is passed on untouched.
        let data = [1u8; 16];
        assert!(matches!(fit_rgba(rr(0, 0, 2, 2), surface, &data), Some((_, Cow::Borrowed(_)))));
    }

    /// The Media Foundation decoder's shared pictures, made from handles of this test: what the
    /// sink gets is their plain data, and it keeps the decoder's picture alive.
    #[cfg(windows)]
    mod shared {
        use std::os::windows::io::OwnedHandle;

        use ironrdp_client::h264::{AdapterLuid as DecoderLuid, SharedNv12Picture};

        use super::*;
        use crate::graphics::{AdapterLuid, SharedFenceValue, SharedNv12Texture};

        fn handle() -> OwnedHandle {
            OwnedHandle::from(std::fs::File::open(std::env::current_exe().unwrap()).unwrap())
        }

        /// Shared pictures from a pool of two textures, alternating, or planes on every
        /// `planes_every`-th call (as when every shared texture is in use).
        struct SharedDecoder {
            calls: u64,
            planes_every: Option<u64>,
        }

        impl SharedDecoder {
            fn new(planes_every: Option<u64>) -> Self {
                Self { calls: 0, planes_every }
            }
        }

        impl H264Decoder for SharedDecoder {
            fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
                Err(DecoderError::msg("GPU pictures only"))
            }
            fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
                tagged(data)
            }
            fn supports_yuv420(&self) -> bool {
                true
            }
            fn decode_picture(&mut self, data: &[u8]) -> DecoderResult<DecodedPicture> {
                self.calls += 1;
                if self.planes_every.is_some_and(|n| self.calls.is_multiple_of(n)) {
                    return tagged(data).map(DecodedPicture::Yuv420);
                }
                let (texture, fence) = (handle(), handle());
                let luid = DecoderLuid { low_part: 0xABCD, high_part: -1 };
                let picture = SharedNv12Picture::from_parts(texture, 100 + self.calls % 2, fence, 7, self.calls, u32::from(PICTURE_W), u32::from(PICTURE_H), luid);
                Ok(OpaquePicture::new(Box::new(picture), u32::from(PICTURE_W), u32::from(PICTURE_H)).into())
            }
            fn supports_opaque_pictures(&self) -> bool {
                true
            }
        }

        fn gpu(texture: (u64, usize), fence: (u64, usize, u64)) -> Pic {
            Pic::Gpu(
                PICTURE_W,
                PICTURE_H,
                SharedNv12Texture { handle: texture.1, id: texture.0, width: u32::from(PICTURE_W), height: u32::from(PICTURE_H) },
                SharedFenceValue { handle: fence.1, id: fence.0, value: fence.2 },
                AdapterLuid { low_part: 0xABCD, high_part: -1 },
            )
        }

        /// Records what reaches it and keeps every GPU picture, as a sink waiting for its GPU does.
        #[derive(Clone, Default)]
        struct Keeping(Recording, Arc<Mutex<Vec<crate::graphics::GpuPicture>>>);

        impl Keeping {
            fn keep(&self, picture: &Picture<'_>) {
                if let Picture::Gpu(p) = picture {
                    self.1.lock().unwrap().push((*p).clone());
                }
            }
        }

        impl GraphicsSink for Keeping {
            fn reset(&mut self, w: u16, h: u16) { self.0.reset(w, h) }
            fn restart(&mut self) { self.0.restart() }
            fn create_surface(&mut self, s: u16, w: u16, h: u16) { self.0.create_surface(s, w, h) }
            fn delete_surface(&mut self, s: u16) { self.0.delete_surface(s) }
            fn map_surface(&mut self, s: u16, x: u32, y: u32) { self.0.map_surface(s, x, y) }
            fn map_surface_scaled(&mut self, s: u16, x: u32, y: u32, w: u32, h: u32) { self.0.map_surface_scaled(s, x, y, w, h) }
            fn upload_rgba(&mut self, s: u16, d: Rect, rgba: &[u8]) { self.0.upload_rgba(s, d, rgba) }
            fn invalidate(&mut self, s: u16, r: Rect) { self.0.invalidate(s, r) }
            fn write_alpha(&mut self, s: u16, d: Rect, a: &[u8]) { self.0.write_alpha(s, d, a) }
            fn solid_fill(&mut self, s: u16, c: Color, r: &[Rect]) { self.0.solid_fill(s, c, r) }
            fn surface_to_surface(&mut self, s: u16, r: Rect, d: u16, p: &[Point]) { self.0.surface_to_surface(s, r, d, p) }
            fn surface_to_cache(&mut self, s: u16, r: Rect, slot: u16) { self.0.surface_to_cache(s, r, slot) }
            fn cache_to_surface(&mut self, slot: u16, s: u16, p: &[Point]) { self.0.cache_to_surface(slot, s, p) }
            fn evict(&mut self, slot: u16) { self.0.evict(slot) }
            fn avc420(&mut self, s: u16, p: Picture<'_>, r: &[Region]) {
                self.keep(&p);
                self.0.avc420(s, p, r)
            }
            fn avc420_at(&mut self, s: u16, p: Picture<'_>, d: Rect) {
                self.keep(&p);
                self.0.avc420_at(s, p, d)
            }
            fn avc444(&mut self, s: u16, v: Avc444Variant, main: Option<Avc444View<'_>>, aux: Option<Avc444View<'_>>) {
                main.iter().chain(&aux).for_each(|view| self.keep(&view.picture));
                self.0.avc444(s, v, main, aux)
            }
            fn start_frame(&mut self) { self.0.start_frame() }
            fn end_frame(&mut self) { self.0.end_frame() }
        }

        fn shared_pipeline(decoder: SharedDecoder) -> (GraphicsPipelineClient, Keeping, mpsc::UnboundedReceiver<GraphicsFrame>) {
            let sink = Keeping::default();
            let (tx, rx) = mpsc::unbounded_channel();
            let adapter = SinkAdapter::new(Box::new(sink.clone()), Some(tx));
            let mut client = GraphicsPipelineClient::new(Box::new(adapter), Some(Box::new(decoder))).with_external_composition();
            client.start(0).unwrap();
            send(
                &mut client,
                &[
                    confirm(),
                    reset(64, 48),
                    create(SURFACE, SURFACE_W, SURFACE_H),
                    GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu { surface_id: SURFACE, output_origin_x: 0, output_origin_y: 0 }),
                ],
            );
            sink.0.take();
            (client, sink, rx)
        }

        #[test]
        fn shared_pictures_reach_the_sink_as_their_plain_data() {
            let (mut client, sink, mut rx) = shared_pipeline(SharedDecoder::new(None));
            let main = [r(0, 0, 16, 16)];
            let aux = [r(8, 8, 40, 30)];
            send(
                &mut client,
                &[
                    start(1),
                    avc420(r(0, 0, 16, 16), &main, 1),
                    avc420(r(2, 2, 18, 18), &[], 2),
                    avc444(Codec1Type::Avc444v2, Encoding::LUMA_AND_CHROMA, (&main, 3), Some((&aux, 4))),
                    end(1),
                ],
            );
            let calls = sink.0.take();
            let kept = sink.1.lock().unwrap().clone();
            assert_eq!(kept.len(), 4, "four pictures, each kept");
            let seen: Vec<Pic> = kept.iter().map(|p| pic(&Picture::Gpu(p))).collect();
            // Texture ids alternate between the pool's two; the fence value counts the pictures.
            let ids = [(101, 1), (100, 2), (101, 3), (100, 4)];
            for (index, ((texture_id, value), seen)) in ids.into_iter().zip(&seen).enumerate() {
                let Pic::Gpu(_, _, texture, fence, _) = *seen else { panic!("{seen:?}") };
                assert_eq!(*seen, gpu((texture_id, texture.handle), (7, fence.handle, value)), "picture {index}");
                assert_ne!(texture.handle, 0);
            }
            assert_eq!(
                calls,
                vec![
                    Call::Start,
                    Call::Avc420(SURFACE, seen[0], finals(&[rr(0, 0, 16, 16)])),
                    Call::Avc420At(SURFACE, seen[1], rr(2, 2, 18, 18)),
                    Call::Avc444(SURFACE, Avc444Variant::V2, Some((seen[2], finals(&[rr(0, 0, 16, 16)]))), Some((seen[3], finals(&[rr(8, 8, 40, 30)])))),
                    Call::End,
                ]
            );
            let frame = rx.try_recv().unwrap();
            assert_eq!((frame.gpu_pictures, frame.plane_pictures), (4, 0));
        }

        /// With every shared texture in use the decoder gives planes, also for just one view of
        /// an AVC444 update; the sink gets both kinds as they come.
        #[test]
        fn views_may_mix_gpu_pictures_and_planes() {
            let (mut client, sink, mut rx) = shared_pipeline(SharedDecoder::new(Some(2)));
            let main = [r(0, 0, 16, 16)];
            send(&mut client, &[start(1), avc444(Codec1Type::Avc444, Encoding::LUMA_AND_CHROMA, (&main, 3), Some((&main, 4))), end(1)]);
            let calls = sink.0.take();
            let Call::Avc444(_, Avc444Variant::V1, Some((main_seen, _)), Some((aux_seen, _))) = calls[1] else { panic!("{calls:?}") };
            assert!(matches!(main_seen, Pic::Gpu(..)), "{main_seen:?}");
            assert_eq!(aux_seen, Pic::Yuv(PICTURE_W, PICTURE_H, 4));
            let frame = rx.try_recv().unwrap();
            assert_eq!((frame.gpu_pictures, frame.plane_pictures), (1, 1));
        }
    }

    // -----------------------------------------------------------------------------------------
    // The adapter shared with the frame streams' reader

    /// Records each sink call by name; painting takes a while, so another side's call would land
    /// inside it if nothing kept them apart.
    struct Calls(Arc<Mutex<Vec<&'static str>>>);

    impl Calls {
        fn note(&self, call: &'static str) {
            self.0.lock().unwrap().push(call);
        }
    }

    impl GraphicsSink for Calls {
        fn reset(&mut self, _: u16, _: u16) {
            self.note("reset");
        }
        fn restart(&mut self) {
            self.note("restart");
        }
        fn create_surface(&mut self, _: u16, _: u16, _: u16) {
            self.note("create");
        }
        fn delete_surface(&mut self, _: u16) {
            self.note("delete");
        }
        fn map_surface(&mut self, _: u16, _: u32, _: u32) {}
        fn map_surface_scaled(&mut self, _: u16, _: u32, _: u32, _: u32, _: u32) {}
        fn upload_rgba(&mut self, _: u16, _: Rect, _: &[u8]) {
            self.note("paint");
            std::thread::sleep(std::time::Duration::from_millis(100));
            self.note("painted");
        }
        fn invalidate(&mut self, _: u16, _: Rect) {}
        fn write_alpha(&mut self, _: u16, _: Rect, _: &[u8]) {}
        fn solid_fill(&mut self, _: u16, _: Color, _: &[Rect]) {}
        fn surface_to_surface(&mut self, _: u16, _: Rect, _: u16, _: &[Point]) {}
        fn surface_to_cache(&mut self, _: u16, _: Rect, _: u16) {}
        fn cache_to_surface(&mut self, _: u16, _: u16, _: &[Point]) {}
        fn evict(&mut self, _: u16) {}
        fn avc420(&mut self, _: u16, _: Picture<'_>, _: &[Region]) {}
        fn avc420_at(&mut self, _: u16, _: Picture<'_>, _: Rect) {}
        fn avc444(&mut self, _: u16, _: Avc444Variant, _: Option<Avc444View<'_>>, _: Option<Avc444View<'_>>) {}
        fn start_frame(&mut self) {
            self.note("start");
        }
        fn end_frame(&mut self) {
            self.note("end");
        }
    }

    fn stream_frame() -> rmstsc_wire::FrameHeader {
        rmstsc_wire::FrameHeader {
            number: 1,
            epoch: 1,
            codec: rmstsc_wire::Codec::Avc420,
            flags: rmstsc_wire::FrameFlags::KEY,
            capture_us: 0,
            surface: SURFACE,
            regions: vec![rmstsc_wire::Region { left: 0, top: 0, right: 3, bottom: 3, qp: 22, quality: 100 }],
            length: 1,
        }
    }

    #[test]
    fn set_up_commands_and_a_frame_never_interleave_in_the_sink() {
        use crate::quic::frames::FrameTarget as _;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let shared = SharedAdapter::new(SinkAdapter::new(Box::new(Calls(calls.clone())), None));
        let mut rdp = RdpSide(shared.clone());
        let stamp = Timestamp { milliseconds: 0, seconds: 0, minutes: 0, hours: 0 };
        let draw = |shared: Arc<SharedAdapter>| {
            std::thread::spawn(move || {
                let picture = DecodedPicture::Rgba(DecodedFrame::new(vec![7; 4 * 4 * 4], 4, 4));
                assert!(shared.draw(&stream_frame(), &picture));
            })
        };

        // RDP's channel is inside a frame of its own when the reader wants to draw.
        rdp.on_start_frame(1, stamp);
        let reader = draw(shared.clone());
        std::thread::sleep(std::time::Duration::from_millis(150));
        calls.lock().unwrap().push("rdp-end");
        rdp.on_frame_complete(1);
        reader.join().unwrap();

        // The reader draws while RDP's channel resets.
        let reader = draw(shared.clone());
        std::thread::sleep(std::time::Duration::from_millis(30));
        rdp.on_reset_graphics(64, 64);
        reader.join().unwrap();

        let calls = calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec!["start", "rdp-end", "end", "start", "paint", "painted", "end", "start", "paint", "painted", "end", "reset"],
            "every start is followed by its own end before anything else reaches the sink"
        );
    }
}
