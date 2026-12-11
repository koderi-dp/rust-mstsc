//! The remote desktop composed on the GPU (the default; `--no-gpu-compose` turns it off): a
//! [`GraphicsSink`] that drives `rmstsc_render`'s [`Compositor`] on the session thread, and the
//! hand-over of its output to the window.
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
//! With GPU composition and GPU decode on DirectX 12 (the default on Windows), H.264 pictures can
//! arrive as textures the decoder shares ([`rmstsc_session::graphics::GpuPicture`]). A sink whose
//! importer cannot be set up reports that at once (see "Failures"). The sink opens each texture once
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
//! # A lost device
//!
//! The window's device can be lost (driver reset or update, GPU reset); the surfaces, the cache
//! and the output go with it. Each sink watches the device it was made on ([`DeviceLoss`]): once
//! that is lost it calls nothing on it any more, logs one warning, and the window learns from
//! [`ComposedOutput::stale_sink`] that the connection draws into nothing. The window builds a new
//! device, puts it into the [`DisplaySlot`], drops the dead output ([`ComposedOutput::display_lost`])
//! and has the session resume the connection; the resumed connection's sink is made on the new
//! device, and the server sends everything again. With pictures on the GPU, the new connection's
//! decoder is set up for the new device's adapter, or decodes on the CPU when the new device cannot
//! take them ([`sink_factory`]).
//!
//! # Failures
//!
//! A command the compositor refuses (unknown surface, short data) changes nothing and is logged at
//! debug level, as IronRDP's compositor ignores it. A GPU picture that cannot be opened is reported
//! once and its update is left out, which leaves that region showing what it showed; the window
//! learns of it ([`ComposedOutput::gpu_pictures_failure`]) and resumes the connection with H.264
//! decoded on the CPU, as after a lost device. Every call runs inside wgpu error scopes on this
//! thread; a GPU error (validation, out of memory, internal) stops composing for the connection:
//! it is logged once at error level, the picture stops changing, the session goes on, and the next
//! connection starts again with a new compositor.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use rmstsc_platform::{ImportedNv12, Nv12Importer};
use rmstsc_render::DeviceLoss;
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
    /// The latest sink: its number (one per connection) and its device's loss.
    sink: Option<(u64, DeviceLoss)>,
    /// Why the latest sink could not use the decoder's pictures on the GPU, if it could not.
    gpu_failure: Option<String>,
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

    /// A connection started, composing on the device `loss` watches: no composed texture until
    /// its first frame. Returns the new sink's number.
    fn connection_started(&self, loss: DeviceLoss) -> u64 {
        let mut p = self.lock();
        p.texture = None;
        p.serial += 1;
        let number = p.sink.as_ref().map_or(1, |(n, _)| n + 1);
        p.sink = Some((number, loss));
        p.gpu_failure = None;
        number
    }

    /// Sink `number` could not use a picture the decoder kept on the GPU (the first reason is kept).
    /// Only the latest sink's failure counts.
    fn gpu_pictures_failed(&self, number: u64, why: String) {
        let mut p = self.lock();
        if p.sink.as_ref().is_some_and(|(n, _)| *n == number) && p.gpu_failure.is_none() {
            p.gpu_failure = Some(why);
        }
    }

    /// The latest connection's sink number and why, when it could not use the decoder's pictures
    /// on the GPU: that connection must be resumed with H.264 decoded on the CPU.
    pub fn gpu_pictures_failure(&self) -> Option<(u64, String)> {
        let p = self.lock();
        let (number, _) = p.sink.as_ref()?;
        p.gpu_failure.clone().map(|why| (*number, why))
    }

    /// The window's device was lost: the output (on that device) is never shown again. The window
    /// shows nothing composed until the next connection's first frame.
    pub fn display_lost(&self) {
        let mut p = self.lock();
        p.texture = None;
        p.serial += 1;
    }

    /// The number of the latest connection's sink when its device is lost (it draws into nothing)
    /// or it could not use the decoder's pictures on the GPU (its H.264 updates are left out): that
    /// connection must be replaced. `None` while it composes (or before any connection).
    pub fn stale_sink(&self) -> Option<u64> {
        let p = self.lock();
        let failed = p.gpu_failure.is_some();
        p.sink.as_ref().filter(|(_, loss)| failed || loss.is_lost()).map(|(number, _)| *number)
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

/// The window's device, as the session's GPU composition uses it.
#[derive(Clone)]
pub struct DisplayDevice {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub loss: DeviceLoss,
    /// The adapter on which the device takes H.264 pictures that stay on the GPU, if it does.
    pub gpu_pictures: Option<AdapterLuid>,
}

/// The window's current device, replaced when a lost one is rebuilt. Clones share it.
#[derive(Clone)]
pub struct DisplaySlot(Arc<Mutex<DisplayDevice>>);

impl DisplaySlot {
    pub fn new(display: DisplayDevice) -> Self {
        Self(Arc::new(Mutex::new(display)))
    }

    pub fn set(&self, display: DisplayDevice) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = display;
    }

    pub fn current(&self) -> DisplayDevice {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// A factory for the session: each connection gets a sink with a new compositor on the device in
/// `display` when the connection starts. With `gpu_pictures`, the sinks take pictures that stay on
/// the GPU whenever that device can import them, and each connection's decoder is set up for that
/// device's adapter (or decodes on the CPU when it cannot). With `smoothing`, the compositors smooth
/// coarse areas.
pub fn sink_factory(display: DisplaySlot, output: ComposedOutput, smoothing: Option<gpu::Smoothing>, gpu_pictures: bool) -> GraphicsSinkFactory {
    let sinks = display.clone();
    let factory = GraphicsSinkFactory::new(move || {
        let mut sink = GpuSink::on(&sinks.current(), output.clone());
        sink.set_smoothing(smoothing);
        Box::new(sink)
    });
    if gpu_pictures { factory.with_current_gpu_pictures(move || display.current().gpu_pictures) } else { factory }
}

/// Whether the compositor works on `device`: one is created (which compiles its shaders and
/// pipelines) and composes a small frame, inside wgpu error scopes. The window checks this once at
/// start-up; when it fails, the framebuffer composes on the CPU instead.
pub fn probe_compositor(device: &wgpu::Device, queue: &wgpu::Queue) -> Result<(), String> {
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let composed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut compositor = Compositor::new(device, queue);
        let whole = gpu::Rect { left: 0, top: 0, right: 16, bottom: 16 };
        compositor.reset(16, 16);
        compositor.start_frame();
        compositor.create_surface(1, 16, 16)?;
        compositor.map_surface(1, 0, 0)?;
        compositor.solid_fill(1, gpu::Color { r: 1, g: 2, b: 3 }, &[whole])?;
        compositor.end_frame();
        Ok::<(), CompositorError>(())
    }));
    // Popped in reverse order; on native backends the futures are ready at once.
    let errors = [pollster::block_on(internal.pop()), pollster::block_on(memory.pop()), pollster::block_on(validation.pop())];
    if let Some(error) = errors.into_iter().flatten().next() {
        return Err(error.to_string());
    }
    match composed {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("the compositor panicked while it was set up".to_owned()),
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
    /// A picture could not be used, which was reported once.
    warned: bool,
    /// Where a failure is reported, as this sink's.
    output: ComposedOutput,
    number: u64,
}

impl GpuPictures {
    /// With `imports`, an importer for the device; one that cannot be made is reported at once as
    /// a failure of this sink, since the connection's decoder then keeps its pictures on the GPU
    /// for nothing.
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, imports: bool, output: ComposedOutput, number: u64) -> Self {
        let mut pictures = Self { importer: None, held: Vec::new(), warned: false, output, number };
        if imports {
            match Nv12Importer::new(device, queue) {
                Ok(importer) => pictures.importer = Some(importer),
                Err(error) => {
                    pictures.refuse(format!("cannot open pictures on this device: {error}"));
                }
            }
        }
        pictures
    }

    /// A picture on the GPU cannot be used: its update is left out, and the window learns (once)
    /// that this connection must be resumed with H.264 decoded on the CPU. The window logs it.
    fn refuse(&mut self, why: impl std::fmt::Display) -> CompositorError {
        if !self.warned {
            self.warned = true;
            let why = why.to_string();
            tracing::debug!(%why, sink = self.number, "an H.264 picture on the GPU cannot be composed; such updates are left out until the connection is resumed");
            self.output.gpu_pictures_failed(self.number, why);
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
    /// Whether the device was lost; then nothing is called on it any more.
    loss: DeviceLoss,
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
    #[cfg(test)]
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, output: ComposedOutput, imports: bool) -> Self {
        Self::with_loss(device, queue, DeviceLoss::default(), output, imports)
    }

    /// A sink composing on the window's device; it takes pictures on the GPU when the device can
    /// import them.
    pub fn on(display: &DisplayDevice, output: ComposedOutput) -> Self {
        Self::with_loss(&display.device, &display.queue, display.loss.clone(), output, display.gpu_pictures.is_some())
    }

    fn with_loss(device: &wgpu::Device, queue: &wgpu::Queue, loss: DeviceLoss, output: ComposedOutput, imports: bool) -> Self {
        let number = output.connection_started(loss.clone());
        let gpu = GpuPictures::new(device, queue, imports, output.clone(), number);
        Self {
            device: device.clone(),
            queue: queue.clone(),
            compositor: Compositor::new(device, queue),
            output,
            reset_pending: false,
            failed: false,
            loss,
            main: Planes::default(),
            aux: Planes::default(),
            gpu,
            smoothing_log: None,
        }
    }

    /// Smoothing of coarse areas, on with settings or off (the default).
    pub fn set_smoothing(&mut self, smoothing: Option<gpu::Smoothing>) {
        self.compositor.set_smoothing(smoothing);
        self.smoothing_log = smoothing.map(|_| (EverySecond::new(), self.compositor.smoothing_stats()));
    }

    /// Runs `command` inside wgpu error scopes; a refused command is logged, a GPU error stops
    /// composition for this connection. Nothing runs once the device is lost.
    fn run(&mut self, what: &'static str, command: impl FnOnce(&mut Self) -> Result<(), CompositorError>) {
        if self.failed {
            return;
        }
        if let Some(reason) = self.loss.reason() {
            self.failed = true;
            // Pictures held for frames that will never finish go back to the decoder now.
            self.gpu.held.clear();
            tracing::warn!(%reason, what, "the graphics device was lost; this connection's picture is no longer composed until the window has a new device and the connection is resumed");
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
