//! The IronRDP side of [`crate::graphics`]: a graphics pipeline handler for IronRDP's external
//! composition that translates every command into plain data for a [`GraphicsSink`].
//!
//! IronRDP hands over the commands as its built-in compositor would apply them, with the region
//! rectangles of H.264 views as the server sent them; the paint rules are in the doc comments of
//! `ironrdp_egfx::client` (`Avc420Update`, `Avc444Update`, `AlphaUpdate`) and are restated on
//! [`GraphicsSink`]. What the sink cannot take as it comes (RGBA pictures from a decoder without
//! YUV output, pixel data shorter than its rectangle) is put into that shape here, the way
//! IronRDP's CPU compositor would paint it.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use ironrdp_client::config::{
    AlphaUpdate, Avc420Update, Avc444Layout, Avc444Update, BitmapUpdate, CacheToSurfacePdu, CapabilitySet, DecodedFrame,
    DecodedPicture, EvictCacheEntryPdu, ExclusiveRectangle, GfxPdu, GraphicsPipelineHandler, H264View,
    MapSurfaceToScaledOutputPdu, MapSurfaceToScaledWindowPdu, MapSurfaceToWindowPdu, SolidFillPdu, Surface,
    SurfaceToCachePdu, SurfaceToSurfacePdu, Timestamp,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::graphics::{Avc444Variant, Avc444View, Color, GraphicsSink, Point, Rect, YuvPicture};

/// One graphics frame the sink completed, for the session's frame notifications and statistics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GraphicsFrame {
    /// Time spent in the sink's methods for this frame, `end_frame` included: the composition's
    /// cost on the session thread.
    pub compose: Duration,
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
    /// Time spent in the sink since the last completed frame.
    compose: Duration,
    /// An opaque (GPU) picture was reported once already.
    warned_opaque: bool,
}

impl SinkAdapter {
    pub(crate) fn new(sink: Box<dyn GraphicsSink>, frames: Option<UnboundedSender<GraphicsFrame>>) -> Self {
        Self { sink, frames, surfaces: std::collections::BTreeMap::new(), compose: Duration::ZERO, warned_opaque: false }
    }

    /// Calls the sink and adds the time it took to the frame's composition time.
    fn timed(&mut self, call: impl FnOnce(&mut dyn GraphicsSink)) {
        let started = Instant::now();
        call(self.sink.as_mut());
        self.compose += started.elapsed();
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
            tracing::warn!("the H.264 decoder returned a GPU picture, which GPU composition cannot take yet; such updates are skipped");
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
        self.upload(update.surface_id, rect(&update.destination_rectangle), &update.data);
    }

    fn on_alpha_updated(&mut self, update: &AlphaUpdate) {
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
        let surface = update.surface_id;
        let view = &update.view;
        match view.picture {
            DecodedPicture::Yuv420(frame) => {
                let picture = YuvPicture::new(frame);
                if view.region_rectangles.is_empty() {
                    let dest = rect(update.destination_rectangle);
                    self.timed(|sink| sink.avc420_at(surface, picture, dest));
                } else {
                    let regions = rects(view.region_rectangles);
                    self.timed(|sink| sink.avc420(surface, picture, &regions));
                }
            }
            DecodedPicture::Rgba(frame) => {
                self.avc420_rgba(surface, update.destination_rectangle, view.region_rectangles, frame);
            }
            DecodedPicture::Opaque(_) => self.skip_opaque(),
            _ => tracing::debug!(surface, "AVC420 picture of an unknown kind; skipped"),
        }
    }

    fn on_avc444_picture(&mut self, update: &Avc444Update<'_>) {
        let surface = update.surface_id;
        let variant = match update.layout {
            Avc444Layout::V1 => Avc444Variant::V1,
            Avc444Layout::V2 => Avc444Variant::V2,
            #[allow(unreachable_patterns)]
            _ => {
                tracing::debug!(surface, "AVC444 layout unknown; skipped");
                return;
            }
        };
        // Both views must be YUV planes: the merge works on the planes.
        let (main, aux) = match (view_planes(update.main.as_ref()), view_planes(update.auxiliary.as_ref())) {
            (Ok(main), Ok(aux)) => (main, aux),
            (Err(ViewError::Opaque), _) | (_, Err(ViewError::Opaque)) => return self.skip_opaque(),
            _ => {
                tracing::debug!(surface, "AVC444 view without YUV planes; skipped");
                return;
            }
        };
        let main = main.as_ref().map(|(picture, regions)| Avc444View { picture: *picture, regions });
        let aux = aux.as_ref().map(|(picture, regions)| Avc444View { picture: *picture, regions });
        self.timed(|sink| sink.avc444(surface, variant, main, aux));
    }

    fn on_start_frame(&mut self, _frame_id: u32, _timestamp: Timestamp) {
        self.timed(|sink| sink.start_frame());
    }

    fn on_frame_complete(&mut self, _frame_id: u32) {
        self.timed(|sink| sink.end_frame());
        let frame = GraphicsFrame { compose: std::mem::take(&mut self.compose) };
        if let Some(frames) = &self.frames {
            // The session loop may have ended; the frame then has nobody to tell.
            let _ = frames.send(frame);
        }
    }

    fn on_close(&mut self) {
        self.surfaces.clear();
        self.timed(|sink| sink.restart());
    }

    fn on_unhandled_pdu(&mut self, pdu: &GfxPdu) {
        tracing::debug!(pdu = pdu_name(pdu), "graphics command not composed");
    }
}

enum ViewError {
    Opaque,
    NotYuv,
}

/// An AVC444 view's planes and regions, if it is present.
fn view_planes<'a>(view: Option<&H264View<'a>>) -> Result<Option<(YuvPicture<'a>, Vec<Rect>)>, ViewError> {
    let Some(view) = view else { return Ok(None) };
    match view.picture {
        DecodedPicture::Yuv420(frame) => Ok(Some((YuvPicture::new(frame), rects(view.region_rectangles)))),
        DecodedPicture::Opaque(_) => Err(ViewError::Opaque),
        _ => Err(ViewError::NotYuv),
    }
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

    /// A picture as far as a test can tell: size and first luma sample.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Pic(u16, u16, u8);

    fn pic(p: &YuvPicture<'_>) -> Pic {
        Pic(p.width(), p.height(), p.luma_row(0).unwrap()[0])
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
        Avc420(u16, Pic, Vec<Rect>),
        Avc420At(u16, Pic, Rect),
        Avc444(u16, Avc444Variant, Option<(Pic, Vec<Rect>)>, Option<(Pic, Vec<Rect>)>),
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

    fn view(v: Option<Avc444View<'_>>) -> Option<(Pic, Vec<Rect>)> {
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
        fn avc420(&mut self, surface: u16, picture: YuvPicture<'_>, regions: &[Rect]) {
            self.push(Call::Avc420(surface, pic(&picture), regions.to_vec()));
        }
        fn avc420_at(&mut self, surface: u16, picture: YuvPicture<'_>, dest: Rect) {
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
                Call::Avc420(SURFACE, Pic(PICTURE_W, PICTURE_H, 41), vec![rr(2, 2, 10, 6), rr(30, 20, 50, 40)]),
                Call::Avc420At(SURFACE, Pic(PICTURE_W, PICTURE_H, 42), rr(8, 4, 24, 20)),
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
        let p = |tag| Pic(PICTURE_W, PICTURE_H, tag);
        let main_rects = vec![rr(0, 0, 16, 16)];
        let aux_rects = vec![rr(8, 8, 40, 30), rr(0, 0, 2, 2)];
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
    fn gpu_pictures_are_skipped_and_the_frame_still_completes() {
        let (mut client, recording, mut rx, _) = pipeline(Some(Box::new(GpuDecoder)));
        let main = [r(0, 0, 16, 16)];
        send(
            &mut client,
            &[start(1), avc420(r(0, 0, 16, 16), &main, 1), avc444(Codec1Type::Avc444v2, Encoding::LUMA, (&main, 2), None), end(1)],
        );
        assert_eq!(recording.take(), vec![Call::Start, Call::End]);
        assert!(rx.try_recv().is_ok());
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
}
