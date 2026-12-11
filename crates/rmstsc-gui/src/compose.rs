//! The remote desktop composed on the GPU (`--gpu-compose`): a [`GraphicsSink`] that drives
//! `rmstsc_render`'s [`Compositor`] on the session thread, and the hand-over of its output to the
//! window.
//!
//! # Threads
//!
//! Each connection's sink owns its compositor; only the session thread touches it, inside
//! IronRDP's graphics callbacks. The window never locks the compositor. What it needs is published
//! in a [`ComposedOutput`]: the output texture to draw (a `wgpu::Texture` handle, shared with the
//! compositor) and a count of completed frames. The compositor records a frame's work into one
//! command buffer and submits it at `EndFrame`; the window's draws are submitted on the same queue,
//! which orders them, so a draw samples the output after whole frames only.
//!
//! A new output texture (after `ResetGraphics`) is published at the end of the first frame drawn
//! into it, so the window never shows it before it holds a picture. A new connection publishes "no
//! texture": the window then keeps the picture it has until either the framebuffer (bitmaps outside
//! the graphics pipeline) or the new connection's first composed frame replaces it.
//!
//! # Pictures on the GPU
//!
//! With `--gpu-compose` and `--gpu-decode` on DirectX 12, H.264 pictures can arrive as textures the
//! decoder shares ([`rmstsc_session::graphics::GpuPicture`]). The sink opens each texture once
//! through `rmstsc_platform`'s [`Nv12Importer`] and gives the compositor views of its planes. Before
//! the compositor records anything that reads a picture, the sink makes the queue's next
//! submission wait for the picture's fence on the GPU; that submission is the frame's or an earlier
//! one (the window's), and a queue runs its work in order, so the frame's reads come after the
//! decoder's write. The sink keeps every picture it used until the GPU has finished the frame
//! (`on_submitted_work_done`), since the decoder writes the next picture into a texture as soon as
//! nothing holds it.
//!
//! # Smoothing of coarse areas
//!
//! With `--smooth-coarse` the compositor smooths the areas whose latest H.264 picture had a
//! quality below 100 ([`gpu::Smoothing`]); a region without a quality value counts as final. With
//! `--log-graphics` the sink logs once a second under `rmstsc_frames` how many pixels are masked,
//! how many coarse pixels arrived and how many output pixels went through the filter.
//!
//! # Failures
//!
//! A command the compositor refuses (unknown surface, short data) changes nothing and is logged at
//! debug level, as IronRDP's compositor ignores it. A GPU picture that cannot be opened is logged
//! once as a warning and its update is left out, which leaves that region showing what it showed. Every call runs inside wgpu error scopes on this
//! thread; a GPU error (validation, out of memory, internal) stops composing for the connection:
//! it is logged once at error level, the picture stops changing, the session goes on, and the next
//! connection starts again with a new compositor.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use rmstsc_platform::{ImportedNv12, Nv12Importer};
use rmstsc_render::compositor::{self as gpu, Compositor, CompositorError, SmoothingStats, YuvPlanes};
use rmstsc_session::frame_stats::{EverySecond, FRAMES_TARGET};
use rmstsc_session::graphics::{AdapterLuid, Avc444Variant, Avc444View, Color, GpuPicture, GraphicsSink, Picture, Point, Rect, Region, YuvPicture};
use rmstsc_session::GraphicsSinkFactory;

#[derive(Default)]
struct Published {
    /// The output to draw, or `None` from the start of a connection until its first composed
    /// frame.
    texture: Option<wgpu::Texture>,
    /// Changes when `texture` does.
    serial: u64,
    /// Composed frames so far, over all connections.
    frames: u64,
}

/// The composed desktop as the window sees it. Clones share it.
#[derive(Clone, Default)]
pub struct ComposedOutput(Arc<Mutex<Published>>);

/// What the window last took from a [`ComposedOutput`].
#[derive(Debug, Default)]
pub struct Shown {
    serial: u64,
    frames: u64,
    /// The window shows the composed output (not the framebuffer).
    pub composing: bool,
}

/// What changed since the window last looked.
#[derive(Debug, Default)]
pub struct News {
    /// A new output texture to show.
    pub show: Option<wgpu::Texture>,
    /// Frames composed since.
    pub frames: u64,
}

impl ComposedOutput {
    fn lock(&self) -> std::sync::MutexGuard<'_, Published> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A connection started: no composed texture until its first frame.
    fn connection_started(&self) {
        let mut p = self.lock();
        p.texture = None;
        p.serial += 1;
    }

    /// A frame was composed; `texture` is a new output to show from now on.
    fn frame_done(&self, texture: Option<wgpu::Texture>) {
        let mut p = self.lock();
        if let Some(texture) = texture {
            p.texture = Some(texture);
            p.serial += 1;
        }
        p.frames += 1;
    }

    /// What changed since `shown`, which it then records. Holds the lock only to copy a handle.
    pub fn take_news(&self, shown: &mut Shown) -> News {
        let p = self.lock();
        let mut news = News { show: None, frames: p.frames.saturating_sub(shown.frames) };
        shown.frames = p.frames;
        if p.serial != shown.serial {
            shown.serial = p.serial;
            shown.composing = p.texture.is_some();
            news.show = p.texture.clone();
        }
        news
    }
}

/// A factory for the session: each connection gets a sink with a new compositor on `device`. With
/// `gpu_pictures`, the adapter of a device that can import them, the sinks take pictures that stay
/// on the GPU. With `smoothing`, the compositors smooth coarse areas.
pub fn sink_factory(
    device: wgpu::Device,
    queue: wgpu::Queue,
    output: ComposedOutput,
    gpu_pictures: Option<AdapterLuid>,
    smoothing: Option<gpu::Smoothing>,
) -> GraphicsSinkFactory {
    let imports = gpu_pictures.is_some();
    let factory = GraphicsSinkFactory::new(move || {
        let mut sink = GpuSink::new(&device, &queue, output.clone(), imports);
        sink.set_smoothing(smoothing);
        Box::new(sink)
    });
    match gpu_pictures {
        Some(adapter) => factory.with_gpu_pictures(adapter),
        None => factory,
    }
}

/// Rows of a [`YuvPicture`] copied into contiguous planes, which the compositor uploads.
#[derive(Default)]
struct Planes {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl Planes {
    fn pack(&mut self, picture: &YuvPicture<'_>) -> YuvPlanes<'_> {
        let (width, height) = (picture.width(), picture.height());
        let (w, h) = (usize::from(width), usize::from(height));
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        fn gather<'a>(plane: &mut Vec<u8>, rows: usize, row_len: usize, row: impl Fn(usize) -> Option<&'a [u8]>) {
            plane.clear();
            for r in 0..rows {
                let bytes = row(r).unwrap_or(&[]);
                let bytes = &bytes[..bytes.len().min(row_len)];
                plane.extend_from_slice(bytes);
                // A missing or short row (never from IronRDP) becomes black rather than misaligned.
                plane.resize(plane.len() + row_len - bytes.len(), 0);
            }
        }
        gather(&mut self.y, h, w, |r| picture.luma_row(r));
        gather(&mut self.u, ch, cw, |r| picture.u_row(r));
        gather(&mut self.v, ch, cw, |r| picture.v_row(r));
        YuvPlanes { width, height, y: &self.y, y_stride: w, u: &self.u, v: &self.v, chroma_stride: cw }
    }
}

fn rect(r: Rect) -> gpu::Rect {
    gpu::Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

fn rects(rs: &[Rect]) -> Vec<gpu::Rect> {
    rs.iter().copied().map(rect).collect()
}

/// A region for the compositor; without a quality value, as final.
fn regions(rs: &[Region]) -> Vec<gpu::Region> {
    rs.iter().map(|r| gpu::Region { rect: rect(r.rect), quality: r.quality.map_or(gpu::FINAL_QUALITY, |q| q.quality) }).collect()
}

fn points(ps: &[Point]) -> Vec<gpu::Point> {
    ps.iter().map(|p| gpu::Point { x: p.x, y: p.y }).collect()
}

/// The pictures a sink takes on the GPU.
struct GpuPictures {
    /// `None` when the sink takes none (or could not open an importer).
    importer: Option<Nv12Importer>,
    /// Pictures used since the last submitted frame, kept until the GPU has read them.
    held: Vec<GpuPicture>,
    /// A picture could not be used, which was logged once.
    warned: bool,
}

impl GpuPictures {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, imports: bool) -> Self {
        let importer = imports.then(|| Nv12Importer::new(device, queue)).and_then(|importer| {
            importer.map_err(|error| tracing::warn!(%error, "pictures on the GPU cannot be opened; such updates are left out")).ok()
        });
        Self { importer, held: Vec::new(), warned: false }
    }

    fn refuse(&mut self, why: impl std::fmt::Display) -> CompositorError {
        if !self.warned {
            self.warned = true;
            tracing::warn!(%why, "an H.264 picture on the GPU cannot be composed; such updates are left out");
        }
        CompositorError::InvalidPicture("GPU picture not opened")
    }

    /// `picture` for the compositor: planes packed into `planes`, or a GPU picture opened into
    /// `opened` after its fence wait is staged; the GPU picture is then held.
    fn picture<'p>(&mut self, picture: &Picture<'_>, planes: &'p mut Planes, opened: &'p mut Option<ImportedNv12>) -> Result<gpu::Picture<'p>, CompositorError> {
        let gpu_picture = match picture {
            Picture::Planes(yuv) => return Ok(gpu::Picture::Planes(planes.pack(yuv))),
            Picture::Gpu(gpu_picture) => *gpu_picture,
        };
        let Some(importer) = &mut self.importer else {
            return Err(self.refuse("this sink does not take pictures on the GPU"));
        };
        if gpu_picture.adapter() != importer.adapter() {
            let why = format!("the picture is on adapter {:?}, the window on {:?}", gpu_picture.adapter(), importer.adapter());
            return Err(self.refuse(why));
        }
        let imported = match importer.import(&gpu_picture.texture()).and_then(|imported| importer.wait_before_next_submit(&gpu_picture.fence()).map(|()| imported)) {
            Ok(imported) => imported,
            Err(error) => return Err(self.refuse(error)),
        };
        self.held.push(gpu_picture.clone());
        let imported = opened.insert(imported);
        Ok(gpu::Picture::Nv12(gpu::Nv12Views { width: gpu_picture.width(), height: gpu_picture.height(), luma: &imported.luma, chroma: &imported.chroma }))
    }
}

/// One connection's graphics, composed on the GPU.
pub struct GpuSink {
    device: wgpu::Device,
    queue: wgpu::Queue,
    compositor: Compositor,
    output: ComposedOutput,
    /// The output was reset and its new texture not yet published.
    reset_pending: bool,
    /// A GPU error ended composition for this connection.
    failed: bool,
    main: Planes,
    aux: Planes,
    gpu: GpuPictures,
    /// With smoothing on: the summary logged once a second (frames counted), and the statistics
    /// at the last summary.
    smoothing_log: Option<(EverySecond<u64>, SmoothingStats)>,
}

/// The smoothing summary of `window`: the counts since `last`.
fn log_smoothing(now: &SmoothingStats, last: &SmoothingStats, frames: u64, window: std::time::Duration) {
    tracing::debug!(
        target: FRAMES_TARGET,
        window_ms = window.as_millis(),
        frames,
        masked_pixels = now.masked_pixels,
        coarse_pixels = now.coarse_pixels - last.coarse_pixels,
        smoothed_pixels = now.smoothed_pixels - last.smoothed_pixels,
        smooth_cpu_us = (now.cpu_time - last.cpu_time).as_micros(),
        "Smoothing"
    );
}

impl GpuSink {
    /// A sink composing on `device`; with `imports`, it takes pictures on the GPU too.
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, output: ComposedOutput, imports: bool) -> Self {
        output.connection_started();
        Self {
            device: device.clone(),
            queue: queue.clone(),
            compositor: Compositor::new(device, queue),
            output,
            reset_pending: false,
            failed: false,
            main: Planes::default(),
            aux: Planes::default(),
            gpu: GpuPictures::new(device, queue, imports),
            smoothing_log: None,
        }
    }

    /// Smoothing of coarse areas, on with settings or off (the default).
    pub fn set_smoothing(&mut self, smoothing: Option<gpu::Smoothing>) {
        self.compositor.set_smoothing(smoothing);
        self.smoothing_log = smoothing.map(|_| (EverySecond::new(), self.compositor.smoothing_stats()));
    }

    /// Runs `command` inside wgpu error scopes; a refused command is logged, a GPU error stops
    /// composition for this connection.
    fn run(&mut self, what: &'static str, command: impl FnOnce(&mut Self) -> Result<(), CompositorError>) {
        if self.failed {
            return;
        }
        let device = self.device.clone();
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let result = command(self);
        // Popped in reverse order; on native backends the futures are ready at once.
        let errors = [pollster::block_on(internal.pop()), pollster::block_on(memory.pop()), pollster::block_on(validation.pop())];
        if let Err(error) = result {
            tracing::debug!(%error, what, "graphics command not composed");
        }
        if let Some(error) = errors.into_iter().flatten().next() {
            self.failed = true;
            tracing::error!(%error, what, "GPU composition failed; the remote desktop is no longer updated until the next connection");
        }
    }
}

impl GraphicsSink for GpuSink {
    fn reset(&mut self, width: u16, height: u16) {
        self.run("reset", |s| {
            s.compositor.reset(width, height);
            s.reset_pending = true;
            Ok(())
        });
    }

    fn restart(&mut self) {
        self.run("restart", |s| {
            s.compositor.restart();
            Ok(())
        });
    }

    fn create_surface(&mut self, surface: u16, width: u16, height: u16) {
        self.run("create surface", |s| s.compositor.create_surface(surface, width, height));
    }

    fn delete_surface(&mut self, surface: u16) {
        self.run("delete surface", |s| {
            s.compositor.delete_surface(surface);
            Ok(())
        });
    }

    fn map_surface(&mut self, surface: u16, x: u32, y: u32) {
        self.run("map surface", |s| s.compositor.map_surface(surface, x, y));
    }

    fn map_surface_scaled(&mut self, surface: u16, x: u32, y: u32, width: u32, height: u32) {
        self.run("map surface scaled", |s| s.compositor.map_surface_scaled(surface, x, y, width, height));
    }

    fn upload_rgba(&mut self, surface: u16, dest: Rect, rgba: &[u8]) {
        self.run("pixels", |s| s.compositor.upload_rgba(surface, rect(dest), rgba));
    }

    fn invalidate(&mut self, surface: u16, r: Rect) {
        self.run("invalidate", |s| s.compositor.invalidate(surface, rect(r)));
    }

    fn write_alpha(&mut self, surface: u16, dest: Rect, alpha: &[u8]) {
        self.run("alpha", |s| s.compositor.write_alpha(surface, rect(dest), alpha));
    }

    fn solid_fill(&mut self, surface: u16, color: Color, rs: &[Rect]) {
        let color = gpu::Color { r: color.r, g: color.g, b: color.b };
        self.run("solid fill", |s| s.compositor.solid_fill(surface, color, &rects(rs)));
    }

    fn surface_to_surface(&mut self, source: u16, r: Rect, destination: u16, ps: &[Point]) {
        self.run("surface to surface", |s| s.compositor.surface_to_surface(source, rect(r), destination, &points(ps)));
    }

    fn surface_to_cache(&mut self, surface: u16, r: Rect, slot: u16) {
        self.run("surface to cache", |s| s.compositor.surface_to_cache(surface, rect(r), slot));
    }

    fn cache_to_surface(&mut self, slot: u16, surface: u16, ps: &[Point]) {
        self.run("cache to surface", |s| s.compositor.cache_to_surface(slot, surface, &points(ps)));
    }

    fn evict(&mut self, slot: u16) {
        self.run("evict", |s| {
            s.compositor.evict(slot);
            Ok(())
        });
    }

    fn avc420(&mut self, surface: u16, picture: Picture<'_>, rs: &[Region]) {
        self.run("AVC420", |s| {
            let mut opened = None;
            let picture = s.gpu.picture(&picture, &mut s.main, &mut opened)?;
            s.compositor.avc420(surface, &picture, &regions(rs))
        });
    }

    fn avc420_at(&mut self, surface: u16, picture: Picture<'_>, dest: Rect) {
        self.run("AVC420", |s| {
            let mut opened = None;
            let picture = s.gpu.picture(&picture, &mut s.main, &mut opened)?;
            s.compositor.avc420_at(surface, &picture, rect(dest))
        });
    }

    fn avc444(&mut self, surface: u16, variant: Avc444Variant, main: Option<Avc444View<'_>>, aux: Option<Avc444View<'_>>) {
        let variant = match variant {
            Avc444Variant::V1 => gpu::Avc444Variant::V1,
            Avc444Variant::V2 => gpu::Avc444Variant::V2,
        };
        let main_regions = main.map(|v| regions(v.regions));
        let aux_regions = aux.map(|v| regions(v.regions));
        self.run("AVC444", |s| {
            let (mut main_opened, mut aux_opened) = (None, None);
            let main = match main.zip(main_regions.as_deref()) {
                Some((v, regions)) => Some(gpu::View { picture: s.gpu.picture(&v.picture, &mut s.main, &mut main_opened)?, regions }),
                None => None,
            };
            let aux = match aux.zip(aux_regions.as_deref()) {
                Some((v, regions)) => Some(gpu::View { picture: s.gpu.picture(&v.picture, &mut s.aux, &mut aux_opened)?, regions }),
                None => None,
            };
            s.compositor.avc444(surface, variant, main, aux)
        });
    }

    fn start_frame(&mut self) {
        self.run("start frame", |s| {
            if s.gpu.importer.is_some() {
                // Runs the callbacks of finished frames, which release their pictures to the
                // decoder; submissions do that too, but the window may not have drawn since.
                let _ = s.device.poll(wgpu::PollType::Poll);
            }
            s.compositor.start_frame();
            Ok(())
        });
    }

    fn end_frame(&mut self) {
        self.run("end frame", |s| {
            s.compositor.end_frame();
            // The frame is submitted: its pictures go back once the GPU has finished it (the
            // callback follows the queue's latest submission, this one or a later one).
            let held = std::mem::take(&mut s.gpu.held);
            if !held.is_empty() {
                s.queue.on_submitted_work_done(move || drop(held));
            }
            let texture = std::mem::take(&mut s.reset_pending).then(|| s.compositor.output_texture().cloned()).flatten();
            s.output.frame_done(texture);
            if let Some((every, last)) = &mut s.smoothing_log
                && tracing::enabled!(target: FRAMES_TARGET, tracing::Level::DEBUG)
            {
                let now = Instant::now();
                every.record(now, |frames| *frames += 1);
                if let Some((frames, window)) = every.take_due(now) {
                    let stats = s.compositor.smoothing_stats();
                    log_smoothing(&stats, last, frames, window);
                    *last = stats;
                }
            }
            Ok(())
        });
    }
}

#[cfg(test)]
#[path = "compose_tests.rs"]
mod tests;
