//! The window's wgpu surface and the desktop renderer, on the first adapter that works (see
//! `crate::display`). A lost device is noticed here (wgpu's report, or a draw that finds the device
//! unusable first); the window then builds a new `Gpu`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use rmstsc_render::{DeviceLoss, DirtyRect, Layout, Renderer};
use rmstsc_session::SharedFramebuffer;
use winit::window::Window;

use crate::display::{AdapterChoice, Mode, adapter_order, platform_backends};

/// The size of [`Gpu`]'s device probe.
const PROBE_BYTES: std::num::NonZeroU64 = std::num::NonZeroU64::MIN.saturating_add(3);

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
    /// The adapter on which the device takes H.264 pictures that stay on the GPU, or why it does not.
    gpu_pictures: Result<rmstsc_platform::AdapterLuid, String>,
    /// Set once the device is lost.
    loss: DeviceLoss,
    /// The adapter in use.
    backend: wgpu::Backend,
    adapter_name: String,
    software: bool,
    /// Why drawing stopped although wgpu has not reported the device lost (yet): the surface was
    /// lost, or the device no longer works. Taken by the window, which rebuilds.
    failure: Option<&'static str>,
    /// Written (4 bytes) before each frame's overlay: whether the device still accepts work.
    probe: wgpu::Buffer,
}

/// A device that draws into the window, on one adapter.
struct Opened {
    surface: wgpu::Surface<'static>,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    with_nv12: bool,
}

/// A device for the window on the adapter `choice` names. With `wants_nv12`, the device also gets
/// NV12 textures when the adapter runs on DirectX 12 and has them.
fn open(window: &Arc<Window>, choice: AdapterChoice, wants_nv12: bool) -> anyhow::Result<Opened> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    if let AdapterChoice::Backend(backend) = choice {
        descriptor.backends = backend.into();
    }
    let instance = wgpu::Instance::new(descriptor);
    let surface = instance.create_surface(window.clone()).context("cannot create a surface for the window")?;
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: Some(&surface),
        force_fallback_adapter: choice == AdapterChoice::Software,
        ..Default::default()
    }))
    .context("no graphics adapter can draw into the window")?;
    let info = adapter.get_info();
    let nv12 = wgpu::Features::TEXTURE_FORMAT_NV12;
    let with_nv12 = wants_nv12 && info.backend == wgpu::Backend::Dx12 && adapter.features().contains(nv12);
    // The adapter's texture size, not WebGPU's default of 8192: a composed desktop (and the
    // desktop texture) may be larger than that.
    let device_descriptor = wgpu::DeviceDescriptor {
        required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
        required_features: if with_nv12 { nv12 } else { wgpu::Features::empty() },
        ..Default::default()
    };
    let (device, queue) = pollster::block_on(adapter.request_device(&device_descriptor)).context("cannot open the graphics device")?;
    let size = window.inner_size();
    let mut config = surface
        .get_default_config(&adapter, size.width.max(1), size.height.max(1))
        .context("the window surface is not supported by the adapter")?;
    // Low latency over tear-free: show the newest frame as soon as possible where supported.
    let caps = surface.get_capabilities(&adapter);
    if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
        config.present_mode = wgpu::PresentMode::Mailbox;
    }
    surface.configure(&device, &config);
    Ok(Opened { surface, adapter, device, queue, config, with_nv12 })
}

impl Gpu {
    /// The window's device for `mode`, on the first adapter of [`adapter_order`] that works:
    /// `previous` is the backend of a device that was lost. Each adapter that does not work is
    /// logged as a warning; when none does, the error names the last failure.
    ///
    /// With `mode.gpu_pictures` (Windows: GPU composition and GPU decode), on DirectX 12 with NV12
    /// textures, so H.264 pictures can stay on the GPU: only DirectX 12 can open the decoder's
    /// shared textures here. When that is not possible the pictures are decoded on the CPU, and
    /// [`Self::gpu_pictures_status`] says why (the window logs it with the display path).
    ///
    /// `on_lost` is called once when the device is lost, with wgpu's reason, from whatever thread
    /// wgpu notices it; it must only pass the news on.
    pub fn new(window: Arc<Window>, mode: Mode, previous: Option<wgpu::Backend>, on_lost: impl Fn(&str) + Send + Sync + 'static) -> anyhow::Result<Self> {
        let wants_nv12 = cfg!(windows) && mode.gpu_pictures;
        let mut last_error = None;
        let mut opened = None;
        for choice in adapter_order(platform_backends(), previous, mode) {
            match open(&window, choice, wants_nv12) {
                Ok(found) => {
                    opened = Some((choice, found));
                    break;
                }
                Err(error) => {
                    tracing::warn!(?choice, error = %format!("{error:#}"), "cannot draw with this graphics adapter; trying the next");
                    last_error = Some(error);
                }
            }
        }
        let Some((choice, Opened { surface, adapter, device, queue, config, with_nv12 })) = opened else {
            let error = last_error.unwrap_or_else(|| anyhow::anyhow!("no graphics adapter to try"));
            return Err(error.context("no graphics adapter can draw the window, not even the software adapter"));
        };
        let info = adapter.get_info();
        tracing::info!(adapter = %info.name, backend = ?info.backend, ?choice, "graphics adapter");
        let loss = DeviceLoss::watch(&device, on_lost);
        // Why pictures cannot stay on the GPU; the window reports it in its display-path line.
        let gpu_pictures = if !wants_nv12 {
            Err("not asked for on this device".to_owned())
        } else if info.backend != wgpu::Backend::Dx12 {
            Err(format!("the window draws with {:?}", info.backend))
        } else if !with_nv12 {
            Err("the DirectX 12 adapter has no NV12 textures".to_owned())
        } else {
            rmstsc_platform::Nv12Importer::new(&device, &queue).map(|importer| importer.adapter()).map_err(|error| error.to_string())
        };
        if let Err(why) = &gpu_pictures {
            tracing::debug!(%why, "H.264 pictures do not stay on the GPU with this device");
        }
        tracing::debug!(
            target: rmstsc_session::frame_stats::FRAMES_TARGET,
            backend = ?info.backend,
            present_mode = ?config.present_mode,
            format = ?config.format,
            "window surface"
        );
        let renderer = Renderer::new(&device, config.format);
        let egui = egui_wgpu::Renderer::new(&device, config.format, egui_wgpu::RendererOptions::default());
        let probe = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rmstsc device probe"),
            size: PROBE_BYTES.get(),
            usage: wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self {
            egui,
            surface,
            device,
            queue,
            config,
            renderer,
            gpu_pictures,
            loss,
            backend: info.backend,
            adapter_name: info.name,
            software: choice == AdapterChoice::Software || info.device_type == wgpu::DeviceType::Cpu,
            failure: None,
            probe,
        })
    }

    /// The device was lost (it draws nothing any more).
    pub fn is_lost(&self) -> bool {
        self.loss.is_lost() || self.failure.is_some()
    }

    /// Records the device as lost (see [`DeviceLoss::mark_lost`]), so whatever composes on it stops
    /// and asks for a new connection, although wgpu has not reported the loss yet.
    pub fn mark_lost(&self, reason: &str) {
        self.loss.mark_lost(reason);
    }

    /// The backend and the adapter's name, for the log.
    pub fn adapter(&self) -> (wgpu::Backend, &str) {
        (self.backend, &self.adapter_name)
    }

    /// The device runs on the software adapter.
    pub fn is_software(&self) -> bool {
        self.software
    }

    /// Why a draw found the window unable to draw although wgpu has not reported the device lost
    /// yet (it does so only once the device's work has drained); asking clears it.
    pub fn take_failure(&mut self) -> Option<&'static str> {
        self.failure.take()
    }

    /// `--debug-lose-device-at`: destroys the device, as a driver reset would lose it. wgpu reports
    /// the loss once the device's submitted work has drained, at the poll that follows.
    pub fn destroy_device(&self) {
        self.device.destroy();
        let _ = self.device.poll(wgpu::PollType::Poll);
    }

    /// Whether the device takes H.264 pictures that stay on the GPU, or why not.
    pub fn gpu_pictures_status(&self) -> Result<(), String> {
        self.gpu_pictures.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    /// Whether the compositor works on this device (see [`crate::compose::probe_compositor`]).
    pub fn probe_compositor(&self) -> Result<(), String> {
        crate::compose::probe_compositor(&self.device, &self.queue)
    }

    /// What the session's GPU composition uses of this device.
    pub fn display_device(&self) -> crate::compose::DisplayDevice {
        crate::compose::DisplayDevice {
            device: self.device.clone(),
            queue: self.queue.clone(),
            loss: self.loss.clone(),
            gpu_pictures: self.gpu_pictures.as_ref().ok().copied(),
        }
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
        if self.is_lost() {
            // The window rebuilds the device; nothing drawn on this one would show.
            return None;
        }
        // egui sends each texture change once, so it is applied even when the frame is skipped
        // (macOS: the window is still occluded); otherwise the font atlas would stay missing.
        for (id, deltas) in &ui.textures.set {
            for delta in deltas {
                self.egui.update_texture(&self.device, &self.queue, *id, delta);
            }
        }
        let drawn = self.draw_frame(layout, dim, &ui);
        for id in &ui.textures.free {
            self.egui.free_texture(id);
        }
        drawn
    }

    /// The part of [`Self::draw`] that needs the window's surface; egui's textures are up to date.
    fn draw_frame(&mut self, layout: Layout, dim: f32, ui: &UiFrame) -> Option<Duration> {
        let started = Instant::now();
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return None;
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                self.failure = Some("the window surface was lost");
                return None;
            }
            other => {
                tracing::debug!(?other, "skipping a frame");
                return None;
            }
        };
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point: ui.pixels_per_point,
        };
        // egui's buffer upload panics when the device no longer gives it staging memory, which
        // happens as soon as the device is lost, before wgpu reports the loss. Asking the same of
        // the probe first tells; the unwind guard covers a loss the session thread's work brings to
        // light in between.
        if self.queue.write_buffer_with(&self.probe, 0, PROBE_BYTES).is_none() {
            self.failure = Some("the graphics device no longer accepts work");
            return None;
        }
        let (device, queue, egui) = (&self.device, &self.queue, &mut self.egui);
        let buffers = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            egui.update_buffers(device, queue, &mut encoder, &ui.paint_jobs, &screen)
        }));
        let Ok(egui_commands) = buffers else {
            self.failure = Some("the graphics device failed while drawing the overlay");
            return None;
        };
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
        self.queue.present(frame);
        Some(started.elapsed())
    }
}
