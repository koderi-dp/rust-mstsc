//! The GPU compositor against CPU models: IronRDP's own AVC420 and AVC444 arithmetic
//! (`ironrdp_egfx`), and a plain model of the surface, cache and output commands that follows
//! IronRDP's CPU compositor. Pixels are read back and must be equal, byte for byte.
//!
//! Like `headless.rs`, the tests run on a software adapter (WARP on Windows, llvmpipe or lavapipe
//! on Linux), and without any adapter they print `SKIPPED` and return, unless
//! `RMSTSC_REQUIRE_GPU_ADAPTER` is set (as in CI). `exact_on_every_hardware_adapter` repeats the
//! colour tests on each hardware adapter it finds (none in CI).
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use ironrdp_egfx::avc444::{Avc444Layout, Yuv444Frame};
use ironrdp_egfx::decode::Yuv420Frame;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use rmstsc_render::compositor::{
    Avc444Variant, Color, Compositor, CompositorError, Nv12Views, Picture, Point, Rect, View, YuvPlanes,
};
use rmstsc_render::{Renderer, Viewport};

// ---------------------------------------------------------------------------------------------
// GPU

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    name: String,
}

static SHARED: OnceLock<Result<Gpu, String>> = OnceLock::new();
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

struct GpuTurn {
    _turn: MutexGuard<'static, ()>,
    gpu: &'static Gpu,
}

impl std::ops::Deref for GpuTurn {
    type Target = Gpu;
    fn deref(&self) -> &Gpu {
        self.gpu
    }
}

fn device_for(adapter: &wgpu::Adapter) -> Result<Gpu, String> {
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).map_err(|e| e.to_string())?;
    let info = adapter.get_info();
    Ok(Gpu { device, queue, name: format!("{} ({:?})", info.name, info.backend) })
}

fn create_gpu() -> Result<Gpu, String> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        force_fallback_adapter: true,
        ..Default::default()
    }))
    .map_err(|e| e.to_string())?;
    device_for(&adapter)
}

fn gpu(test: &str) -> Option<GpuTurn> {
    let turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    match SHARED.get_or_init(create_gpu) {
        Ok(gpu) => Some(GpuTurn { _turn: turn, gpu }),
        Err(e) if std::env::var_os("RMSTSC_REQUIRE_GPU_ADAPTER").is_some() => {
            panic!("{test}: no wgpu fallback adapter, and RMSTSC_REQUIRE_GPU_ADAPTER is set ({e})")
        }
        Err(e) => {
            println!("SKIPPED {test}: no wgpu fallback adapter ({e})");
            None
        }
    }
}

/// Reads a 4-bytes-per-pixel texture back, rows tightly packed.
fn read_texture(gpu: &Gpu, texture: &wgpu::Texture) -> Vec<u8> {
    let (width, height) = (texture.width(), texture.height());
    let padded_row = (width * 4).div_ceil(256) * 256;
    let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: u64::from(padded_row * height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded_row), rows_per_image: Some(height) },
        },
        texture.size(),
    );
    gpu.queue.submit([encoder.finish()]);
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
    gpu.device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let bytes = slice.get_mapped_range().unwrap();
    let mut pixels = Vec::new();
    for row in bytes.chunks(padded_row as usize).take(height as usize) {
        pixels.extend_from_slice(&row[..(width * 4) as usize]);
    }
    pixels
}

fn surface_pixels(gpu: &Gpu, compositor: &Compositor, id: u16) -> Vec<u8> {
    read_texture(gpu, compositor.surface_texture(id).expect("surface texture"))
}

/// Asserts two RGBA pictures are equal, reporting the largest channel difference and the first
/// differing pixel.
fn assert_same(got: &[u8], want: &[u8], width: usize, context: &str) {
    assert_eq!(got.len(), want.len(), "{context}: sizes differ");
    let mut max = 0u8;
    let mut differing = 0usize;
    let mut first = None;
    for (i, (g, w)) in got.as_chunks::<4>().0.iter().zip(want.as_chunks::<4>().0).enumerate() {
        let d = g.iter().zip(w).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        if d > 0 {
            differing += 1;
            first.get_or_insert((i % width, i / width, g.to_vec(), w.to_vec()));
            max = max.max(d);
        }
    }
    assert!(
        differing == 0,
        "{context}: {differing} pixels differ, max channel difference {max}, first (x, y, got, want) {first:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Inputs

/// xorshift64*, so the tests need no extra crate and every failure names a reproducible seed.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u32) -> u32 {
        (self.next() >> 32) as u32 % n.max(1)
    }
    fn byte(&mut self) -> u8 {
        (self.next() >> 56) as u8
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u32) as usize]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Values {
    /// Every byte uniformly random.
    Random,
    /// Extremes for the clamps, and chroma whose 2x2 blocks land on and around the reverse
    /// filter's threshold of 30 (chroma 128 plus or minus 9, 10, 11 sum to 27 to 33).
    Adversarial,
}

impl Values {
    fn luma(self, rng: &mut Rng) -> u8 {
        match self {
            Values::Random => rng.byte(),
            Values::Adversarial => {
                let any = rng.byte();
                rng.pick(&[0, 255, 1, 254, 16, 235, any])
            }
        }
    }
    fn chroma(self, rng: &mut Rng) -> u8 {
        match self {
            Values::Random => rng.byte(),
            Values::Adversarial => {
                let any = rng.byte();
                rng.pick(&[128, 128, 137, 138, 139, 119, 118, 117, 0, 255, 127, 129, 98, 158, any])
            }
        }
    }
}

/// Planes of one decoded picture, with padded strides.
#[derive(Clone)]
struct Pic {
    width: u16,
    height: u16,
    y: Vec<u8>,
    y_stride: usize,
    u: Vec<u8>,
    v: Vec<u8>,
    chroma_stride: usize,
}

impl Pic {
    fn new(rng: &mut Rng, width: u16, height: u16, values: Values) -> Self {
        let y_stride = usize::from(width) + rng.below(5) as usize;
        let chroma_stride = usize::from(width.div_ceil(2)) + rng.below(4) as usize;
        let chroma_rows = usize::from(height.div_ceil(2));
        let y = (0..y_stride * usize::from(height)).map(|_| values.luma(rng)).collect();
        let u = (0..chroma_stride * chroma_rows).map(|_| values.chroma(rng)).collect();
        let v = (0..chroma_stride * chroma_rows).map(|_| values.chroma(rng)).collect();
        Self { width, height, y, y_stride, u, v, chroma_stride }
    }

    fn frame(&self) -> Yuv420Frame {
        Yuv420Frame::new(
            self.width,
            self.height,
            self.y.clone(),
            self.y_stride,
            self.u.clone(),
            self.v.clone(),
            self.chroma_stride,
        )
        .unwrap()
    }

    fn planes(&self) -> Picture<'_> {
        Picture::Planes(YuvPlanes {
            width: self.width,
            height: self.height,
            y: &self.y,
            y_stride: self.y_stride,
            u: &self.u,
            v: &self.v,
            chroma_stride: self.chroma_stride,
        })
    }
}

/// The same picture as an NV12-like pair of textures: R8 luma, RG8 interleaved chroma.
struct Nv12Pic {
    width: u16,
    height: u16,
    luma: wgpu::TextureView,
    chroma: wgpu::TextureView,
}

impl Nv12Pic {
    fn new(gpu: &Gpu, pic: &Pic) -> Self {
        let (w, h) = (u32::from(pic.width), u32::from(pic.height));
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let texture = |format, width, height| {
            gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("test nv12 plane"),
                size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let luma = texture(wgpu::TextureFormat::R8Unorm, w, h);
        let chroma = texture(wgpu::TextureFormat::Rg8Unorm, cw, ch);
        gpu.queue.write_texture(
            luma.as_image_copy(),
            &pic.y,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(pic.y_stride as u32), rows_per_image: Some(h) },
            luma.size(),
        );
        let mut interleaved = Vec::new();
        for row in 0..ch as usize {
            for col in 0..cw as usize {
                interleaved.push(pic.u[row * pic.chroma_stride + col]);
                interleaved.push(pic.v[row * pic.chroma_stride + col]);
            }
        }
        gpu.queue.write_texture(
            chroma.as_image_copy(),
            &interleaved,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(cw * 2), rows_per_image: Some(ch) },
            chroma.size(),
        );
        Self {
            width: pic.width,
            height: pic.height,
            luma: luma.create_view(&wgpu::TextureViewDescriptor::default()),
            chroma: chroma.create_view(&wgpu::TextureViewDescriptor::default()),
        }
    }

    fn picture(&self) -> Picture<'_> {
        Picture::Nv12(Nv12Views { width: self.width, height: self.height, luma: &self.luma, chroma: &self.chroma })
    }
}

fn rect(left: u16, top: u16, right: u16, bottom: u16) -> Rect {
    Rect { left, top, right, bottom }
}

/// A rectangle for a `width` x `height` surface, drawn from the shapes that tend to break
/// conversions: anywhere inside, touching or crossing the right and bottom edges, single pixels,
/// odd-aligned, one-pixel strips, and empty or inverted ones.
fn random_rect(rng: &mut Rng, width: u16, height: u16) -> Rect {
    let (w, h) = (u32::from(width), u32::from(height));
    let any = |rng: &mut Rng, n: u32| rng.below(n + 1) as u16;
    match rng.below(9) {
        0 | 1 => {
            let (l, t) = (any(rng, w - 1), any(rng, h - 1));
            let (r, b) = (l + 1 + any(rng, w - 1 - u32::from(l)), t + 1 + any(rng, h - 1 - u32::from(t)));
            rect(l, t, r, b)
        }
        2 => {
            // Touching the right and bottom edges.
            let (l, t) = (any(rng, w - 1), any(rng, h - 1));
            rect(l, t, width, height)
        }
        3 => {
            // Crossing them.
            let (l, t) = (any(rng, w), any(rng, h));
            rect(l, t, width + 1 + any(rng, 20), height + 1 + any(rng, 20))
        }
        4 => {
            let (l, t) = (any(rng, w - 1), any(rng, h - 1));
            rect(l, t, l + 1, t + 1)
        }
        5 => {
            // Odd-aligned on every edge.
            let l = any(rng, w - 1) | 1;
            let t = any(rng, h - 1) | 1;
            rect(l, t, (l + 2 + any(rng, 8)) | 1, (t + 2 + any(rng, 8)) | 1)
        }
        6 => {
            let t = any(rng, h - 1);
            rect(0, t, width, t + 1)
        }
        7 => rect(0, 0, width, height),
        _ => {
            // Empty or inverted.
            let (l, t) = (any(rng, w), any(rng, h));
            rect(l, t, l.saturating_sub(any(rng, 3)), t + any(rng, 3))
        }
    }
}

fn random_rects(rng: &mut Rng, width: u16, height: u16, max: u32) -> Vec<Rect> {
    (0..1 + rng.below(max)).map(|_| random_rect(rng, width, height)).collect()
}

fn excl(r: &Rect) -> ExclusiveRectangle {
    ExclusiveRectangle { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

// ---------------------------------------------------------------------------------------------
// CPU model, following IronRDP's client compositor (`ironrdp-egfx` `compositor.rs` and
// `client/mod.rs` at the pinned commit) for everything the GPU compositor does.

const BPP: usize = 4;

struct Surf {
    width: u16,
    height: u16,
    data: Vec<u8>,
    has_alpha: bool,
    /// origin x, origin y, target width, target height.
    mapping: Option<(u32, u32, u32, u32)>,
}

#[derive(Default)]
struct Model {
    surfaces: BTreeMap<u16, Surf>,
    frames: BTreeMap<u16, Yuv444Frame>,
    cache: BTreeMap<u16, (u16, u16, Vec<u8>)>,
    cache_budget: usize,
    output: (u16, u16, Vec<u8>),
    dirty: Vec<(u16, Rect)>,
}

fn copy_region(src: &[u8], src_width: u16, x: u16, y: u16, w: u16, h: u16) -> Vec<u8> {
    let stride = usize::from(src_width) * BPP;
    let row_bytes = usize::from(w) * BPP;
    let mut out = Vec::new();
    for row in 0..usize::from(h) {
        let start = (usize::from(y) + row) * stride + usize::from(x) * BPP;
        // As IronRDP: rows outside the source become zeroes (only reached with no columns).
        match src.get(start..start + row_bytes) {
            Some(row) => out.extend_from_slice(row),
            None => out.resize(out.len() + row_bytes, 0),
        }
    }
    out
}

fn blit(surface: &mut Surf, x: u16, y: u16, w: u16, h: u16, src: &[u8]) {
    let cols = usize::from(w).min(usize::from(surface.width).saturating_sub(usize::from(x)));
    let rows = usize::from(h).min(usize::from(surface.height).saturating_sub(usize::from(y)));
    let stride = usize::from(surface.width) * BPP;
    if cols == 0 {
        return;
    }
    for row in 0..rows {
        let d = (usize::from(y) + row) * stride + usize::from(x) * BPP;
        let s = row * usize::from(w) * BPP;
        surface.data[d..d + cols * BPP].copy_from_slice(&src[s..s + cols * BPP]);
    }
}

impl Model {
    fn new() -> Self {
        Self { cache_budget: 100 * 1024 * 1024, ..Default::default() }
    }

    fn reset(&mut self, width: u16, height: u16) {
        self.surfaces.clear();
        self.frames.clear();
        self.dirty.clear();
        self.output = (width, height, vec![0; usize::from(width) * usize::from(height) * BPP]);
    }

    fn create_surface(&mut self, id: u16, width: u16, height: u16) {
        self.frames.remove(&id);
        let data = vec![0; usize::from(width) * usize::from(height) * BPP];
        self.surfaces.insert(id, Surf { width, height, data, has_alpha: false, mapping: None });
    }

    fn delete_surface(&mut self, id: u16) {
        self.surfaces.remove(&id);
        self.frames.remove(&id);
    }

    fn map(&mut self, id: u16, x: u32, y: u32, target: Option<(u32, u32)>) {
        let Some(s) = self.surfaces.get_mut(&id) else { return };
        let (tw, th) = target.unwrap_or((u32::from(s.width), u32::from(s.height)));
        s.mapping = Some((x, y, tw, th));
        let (w, h) = (s.width, s.height);
        self.record_dirty(id, 0, 0, w, h);
    }

    fn record_dirty(&mut self, id: u16, x: u16, y: u16, w: u16, h: u16) {
        let Some(s) = self.surfaces.get(&id) else { return };
        let left = x.min(s.width);
        let top = y.min(s.height);
        let right = x.saturating_add(w).min(s.width);
        let bottom = y.saturating_add(h).min(s.height);
        if left < right && top < bottom {
            self.dirty.push((id, rect(left, top, right, bottom)));
        }
    }

    fn upload(&mut self, id: u16, dest: Rect, rgba: &[u8]) {
        let (w, h) = (dest.right.saturating_sub(dest.left), dest.bottom.saturating_sub(dest.top));
        if let Some(s) = self.surfaces.get_mut(&id) {
            blit(s, dest.left, dest.top, w, h, rgba);
        }
        self.record_dirty(id, dest.left, dest.top, w, h);
    }

    fn write_alpha(&mut self, id: u16, dest: Rect, alpha: &[u8]) {
        let (w, h) = (dest.right.saturating_sub(dest.left), dest.bottom.saturating_sub(dest.top));
        let Some(s) = self.surfaces.get_mut(&id) else { return };
        if !s.has_alpha {
            for px in s.data.as_chunks_mut::<BPP>().0 {
                px[3] = 0xFF;
            }
            s.has_alpha = true;
        }
        let cols = usize::from(w).min(usize::from(s.width).saturating_sub(usize::from(dest.left)));
        let rows = usize::from(h).min(usize::from(s.height).saturating_sub(usize::from(dest.top)));
        for row in 0..rows {
            for col in 0..cols {
                let d = ((usize::from(dest.top) + row) * usize::from(s.width) + usize::from(dest.left) + col) * BPP;
                s.data[d + 3] = alpha[row * usize::from(w) + col];
            }
        }
        self.record_dirty(id, dest.left, dest.top, w, h);
    }

    fn fill(&mut self, id: u16, color: Color, rects: &[Rect]) {
        for r in rects {
            let (w, h) = (r.right.saturating_sub(r.left), r.bottom.saturating_sub(r.top));
            if let Some(s) = self.surfaces.get_mut(&id) {
                let px = [color.r, color.g, color.b, 0xFF];
                let tile: Vec<u8> = px.iter().copied().cycle().take(usize::from(w) * usize::from(h) * BPP).collect();
                blit(s, r.left, r.top, w, h, &tile);
            }
            self.record_dirty(id, r.left, r.top, w, h);
        }
    }

    fn surface_to_surface(&mut self, src: u16, r: Rect, dst: u16, points: &[Point]) {
        let Some(s) = self.surfaces.get(&src) else { return };
        let w = r.right.saturating_sub(r.left).min(s.width.saturating_sub(r.left));
        let h = r.bottom.saturating_sub(r.top).min(s.height.saturating_sub(r.top));
        let tile = copy_region(&s.data, s.width, r.left, r.top, w, h);
        if let Some(d) = self.surfaces.get_mut(&dst) {
            for p in points {
                blit(d, p.x, p.y, w, h, &tile);
            }
        }
        for p in points {
            self.record_dirty(dst, p.x, p.y, w, h);
        }
    }

    fn cache_bytes(&self) -> usize {
        self.cache.values().map(|(_, _, d)| d.len()).sum()
    }

    fn surface_to_cache(&mut self, id: u16, r: Rect, slot: u16) {
        let Some(s) = self.surfaces.get(&id) else { return };
        let w = r.right.saturating_sub(r.left).min(s.width.saturating_sub(r.left));
        let h = r.bottom.saturating_sub(r.top).min(s.height.saturating_sub(r.top));
        if w == 0 || h == 0 {
            return;
        }
        let tile = copy_region(&s.data, s.width, r.left, r.top, w, h);
        self.cache.remove(&slot);
        if self.cache_bytes() + tile.len() <= self.cache_budget {
            self.cache.insert(slot, (w, h, tile));
        }
    }

    fn cache_to_surface(&mut self, slot: u16, id: u16, points: &[Point]) {
        let Some((w, h, tile)) = self.cache.get(&slot).cloned() else { return };
        if let Some(s) = self.surfaces.get_mut(&id) {
            for p in points {
                blit(s, p.x, p.y, w, h, &tile);
            }
        }
        for p in points {
            self.record_dirty(id, p.x, p.y, w, h);
        }
    }

    fn import(&mut self, slot: u16, w: u16, h: u16, rgba: &[u8]) -> bool {
        if w == 0 || h == 0 || rgba.len() != usize::from(w) * usize::from(h) * BPP {
            return false;
        }
        self.cache.remove(&slot);
        if self.cache_bytes() + rgba.len() > self.cache_budget {
            return false;
        }
        self.cache.insert(slot, (w, h, rgba.to_vec()));
        true
    }

    /// `decode_avc420` with region rectangles.
    fn avc420(&mut self, id: u16, pic: &Yuv420Frame, regions: &[Rect]) {
        let Some(s) = self.surfaces.get(&id) else { return };
        let (sw, sh) = (s.width, s.height);
        for r in regions {
            let right = r.right.min(sw).min(pic.width());
            let bottom = r.bottom.min(sh).min(pic.height());
            if r.left >= right || r.top >= bottom {
                continue;
            }
            let clipped = rect(r.left, r.top, right, bottom);
            let data = pic.region_to_rgba(&excl(&clipped));
            self.upload(id, clipped, &data);
        }
    }

    /// `paint_avc420` without region rectangles: `dest` painted from the picture's top left
    /// corner (the pipeline has checked that the picture is at least as large as `dest`).
    fn avc420_at(&mut self, id: u16, pic: &Yuv420Frame, dest: Rect) {
        let (w, h) = (dest.right.saturating_sub(dest.left), dest.bottom.saturating_sub(dest.top));
        let data = pic.region_to_rgba(&excl(&rect(0, 0, w, h)));
        self.upload(id, dest, &data);
    }

    /// A restarted channel: no surfaces, no cache; the output keeps its pixels.
    fn restart(&mut self) {
        self.surfaces.clear();
        self.frames.clear();
        self.cache.clear();
        self.dirty.clear();
    }

    /// `decode_avc444` after decoding.
    fn avc444(
        &mut self,
        id: u16,
        layout: Avc444Layout,
        main: Option<(&Yuv420Frame, &[Rect])>,
        aux: Option<(&Yuv420Frame, &[Rect])>,
    ) -> bool {
        let Some(s) = self.surfaces.get(&id) else { return false };
        let (width, height) = (s.width, s.height);
        if let (Some((m, _)), Some((a, _))) = (main, aux)
            && (m.width(), m.height()) != (a.width(), a.height())
        {
            return false;
        }
        if main.is_none() && !self.frames.contains_key(&id) {
            return false;
        }
        let frame = self.frames.entry(id).or_insert_with(|| Yuv444Frame::new(width, height));
        if let Some((view, rects)) = main {
            let rects: Vec<_> = rects.iter().map(excl).collect();
            frame.apply_main_view(view, &rects);
        }
        if let Some((view, rects)) = aux {
            let rects: Vec<_> = rects.iter().map(excl).collect();
            frame.apply_auxiliary_view(layout, view, &rects);
        }
        let mut painted = std::collections::BTreeSet::new();
        let mut updates = Vec::new();
        for r in main.into_iter().chain(aux).flat_map(|(_, rects)| rects.iter()) {
            let clipped = rect(r.left, r.top, r.right.min(width), r.bottom.min(height));
            if clipped.left < clipped.right
                && clipped.top < clipped.bottom
                && painted.insert((clipped.left, clipped.top, clipped.right, clipped.bottom))
            {
                updates.push((clipped, frame.to_rgba(&excl(&clipped))));
            }
        }
        for (r, data) in updates {
            self.upload(id, r, &data);
        }
        true
    }

    /// `Compositor::end_frame` and `materialize` for surfaces mapped to the output.
    fn end_frame(&mut self) {
        let (ow, oh) = (u32::from(self.output.0), u32::from(self.output.1));
        for (id, d) in std::mem::take(&mut self.dirty) {
            let Some(s) = self.surfaces.get(&id) else { continue };
            let Some((ox, oy, tw, th)) = s.mapping else { continue };
            if tw == 0 || th == 0 {
                continue;
            }
            let edge = |e: u16, len: u16, target: u32| {
                (u64::from(e) * u64::from(target)).div_ceil(u64::from(len)) as u32
            };
            let left = ox.saturating_add(edge(d.left, s.width, tw)).min(ow);
            let top = oy.saturating_add(edge(d.top, s.height, th)).min(oh);
            let right = ox.saturating_add(edge(d.right, s.width, tw)).min(ow);
            let bottom = oy.saturating_add(edge(d.bottom, s.height, th)).min(oh);
            for y in top..bottom {
                for x in left..right {
                    let sx = (u64::from(x - ox) * u64::from(s.width) / u64::from(tw)) as usize;
                    let sy = (u64::from(y - oy) * u64::from(s.height) / u64::from(th)) as usize;
                    let from = (sy * usize::from(s.width) + sx) * BPP;
                    let to = (y as usize * ow as usize + x as usize) * BPP;
                    self.output.2[to..to + BPP].copy_from_slice(&s.data[from..from + BPP]);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// H.264 colour: AVC420 and AVC444 against IronRDP's arithmetic

/// Sizes that matter for the arithmetic: odd widths and heights, one pixel, and sizes that are
/// and are not whole macroblocks.
const SIZES: [(u16, u16); 7] = [(37, 23), (1, 1), (17, 15), (64, 48), (33, 65), (2, 3), (50, 18)];

/// Picture sizes for a surface: padded to whole macroblocks as decoders deliver them, exactly
/// the surface's size, or cropped smaller than the surface.
fn picture_size(rng: &mut Rng, (w, h): (u16, u16)) -> (u16, u16) {
    match rng.below(4) {
        0 | 1 => (w.next_multiple_of(16), h.next_multiple_of(16)),
        2 => (w, h),
        _ => ((w - w / 4).max(1), (h - h / 3).max(1)),
    }
}

fn check_avc420(gpu: &Gpu, seed: u64, values: Values, nv12: bool) {
    let mut rng = Rng::new(seed);
    for &(w, h) in &SIZES {
        let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
        let mut model = Model::new();
        compositor.reset(w, h);
        model.reset(w, h);
        compositor.create_surface(7, w, h).unwrap();
        model.create_surface(7, w, h);
        for frame in 0..3 {
            let (pw, ph) = picture_size(&mut rng, (w, h));
            let pic = Pic::new(&mut rng, pw, ph, values);
            let regions = random_rects(&mut rng, w, h, 6);
            let gpu_pic = nv12.then(|| Nv12Pic::new(gpu, &pic));
            let picture = gpu_pic.as_ref().map_or_else(|| pic.planes(), Nv12Pic::picture);
            compositor.avc420(7, &picture, &regions).unwrap();
            model.avc420(7, &pic.frame(), &regions);
            compositor.end_frame();
            let context = format!("{}: AVC420 seed {seed} {values:?} nv12 {nv12} size {w}x{h} frame {frame} picture {pw}x{ph} regions {regions:?}", gpu.name);
            assert_same(&surface_pixels(gpu, &compositor, 7), &model.surfaces[&7].data, usize::from(w), &context);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Update {
    Both,
    MainOnly,
    AuxOnly,
}

/// A sequence of AVC444 updates on one surface, each compared with IronRDP's `Yuv444Frame`.
fn check_avc444(gpu: &Gpu, seed: u64, variant: Avc444Variant, values: Values, updates: &[Update], same_regions: bool, nv12: bool) {
    let layout = match variant {
        Avc444Variant::V1 => Avc444Layout::V1,
        Avc444Variant::V2 => Avc444Layout::V2,
    };
    let mut rng = Rng::new(seed);
    for &(w, h) in &SIZES {
        let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
        let mut model = Model::new();
        compositor.reset(w, h);
        model.reset(w, h);
        compositor.create_surface(3, w, h).unwrap();
        model.create_surface(3, w, h);
        let (pw, ph) = picture_size(&mut rng, (w, h));
        for (step, update) in updates.iter().enumerate() {
            let main_pic = Pic::new(&mut rng, pw, ph, values);
            let aux_pic = Pic::new(&mut rng, pw, ph, values);
            let main_regions = random_rects(&mut rng, w, h, 5);
            let aux_regions = if same_regions { main_regions.clone() } else { random_rects(&mut rng, w, h, 5) };
            let (main_gpu, aux_gpu) = if nv12 {
                (Some(Nv12Pic::new(gpu, &main_pic)), Some(Nv12Pic::new(gpu, &aux_pic)))
            } else {
                (None, None)
            };
            let main_picture = main_gpu.as_ref().map_or_else(|| main_pic.planes(), Nv12Pic::picture);
            let aux_picture = aux_gpu.as_ref().map_or_else(|| aux_pic.planes(), Nv12Pic::picture);
            let (use_main, use_aux) = match update {
                Update::Both => (true, true),
                Update::MainOnly => (true, false),
                Update::AuxOnly => (false, true),
            };
            let main = use_main.then_some(View { picture: main_picture, regions: &main_regions });
            let aux = use_aux.then_some(View { picture: aux_picture, regions: &aux_regions });
            let main_frame = main_pic.frame();
            let aux_frame = aux_pic.frame();
            let accepted = model.avc444(
                3,
                layout,
                use_main.then_some((&main_frame, &main_regions[..])),
                use_aux.then_some((&aux_frame, &aux_regions[..])),
            );
            let result = compositor.avc444(3, variant, main, aux);
            assert_eq!(result.is_ok(), accepted, "{}: step {step} {update:?}: {result:?}", gpu.name);
            // Several updates within one frame now and then: the state must carry within a
            // frame as well as across frames.
            if rng.below(3) != 0 {
                compositor.end_frame();
            }
            compositor.end_frame();
            let context = format!(
                "{}: AVC444 {variant:?} seed {seed} {values:?} nv12 {nv12} size {w}x{h} picture {pw}x{ph} step {step} {update:?} main {main_regions:?} aux {aux_regions:?}",
                gpu.name
            );
            assert_same(&surface_pixels(gpu, &compositor, 3), &model.surfaces[&3].data, usize::from(w), &context);
        }
    }
}

const BOTH: [Update; 1] = [Update::Both];
const MAIN_THEN_AUX: [Update; 4] = [Update::MainOnly, Update::AuxOnly, Update::AuxOnly, Update::MainOnly];

fn mixed_updates(rng: &mut Rng, count: usize) -> Vec<Update> {
    let mut updates = vec![Update::MainOnly];
    updates.extend((1..count).map(|_| rng.pick(&[Update::Both, Update::MainOnly, Update::AuxOnly])));
    updates
}

#[test]
fn avc420_matches_ironrdp() {
    let Some(gpu) = gpu("avc420_matches_ironrdp") else { return };
    for seed in 1..=4 {
        check_avc420(&gpu, seed, Values::Random, false);
        check_avc420(&gpu, seed, Values::Adversarial, false);
    }
}

#[test]
fn avc444_both_views_match_ironrdp() {
    let Some(gpu) = gpu("avc444_both_views_match_ironrdp") else { return };
    for variant in [Avc444Variant::V1, Avc444Variant::V2] {
        for seed in 1..=4 {
            for values in [Values::Random, Values::Adversarial] {
                check_avc444(&gpu, seed, variant, values, &BOTH, true, false);
            }
        }
    }
}

#[test]
fn avc444_main_then_aux_in_separate_updates_matches_ironrdp() {
    let Some(gpu) = gpu("avc444_main_then_aux_in_separate_updates_matches_ironrdp") else { return };
    for variant in [Avc444Variant::V1, Avc444Variant::V2] {
        for seed in 10..=12 {
            check_avc444(&gpu, seed, variant, Values::Adversarial, &MAIN_THEN_AUX, true, false);
            check_avc444(&gpu, seed, variant, Values::Random, &MAIN_THEN_AUX, false, false);
        }
    }
}

#[test]
fn avc444_aux_regions_differing_from_main_match_ironrdp() {
    let Some(gpu) = gpu("avc444_aux_regions_differing_from_main_match_ironrdp") else { return };
    for variant in [Avc444Variant::V1, Avc444Variant::V2] {
        for seed in 20..=23 {
            check_avc444(&gpu, seed, variant, Values::Random, &BOTH, false, false);
            check_avc444(&gpu, seed, variant, Values::Adversarial, &BOTH, false, false);
        }
    }
}

#[test]
fn avc444_state_carries_over_many_frames() {
    let Some(gpu) = gpu("avc444_state_carries_over_many_frames") else { return };
    for variant in [Avc444Variant::V1, Avc444Variant::V2] {
        for seed in 30..=32 {
            let updates = mixed_updates(&mut Rng::new(seed), 8);
            check_avc444(&gpu, seed, variant, Values::Adversarial, &updates, false, false);
            check_avc444(&gpu, seed + 100, variant, Values::Random, &updates, seed % 2 == 0, false);
        }
    }
}

#[test]
fn nv12_textures_convert_like_planes() {
    let Some(gpu) = gpu("nv12_textures_convert_like_planes") else { return };
    check_avc420(&gpu, 40, Values::Adversarial, true);
    check_avc420(&gpu, 41, Values::Random, true);
    for variant in [Avc444Variant::V1, Avc444Variant::V2] {
        let updates = mixed_updates(&mut Rng::new(42), 5);
        check_avc444(&gpu, 42, variant, Values::Adversarial, &updates, false, true);
        check_avc444(&gpu, 43, variant, Values::Random, &BOTH, true, true);
    }
}

/// AVC420 updates without region rectangles: the destination, anywhere on the surface, is
/// painted from the picture's top left corner, as IronRDP's `paint_avc420` does.
fn check_avc420_at(gpu: &Gpu, seed: u64, values: Values, nv12: bool) {
    let mut rng = Rng::new(seed);
    for &(w, h) in &SIZES {
        let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
        let mut model = Model::new();
        compositor.reset(w, h);
        model.reset(w, h);
        compositor.create_surface(7, w, h).unwrap();
        model.create_surface(7, w, h);
        for frame in 0..4 {
            let dest = random_rect(&mut rng, w, h);
            let (dw, dh) = (dest.right.saturating_sub(dest.left), dest.bottom.saturating_sub(dest.top));
            // At least the destination's size, as the pipeline checks; often whole macroblocks.
            let (pw, ph) = match rng.below(3) {
                0 => (dw.max(1), dh.max(1)),
                1 => (dw.max(1).next_multiple_of(16), dh.max(1).next_multiple_of(16)),
                _ => (dw.max(1) + rng.below(9) as u16, dh.max(1) + rng.below(9) as u16),
            };
            let pic = Pic::new(&mut rng, pw, ph, values);
            let gpu_pic = nv12.then(|| Nv12Pic::new(gpu, &pic));
            let picture = gpu_pic.as_ref().map_or_else(|| pic.planes(), Nv12Pic::picture);
            compositor.avc420_at(7, &picture, dest).unwrap();
            model.avc420_at(7, &pic.frame(), dest);
            compositor.end_frame();
            let context = format!("{}: AVC420 at seed {seed} {values:?} nv12 {nv12} size {w}x{h} frame {frame} picture {pw}x{ph} dest {dest:?}", gpu.name);
            assert_same(&surface_pixels(gpu, &compositor, 7), &model.surfaces[&7].data, usize::from(w), &context);
        }
    }
}

#[test]
fn avc420_without_regions_paints_the_destination_from_the_picture_origin() {
    let Some(gpu) = gpu("avc420_without_regions_paints_the_destination_from_the_picture_origin") else { return };
    for seed in 90..=93 {
        check_avc420_at(&gpu, seed, Values::Random, false);
        check_avc420_at(&gpu, seed, Values::Adversarial, false);
    }
    check_avc420_at(&gpu, 94, Values::Adversarial, true);
    // A picture smaller than the destination (the pipeline never sends one) paints only what it
    // covers, and an unknown surface is refused.
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    compositor.create_surface(1, 8, 8).unwrap();
    let pic = Pic::new(&mut Rng::new(95), 2, 2, Values::Random);
    compositor.avc420_at(1, &pic.planes(), rect(4, 4, 8, 8)).unwrap();
    assert_eq!(compositor.avc420_at(2, &pic.planes(), rect(0, 0, 2, 2)), Err(CompositorError::UnknownSurface(2)));
    compositor.end_frame();
}

#[test]
fn an_invalidated_rectangle_is_drawn_again_over_what_covered_it() {
    let Some(gpu) = gpu("an_invalidated_rectangle_is_drawn_again_over_what_covered_it") else { return };
    let mut rng = Rng::new(97);
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    let mut model = Model::new();
    compositor.reset(30, 20);
    model.reset(30, 20);
    // Two surfaces overlapping in the output: whichever region is drawn last is on top.
    for (id, x, y) in [(1u16, 0u32, 0u32), (2, 10, 5)] {
        compositor.create_surface(id, 20, 15).unwrap();
        model.create_surface(id, 20, 15);
        let data = random_rgba(&mut rng, 20 * 15 * BPP);
        compositor.upload_rgba(id, rect(0, 0, 20, 15), &data).unwrap();
        model.upload(id, rect(0, 0, 20, 15), &data);
        compositor.map_surface(id, x, y).unwrap();
        model.map(id, x, y, None);
    }
    compositor.end_frame();
    model.end_frame();
    assert_all_equal(&gpu, &compositor, &model, "surface 2 on top");
    // Surface 1's overlapping part comes back on top, unchanged; clipped to the surface.
    compositor.invalidate(1, rect(12, 6, 40, 40)).unwrap();
    model.record_dirty(1, 12, 6, 28, 34);
    compositor.end_frame();
    model.end_frame();
    assert_all_equal(&gpu, &compositor, &model, "surface 1 on top");
    assert_eq!(compositor.invalidate(3, rect(0, 0, 1, 1)), Err(CompositorError::UnknownSurface(3)));
    compositor.end_frame();
}

#[test]
fn a_restart_forgets_surfaces_and_cache_and_keeps_the_output() {
    let Some(gpu) = gpu("a_restart_forgets_surfaces_and_cache_and_keeps_the_output") else { return };
    let mut rng = Rng::new(96);
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    let mut model = Model::new();
    compositor.reset(20, 10);
    model.reset(20, 10);
    compositor.create_surface(1, 20, 10).unwrap();
    model.create_surface(1, 20, 10);
    compositor.map_surface(1, 0, 0).unwrap();
    model.map(1, 0, 0, None);
    let data = random_rgba(&mut rng, 20 * 10 * BPP);
    compositor.upload_rgba(1, rect(0, 0, 20, 10), &data).unwrap();
    model.upload(1, rect(0, 0, 20, 10), &data);
    compositor.surface_to_cache(1, rect(0, 0, 4, 4), 3).unwrap();
    model.surface_to_cache(1, rect(0, 0, 4, 4), 3);
    compositor.end_frame();
    model.end_frame();
    let output = compositor.output_texture().unwrap().clone();
    // A change recorded but not yet drawn is forgotten with its surface.
    compositor.solid_fill(1, Color { r: 1, g: 2, b: 3 }, &[rect(0, 0, 20, 10)]).unwrap();
    compositor.restart();
    model.restart();
    assert!(compositor.surface_texture(1).is_none());
    assert_eq!(compositor.cache_bytes(), 0);
    assert_eq!(compositor.output_size(), (20, 10));
    assert_eq!(compositor.output_texture(), Some(&output), "the output texture stays");
    // The old slot is empty: a paste from it draws nothing.
    compositor.create_surface(2, 20, 10).unwrap();
    model.create_surface(2, 20, 10);
    compositor.cache_to_surface(3, 2, &[Point { x: 0, y: 0 }]).unwrap();
    model.cache_to_surface(3, 2, &[Point { x: 0, y: 0 }]);
    assert!(compositor.end_frame().is_empty());
    model.end_frame();
    assert_all_equal(&gpu, &compositor, &model, "restarted");
}

#[test]
fn avc444_chroma_without_luma_is_an_error() {
    let Some(gpu) = gpu("avc444_chroma_without_luma_is_an_error") else { return };
    let mut rng = Rng::new(50);
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    compositor.reset(16, 16);
    compositor.create_surface(1, 16, 16).unwrap();
    let pic = Pic::new(&mut rng, 16, 16, Values::Random);
    let regions = [rect(0, 0, 16, 16)];
    let aux = View { picture: pic.planes(), regions: &regions };
    assert_eq!(compositor.avc444(1, Avc444Variant::V2, None, Some(aux)), Err(CompositorError::ChromaWithoutLuma(1)));
    // A surface created again forgets its picture.
    compositor.avc444(1, Avc444Variant::V2, Some(aux), None).unwrap();
    compositor.avc444(1, Avc444Variant::V2, None, Some(aux)).unwrap();
    compositor.create_surface(1, 16, 16).unwrap();
    assert_eq!(compositor.avc444(1, Avc444Variant::V2, None, Some(aux)), Err(CompositorError::ChromaWithoutLuma(1)));
    // Views of two sizes are two pictures.
    let other = Pic::new(&mut rng, 32, 16, Values::Random);
    let main = View { picture: other.planes(), regions: &regions };
    assert_eq!(compositor.avc444(1, Avc444Variant::V1, Some(main), Some(aux)), Err(CompositorError::ViewSizesDiffer));
    assert_eq!(compositor.avc444(9, Avc444Variant::V1, Some(main), None), Err(CompositorError::UnknownSurface(9)));
    compositor.end_frame();
}

#[test]
fn malformed_planes_are_refused() {
    let Some(gpu) = gpu("malformed_planes_are_refused") else { return };
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    compositor.create_surface(1, 8, 8).unwrap();
    let plane = [0u8; 64];
    let short = YuvPlanes { width: 8, height: 8, y: &plane[..63], y_stride: 8, u: &plane[..16], v: &plane[..16], chroma_stride: 4 };
    assert!(matches!(compositor.avc420(1, &Picture::Planes(short), &[rect(0, 0, 8, 8)]), Err(CompositorError::InvalidPicture(_))));
    let narrow = YuvPlanes { y: &plane, y_stride: 7, ..short };
    assert!(matches!(compositor.avc420(1, &Picture::Planes(narrow), &[rect(0, 0, 8, 8)]), Err(CompositorError::InvalidPicture(_))));
    compositor.end_frame();
}

// ---------------------------------------------------------------------------------------------
// Surfaces, cache and output against the plain model

fn random_rgba(rng: &mut Rng, len: usize) -> Vec<u8> {
    (0..len).map(|_| rng.byte()).collect()
}

fn random_point(rng: &mut Rng, w: u16, h: u16) -> Point {
    Point { x: rng.below(u32::from(w) + 4) as u16, y: rng.below(u32::from(h) + 4) as u16 }
}

fn assert_all_equal(gpu: &Gpu, compositor: &Compositor, model: &Model, context: &str) {
    for (id, s) in &model.surfaces {
        assert_same(&surface_pixels(gpu, compositor, *id), &s.data, usize::from(s.width), &format!("{context}: surface {id}"));
    }
    let output = read_texture(gpu, compositor.output_texture().expect("output texture"));
    assert_same(&output, &model.output.2, usize::from(model.output.0), &format!("{context}: output"));
}

#[test]
fn surface_and_cache_commands_match_the_model() {
    let Some(gpu) = gpu("surface_and_cache_commands_match_the_model") else { return };
    for seed in 60..64 {
        let mut rng = Rng::new(seed);
        let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
        let mut model = Model::new();
        let (ow, oh) = (90, 70);
        compositor.reset(ow, oh);
        model.reset(ow, oh);
        let sizes = [(1u16, 40u16, 30u16), (2, 17, 9), (3, 64, 64)];
        for (id, w, h) in sizes {
            compositor.create_surface(id, w, h).unwrap();
            model.create_surface(id, w, h);
        }
        compositor.map_surface(1, 5, 3).unwrap();
        model.map(1, 5, 3, None);
        compositor.map_surface_scaled(2, 50, 40, 31, 20).unwrap();
        model.map(2, 50, 40, Some((31, 20)));
        for step in 0..60 {
            let (id, w, h) = sizes[rng.below(3) as usize];
            let what = rng.below(9);
            match what {
                0 | 1 => {
                    let r = random_rect(&mut rng, w, h);
                    let len = usize::from(r.right.saturating_sub(r.left)) * usize::from(r.bottom.saturating_sub(r.top)) * BPP;
                    let data = random_rgba(&mut rng, len);
                    compositor.upload_rgba(id, r, &data).unwrap();
                    model.upload(id, r, &data);
                }
                2 => {
                    let rects = random_rects(&mut rng, w, h, 4);
                    let color = Color { r: rng.byte(), g: rng.byte(), b: rng.byte() };
                    compositor.solid_fill(id, color, &rects).unwrap();
                    model.fill(id, color, &rects);
                }
                3 => {
                    // Same surface, overlapping: must read everything before writing.
                    let r = random_rect(&mut rng, w, h);
                    let points: Vec<_> = (0..1 + rng.below(3)).map(|_| random_point(&mut rng, w, h)).collect();
                    compositor.surface_to_surface(id, r, id, &points).unwrap();
                    model.surface_to_surface(id, r, id, &points);
                }
                4 => {
                    let (dst, dw, dh) = sizes[rng.below(3) as usize];
                    let r = random_rect(&mut rng, w, h);
                    let points: Vec<_> = (0..1 + rng.below(3)).map(|_| random_point(&mut rng, dw, dh)).collect();
                    compositor.surface_to_surface(id, r, dst, &points).unwrap();
                    model.surface_to_surface(id, r, dst, &points);
                }
                5 => {
                    let slot = rng.below(4) as u16;
                    let r = random_rect(&mut rng, w, h);
                    compositor.surface_to_cache(id, r, slot).unwrap();
                    model.surface_to_cache(id, r, slot);
                }
                6 => {
                    let slot = rng.below(5) as u16;
                    let points: Vec<_> = (0..1 + rng.below(3)).map(|_| random_point(&mut rng, w, h)).collect();
                    compositor.cache_to_surface(slot, id, &points).unwrap();
                    model.cache_to_surface(slot, id, &points);
                }
                7 => {
                    let slot = rng.below(5) as u16;
                    if rng.below(2) == 0 {
                        compositor.evict(slot);
                        model.cache.remove(&slot);
                    } else {
                        let (tw, th) = (1 + rng.below(12) as u16, 1 + rng.below(12) as u16);
                        let data = random_rgba(&mut rng, usize::from(tw) * usize::from(th) * BPP);
                        assert!(compositor.import_cache(slot, tw, th, &data).is_ok());
                        assert!(model.import(slot, tw, th, &data));
                    }
                }
                _ => {
                    let r = random_rect(&mut rng, w, h);
                    let len = usize::from(r.right.saturating_sub(r.left)) * usize::from(r.bottom.saturating_sub(r.top));
                    let alpha: Vec<u8> = (0..len).map(|_| rng.byte()).collect();
                    compositor.write_alpha(id, r, &alpha).unwrap();
                    model.write_alpha(id, r, &alpha);
                }
            }
            if rng.below(4) == 0 {
                compositor.end_frame();
                model.end_frame();
                assert_all_equal(&gpu, &compositor, &model, &format!("seed {seed} step {step} (command {what})"));
            }
        }
        compositor.end_frame();
        model.end_frame();
        assert_all_equal(&gpu, &compositor, &model, &format!("seed {seed} end"));
        assert_eq!(compositor.cache_bytes(), model.cache_bytes() as u64, "seed {seed}: cache bytes");
    }
}

#[test]
fn short_pixel_data_is_refused() {
    let Some(gpu) = gpu("short_pixel_data_is_refused") else { return };
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    compositor.create_surface(1, 4, 4).unwrap();
    assert!(matches!(compositor.upload_rgba(1, rect(0, 0, 2, 2), &[0; 15]), Err(CompositorError::DataTooShort { .. })));
    assert!(matches!(compositor.write_alpha(1, rect(0, 0, 2, 2), &[0; 3]), Err(CompositorError::DataTooShort { .. })));
    assert!(compositor.import_cache(0, 2, 2, &[0; 15]).is_err());
    assert_eq!(compositor.upload_rgba(2, rect(0, 0, 1, 1), &[0; 4]), Err(CompositorError::UnknownSurface(2)));
    compositor.end_frame();
}

#[test]
fn the_cache_budget_refuses_entries_beyond_it() {
    let Some(gpu) = gpu("the_cache_budget_refuses_entries_beyond_it") else { return };
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    compositor.set_cache_budget(2 * 8 * 8 * 4);
    compositor.create_surface(1, 8, 8).unwrap();
    compositor.surface_to_cache(1, rect(0, 0, 8, 8), 0).unwrap();
    compositor.surface_to_cache(1, rect(0, 0, 8, 8), 1).unwrap();
    assert_eq!(compositor.cache_bytes(), 512);
    assert_eq!(compositor.surface_to_cache(1, rect(0, 0, 1, 1), 2), Err(CompositorError::CacheFull { slot: 2 }));
    // Replacing a slot frees its old entry first.
    compositor.surface_to_cache(1, rect(0, 0, 4, 4), 1).unwrap();
    assert_eq!(compositor.cache_bytes(), 256 + 64);
    compositor.evict(0);
    compositor.evict(1);
    assert_eq!(compositor.cache_bytes(), 0);
    compositor.end_frame();
}

#[test]
fn mapping_places_and_scales_surfaces_in_the_output() {
    let Some(gpu) = gpu("mapping_places_and_scales_surfaces_in_the_output") else { return };
    let mut rng = Rng::new(70);
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    let mut model = Model::new();
    compositor.reset(64, 48);
    model.reset(64, 48);
    for (id, w, h) in [(1u16, 20u16, 10u16), (2, 7, 5), (3, 30, 30)] {
        compositor.create_surface(id, w, h).unwrap();
        model.create_surface(id, w, h);
        let data = random_rgba(&mut rng, usize::from(w) * usize::from(h) * BPP);
        compositor.upload_rgba(id, rect(0, 0, w, h), &data).unwrap();
        model.upload(id, rect(0, 0, w, h), &data);
    }
    compositor.map_surface(1, 3, 2).unwrap();
    model.map(1, 3, 2, None);
    // Enlarged and reduced, partly off the output.
    compositor.map_surface_scaled(2, 40, 30, 23, 13).unwrap();
    model.map(2, 40, 30, Some((23, 13)));
    compositor.map_surface_scaled(3, 10, 20, 11, 17).unwrap();
    model.map(3, 10, 20, Some((11, 17)));
    let changed = compositor.end_frame();
    model.end_frame();
    assert!(!changed.is_empty());
    assert_all_equal(&gpu, &compositor, &model, "mapped");
    // A change after mapping reaches the output through the mapping.
    compositor.solid_fill(2, Color { r: 1, g: 2, b: 3 }, &[rect(1, 1, 4, 3)]).unwrap();
    model.fill(2, Color { r: 1, g: 2, b: 3 }, &[rect(1, 1, 4, 3)]);
    let changed = compositor.end_frame();
    model.end_frame();
    assert_eq!(changed.len(), 1);
    assert_all_equal(&gpu, &compositor, &model, "changed after mapping");
    // A deleted surface paints nothing more; its pixels stay until something covers them.
    compositor.delete_surface(1);
    model.delete_surface(1);
    assert_eq!(compositor.solid_fill(1, Color { r: 9, g: 9, b: 9 }, &[rect(0, 0, 5, 5)]), Err(CompositorError::UnknownSurface(1)));
    assert!(compositor.end_frame().is_empty());
    model.end_frame();
    assert_all_equal(&gpu, &compositor, &model, "deleted");
    // Reset: new output size, no surfaces, cache kept.
    compositor.surface_to_cache(3, rect(0, 0, 4, 4), 5).unwrap();
    compositor.reset(32, 16);
    model.reset(32, 16);
    assert_eq!(compositor.output_size(), (32, 16));
    assert!(compositor.surface_texture(3).is_none());
    assert_eq!(compositor.cache_bytes(), 64);
    compositor.create_surface(4, 32, 16).unwrap();
    model.create_surface(4, 32, 16);
    compositor.map_surface(4, 0, 0).unwrap();
    model.map(4, 0, 0, None);
    compositor.cache_to_surface(5, 4, &[Point { x: 30, y: 14 }]).unwrap();
    compositor.end_frame();
    let out = read_texture(&gpu, compositor.output_texture().unwrap());
    assert_eq!(out.len(), 32 * 16 * 4);
    let surface3 = &model.surfaces.get(&3);
    assert!(surface3.is_none());
}

#[test]
fn renderer_draws_the_composed_output_with_scaling_and_dimming() {
    let Some(gpu) = gpu("renderer_draws_the_composed_output_with_scaling_and_dimming") else { return };
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    compositor.reset(4, 2);
    compositor.create_surface(1, 4, 2).unwrap();
    compositor.map_surface(1, 0, 0).unwrap();
    compositor.solid_fill(1, Color { r: 0xC8, g: 0x64, b: 0x32 }, &[rect(0, 0, 2, 2)]).unwrap();
    compositor.solid_fill(1, Color { r: 0x10, g: 0x20, b: 0x30 }, &[rect(2, 0, 4, 2)]).unwrap();
    compositor.end_frame();
    for format in [wgpu::TextureFormat::Bgra8Unorm, wgpu::TextureFormat::Bgra8UnormSrgb] {
        let mut renderer = Renderer::new(&gpu.device, format);
        renderer.show_texture(&gpu.device, compositor.output_texture().unwrap());
        assert_eq!(renderer.desktop_size(), Some((4, 2)));
        let whole = Viewport { x: 0.0, y: 0.0, width: 4.0, height: 2.0 };
        let shown = render(&gpu, &renderer, format, (4, 2), whole, whole, 0.0);
        let near = |got: u32, want: u32| (0..3).all(|i| ((got >> (8 * i)) & 0xFF).abs_diff((want >> (8 * i)) & 0xFF) <= 1);
        assert!(near(shown[0], 0xFFC8_6432) && near(shown[3], 0xFF10_2030), "{format:?}: {shown:08x?}");
        // Half size: two target pixels, one from each half.
        let small = render(&gpu, &renderer, format, (2, 1), Viewport { x: 0.0, y: 0.0, width: 2.0, height: 1.0 }, whole, 0.0);
        assert!(near(small[0], 0xFFC8_6432) && near(small[1], 0xFF10_2030), "{format:?}: {small:08x?}");
        let dimmed = render(&gpu, &renderer, format, (4, 2), whole, whole, 0.5);
        if !format.is_srgb() {
            assert!(near(dimmed[0], 0xFF64_3219), "{format:?}: {dimmed:08x?}");
        }
        // Uploading still works after showing a texture: it replaces it with the renderer's own.
        renderer.upload(&gpu.device, &gpu.queue, 1, 1, &[0x00FF_0000], rmstsc_render::DirtyRect { x: 0, y: 0, width: 1, height: 1 });
        assert_eq!(renderer.desktop_size(), Some((1, 1)));
    }
}

/// Clears a target to black and draws the `source` part of the renderer's picture into
/// `viewport`; returns pixels as 0xAARRGGBB.
fn render(
    gpu: &Gpu,
    renderer: &Renderer,
    format: wgpu::TextureFormat,
    (width, height): (u32, u32),
    viewport: Viewport,
    source: Viewport,
    dim: f32,
) -> Vec<u32> {
    let target = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test target"),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("test pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
            })],
            ..Default::default()
        });
        renderer.draw(&gpu.queue, &mut pass, viewport, source, dim);
    }
    gpu.queue.submit([encoder.finish()]);
    read_texture(gpu, &target).as_chunks::<4>().0.iter().map(|px| u32::from_le_bytes(*px)).collect()
}

#[test]
fn the_compositor_can_move_to_another_thread() {
    fn send<T: Send>() {}
    send::<Compositor>();
}

/// The colour tests on every hardware adapter of the machine (DirectX 12 and Vulkan on Windows,
/// Vulkan on Linux, Metal on macOS). Software adapters are covered by the tests above.
#[test]
fn exact_on_every_hardware_adapter() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN | wgpu::Backends::DX12 | wgpu::Backends::METAL));
    let mut tested = 0;
    for adapter in adapters {
        if adapter.get_info().device_type == wgpu::DeviceType::Cpu {
            continue;
        }
        let Ok(gpu) = device_for(&adapter) else { continue };
        println!("testing on {}", gpu.name);
        check_avc420(&gpu, 80, Values::Adversarial, false);
        check_avc420(&gpu, 81, Values::Random, true);
        for variant in [Avc444Variant::V1, Avc444Variant::V2] {
            let updates = mixed_updates(&mut Rng::new(82), 6);
            check_avc444(&gpu, 82, variant, Values::Adversarial, &updates, false, false);
            check_avc444(&gpu, 83, variant, Values::Random, &BOTH, true, true);
        }
        tested += 1;
    }
    if tested == 0 {
        println!("SKIPPED exact_on_every_hardware_adapter: no hardware adapter");
    }
}
