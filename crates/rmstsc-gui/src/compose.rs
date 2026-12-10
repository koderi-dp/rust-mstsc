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
//! # Failures
//!
//! A command the compositor refuses (unknown surface, short data) changes nothing and is logged at
//! debug level, as IronRDP's compositor ignores it. Every call runs inside wgpu error scopes on this
//! thread; a GPU error (validation, out of memory, internal) stops composing for the connection:
//! it is logged once at error level, the picture stops changing, the session goes on, and the next
//! connection starts again with a new compositor.

use std::sync::{Arc, Mutex, PoisonError};

use rmstsc_render::compositor::{self as gpu, Compositor, CompositorError, YuvPlanes};
use rmstsc_session::graphics::{Avc444Variant, Avc444View, Color, GraphicsSink, Point, Rect, YuvPicture};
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

/// A factory for the session: each connection gets a sink with a new compositor on `device`.
pub fn sink_factory(device: wgpu::Device, queue: wgpu::Queue, output: ComposedOutput) -> GraphicsSinkFactory {
    GraphicsSinkFactory::new(move || Box::new(GpuSink::new(&device, &queue, output.clone())))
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

fn points(ps: &[Point]) -> Vec<gpu::Point> {
    ps.iter().map(|p| gpu::Point { x: p.x, y: p.y }).collect()
}

/// One connection's graphics, composed on the GPU.
pub struct GpuSink {
    device: wgpu::Device,
    compositor: Compositor,
    output: ComposedOutput,
    /// The output was reset and its new texture not yet published.
    reset_pending: bool,
    /// A GPU error ended composition for this connection.
    failed: bool,
    main: Planes,
    aux: Planes,
}

impl GpuSink {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, output: ComposedOutput) -> Self {
        output.connection_started();
        Self {
            device: device.clone(),
            compositor: Compositor::new(device, queue),
            output,
            reset_pending: false,
            failed: false,
            main: Planes::default(),
            aux: Planes::default(),
        }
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

    fn avc420(&mut self, surface: u16, picture: YuvPicture<'_>, regions: &[Rect]) {
        self.run("AVC420", |s| {
            let planes = s.main.pack(&picture);
            s.compositor.avc420(surface, &gpu::Picture::Planes(planes), &rects(regions))
        });
    }

    fn avc420_at(&mut self, surface: u16, picture: YuvPicture<'_>, dest: Rect) {
        self.run("AVC420", |s| {
            let planes = s.main.pack(&picture);
            s.compositor.avc420_at(surface, &gpu::Picture::Planes(planes), rect(dest))
        });
    }

    fn avc444(&mut self, surface: u16, variant: Avc444Variant, main: Option<Avc444View<'_>>, aux: Option<Avc444View<'_>>) {
        let variant = match variant {
            Avc444Variant::V1 => gpu::Avc444Variant::V1,
            Avc444Variant::V2 => gpu::Avc444Variant::V2,
        };
        let main_regions = main.map(|v| rects(v.regions));
        let aux_regions = aux.map(|v| rects(v.regions));
        self.run("AVC444", |s| {
            let main = main.zip(main_regions.as_deref()).map(|(v, regions)| gpu::View { picture: gpu::Picture::Planes(s.main.pack(&v.picture)), regions });
            let aux = aux.zip(aux_regions.as_deref()).map(|(v, regions)| gpu::View { picture: gpu::Picture::Planes(s.aux.pack(&v.picture)), regions });
            s.compositor.avc444(surface, variant, main, aux)
        });
    }

    fn start_frame(&mut self) {
        self.run("start frame", |s| {
            s.compositor.start_frame();
            Ok(())
        });
    }

    fn end_frame(&mut self) {
        self.run("end frame", |s| {
            s.compositor.end_frame();
            let texture = std::mem::take(&mut s.reset_pending).then(|| s.compositor.output_texture().cloned()).flatten();
            s.output.frame_done(texture);
            Ok(())
        });
    }
}

#[cfg(test)]
#[path = "compose_tests.rs"]
mod tests;
