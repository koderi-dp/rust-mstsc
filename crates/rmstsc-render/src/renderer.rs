use crate::scale::Viewport;

/// A changed rectangle of the framebuffer, in desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

struct DesktopTexture {
    texture: wgpu::Texture,
    /// Bind groups for nearest sampling (unscaled) and linear sampling (scaled).
    nearest: wgpu::BindGroup,
    linear: wgpu::BindGroup,
    width: u16,
    height: u16,
    /// A texture of someone else's (`show_texture`), which `upload` must not write to.
    external: bool,
}

/// Draws the remote desktop: keeps it in one texture, uploads only changed rectangles, and draws it
/// scaled into a viewport of the current render pass.
pub struct Renderer {
    pipeline: wgpu::RenderPipeline,
    /// The shown part of the desktop in texture coordinates (vec4: origin, size), set by `draw`.
    source: wgpu::Buffer,
    layout: wgpu::BindGroupLayout,
    nearest_sampler: wgpu::Sampler,
    linear_sampler: wgpu::Sampler,
    texture_format: wgpu::TextureFormat,
    desktop: Option<DesktopTexture>,
}

impl Renderer {
    /// `target_format` is the format of the surface or texture the renderer draws into.
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rmstsc desktop shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rmstsc desktop"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rmstsc desktop"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rmstsc desktop"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = |filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("rmstsc desktop"),
                mag_filter: filter,
                min_filter: filter,
                ..Default::default()
            })
        };
        let source = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rmstsc desktop source"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            pipeline,
            source,
            layout,
            nearest_sampler: sampler(wgpu::FilterMode::Nearest),
            linear_sampler: sampler(wgpu::FilterMode::Linear),
            // The desktop's bytes are sRGB-encoded already. With an sRGB target the texture is read
            // as sRGB too, so the shader's decode and the target's encode cancel out.
            texture_format: if target_format.is_srgb() {
                wgpu::TextureFormat::Bgra8UnormSrgb
            } else {
                wgpu::TextureFormat::Bgra8Unorm
            },
            desktop: None,
        }
    }

    /// The size of the desktop texture, once something was uploaded.
    pub fn desktop_size(&self) -> Option<(u16, u16)> {
        self.desktop.as_ref().map(|d| (d.width, d.height))
    }

    /// The texture `draw` samples, at the desktop's size: the renderer's own (`Bgra8Unorm`, or
    /// `Bgra8UnormSrgb` for an sRGB target, filled by `upload`) or the one given to
    /// `show_texture`. Both can be copied from (`COPY_SRC`), for example to read the picture back.
    pub fn shown_texture(&self) -> Option<&wgpu::Texture> {
        self.desktop.as_ref().map(|d| &d.texture)
    }

    /// Uploads the `dirty` part of a `width` x `height` framebuffer (`pixels`: row-major,
    /// `0x00RRGGBB`). A new size replaces the texture and uploads all of it, whatever `dirty` says.
    /// Calls with an empty size or too few pixels are ignored.
    /// Returns the number of pixels written to the texture, 0 when nothing was.
    pub fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u16,
        height: u16,
        pixels: &[u32],
        dirty: DirtyRect,
    ) -> u64 {
        let (w, h) = (u32::from(width), u32::from(height));
        if w == 0 || h == 0 || pixels.len() < (w * h) as usize {
            return 0;
        }
        let mut rect = dirty;
        if self.desktop_size() != Some((width, height)) || self.desktop.as_ref().is_some_and(|d| d.external) {
            self.desktop = Some(self.create_texture(device, width, height));
            rect = DirtyRect { x: 0, y: 0, width: w, height: h };
        }
        // Keep the rectangle inside the framebuffer.
        let x = rect.x.min(w);
        let y = rect.y.min(h);
        let rect_w = rect.width.min(w - x);
        let rect_h = rect.height.min(h - y);
        let Some(desktop) = &self.desktop else { return 0 };
        if rect_w == 0 || rect_h == 0 {
            return 0;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &desktop.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(pixels),
            wgpu::TexelCopyBufferLayout {
                offset: u64::from(y * w + x) * 4,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d { width: rect_w, height: rect_h, depth_or_array_layers: 1 },
        );
        u64::from(rect_w) * u64::from(rect_h)
    }

    /// Draws the `source` part of the desktop (desktop pixels) into `viewport` of the current pass; the
    /// rest of the target keeps whatever the pass cleared it to. Nothing is drawn before the first
    /// upload, into an empty viewport, or from an empty source. `queue` updates the shown part; the
    /// write takes effect before the pass's commands run, as long as both go in the same submit.
    /// `dim` darkens the picture: 0 draws it as it is, 0.5 at half brightness.
    pub fn draw(&self, queue: &wgpu::Queue, pass: &mut wgpu::RenderPass<'_>, viewport: Viewport, source: Viewport, dim: f32) {
        let Some(desktop) = &self.desktop else { return };
        if viewport.width <= 0.0 || viewport.height <= 0.0 || source.width <= 0.0 || source.height <= 0.0 {
            return;
        }
        let (w, h) = (f32::from(desktop.width), f32::from(desktop.height));
        let params: [f32; 8] =
            [source.x / w, source.y / h, source.width / w, source.height / h, dim.clamp(0.0, 1.0), 0.0, 0.0, 0.0];
        queue.write_buffer(&self.source, 0, bytemuck::cast_slice(&params));
        let unscaled = viewport.width == source.width && viewport.height == source.height;
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, if unscaled { &desktop.nearest } else { &desktop.linear }, &[]);
        pass.set_viewport(viewport.x, viewport.y, viewport.width, viewport.height, 0.0, 1.0);
        pass.draw(0..3, 0..1);
    }

    /// Shows `texture` instead of uploaded pixels, for example the output of
    /// [`crate::compositor::Compositor`]; `draw` then scales and dims it as it does uploads. The
    /// texture's fourth channel is ignored. It must be a 2D float texture with `TEXTURE_BINDING`,
    /// and when the target is sRGB, viewable in the sRGB variant of its format (the compositor's
    /// output is). The next `upload` replaces it with the renderer's own texture.
    pub fn show_texture(&mut self, device: &wgpu::Device, texture: &wgpu::Texture) {
        // As for uploads: the bytes are sRGB-encoded already, so an sRGB target reads them as sRGB.
        let format = if self.texture_format.is_srgb() {
            texture.format().add_srgb_suffix()
        } else {
            texture.format().remove_srgb_suffix()
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor { format: Some(format), ..Default::default() });
        let size = |n: u32| u16::try_from(n).unwrap_or(u16::MAX);
        self.desktop = Some(self.bind(device, texture.clone(), &view, size(texture.width()), size(texture.height()), true));
    }

    fn create_texture(&self, device: &wgpu::Device, width: u16, height: u16) -> DesktopTexture {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("rmstsc desktop"),
            size: wgpu::Extent3d { width: u32::from(width), height: u32::from(height), depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.texture_format,
            // COPY_SRC: the picture can be read back (`rmstsc-gui --dump-frames`).
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.bind(device, texture, &view, width, height, false)
    }

    fn bind(
        &self,
        device: &wgpu::Device,
        texture: wgpu::Texture,
        view: &wgpu::TextureView,
        width: u16,
        height: u16,
        external: bool,
    ) -> DesktopTexture {
        let bind_group = |sampler: &wgpu::Sampler| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("rmstsc desktop"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
                    wgpu::BindGroupEntry { binding: 2, resource: self.source.as_entire_binding() },
                ],
            })
        };
        DesktopTexture {
            nearest: bind_group(&self.nearest_sampler),
            linear: bind_group(&self.linear_sampler),
            texture,
            width,
            height,
            external,
        }
    }
}
