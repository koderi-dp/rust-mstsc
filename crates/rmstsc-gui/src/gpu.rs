//! The window's wgpu surface and the desktop renderer.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use rmstsc_render::{DirtyRect, Layout, Renderer};
use rmstsc_session::SharedFramebuffer;
use winit::window::Window;

/// The egui overlay for one frame, already tessellated.
pub struct UiFrame {
    pub paint_jobs: Vec<egui::ClippedPrimitive>,
    pub textures: egui::TexturesDelta,
    pub pixels_per_point: f32,
}

pub struct Gpu {
    egui: egui_wgpu::Renderer,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    renderer: Renderer,
    /// The adapter on which the device takes H.264 pictures that stay on the GPU, if it does.
    gpu_pictures: Option<rmstsc_platform::AdapterLuid>,
}

/// A surface for the window and an adapter that can draw into it, from `backends` (wgpu's
/// default choice when `None`).
fn surface_and_adapter(window: Arc<Window>, backends: Option<wgpu::Backends>) -> anyhow::Result<(wgpu::Surface<'static>, wgpu::Adapter)> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    if let Some(backends) = backends {
        descriptor.backends = backends;
    }
    let instance = wgpu::Instance::new(descriptor);
    let surface = instance.create_surface(window).context("cannot create a surface for the window")?;
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: Some(&surface),
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .context("no graphics adapter can draw into the window")?;
    Ok((surface, adapter))
}

impl Gpu {
    /// The window's device. With `gpu_pictures` (Windows: GPU composition and GPU decode), on
    /// DirectX 12 with NV12 textures, so H.264 pictures can stay on the GPU: only DirectX 12 can
    /// open the decoder's shared textures here. When that is not possible, one warning, and the
    /// pictures are copied to memory.
    pub fn new(window: Arc<Window>, gpu_pictures: bool) -> anyhow::Result<Self> {
        let size = window.inner_size();
        let dx12 = cfg!(windows) && gpu_pictures;
        let (surface, adapter) = if dx12 {
            match surface_and_adapter(window.clone(), Some(wgpu::Backends::DX12)) {
                Ok(found) => found,
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "no DirectX 12 adapter for the window; H.264 pictures decoded on the GPU are copied to memory");
                    surface_and_adapter(window, None)?
                }
            }
        } else {
            surface_and_adapter(window, None)?
        };
        let info = adapter.get_info();
        tracing::info!(adapter = %info.name, backend = ?info.backend, "graphics adapter");
        let nv12 = wgpu::Features::TEXTURE_FORMAT_NV12;
        let with_nv12 = dx12 && info.backend == wgpu::Backend::Dx12 && adapter.features().contains(nv12);
        if dx12 && info.backend == wgpu::Backend::Dx12 && !with_nv12 {
            tracing::warn!("the DirectX 12 adapter has no NV12 textures; H.264 pictures decoded on the GPU are copied to memory");
        }
        // The adapter's texture size, not WebGPU's default of 8192: a composed desktop (and the
        // desktop texture) may be larger than that.
        let descriptor = wgpu::DeviceDescriptor {
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            required_features: if with_nv12 { nv12 } else { wgpu::Features::empty() },
            ..Default::default()
        };
        let (device, queue) =
            pollster::block_on(adapter.request_device(&descriptor)).context("cannot open the graphics device")?;
        let gpu_pictures = with_nv12
            .then(|| rmstsc_platform::Nv12Importer::new(&device, &queue))
            .and_then(|importer| match importer {
                Ok(importer) => Some(importer.adapter()),
                Err(error) => {
                    tracing::warn!(%error, "pictures on the GPU cannot be opened; H.264 pictures decoded on the GPU are copied to memory");
                    None
                }
            });
        device.set_device_lost_callback(|reason, message| {
            tracing::error!(?reason, %message, "the graphics device was lost; the window can no longer draw");
        });
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .context("the window surface is not supported by the adapter")?;
        // Low latency over tear-free: show the newest frame as soon as possible where supported.
        let caps = surface.get_capabilities(&adapter);
        if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            config.present_mode = wgpu::PresentMode::Mailbox;
        }
        surface.configure(&device, &config);
        tracing::debug!(
            target: rmstsc_session::frame_stats::FRAMES_TARGET,
            backend = ?info.backend,
            present_mode = ?config.present_mode,
            format = ?config.format,
            "window surface"
        );
        let renderer = Renderer::new(&device, config.format);
        let egui = egui_wgpu::Renderer::new(&device, config.format, egui_wgpu::RendererOptions::default());
        Ok(Self { egui, surface, device, queue, config, renderer, gpu_pictures })
    }

    /// The adapter on which H.264 pictures can stay on the GPU, when they can.
    pub fn gpu_pictures(&self) -> Option<rmstsc_platform::AdapterLuid> {
        self.gpu_pictures
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    /// The window surface's size in physical pixels.
    pub fn surface_size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// The remote desktop's size, once a frame arrived.
    pub fn desktop_size(&self) -> Option<(u16, u16)> {
        self.renderer.desktop_size()
    }

    /// Uploads what changed in the framebuffer to the desktop texture.
    /// Uploads what changed since the last frame; the number of pixels written, `None` when
    /// nothing changed.
    pub fn upload(&mut self, framebuffer: &SharedFramebuffer) -> Option<u64> {
        let (device, queue, renderer) = (&self.device, &self.queue, &mut self.renderer);
        framebuffer.take_dirty(|s| {
            let dirty = DirtyRect {
                x: u32::from(s.dirty.x),
                y: u32::from(s.dirty.y),
                width: u32::from(s.dirty.width),
                height: u32::from(s.dirty.height),
            };
            renderer.upload(device, queue, s.width, s.height, s.pixels, dirty)
        })
    }

    /// The device and queue, for composing on the GPU from another thread.
    pub fn device_and_queue(&self) -> (wgpu::Device, wgpu::Queue) {
        (self.device.clone(), self.queue.clone())
    }

    /// Shows `texture` (the composed desktop) instead of the framebuffer's pixels, until the next
    /// upload.
    pub fn show_texture(&mut self, texture: &wgpu::Texture) {
        self.renderer.show_texture(&self.device, texture);
    }

    /// Reads back the picture `draw` shows, unscaled and without the overlay (see `crate::dump`).
    pub fn read_shown(&self) -> anyhow::Result<crate::dump::RgbImage> {
        let texture = self.renderer.shown_texture().context("no picture is shown yet")?;
        crate::dump::read_rgb(&self.device, &self.queue, texture)
    }

    /// The format of the texture `draw` shows, if any.
    pub fn shown_format(&self) -> Option<wgpu::TextureFormat> {
        self.renderer.shown_texture().map(wgpu::Texture::format)
    }

    /// The device's largest texture side, for egui's font atlas.
    pub fn max_texture_side(&self) -> usize {
        self.device.limits().max_texture_dimension_2d as usize
    }

    /// Draws a frame: the desktop with `layout`, then the egui overlay on top. Skips the frame when
    /// the surface is unavailable right now. Returns the time from acquiring the surface texture
    /// through presenting it, `None` for a skipped frame.
    pub fn draw(&mut self, layout: Layout, dim: f32, ui: UiFrame) -> Option<Duration> {
        let started = Instant::now();
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return None;
            }
            other => {
                tracing::debug!(?other, "skipping a frame");
                return None;
            }
        };
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        for (id, deltas) in &ui.textures.set {
            for delta in deltas {
                self.egui.update_texture(&self.device, &self.queue, *id, delta);
            }
        }
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point: ui.pixels_per_point,
        };
        let egui_commands = self.egui.update_buffers(&self.device, &self.queue, &mut encoder, &ui.paint_jobs, &screen);
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rmstsc frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            self.renderer.draw(&self.queue, &mut pass, layout.viewport, layout.source, dim);
            // egui sets its own viewport; it covers the whole window.
            pass.set_viewport(0.0, 0.0, self.config.width as f32, self.config.height as f32, 0.0, 1.0);
            let mut pass = pass.forget_lifetime();
            self.egui.render(&mut pass, &ui.paint_jobs, &screen);
        }
        self.queue.submit(egui_commands.into_iter().chain([encoder.finish()]));
        for id in &ui.textures.free {
            self.egui.free_texture(id);
        }
        self.queue.present(frame);
        Some(started.elapsed())
    }
}
