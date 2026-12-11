//! Composition of the remote desktop on the GPU: the graphics pipeline's surfaces and bitmap
//! cache as textures, and its commands ([MS-RDPEGFX]) as GPU copies and render passes.
//!
//! The module depends on nothing but wgpu: it has its own plain input types, so it is fed by
//! whatever hands over the graphics commands, and it runs on every wgpu backend (DirectX 12,
//! Vulkan, Metal).
//!
//! # H.264
//!
//! AVC420 and AVC444 pictures enter as a [`Picture`]: either three planes decoded on the CPU,
//! uploaded here, or an NV12 texture from a hardware decoder, as views of its two planes. The
//! colour conversion, the AVC444 view merge and the reverse chroma filter run in shaders, and
//! reproduce IronRDP's CPU arithmetic (`ironrdp-egfx`, `avc444.rs` and `decode.rs`) exactly. For
//! AVC444 each surface keeps its full-resolution picture between updates, as one RGBA8 texture
//! with Y, U and V in its first three channels, padded to whole macroblocks as `Yuv444Frame` is.
//!
//! # Frames
//!
//! Commands are recorded into one command encoder and submitted by [`Compositor::end_frame`].
//! Pixel data goes through a staging buffer, so every command sees the effects of the commands
//! before it in the frame, as on the CPU. Each pass draws one quad per rectangle, so the GPU's
//! work follows the size of the change, not of the surface. The output texture is updated at
//! [`Compositor::end_frame`] from the regions that changed, through the surfaces' mappings.
//!
//! # Threads
//!
//! [`Compositor`] is `Send` (every wgpu type is), not shared: one thread drives it with `&mut`.
//! Another thread may draw [`Compositor::output_texture`] at the same time through its own
//! submissions on the same queue (for example with [`crate::Renderer::show_texture`]); the queue
//! orders submissions, and a frame's changes are submitted as one, so a submission that samples
//! the output sees whole frames.
//!
//! # Smoothing of coarse areas
//!
//! Off unless [`Compositor::set_smoothing`] turns it on; off, nothing of it exists (no textures,
//! no passes). A host refining an area sends it first at a coarse quality and later again at
//! quality 100 ([`Region::quality`]). On, each surface gets a coarse mask, one byte per pixel on
//! the GPU (R8) and mirrored on the CPU, created with the surface's first coarse picture: an H.264
//! region (AVC420, or an AVC444 main view) sets it where its quality is below 100 and clears it
//! where it is 100; every other change of the pixels (uploads, fills, cache pastes, AVC420 without
//! regions) clears it, and surface-to-surface copies carry it with the pixels. AVC444 auxiliary
//! (chroma) views and alpha leave it as it is. The surfaces keep their pixels: the filter runs only
//! on the way into the output (rule in `compositor.wgsl`), over each changed rectangle widened by
//! the filter's reach of four pixels. Surfaces without a set mask pixel are presented as without
//! smoothing.
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{Duration, Instant};

/// Largest surface edge, as in IronRDP's compositor.
const MAX_SURFACE_DIM: u16 = 16384;
/// Largest output edge, as in IronRDP's compositor.
const MAX_OUTPUT_DIM: u16 = 32766;
/// Macroblock size; AVC444 pictures are padded to whole macroblocks.
const MACROBLOCK: u32 = 16;
/// The bitmap cache's capacity without `SMALL_CACHE` (MS-RDPEGFX 3.3.1.4).
pub const DEFAULT_CACHE_BUDGET: u64 = 100 * 1024 * 1024;

const SURFACE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const ROW_ALIGNMENT: u64 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as u64;
/// An instance of a pass's quad: rectangle, info, params; see `compositor.wgsl`.
type Instance = [u32; 12];

/// A rectangle with exclusive right and bottom edges, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rect {
    pub left: u16,
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
}

/// A pixel position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: u16,
    pub y: u16,
}

/// An opaque colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// A YUV 4:2:0 picture decoded on the CPU, like IronRDP's `Yuv420Frame`: chroma planes half
/// the width and height, rounded up.
#[derive(Clone, Copy, Debug)]
pub struct YuvPlanes<'a> {
    pub width: u16,
    pub height: u16,
    /// At least `y_stride * height` bytes.
    pub y: &'a [u8],
    pub y_stride: usize,
    /// Each at least `chroma_stride * height.div_ceil(2)` bytes.
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub chroma_stride: usize,
}

/// A YUV 4:2:0 picture in an NV12 texture, as views of its planes: `luma` as `R8Unorm` (at least
/// `width` x `height`), `chroma` as `Rg8Unorm` with U in red and V in green (at least half of
/// that, rounded up). The views must be usable as non-filtered float textures in fragment
/// shaders, on the compositor's device.
#[derive(Clone, Copy, Debug)]
pub struct Nv12Views<'a> {
    pub width: u16,
    pub height: u16,
    pub luma: &'a wgpu::TextureView,
    pub chroma: &'a wgpu::TextureView,
}

/// A decoded H.264 picture. Pixel (x, y) of a picture belongs to pixel (x, y) of its surface,
/// except in [`Compositor::avc420_at`], which places the picture's corner at its destination.
#[derive(Clone, Copy, Debug)]
pub enum Picture<'a> {
    /// Planes in memory, uploaded by the compositor.
    Planes(YuvPlanes<'a>),
    /// Planes already on the GPU.
    Nv12(Nv12Views<'a>),
}

impl Picture<'_> {
    fn size(&self) -> (u16, u16) {
        match self {
            Picture::Planes(p) => (p.width, p.height),
            Picture::Nv12(p) => (p.width, p.height),
        }
    }
}

/// The quality of a final picture; lower qualities are coarse pictures sent ahead of it.
pub const FINAL_QUALITY: u8 = 100;

/// A region rectangle of an H.264 picture, with the quality the host gave it (the `qualityVal`
/// of MS-RDPEGFX 2.2.4.4.2). A plain [`Rect`] is a region of [`FINAL_QUALITY`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub rect: Rect,
    pub quality: u8,
}

impl From<Rect> for Region {
    fn from(rect: Rect) -> Self {
        Self { rect, quality: FINAL_QUALITY }
    }
}

/// One view of an AVC444 update: its picture and the rectangles it updates, as [`Rect`]s or
/// [`Region`]s.
#[derive(Clone, Copy, Debug)]
pub struct View<'a, R = Rect> {
    pub picture: Picture<'a>,
    pub regions: &'a [R],
}

/// Smoothing of coarse areas; see the module's documentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Smoothing {
    /// A channel is averaged when the range of its eight taps is below this, in 8-bit steps.
    pub threshold: u8,
    /// Tint the masked pixels in the output, to see where the filter applies.
    pub debug: bool,
}

impl Default for Smoothing {
    /// mstsc's threshold: 18 * 2 / 255 in normalised values, a range of at most 35 steps.
    fn default() -> Self {
        Self { threshold: 36, debug: false }
    }
}

/// What smoothing has done; the counts and the time add up from [`Compositor::new`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SmoothingStats {
    /// Pixels whose latest picture was coarse, over all surfaces, now.
    pub masked_pixels: u64,
    /// Pixels painted by coarse regions.
    pub coarse_pixels: u64,
    /// Output pixels drawn through the filter.
    pub smoothed_pixels: u64,
    /// Time on the CPU keeping the masks and recording the filter's passes.
    pub cpu_time: Duration,
}

/// How an AVC444 auxiliary view packs its chroma.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Avc444Variant {
    /// `RFX_AVC444_BITMAP_STREAM` (MS-RDPEGFX 3.3.8.3.2).
    V1,
    /// `RFX_AVC444V2_BITMAP_STREAM` (MS-RDPEGFX 3.3.8.3.3).
    V2,
}

/// Why a command was refused. A refused command changes nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompositorError {
    UnknownSurface(u16),
    /// Empty, beyond 16384 pixels, or beyond the device's texture size.
    BadSurfaceSize { width: u16, height: u16 },
    DataTooShort { needed: usize, got: usize },
    InvalidPicture(&'static str),
    /// An AVC444 update with only an auxiliary view for a surface without a picture.
    ChromaWithoutLuma(u16),
    /// The two views of an AVC444 update differ in size.
    ViewSizesDiffer,
    /// The cache budget cannot hold the entry; the slot is left empty.
    CacheFull { slot: u16 },
    /// A cache import with an empty size or pixel data of the wrong length.
    InvalidCacheEntry,
}

impl fmt::Display for CompositorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSurface(id) => write!(f, "no surface {id}"),
            Self::BadSurfaceSize { width, height } => write!(f, "cannot create a {width} x {height} surface"),
            Self::DataTooShort { needed, got } => write!(f, "pixel data too short: {got} bytes, {needed} needed"),
            Self::InvalidPicture(why) => write!(f, "invalid picture: {why}"),
            Self::ChromaWithoutLuma(id) => write!(f, "AVC444 chroma without a luma picture on surface {id}"),
            Self::ViewSizesDiffer => write!(f, "AVC444 views differ in size"),
            Self::CacheFull { slot } => write!(f, "cache budget exceeded by slot {slot}"),
            Self::InvalidCacheEntry => write!(f, "invalid cache entry"),
        }
    }
}

impl std::error::Error for CompositorError {}

struct Mapping {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// A surface's AVC444 picture: Y, U, V in red, green, blue, padded to whole macroblocks.
struct YuvState {
    view: wgpu::TextureView,
    source: wgpu::BindGroup,
    width: u32,
    height: u32,
}

struct Surface {
    width: u16,
    height: u16,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    /// The surface as `source_texture`, for drawing it into the output.
    source: wgpu::BindGroup,
    mapping: Option<Mapping>,
    /// Whether the alpha codec has written to it; before that its pixels are made opaque.
    has_alpha: bool,
    yuv: Option<YuvState>,
    /// With smoothing on, from the surface's first coarse picture.
    smooth: Option<Box<SmoothState>>,
}

/// A surface's coarse mask and the textures of the filter's passes.
struct SmoothState {
    /// R8: 255 where the latest picture was coarse.
    mask: wgpu::Texture,
    mask_view: wgpu::TextureView,
    /// The horizontal pass's result, in surface pixels; valid only where a frame just wrote it.
    filtered_view: wgpu::TextureView,
    /// The surface and the mask, for the horizontal pass.
    first: wgpu::BindGroup,
    /// `filtered` and the mask, for the vertical pass.
    second: wgpu::BindGroup,
    /// The mask on the CPU: 1 where coarse, row by row.
    bits: Vec<u8>,
    width: usize,
    /// Set pixels in `bits`.
    count: u64,
    /// The mask changed in the current frame.
    changed: bool,
}

impl SmoothState {
    fn new(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, surface_view: &wgpu::TextureView, (width, height): (u16, u16)) -> Self {
        let size = (u32::from(width), u32::from(height));
        let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST;
        let mask = texture(device, "rmstsc compositor coarse mask", size, wgpu::TextureFormat::R8Unorm, usage);
        let mask_view = mask.create_view(&wgpu::TextureViewDescriptor::default());
        let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
        let filtered = texture(device, "rmstsc compositor smoothed rows", size, SURFACE_FORMAT, usage);
        let filtered_view = filtered.create_view(&wgpu::TextureViewDescriptor::default());
        let bind = |source: &wgpu::TextureView| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("rmstsc compositor smoothing"),
                layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(source) },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&mask_view) },
                ],
            })
        };
        let (first, second) = (bind(surface_view), bind(&filtered_view));
        let pixels = usize::from(width) * usize::from(height);
        Self { mask, mask_view, filtered_view, first, second, bits: vec![0; pixels], width: usize::from(width), count: 0, changed: false }
    }

    /// Set pixels within `[left, top, right, bottom]`.
    fn ones(&self, [l, t, r, b]: [u32; 4]) -> u64 {
        (t as usize..b as usize).map(|y| self.row(y, l, r).iter().filter(|&&v| v != 0).count() as u64).sum()
    }

    fn row(&self, y: usize, l: u32, r: u32) -> &[u8] {
        &self.bits[y * self.width + l as usize..y * self.width + r as usize]
    }

    /// Sets the mask within the rectangle to `value` (0 or 1); whether anything changed.
    fn write(&mut self, rect: [u32; 4], value: u8) -> bool {
        let [l, t, r, b] = rect;
        let old = self.ones(rect);
        let new = if value == 0 { 0 } else { u64::from(r - l) * u64::from(b - t) };
        if old == new {
            return false;
        }
        for y in t as usize..b as usize {
            self.bits[y * self.width + l as usize..y * self.width + r as usize].fill(value);
        }
        self.count = self.count - old + new;
        true
    }

    /// The mask within the rectangle, row by row.
    fn read(&self, [l, t, r, b]: [u32; 4]) -> Vec<u8> {
        (t as usize..b as usize).flat_map(|y| self.row(y, l, r).iter().copied()).collect()
    }

    /// `cols` x `rows` of `tile` (rows `stride` apart) at (`x`, `y`).
    fn put(&mut self, (x, y): (u32, u32), (cols, rows): (u32, u32), tile: &[u8], stride: usize) {
        let rect = [x, y, x + cols, y + rows];
        let old = self.ones(rect);
        let mut new = 0;
        for row in 0..rows as usize {
            let source = &tile[row * stride..row * stride + cols as usize];
            new += source.iter().filter(|&&v| v != 0).count() as u64;
            let start = (y as usize + row) * self.width + x as usize;
            self.bits[start..start + cols as usize].copy_from_slice(source);
        }
        self.count = self.count - old + new;
    }
}

/// The smoothing in use and its pipelines.
struct SmoothPipelines {
    settings: Smoothing,
    layout: wgpu::BindGroupLayout,
    /// Writes the mask: `fs_fill` into R8.
    mask: wgpu::RenderPipeline,
    first: wgpu::RenderPipeline,
    second: wgpu::RenderPipeline,
}

impl SmoothPipelines {
    fn new(device: &wgpu::Device, module: &wgpu::ShaderModule, settings: Smoothing) -> Self {
        let entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rmstsc compositor smoothing"),
            entries: &[entry(3), entry(4)],
        });
        let pipeline_layout = |group: Option<&wgpu::BindGroupLayout>| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("rmstsc compositor smoothing"),
                bind_group_layouts: &[group],
                immediate_size: 0,
            })
        };
        let constants = [("SMOOTH_THRESHOLD", f64::from(settings.threshold)), ("SMOOTH_DEBUG", if settings.debug { 1.0 } else { 0.0 })];
        let mask = render_pipeline(device, module, &pipeline_layout(None), "fs_fill", wgpu::TextureFormat::R8Unorm, &[]);
        let smoothing = pipeline_layout(Some(&layout));
        let first = render_pipeline(device, module, &smoothing, "fs_smooth_first", SURFACE_FORMAT, &constants);
        let second = render_pipeline(device, module, &smoothing, "fs_smooth_second", SURFACE_FORMAT, &constants);
        Self { settings, layout, mask, first, second }
    }
}

/// A pipeline drawing `Instance` quads with fragment `entry` into all channels of `format`.
fn render_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    entry: &str,
    format: wgpu::TextureFormat,
    constants: &[(&str, f64)],
) -> wgpu::RenderPipeline {
    let attributes = wgpu::vertex_attr_array![0 => Uint32x4, 1 => Uint32x4, 2 => Uint32x4];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(entry),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_rect"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: size_of::<Instance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &attributes,
            })],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(entry),
            compilation_options: wgpu::PipelineCompilationOptions { constants, ..Default::default() },
            targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

struct CacheEntry {
    texture: wgpu::Texture,
    width: u16,
    height: u16,
}

impl CacheEntry {
    fn bytes(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * 4
    }
}

/// Textures for the planes of one picture uploaded from memory.
struct PlaneSet {
    width: u16,
    height: u16,
    y: wgpu::Texture,
    u: wgpu::Texture,
    v: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

struct Output {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u16,
    height: u16,
}

struct Pipelines {
    module: wgpu::ShaderModule,
    picture_layout: wgpu::BindGroupLayout,
    source_layout: wgpu::BindGroupLayout,
    fill: wgpu::RenderPipeline,
    opaque: wgpu::RenderPipeline,
    alpha: wgpu::RenderPipeline,
    avc420: wgpu::RenderPipeline,
    main_luma: wgpu::RenderPipeline,
    main_chroma: wgpu::RenderPipeline,
    aux_v1: wgpu::RenderPipeline,
    aux_v2: wgpu::RenderPipeline,
    convert: wgpu::RenderPipeline,
    present: wgpu::RenderPipeline,
}

impl Pipelines {
    fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rmstsc compositor"),
            source: wgpu::ShaderSource::Wgsl(include_str!("compositor.wgsl").into()),
        });
        let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let picture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rmstsc compositor picture"),
            entries: &[texture_entry(0), texture_entry(1), texture_entry(2)],
        });
        let source_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rmstsc compositor source"),
            entries: &[texture_entry(3)],
        });
        let layout = |group: Option<&wgpu::BindGroupLayout>| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("rmstsc compositor"),
                bind_group_layouts: &[group],
                immediate_size: 0,
            })
        };
        let none = layout(None);
        let picture = layout(Some(&picture_layout));
        let source = layout(Some(&source_layout));
        let attributes = wgpu::vertex_attr_array![0 => Uint32x4, 1 => Uint32x4, 2 => Uint32x4];
        let pipeline = |layout: &wgpu::PipelineLayout, entry: &str, write_mask| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_rect"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: size_of::<Instance>() as u64,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &attributes,
                    })],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState { format: SURFACE_FORMAT, blend: None, write_mask })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let all = wgpu::ColorWrites::ALL;
        let chroma = wgpu::ColorWrites::GREEN | wgpu::ColorWrites::BLUE;
        Self {
            fill: pipeline(&none, "fs_fill", all),
            opaque: pipeline(&none, "fs_fill", wgpu::ColorWrites::ALPHA),
            alpha: pipeline(&source, "fs_alpha", wgpu::ColorWrites::ALPHA),
            avc420: pipeline(&picture, "fs_avc420", all),
            main_luma: pipeline(&picture, "fs_main_luma", wgpu::ColorWrites::RED),
            main_chroma: pipeline(&picture, "fs_main_chroma", chroma),
            aux_v1: pipeline(&picture, "fs_aux_v1", chroma),
            aux_v2: pipeline(&picture, "fs_aux_v2", chroma),
            convert: pipeline(&source, "fs_avc444_convert", all),
            present: pipeline(&source, "fs_present", all),
            picture_layout,
            source_layout,
            module,
        }
    }
}

/// The frame being recorded: the command encoder and the staging buffer.
///
/// Data for a frame is gathered in `pending` and written to `buffer` with one queue write before
/// the frame is submitted; commands copy from it in encoder order. A frame that needs more than
/// the buffer holds writes what it has and moves to a larger buffer, which the commands already
/// recorded do not notice: they hold the old one.
struct Recorder {
    device: wgpu::Device,
    queue: wgpu::Queue,
    encoder: Option<wgpu::CommandEncoder>,
    buffer: wgpu::Buffer,
    pending: Vec<u8>,
}

impl Recorder {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        Self {
            buffer: Self::staging(device, 1 << 20),
            device: device.clone(),
            queue: queue.clone(),
            encoder: None,
            pending: Vec::new(),
        }
    }

    fn staging(device: &wgpu::Device, size: u64) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rmstsc compositor staging"),
            size,
            usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::VERTEX,
            mapped_at_creation: false,
        })
    }

    fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.encoder.get_or_insert_with(|| {
            self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("rmstsc compositor frame") })
        })
    }

    /// Reserves `len` bytes of staging space; returns the buffer, the offset, and the bytes to fill.
    fn reserve(&mut self, len: usize) -> (wgpu::Buffer, u64, &mut [u8]) {
        let mut offset = self.pending.len().next_multiple_of(ROW_ALIGNMENT as usize);
        if (offset + len) as u64 > self.buffer.size() {
            self.flush();
            let size = (len as u64).next_power_of_two().max(self.buffer.size() * 2);
            self.buffer = Self::staging(&self.device, size);
            offset = 0;
        }
        self.pending.resize(offset + len, 0);
        (self.buffer.clone(), offset as u64, &mut self.pending[offset..])
    }

    /// Stages `rows` rows of `row_bytes` bytes, `stride` apart in `data`, with rows padded for a
    /// copy into a texture. Returns the copy's source.
    fn stage_rows(&mut self, data: &[u8], stride: usize, row_bytes: usize, rows: usize) -> (wgpu::Buffer, u64, u32) {
        let padded = row_bytes.next_multiple_of(ROW_ALIGNMENT as usize);
        let (buffer, offset, staged) = self.reserve(padded * rows);
        for (row, out) in staged.chunks_mut(padded).take(rows).enumerate() {
            out[..row_bytes].copy_from_slice(&data[row * stride..row * stride + row_bytes]);
        }
        (buffer, offset, padded as u32)
    }

    fn copy_staged(&mut self, (buffer, offset, bytes_per_row): (wgpu::Buffer, u64, u32), texture: &wgpu::Texture, origin: (u32, u32), size: (u32, u32)) {
        self.encoder().copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout { offset, bytes_per_row: Some(bytes_per_row), rows_per_image: None },
            },
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x: origin.0, y: origin.1, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        );
    }

    fn copy(&mut self, from: &wgpu::Texture, from_origin: (u32, u32), to: &wgpu::Texture, to_origin: (u32, u32), size: (u32, u32)) {
        let at = |texture, (x, y)| wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        };
        self.encoder().copy_texture_to_texture(
            at(from, from_origin),
            at(to, to_origin),
            wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        );
    }

    /// One render pass into `target`, cleared to `clear` first if given, drawing a quad per
    /// instance.
    fn draw(
        &mut self,
        target: &wgpu::TextureView,
        clear: Option<wgpu::Color>,
        pipeline: &wgpu::RenderPipeline,
        bind_group: Option<&wgpu::BindGroup>,
        instances: &[Instance],
    ) {
        if instances.is_empty() && clear.is_none() {
            return;
        }
        let bytes: &[u8] = bytemuck::cast_slice(instances);
        let (buffer, offset, staged) = self.reserve(bytes.len());
        staged[..bytes.len()].copy_from_slice(bytes);
        let mut pass = self.encoder().begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("rmstsc compositor"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: clear.map_or(wgpu::LoadOp::Load, wgpu::LoadOp::Clear), store: wgpu::StoreOp::Store },
            })],
            ..Default::default()
        });
        if instances.is_empty() {
            return;
        }
        pass.set_pipeline(pipeline);
        if let Some(bind_group) = bind_group {
            pass.set_bind_group(0, bind_group, &[]);
        }
        pass.set_vertex_buffer(0, buffer.slice(offset..offset + bytes.len() as u64));
        pass.draw(0..6, 0..instances.len() as u32);
    }

    /// Writes the staged data to the staging buffer, ahead of the next submission.
    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let len = self.pending.len().next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT as usize);
        self.pending.resize(len, 0);
        self.queue.write_buffer(&self.buffer, 0, &self.pending);
        self.pending.clear();
    }

    fn submit(&mut self) {
        self.flush();
        if let Some(encoder) = self.encoder.take() {
            self.queue.submit([encoder.finish()]);
        }
    }
}

fn instance(rect: [u32; 4], target: (u32, u32), zw: [u32; 2], params: [u32; 4]) -> Instance {
    let [l, t, r, b] = rect;
    let [z, w] = zw;
    let [p0, p1, p2, p3] = params;
    [l, t, r, b, target.0, target.1, z, w, p0, p1, p2, p3]
}

fn texture(device: &wgpu::Device, label: &str, (width, height): (u32, u32), format: wgpu::TextureFormat, usage: wgpu::TextureUsages) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        // The output is shown through an sRGB view on sRGB targets; see `Renderer::show_texture`.
        view_formats: if format == SURFACE_FORMAT { &[SURFACE_FORMAT_SRGB] } else { &[] },
    })
}

const SURFACE_FORMAT_SRGB: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

fn source_bind_group(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, view: &wgpu::TextureView) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("rmstsc compositor source"),
        layout,
        entries: &[wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(view) }],
    })
}

fn picture_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    [y, u, v]: [&wgpu::TextureView; 3],
) -> wgpu::BindGroup {
    let entry = |binding, view| wgpu::BindGroupEntry { binding, resource: wgpu::BindingResource::TextureView(view) };
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("rmstsc compositor picture"),
        layout,
        entries: &[entry(0, y), entry(1, u), entry(2, v)],
    })
}

/// `rect` within a `width` x `height` surface: (left, top, columns, rows), clipped the way
/// IronRDP's `blit_region` clips, or `None` when nothing is left.
fn clip(x: u16, y: u16, w: u16, h: u16, width: u16, height: u16) -> Option<(u32, u32, u32, u32)> {
    let cols = w.min(width.saturating_sub(x));
    let rows = h.min(height.saturating_sub(y));
    (cols > 0 && rows > 0).then_some((u32::from(x), u32::from(y), u32::from(cols), u32::from(rows)))
}

fn size_of_rect(r: &Rect) -> (u16, u16) {
    (r.right.saturating_sub(r.left), r.bottom.saturating_sub(r.top))
}

/// `Yuv444Frame::chroma_block_area`: the part of `r` inside the picture, widened to whole 2x2
/// chroma blocks.
fn chroma_block_area(r: &Rect, width: u16, height: u16) -> Option<[u32; 4]> {
    let left = u32::from(r.left) & !1;
    let top = u32::from(r.top) & !1;
    let right = u32::from(r.right.min(width)).next_multiple_of(2);
    let bottom = u32::from(r.bottom.min(height)).next_multiple_of(2);
    (left < right && top < bottom).then_some([left, top, right, bottom])
}

/// IronRDP's `scaled_edge`: a source edge in target space, rounded up.
fn scaled_edge(edge: u16, length: u16, target: u32) -> u64 {
    if length == 0 {
        return 0;
    }
    (u64::from(edge) * u64::from(target)).div_ceil(u64::from(length))
}

/// The remote desktop's surfaces, bitmap cache and output as GPU textures.
pub struct Compositor {
    recorder: Recorder,
    pipelines: Pipelines,
    max_dimension: u32,
    output: Option<Output>,
    surfaces: BTreeMap<u16, Surface>,
    cache: BTreeMap<u16, CacheEntry>,
    cache_bytes: u64,
    cache_budget: u64,
    /// Upload textures for pictures from memory, one set per picture of a frame.
    planes: Vec<PlaneSet>,
    planes_used: usize,
    /// For copies within one surface, which must read everything before writing.
    scratch: Option<wgpu::Texture>,
    /// Alpha codec values on their way into a surface.
    alpha_scratch: Option<wgpu::Texture>,
    /// Surface rectangles changed in this frame, in order.
    dirty: Vec<(u16, Rect)>,
    /// Smoothing of coarse areas, when on.
    smoothing: Option<SmoothPipelines>,
    /// For mask copies within one surface.
    mask_scratch: Option<wgpu::Texture>,
    stats: SmoothingStats,
}

impl Compositor {
    /// A compositor on `device`, with no output until [`Self::reset`].
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        Self {
            recorder: Recorder::new(device, queue),
            pipelines: Pipelines::new(device),
            max_dimension: device.limits().max_texture_dimension_2d,
            output: None,
            surfaces: BTreeMap::new(),
            cache: BTreeMap::new(),
            cache_bytes: 0,
            cache_budget: DEFAULT_CACHE_BUDGET,
            planes: Vec::new(),
            planes_used: 0,
            scratch: None,
            alpha_scratch: None,
            dirty: Vec::new(),
            smoothing: None,
            mask_scratch: None,
            stats: SmoothingStats::default(),
        }
    }

    /// Turns smoothing of coarse areas on (with these settings) or off; see the module's
    /// documentation. Off by default. A change forgets every mask (the next coarse pictures set
    /// them again) and draws the surfaces that had one into the output again at the next
    /// [`Self::end_frame`].
    pub fn set_smoothing(&mut self, smoothing: Option<Smoothing>) {
        if self.smoothing.as_ref().map(|s| s.settings) == smoothing {
            return;
        }
        let mut redraw = Vec::new();
        for (&id, s) in &mut self.surfaces {
            if s.smooth.take().is_some_and(|state| state.count > 0) {
                redraw.push((id, s.width, s.height));
            }
        }
        for (id, w, h) in redraw {
            self.record_dirty(id, 0, 0, w, h);
        }
        self.smoothing = smoothing.map(|settings| SmoothPipelines::new(&self.recorder.device, &self.pipelines.module, settings));
        if self.smoothing.is_none() {
            self.mask_scratch = None;
        }
    }

    /// What smoothing has done so far.
    pub fn smoothing_stats(&self) -> SmoothingStats {
        let masked_pixels = self.surfaces.values().filter_map(|s| s.smooth.as_ref()).map(|state| state.count).sum();
        SmoothingStats { masked_pixels, ..self.stats }
    }

    /// Sets (coarse) or clears the mask of `surface` over rectangles within it, in order. Does
    /// nothing with smoothing off, or for clears of a surface without a mask.
    fn mark(&mut self, surface: u16, rects: &[([u32; 4], bool)]) {
        let Some(smoothing) = &self.smoothing else { return };
        let Some(s) = self.surfaces.get_mut(&surface) else { return };
        if s.smooth.is_none() && !rects.iter().any(|(_, coarse)| *coarse) {
            return;
        }
        let started = Instant::now();
        let size = (s.width, s.height);
        let state = s.smooth.get_or_insert_with(|| Box::new(SmoothState::new(&self.recorder.device, &smoothing.layout, &s.view, size)));
        let target = (u32::from(size.0), u32::from(size.1));
        let mut quads = Vec::new();
        for &(rect @ [l, t, r, b], coarse) in rects {
            if coarse {
                self.stats.coarse_pixels += u64::from(r - l) * u64::from(b - t);
            }
            if state.write(rect, u8::from(coarse)) {
                quads.push(instance(rect, target, [0, 0], [if coarse { 255 } else { 0 }, 0, 0, 0]));
            }
        }
        if !quads.is_empty() {
            state.changed = true;
            self.recorder.draw(&state.mask_view, None, &smoothing.mask, None, &quads);
        }
        self.stats.cpu_time += started.elapsed();
    }

    /// Clears the mask over `rects` (x, y, columns, rows, within the surface).
    fn clear_mask(&mut self, surface: u16, rects: &[(u32, u32, u32, u32)]) {
        if self.smoothing.is_some() {
            let rects: Vec<_> = rects.iter().map(|&(x, y, cols, rows)| ([x, y, x + cols, y + rows], false)).collect();
            self.mark(surface, &rects);
        }
    }

    /// The mask of `src` within `from` (clipped to the source) copied with the pixels to each of
    /// `to` (x, y, columns, rows, clipped to the destination), all read before any is written.
    fn copy_mask(&mut self, src: u16, from: [u32; 4], dst: u16, to: &[(u32, u32, u32, u32)]) {
        if self.smoothing.is_none() || to.is_empty() {
            return;
        }
        let source = self.surfaces.get(&src).and_then(|s| s.smooth.as_ref()).filter(|state| state.ones(from) > 0);
        let Some(source) = source else {
            return self.clear_mask(dst, to);
        };
        let started = Instant::now();
        let [l, t, r, b] = from;
        let (w, h) = (r - l, b - t);
        let tile = source.read(from);
        let mask = source.mask.clone();
        let (texture, origin) = if src == dst {
            let scratch = grown(&mut self.mask_scratch, &self.recorder.device, (w, h), wgpu::TextureFormat::R8Unorm, wgpu::TextureUsages::COPY_SRC);
            self.recorder.copy(&mask, (l, t), &scratch, (0, 0), (w, h));
            (scratch, (0, 0))
        } else {
            (mask, (l, t))
        };
        // Coarse pixels arrive: the destination needs a mask if it has none.
        let (Some(smoothing), Some(s)) = (&self.smoothing, self.surfaces.get_mut(&dst)) else { return };
        let size = (s.width, s.height);
        let state = s.smooth.get_or_insert_with(|| Box::new(SmoothState::new(&self.recorder.device, &smoothing.layout, &s.view, size)));
        for &(x, y, cols, rows) in to {
            self.recorder.copy(&texture, origin, &state.mask, (x, y), (cols, rows));
            state.put((x, y), (cols, rows), &tile, w as usize);
        }
        state.changed = true;
        self.stats.cpu_time += started.elapsed();
    }

    /// `ResetGraphics`: a new, black output of `width` x `height` pixels (limited to 32766 and
    /// to the device's texture size), and no surfaces. The cache stays, as in IronRDP: servers
    /// keep using it across resets. The output texture is a new one.
    pub fn reset(&mut self, width: u16, height: u16) {
        self.surfaces.clear();
        self.dirty.clear();
        let limit = u32::from(MAX_OUTPUT_DIM).min(self.max_dimension);
        let (w, h) = (u32::from(width).min(limit), u32::from(height).min(limit));
        self.output = (w > 0 && h > 0).then(|| {
            let usage = wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST;
            let texture = texture(&self.recorder.device, "rmstsc compositor output", (w, h), SURFACE_FORMAT, usage);
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            Output { texture, view, width: w as u16, height: h as u16 }
        });
    }

    /// The output's size, (0, 0) before the first [`Self::reset`].
    pub fn output_size(&self) -> (u16, u16) {
        self.output.as_ref().map_or((0, 0), |o| (o.width, o.height))
    }

    /// The composed desktop: `Rgba8Unorm`, viewable as `Rgba8UnormSrgb`, usable as a texture
    /// binding and copy source. Replaced by [`Self::reset`].
    pub fn output_texture(&self) -> Option<&wgpu::Texture> {
        self.output.as_ref().map(|o| &o.texture)
    }

    /// A surface's pixels: `Rgba8Unorm`, a copy source.
    pub fn surface_texture(&self, id: u16) -> Option<&wgpu::Texture> {
        self.surfaces.get(&id).map(|s| &s.texture)
    }

    /// `CreateSurface`: a transparent black surface; replaces one with the same id.
    pub fn create_surface(&mut self, id: u16, width: u16, height: u16) -> Result<(), CompositorError> {
        self.surfaces.remove(&id);
        let limit = u32::from(MAX_SURFACE_DIM).min(self.max_dimension);
        if width == 0 || height == 0 || u32::from(width) > limit || u32::from(height) > limit {
            return Err(CompositorError::BadSurfaceSize { width, height });
        }
        let usage = wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST;
        let size = (u32::from(width), u32::from(height));
        let texture = texture(&self.recorder.device, "rmstsc compositor surface", size, SURFACE_FORMAT, usage);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let source = source_bind_group(&self.recorder.device, &self.pipelines.source_layout, &view);
        self.surfaces.insert(id, Surface { width, height, texture, view, source, mapping: None, has_alpha: false, yuv: None, smooth: None });
        Ok(())
    }

    /// `DeleteSurface`. What it showed in the output stays until something else is drawn there.
    pub fn delete_surface(&mut self, id: u16) {
        self.surfaces.remove(&id);
    }

    /// `MapSurfaceToOutput`: the surface is shown 1:1 with its top left at the origin.
    pub fn map_surface(&mut self, id: u16, origin_x: u32, origin_y: u32) -> Result<(), CompositorError> {
        let (w, h) = self.surface_size(id)?;
        self.map_surface_scaled(id, origin_x, origin_y, u32::from(w), u32::from(h))
    }

    /// `MapSurfaceToScaledOutput`: the surface is shown scaled to `target_width` x
    /// `target_height`, nearest neighbour as in IronRDP. The whole surface is drawn at the next
    /// [`Self::end_frame`].
    pub fn map_surface_scaled(
        &mut self,
        id: u16,
        origin_x: u32,
        origin_y: u32,
        target_width: u32,
        target_height: u32,
    ) -> Result<(), CompositorError> {
        let surface = self.surfaces.get_mut(&id).ok_or(CompositorError::UnknownSurface(id))?;
        surface.mapping = Some(Mapping { x: origin_x, y: origin_y, width: target_width, height: target_height });
        let (w, h) = (surface.width, surface.height);
        self.record_dirty(id, 0, 0, w, h);
        Ok(())
    }

    /// Pixels of a non-H.264 codec: `dest`'s width x height RGBA pixels, row by row, clipped to
    /// the surface.
    pub fn upload_rgba(&mut self, surface: u16, dest: Rect, rgba: &[u8]) -> Result<(), CompositorError> {
        let s = self.surfaces.get(&surface).ok_or(CompositorError::UnknownSurface(surface))?;
        let (w, h) = size_of_rect(&dest);
        let needed = usize::from(w) * usize::from(h) * 4;
        if rgba.len() < needed {
            return Err(CompositorError::DataTooShort { needed, got: rgba.len() });
        }
        if let Some((x, y, cols, rows)) = clip(dest.left, dest.top, w, h, s.width, s.height) {
            let staged = self.recorder.stage_rows(rgba, usize::from(w) * 4, cols as usize * 4, rows as usize);
            self.recorder.copy_staged(staged, &s.texture, (x, y), (cols, rows));
            self.clear_mask(surface, &[(x, y, cols, rows)]);
        }
        self.record_dirty(surface, dest.left, dest.top, w, h);
        Ok(())
    }

    /// The alpha codec: `dest`'s width x height alpha values, row by row, replace the alpha of
    /// those pixels (clipped to the surface). Before a surface's first alpha update all its
    /// pixels are made opaque, as in IronRDP.
    pub fn write_alpha(&mut self, surface: u16, dest: Rect, alpha: &[u8]) -> Result<(), CompositorError> {
        let s = self.surfaces.get_mut(&surface).ok_or(CompositorError::UnknownSurface(surface))?;
        let (w, h) = size_of_rect(&dest);
        let needed = usize::from(w) * usize::from(h);
        if alpha.len() < needed {
            return Err(CompositorError::DataTooShort { needed, got: alpha.len() });
        }
        let target = (u32::from(s.width), u32::from(s.height));
        if !s.has_alpha {
            s.has_alpha = true;
            let whole = instance([0, 0, target.0, target.1], target, [0, 0], [0; 4]);
            self.recorder.draw(&s.view, None, &self.pipelines.opaque, None, &[whole]);
        }
        if let Some((x, y, cols, rows)) = clip(dest.left, dest.top, w, h, s.width, s.height) {
            let scratch = grown(&mut self.alpha_scratch, &self.recorder.device, (cols, rows), wgpu::TextureFormat::R8Unorm, wgpu::TextureUsages::TEXTURE_BINDING);
            let staged = self.recorder.stage_rows(alpha, usize::from(w), cols as usize, rows as usize);
            self.recorder.copy_staged(staged, &scratch, (0, 0), (cols, rows));
            let view = scratch.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = source_bind_group(&self.recorder.device, &self.pipelines.source_layout, &view);
            let quad = instance([x, y, x + cols, y + rows], target, [x, y], [0; 4]);
            self.recorder.draw(&s.view, None, &self.pipelines.alpha, Some(&bind_group), &[quad]);
        }
        self.record_dirty(surface, dest.left, dest.top, w, h);
        Ok(())
    }

    /// `SolidFill`: opaque `color` in each rectangle, clipped to the surface.
    pub fn solid_fill(&mut self, surface: u16, color: Color, rects: &[Rect]) -> Result<(), CompositorError> {
        let s = self.surfaces.get(&surface).ok_or(CompositorError::UnknownSurface(surface))?;
        let target = (u32::from(s.width), u32::from(s.height));
        let params = [u32::from(color.r), u32::from(color.g), u32::from(color.b), 0];
        let clipped: Vec<_> = rects
            .iter()
            .filter_map(|r| {
                let (w, h) = size_of_rect(r);
                clip(r.left, r.top, w, h, s.width, s.height)
            })
            .collect();
        let quads: Vec<_> = clipped.iter().map(|&(x, y, cols, rows)| instance([x, y, x + cols, y + rows], target, [0, 0], params)).collect();
        self.recorder.draw(&s.view, None, &self.pipelines.fill, None, &quads);
        self.clear_mask(surface, &clipped);
        for r in rects {
            let (w, h) = size_of_rect(r);
            self.record_dirty(surface, r.left, r.top, w, h);
        }
        Ok(())
    }

    /// `SurfaceToSurface`: `src_rect` (clipped to the source) to each point of `dst` (clipped
    /// there). Within one surface, every copy reads the pixels from before the command.
    pub fn surface_to_surface(&mut self, src: u16, src_rect: Rect, dst: u16, points: &[Point]) -> Result<(), CompositorError> {
        let from = self.surfaces.get(&src).ok_or(CompositorError::UnknownSurface(src))?;
        let to = self.surfaces.get(&dst).ok_or(CompositorError::UnknownSurface(dst))?;
        let w = src_rect.right.saturating_sub(src_rect.left).min(from.width.saturating_sub(src_rect.left));
        let h = src_rect.bottom.saturating_sub(src_rect.top).min(from.height.saturating_sub(src_rect.top));
        if w > 0 && h > 0 {
            let (source, origin) = if src == dst {
                let scratch = grown(&mut self.scratch, &self.recorder.device, (u32::from(w), u32::from(h)), SURFACE_FORMAT, wgpu::TextureUsages::COPY_SRC);
                let origin = (u32::from(src_rect.left), u32::from(src_rect.top));
                self.recorder.copy(&from.texture, origin, &scratch, (0, 0), (u32::from(w), u32::from(h)));
                (scratch, (0, 0))
            } else {
                (from.texture.clone(), (u32::from(src_rect.left), u32::from(src_rect.top)))
            };
            let mut pasted = Vec::new();
            for p in points {
                if let Some((x, y, cols, rows)) = clip(p.x, p.y, w, h, to.width, to.height) {
                    self.recorder.copy(&source, origin, &to.texture, (x, y), (cols, rows));
                    pasted.push((x, y, cols, rows));
                }
            }
            let from = [u32::from(src_rect.left), u32::from(src_rect.top), u32::from(src_rect.left + w), u32::from(src_rect.top + h)];
            self.copy_mask(src, from, dst, &pasted);
        }
        for p in points {
            self.record_dirty(dst, p.x, p.y, w, h);
        }
        Ok(())
    }

    /// `SurfaceToCache`: `rect` (clipped to the surface) into `slot`, replacing what it held. An
    /// empty rectangle leaves the slot as it was. Beyond the cache budget the slot is left empty
    /// and the command refused.
    pub fn surface_to_cache(&mut self, surface: u16, rect: Rect, slot: u16) -> Result<(), CompositorError> {
        let s = self.surfaces.get(&surface).ok_or(CompositorError::UnknownSurface(surface))?;
        let w = rect.right.saturating_sub(rect.left).min(s.width.saturating_sub(rect.left));
        let h = rect.bottom.saturating_sub(rect.top).min(s.height.saturating_sub(rect.top));
        if w == 0 || h == 0 {
            return Ok(());
        }
        let from = s.texture.clone();
        let entry = self.claim_slot(slot, w, h)?;
        let size = (u32::from(w), u32::from(h));
        self.recorder.copy(&from, (u32::from(rect.left), u32::from(rect.top)), &entry.texture, (0, 0), size);
        self.insert_slot(slot, entry);
        Ok(())
    }

    /// `CacheToSurface`: the slot's pixels at each point, clipped to the surface. An empty slot
    /// draws nothing.
    pub fn cache_to_surface(&mut self, slot: u16, surface: u16, points: &[Point]) -> Result<(), CompositorError> {
        let s = self.surfaces.get(&surface).ok_or(CompositorError::UnknownSurface(surface))?;
        let Some(entry) = self.cache.get(&slot) else {
            return Ok(());
        };
        let (w, h) = (entry.width, entry.height);
        let mut pasted = Vec::new();
        for p in points {
            if let Some((x, y, cols, rows)) = clip(p.x, p.y, w, h, s.width, s.height) {
                self.recorder.copy(&entry.texture, (0, 0), &s.texture, (x, y), (cols, rows));
                pasted.push((x, y, cols, rows));
            }
        }
        self.clear_mask(surface, &pasted);
        for p in points {
            self.record_dirty(surface, p.x, p.y, w, h);
        }
        Ok(())
    }

    /// `EvictCacheEntry`.
    pub fn evict(&mut self, slot: u16) {
        if let Some(entry) = self.cache.remove(&slot) {
            self.cache_bytes -= entry.bytes();
        }
    }

    /// A cache entry read back from the persistent cache (`CacheImportReply`): `width` x
    /// `height` RGBA pixels, exactly.
    pub fn import_cache(&mut self, slot: u16, width: u16, height: u16, rgba: &[u8]) -> Result<(), CompositorError> {
        if width == 0 || height == 0 || rgba.len() != usize::from(width) * usize::from(height) * 4 {
            return Err(CompositorError::InvalidCacheEntry);
        }
        let entry = self.claim_slot(slot, width, height)?;
        let staged = self.recorder.stage_rows(rgba, usize::from(width) * 4, usize::from(width) * 4, usize::from(height));
        self.recorder.copy_staged(staged, &entry.texture, (0, 0), (u32::from(width), u32::from(height)));
        self.insert_slot(slot, entry);
        Ok(())
    }

    /// Bytes the cache entries hold; at most the budget.
    pub fn cache_bytes(&self) -> u64 {
        self.cache_bytes
    }

    /// The most bytes of cache entries kept; [`DEFAULT_CACHE_BUDGET`] until set. Entries beyond
    /// it are refused, not evicted: the server decides what the cache holds.
    pub fn set_cache_budget(&mut self, bytes: u64) {
        self.cache_budget = bytes;
    }

    /// An AVC420 update: each region (clipped to the surface and the picture) converted to RGB
    /// into the surface, as `Yuv420Frame::region_to_rgba`. With smoothing on, each region sets the
    /// coarse mask by its quality.
    pub fn avc420<R: Copy + Into<Region>>(&mut self, surface: u16, picture: &Picture<'_>, regions: &[R]) -> Result<(), CompositorError> {
        let (sw, sh) = self.surface_size(surface)?;
        let (bind_group, v_channel) = self.bind_picture(picture)?;
        let (pw, ph) = picture.size();
        let mut painted = Vec::new();
        let mut marks = Vec::new();
        for region in regions.iter().map(|&r| r.into()) {
            let r = region.rect;
            let right = r.right.min(sw).min(pw);
            let bottom = r.bottom.min(sh).min(ph);
            if r.left < right && r.top < bottom {
                let clipped = Rect { left: r.left, top: r.top, right, bottom };
                painted.push(clipped);
                marks.push((rect_u32(&clipped), region.quality < FINAL_QUALITY));
            }
        }
        let s = &self.surfaces[&surface];
        let target = (u32::from(sw), u32::from(sh));
        let quads: Vec<_> = painted.iter().map(|r| instance(rect_u32(r), target, [v_channel, 0], [0; 4])).collect();
        self.recorder.draw(&s.view, None, &self.pipelines.avc420, Some(&bind_group), &quads);
        self.mark(surface, &marks);
        for r in painted {
            let (w, h) = size_of_rect(&r);
            self.record_dirty(surface, r.left, r.top, w, h);
        }
        Ok(())
    }

    /// An AVC420 update without region rectangles: `dest`, clipped to the surface and to the
    /// picture's size, is painted from the picture's top left corner (surface pixel (x, y) from
    /// picture pixel (x - dest.left, y - dest.top)), as IronRDP's `paint_avc420` does when the
    /// metablock lists no regions.
    pub fn avc420_at(&mut self, surface: u16, picture: &Picture<'_>, dest: Rect) -> Result<(), CompositorError> {
        let (sw, sh) = self.surface_size(surface)?;
        let (bind_group, v_channel) = self.bind_picture(picture)?;
        let (pw, ph) = picture.size();
        let right = dest.right.min(sw).min(dest.left.saturating_add(pw));
        let bottom = dest.bottom.min(sh).min(dest.top.saturating_add(ph));
        if dest.left < right && dest.top < bottom {
            let painted = Rect { left: dest.left, top: dest.top, right, bottom };
            let s = &self.surfaces[&surface];
            let target = (u32::from(sw), u32::from(sh));
            let origin = [u32::from(dest.left), u32::from(dest.top), 0, 0];
            let quad = instance(rect_u32(&painted), target, [v_channel, 0], origin);
            self.recorder.draw(&s.view, None, &self.pipelines.avc420, Some(&bind_group), &[quad]);
            // No regions, no quality: as final.
            self.mark(surface, &[(rect_u32(&painted), false)]);
            let (w, h) = size_of_rect(&painted);
            self.record_dirty(surface, painted.left, painted.top, w, h);
        }
        Ok(())
    }

    /// Marks `rect` (clipped to the surface) as changed without changing its pixels, so it is
    /// drawn into the output again at the next [`Self::end_frame`], in its place among the frame's
    /// changes. For commands that paint less than they cover, such as IronRDP's pixel updates
    /// with data shorter than their rectangle, which still count the whole rectangle.
    pub fn invalidate(&mut self, surface: u16, rect: Rect) -> Result<(), CompositorError> {
        self.surface_size(surface)?;
        let (w, h) = size_of_rect(&rect);
        self.record_dirty(surface, rect.left, rect.top, w, h);
        Ok(())
    }

    /// A restarted graphics channel (a new capability exchange): no surfaces and an empty
    /// cache, as IronRDP's `restart_channel_state` leaves them. The output keeps its texture
    /// and pixels until the next [`Self::reset`]; changes not yet drawn into it are dropped.
    pub fn restart(&mut self) {
        self.surfaces.clear();
        self.cache.clear();
        self.cache_bytes = 0;
        self.dirty.clear();
    }

    /// An AVC444 (`V1`) or AVC444v2 (`V2`) update, after decoding: the views merge into the
    /// surface's picture within their regions (main view first), and every region of both views,
    /// clipped to the surface, is converted into the surface, as IronRDP's `decode_avc444` does
    /// with `Yuv444Frame`. The picture lives until the surface is created again, deleted, or the
    /// output reset. With smoothing on, each region of the main view sets the coarse mask by its
    /// quality; the auxiliary view, which carries only chroma, leaves the mask as it is.
    pub fn avc444<R: Copy + Into<Region>>(
        &mut self,
        surface: u16,
        variant: Avc444Variant,
        main: Option<View<'_, R>>,
        aux: Option<View<'_, R>>,
    ) -> Result<(), CompositorError> {
        let regions = |view: &View<'_, R>| -> Vec<Region> { view.regions.iter().map(|&r| r.into()).collect() };
        let main_regions = main.as_ref().map(regions).unwrap_or_default();
        let main_rects: Vec<Rect> = main_regions.iter().map(|r| r.rect).collect();
        let aux_rects: Vec<Rect> = aux.as_ref().map(regions).unwrap_or_default().iter().map(|r| r.rect).collect();
        let main = main.map(|view| View { picture: view.picture, regions: &main_rects[..] });
        let aux = aux.map(|view| View { picture: view.picture, regions: &aux_rects[..] });
        self.avc444_views(surface, variant, main, aux)?;
        if self.smoothing.is_some() {
            let (sw, sh) = self.surface_size(surface)?;
            let marks: Vec<_> = main_regions
                .iter()
                .map(|r| (Rect { right: r.rect.right.min(sw), bottom: r.rect.bottom.min(sh), ..r.rect }, r.quality < FINAL_QUALITY))
                .filter(|(r, _)| r.left < r.right && r.top < r.bottom)
                .map(|(r, coarse)| (rect_u32(&r), coarse))
                .collect();
            self.mark(surface, &marks);
        }
        Ok(())
    }

    fn avc444_views(&mut self, surface: u16, variant: Avc444Variant, main: Option<View<'_>>, aux: Option<View<'_>>) -> Result<(), CompositorError> {
        let (sw, sh) = self.surface_size(surface)?;
        if let (Some(m), Some(a)) = (&main, &aux)
            && m.picture.size() != a.picture.size()
        {
            return Err(CompositorError::ViewSizesDiffer);
        }
        if main.is_none() && self.surfaces[&surface].yuv.is_none() {
            return Err(CompositorError::ChromaWithoutLuma(surface));
        }
        let main_bound = main.as_ref().map(|m| self.bind_picture(&m.picture)).transpose()?;
        let aux_bound = aux.as_ref().map(|a| self.bind_picture(&a.picture)).transpose()?;

        let device = &self.recorder.device;
        let Some(s) = self.surfaces.get_mut(&surface) else {
            return Err(CompositorError::UnknownSurface(surface));
        };
        let created = s.yuv.is_none();
        let yuv = s.yuv.get_or_insert_with(|| {
            let size = (u32::from(sw).next_multiple_of(MACROBLOCK), u32::from(sh).next_multiple_of(MACROBLOCK));
            let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
            let texture = texture(device, "rmstsc compositor avc444 picture", size, SURFACE_FORMAT, usage);
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let source = source_bind_group(device, &self.pipelines.source_layout, &view);
            YuvState { view, source, width: size.0, height: size.1 }
        });
        let state = (yuv.width, yuv.height);
        if created {
            // `Yuv444Frame::new`: black, Y 0 and U, V 128.
            let black = wgpu::Color { r: 0.0, g: 128.0 / 255.0, b: 128.0 / 255.0, a: 0.0 };
            self.recorder.draw(&yuv.view, Some(black), &self.pipelines.main_luma, None, &[]);
        }
        let s = &self.surfaces[&surface];
        let Some(yuv) = &s.yuv else { return Err(CompositorError::UnknownSurface(surface)) };

        if let (Some(view), Some((bind_group, v_channel))) = (&main, &main_bound) {
            let (pw, ph) = (u32::from(view.picture.size().0), u32::from(view.picture.size().1));
            let mut luma = Vec::new();
            let mut chroma = Vec::new();
            for r in view.regions {
                let Some([left, top, right, bottom]) = chroma_block_area(r, sw, sh) else { continue };
                let (chroma_right, chroma_bottom) = (right.min(pw), bottom.min(ph));
                if left < chroma_right && top < chroma_bottom {
                    chroma.push(instance([left, top, chroma_right, chroma_bottom], state, [*v_channel, 0], [0; 4]));
                }
                let (luma_left, luma_top) = (u32::from(r.left), u32::from(r.top));
                let luma_right = chroma_right.min(u32::from(r.right));
                let luma_bottom = u32::from(r.bottom.min(sh)).min(ph);
                if luma_left < luma_right && luma_top < luma_bottom {
                    luma.push(instance([luma_left, luma_top, luma_right, luma_bottom], state, [*v_channel, 0], [0; 4]));
                }
            }
            self.recorder.draw(&yuv.view, None, &self.pipelines.main_luma, Some(bind_group), &luma);
            self.recorder.draw(&yuv.view, None, &self.pipelines.main_chroma, Some(bind_group), &chroma);
        }
        if let (Some(view), Some((bind_group, v_channel))) = (&aux, &aux_bound) {
            let (pw, ph) = (u32::from(view.picture.size().0), u32::from(view.picture.size().1));
            // `v2_view_width`: V starts at half the view width rounded up to a whole macroblock.
            let params = [pw, ph, pw.next_multiple_of(MACROBLOCK) / 2, 0];
            let quads: Vec<_> = view
                .regions
                .iter()
                .filter_map(|r| chroma_block_area(r, sw, sh))
                .map(|area| instance(area, state, [*v_channel, 0], params))
                .collect();
            let pipeline = match variant {
                Avc444Variant::V1 => &self.pipelines.aux_v1,
                Avc444Variant::V2 => &self.pipelines.aux_v2,
            };
            self.recorder.draw(&yuv.view, None, pipeline, Some(bind_group), &quads);
        }

        let mut seen = BTreeSet::new();
        let painted: Vec<Rect> = main
            .iter()
            .chain(&aux)
            .flat_map(|view| view.regions)
            .map(|r| Rect { left: r.left, top: r.top, right: r.right.min(sw), bottom: r.bottom.min(sh) })
            .filter(|r| r.left < r.right && r.top < r.bottom && seen.insert(*r))
            .collect();
        let target = (u32::from(sw), u32::from(sh));
        let quads: Vec<_> = painted.iter().map(|r| instance(rect_u32(r), target, [0, 0], [0; 4])).collect();
        self.recorder.draw(&s.view, None, &self.pipelines.convert, Some(&yuv.source), &quads);
        for r in painted {
            let (w, h) = size_of_rect(&r);
            self.record_dirty(surface, r.left, r.top, w, h);
        }
        Ok(())
    }

    /// `StartFrame`. Commands outside a frame are recorded the same way, so this only prepares
    /// the encoder.
    pub fn start_frame(&mut self) {
        self.recorder.encoder();
    }

    /// `EndFrame`: draws the regions changed since the last call into the output, through the
    /// surfaces' current mappings, and submits the frame's work. Returns the output rectangles
    /// drawn, in order.
    ///
    /// With smoothing on, a surface with coarse pixels is drawn through the filter, and its
    /// changed regions are widened by the filter's reach (four pixels) so that their neighbours
    /// follow; so are those of a surface whose mask changed in this frame.
    pub fn end_frame(&mut self) -> Vec<Rect> {
        let mut changed = Vec::new();
        let dirty = std::mem::take(&mut self.dirty);
        if let Some(output) = &self.output {
            // Consecutive regions of one surface go into one draw: the output's quads, and with the
            // filter the horizontal pass's quads in surface pixels.
            struct Batch {
                id: u16,
                smoothed: bool,
                quads: Vec<Instance>,
                rows: Vec<Instance>,
            }
            let mut batches: Vec<Batch> = Vec::new();
            let target = (u32::from(output.width), u32::from(output.height));
            for (id, d) in dirty {
                let Some(s) = self.surfaces.get(&id) else { continue };
                let Some(m) = &s.mapping else { continue };
                if m.width == 0 || m.height == 0 {
                    continue;
                }
                let state = s.smooth.as_ref().filter(|_| self.smoothing.is_some());
                let smoothed = state.is_some_and(|state| state.count > 0);
                let d = if state.is_some_and(|state| state.count > 0 || state.changed) { widened(d, REACH, s.width, s.height) } else { d };
                let at = |origin: u32, edge, length, scaled_to, limit: u16| {
                    (u64::from(origin) + scaled_edge(edge, length, scaled_to)).min(u64::from(limit)) as u32
                };
                let left = at(m.x, d.left, s.width, m.width, output.width);
                let top = at(m.y, d.top, s.height, m.height, output.height);
                let right = at(m.x, d.right, s.width, m.width, output.width);
                let bottom = at(m.y, d.bottom, s.height, m.height, output.height);
                if !(left < right && top < bottom) {
                    continue;
                }
                let size = [u32::from(s.width), u32::from(s.height)];
                let quad = instance([left, top, right, bottom], target, size, [m.x, m.y, m.width, m.height]);
                let batch = match batches.last_mut() {
                    Some(batch) if batch.id == id && batch.smoothed == smoothed => batch,
                    _ => {
                        batches.push(Batch { id, smoothed, quads: Vec::new(), rows: Vec::new() });
                        batches.last_mut().expect("just pushed")
                    }
                };
                batch.quads.push(quad);
                if smoothed {
                    // The vertical pass reads the horizontal one four rows above and below.
                    let rows = [u32::from(d.left), u32::from(d.top.saturating_sub(REACH)), u32::from(d.right), u32::from(d.bottom.saturating_add(REACH).min(s.height))];
                    batch.rows.push(instance(rows, (size[0], size[1]), size, [0; 4]));
                    self.stats.smoothed_pixels += u64::from(right - left) * u64::from(bottom - top);
                }
                changed.push(Rect { left: left as u16, top: top as u16, right: right as u16, bottom: bottom as u16 });
            }
            for batch in batches {
                let s = &self.surfaces[&batch.id];
                match (&self.smoothing, &s.smooth) {
                    (Some(smoothing), Some(state)) if batch.smoothed => {
                        let started = Instant::now();
                        self.recorder.draw(&state.filtered_view, None, &smoothing.first, Some(&state.first), &batch.rows);
                        self.recorder.draw(&output.view, None, &smoothing.second, Some(&state.second), &batch.quads);
                        self.stats.cpu_time += started.elapsed();
                    }
                    _ => self.recorder.draw(&output.view, None, &self.pipelines.present, Some(&s.source), &batch.quads),
                }
            }
        }
        if self.smoothing.is_some() {
            for state in self.surfaces.values_mut().filter_map(|s| s.smooth.as_mut()) {
                state.changed = false;
            }
        }
        self.recorder.submit();
        self.planes_used = 0;
        changed
    }

    fn surface_size(&self, id: u16) -> Result<(u16, u16), CompositorError> {
        self.surfaces.get(&id).map(|s| (s.width, s.height)).ok_or(CompositorError::UnknownSurface(id))
    }

    /// IronRDP's `record_dirty`: the rectangle clipped to the surface, consecutive repeats once.
    fn record_dirty(&mut self, id: u16, x: u16, y: u16, w: u16, h: u16) {
        let Some(s) = self.surfaces.get(&id) else { return };
        let r = Rect {
            left: x.min(s.width),
            top: y.min(s.height),
            right: x.saturating_add(w).min(s.width),
            bottom: y.saturating_add(h).min(s.height),
        };
        if r.right <= r.left || r.bottom <= r.top {
            return;
        }
        if let Some((last_id, last)) = self.dirty.last()
            && *last_id == id
            && last.left <= r.left
            && last.top <= r.top
            && last.right >= r.right
            && last.bottom >= r.bottom
        {
            return;
        }
        self.dirty.push((id, r));
    }

    /// Empties `slot` and makes room for a `width` x `height` entry within the budget. The old
    /// entry's texture is used again when it has the size.
    fn claim_slot(&mut self, slot: u16, width: u16, height: u16) -> Result<CacheEntry, CompositorError> {
        let old = self.cache.remove(&slot);
        if let Some(old) = &old {
            self.cache_bytes -= old.bytes();
        }
        let bytes = u64::from(width) * u64::from(height) * 4;
        if self.cache_bytes + bytes > self.cache_budget {
            return Err(CompositorError::CacheFull { slot });
        }
        if let Some(old) = old.filter(|old| (old.width, old.height) == (width, height)) {
            return Ok(old);
        }
        let usage = wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST;
        let texture = texture(&self.recorder.device, "rmstsc compositor cache", (u32::from(width), u32::from(height)), SURFACE_FORMAT, usage);
        Ok(CacheEntry { texture, width, height })
    }

    fn insert_slot(&mut self, slot: u16, entry: CacheEntry) {
        self.cache_bytes += entry.bytes();
        self.cache.insert(slot, entry);
    }

    /// Checks a picture and binds it for the picture passes; returns the bind group and the
    /// channel that holds V in the V plane's texture. Planes from memory are uploaded into a set
    /// of textures of their own for this frame.
    fn bind_picture(&mut self, picture: &Picture<'_>) -> Result<(wgpu::BindGroup, u32), CompositorError> {
        let (width, height) = picture.size();
        if width == 0 || height == 0 {
            return Err(CompositorError::InvalidPicture("empty picture"));
        }
        if u32::from(width) > self.max_dimension || u32::from(height) > self.max_dimension {
            return Err(CompositorError::InvalidPicture("picture larger than the device's textures"));
        }
        match picture {
            Picture::Nv12(views) => {
                let bind_group = picture_bind_group(&self.recorder.device, &self.pipelines.picture_layout, [views.luma, views.chroma, views.chroma]);
                Ok((bind_group, 1))
            }
            Picture::Planes(planes) => {
                let chroma_width = usize::from(width.div_ceil(2));
                let chroma_rows = usize::from(height.div_ceil(2));
                if planes.y_stride < usize::from(width) || planes.chroma_stride < chroma_width {
                    return Err(CompositorError::InvalidPicture("stride narrower than its plane"));
                }
                let fits = |plane: &[u8], stride: usize, rows: usize| stride.checked_mul(rows).is_some_and(|n| n <= plane.len());
                if !(fits(planes.y, planes.y_stride, usize::from(height))
                    && fits(planes.u, planes.chroma_stride, chroma_rows)
                    && fits(planes.v, planes.chroma_stride, chroma_rows))
                {
                    return Err(CompositorError::InvalidPicture("plane shorter than its rows"));
                }
                let index = self.plane_set(width, height);
                let set = &self.planes[index];
                let queue = &self.recorder.queue;
                let write = |texture: &wgpu::Texture, data: &[u8], stride: usize| {
                    queue.write_texture(
                        texture.as_image_copy(),
                        data,
                        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride as u32), rows_per_image: None },
                        texture.size(),
                    );
                };
                write(&set.y, planes.y, planes.y_stride);
                write(&set.u, planes.u, planes.chroma_stride);
                write(&set.v, planes.v, planes.chroma_stride);
                Ok((set.bind_group.clone(), 0))
            }
        }
    }

    /// The index of the next unused set of plane textures of this frame, sized for a `width` x `height`
    /// picture. Each picture of a frame gets its own set: queue writes land before the frame's
    /// commands run, so one set written twice in a frame would show its second picture twice.
    fn plane_set(&mut self, width: u16, height: u16) -> usize {
        let index = self.planes_used;
        self.planes_used += 1;
        let fits = self.planes.get(index).is_some_and(|set| (set.width, set.height) == (width, height));
        if !fits {
            let device = &self.recorder.device;
            let usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
            let r8 = wgpu::TextureFormat::R8Unorm;
            let (w, h) = (u32::from(width), u32::from(height));
            let y = texture(device, "rmstsc compositor luma", (w, h), r8, usage);
            let u = texture(device, "rmstsc compositor u", (w.div_ceil(2), h.div_ceil(2)), r8, usage);
            let v = texture(device, "rmstsc compositor v", (w.div_ceil(2), h.div_ceil(2)), r8, usage);
            let view = |t: &wgpu::Texture| t.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = picture_bind_group(device, &self.pipelines.picture_layout, [&view(&y), &view(&u), &view(&v)]);
            let set = PlaneSet { width, height, y, u, v, bind_group };
            if index < self.planes.len() {
                self.planes[index] = set;
            } else {
                self.planes.push(set);
            }
        }
        index
    }
}

/// How far the filter reaches: a pixel's result depends on the pixels and the mask up to four
/// pixels away along each pass.
const REACH: u16 = 4;

/// `r` grown by `by` pixels on every side, within a `width` x `height` surface.
fn widened(r: Rect, by: u16, width: u16, height: u16) -> Rect {
    Rect {
        left: r.left.saturating_sub(by),
        top: r.top.saturating_sub(by),
        right: r.right.saturating_add(by).min(width),
        bottom: r.bottom.saturating_add(by).min(height),
    }
}

fn rect_u32(r: &Rect) -> [u32; 4] {
    [u32::from(r.left), u32::from(r.top), u32::from(r.right), u32::from(r.bottom)]
}

/// The texture in `slot`, replaced by a larger one when it is smaller than `size`. A replaced
/// texture stays alive as long as commands recorded earlier use it.
fn grown(
    slot: &mut Option<wgpu::Texture>,
    device: &wgpu::Device,
    (width, height): (u32, u32),
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    if let Some(t) = slot
        && t.width() >= width
        && t.height() >= height
    {
        return t.clone();
    }
    let (w, h) = slot.as_ref().map_or((width, height), |t| (t.width().max(width), t.height().max(height)));
    let t = texture(device, "rmstsc compositor scratch", (w, h), format, usage | wgpu::TextureUsages::COPY_DST);
    *slot = Some(t.clone());
    t
}
