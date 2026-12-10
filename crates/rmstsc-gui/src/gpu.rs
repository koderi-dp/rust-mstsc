//! The window's wgpu surface and the desktop renderer.

use std::sync::Arc;

use anyhow::Context as _;
use rmstsc_render::{DirtyRect, Renderer, ScaleMode, Viewport, viewport};
use rmstsc_session::SharedFramebuffer;
use winit::window::Window;

pub struct Gpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    renderer: Renderer,
}

/// What the last frame showed, for mapping mouse positions.
#[derive(Clone, Copy, Debug)]
pub struct Shown {
    pub desktop: (u16, u16),
    pub viewport: Viewport,
}

impl Gpu {
    pub fn new(window: Arc<Window>) -> anyhow::Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let size = window.inner_size();
        let surface = instance.create_surface(window).context("cannot create a surface for the window")?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .context("no graphics adapter can draw into the window")?;
        let info = adapter.get_info();
        tracing::info!(adapter = %info.name, backend = ?info.backend, "graphics adapter");
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .context("cannot open the graphics device")?;
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .context("the window surface is not supported by the adapter")?;
        // Low latency over tear-free: show the newest frame as soon as possible where supported.
        let caps = surface.get_capabilities(&adapter);
        if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            config.present_mode = wgpu::PresentMode::Mailbox;
        }
        surface.configure(&device, &config);
        let renderer = Renderer::new(&device, config.format);
        Ok(Self { surface, device, queue, config, renderer })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    /// Uploads what changed in the framebuffer and draws a frame. Returns what was shown, or `None`
    /// if nothing could be drawn (no desktop yet, or the surface is unavailable right now).
    pub fn render(&mut self, framebuffer: &SharedFramebuffer, mode: ScaleMode) -> Option<Shown> {
        let (device, queue, renderer) = (&self.device, &self.queue, &mut self.renderer);
        framebuffer.take_dirty(|s| {
            let dirty = DirtyRect {
                x: u32::from(s.dirty.x),
                y: u32::from(s.dirty.y),
                width: u32::from(s.dirty.width),
                height: u32::from(s.dirty.height),
            };
            renderer.upload(device, queue, s.width, s.height, s.pixels, dirty);
        });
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
        let desktop = self.renderer.desktop_size();
        let view_rect = desktop
            .map(|d| viewport((self.config.width, self.config.height), d, mode))
            .unwrap_or(Viewport { x: 0.0, y: 0.0, width: 0.0, height: 0.0 });
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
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
            self.renderer.draw(&mut pass, view_rect);
        }
        self.queue.submit([encoder.finish()]);
        frame.present();
        desktop.map(|desktop| Shown { desktop, viewport: view_rect })
    }
}
