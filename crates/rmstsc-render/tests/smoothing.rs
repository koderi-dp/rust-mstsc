//! Smoothing of coarse H.264 areas (`Compositor::set_smoothing`) against a CPU reference of the
//! two-pass rule, and the life cycle of the per-surface coarse mask.
//!
//! The reference takes the stored surface (read back from the GPU) and a mask kept by the test
//! from the commands it sends, and computes what the output must show; the compositor's output
//! must equal it byte for byte. The stored surface itself must stay what it is without smoothing.
//!
//! Like `compositor.rs`, the tests run on a software adapter and print `SKIPPED` without one,
//! unless `RMSTSC_REQUIRE_GPU_ADAPTER` is set; `smoothing_exact_on_every_hardware_adapter` repeats
//! the random sequences on each hardware adapter found.
#![allow(clippy::unwrap_used)]

use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use rmstsc_render::compositor::{
    Avc444Variant, Color, Compositor, Picture, Point, Rect, Region, Smoothing, View, YuvPlanes,
};

// ---------------------------------------------------------------------------------------------
// GPU

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    name: String,
}

static SHARED: OnceLock<Result<Gpu, String>> = OnceLock::new();
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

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

fn gpu(test: &str) -> Option<(MutexGuard<'static, ()>, &'static Gpu)> {
    let turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    match SHARED.get_or_init(create_gpu) {
        Ok(gpu) => Some((turn, gpu)),
        Err(e) if std::env::var_os("RMSTSC_REQUIRE_GPU_ADAPTER").is_some() => {
            panic!("{test}: no wgpu fallback adapter, and RMSTSC_REQUIRE_GPU_ADAPTER is set ({e})")
        }
        Err(e) => {
            println!("SKIPPED {test}: no wgpu fallback adapter ({e})");
            None
        }
    }
}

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
    assert!(differing == 0, "{context}: {differing} pixels differ, max channel difference {max}, first (x, y, got, want) {first:?}");
}

// ---------------------------------------------------------------------------------------------
// Inputs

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
}

fn rect(left: u16, top: u16, right: u16, bottom: u16) -> Rect {
    Rect { left, top, right, bottom }
}

fn region(r: Rect, quality: u8) -> Region {
    Region { rect: r, quality }
}

/// YUV 4:2:0 planes, chroma half size rounded up, tightly packed.
struct Pic {
    width: u16,
    height: u16,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl Pic {
    /// Luma from `luma(x, y)`; chroma 128 (grey: red, green and blue all equal the luma).
    fn grey(width: u16, height: u16, luma: impl Fn(u16, u16) -> u8) -> Self {
        let (cw, ch) = (usize::from(width.div_ceil(2)), usize::from(height.div_ceil(2)));
        let y = (0..height).flat_map(|row| (0..width).map(move |col| (row, col))).map(|(row, col)| luma(col, row)).collect();
        Self { width, height, y, u: vec![128; cw * ch], v: vec![128; cw * ch] }
    }

    /// Luma around `base` with noise of `amplitude`, chroma around 128 with a quarter of it: each
    /// colour channel varies on its own.
    fn noisy(rng: &mut Rng, width: u16, height: u16, base: u8, amplitude: u8) -> Self {
        let (cw, ch) = (usize::from(width.div_ceil(2)), usize::from(height.div_ceil(2)));
        let mut around = |centre: u8, amplitude: u8| -> u8 {
            let a = i32::from(amplitude);
            let n = if a == 0 { 0 } else { rng.below(2 * a as u32 + 1) as i32 - a };
            (i32::from(centre) + n).clamp(0, 255) as u8
        };
        let y = (0..usize::from(width) * usize::from(height)).map(|_| around(base, amplitude)).collect();
        let u = (0..cw * ch).map(|_| around(128, amplitude / 4)).collect();
        let v = (0..cw * ch).map(|_| around(128, amplitude / 4)).collect();
        Self { width, height, y, u, v }
    }

    fn planes(&self) -> Picture<'_> {
        Picture::Planes(YuvPlanes {
            width: self.width,
            height: self.height,
            y: &self.y,
            y_stride: usize::from(self.width),
            u: &self.u,
            v: &self.v,
            chroma_stride: usize::from(self.width.div_ceil(2)),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Reference

/// The two-pass rule: a pixel is filtered in a pass when the mask is set at it and at the four
/// pixels on either side along the pass (so all eight taps, -4 to +3, lie inside the masked area
/// and the surface, with a four-pixel unfiltered border on each side). Each colour channel of a
/// filtered pixel becomes the rounded mean of its eight taps when their range is below
/// `threshold`, and stays otherwise; alpha stays. The vertical pass reads the horizontal one's
/// result.
fn reference(pixels: &[u8], mask: &[bool], width: usize, height: usize, threshold: u8) -> Vec<u8> {
    let pass = |src: &[u8], dx: isize, dy: isize| -> Vec<u8> {
        let mut out = src.to_vec();
        let at = |x: isize, y: isize| (x >= 0 && y >= 0 && (x as usize) < width && (y as usize) < height).then(|| y as usize * width + x as usize);
        for y in 0..height as isize {
            for x in 0..width as isize {
                let filtered = (-4..=4).all(|k| at(x + k * dx, y + k * dy).is_some_and(|i| mask[i]));
                if !filtered {
                    continue;
                }
                let here = at(x, y).unwrap();
                for c in 0..3 {
                    let taps: Vec<u32> = (-4..=3).map(|i| u32::from(src[at(x + i * dx, y + i * dy).unwrap() * 4 + c])).collect();
                    let range = taps.iter().max().unwrap() - taps.iter().min().unwrap();
                    if range < u32::from(threshold) {
                        out[here * 4 + c] = ((taps.iter().sum::<u32>() + 4) >> 3) as u8;
                    }
                }
            }
        }
        out
    };
    let first = pass(pixels, 1, 0);
    pass(&first, 0, 1)
}

/// `--smooth-debug`: masked pixels halfway to full red, green and blue halved.
fn tint(pixels: &mut [u8], mask: &[bool]) {
    for (px, &m) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(mask) {
        if m {
            px[0] = ((u32::from(px[0]) + 256) >> 1) as u8;
            px[1] >>= 1;
            px[2] >>= 1;
        }
    }
}

/// The coarse mask as the test expects it, per surface.
struct Mask {
    width: usize,
    height: usize,
    bits: Vec<bool>,
}

impl Mask {
    fn new(width: u16, height: u16) -> Self {
        let (width, height) = (usize::from(width), usize::from(height));
        Self { width, height, bits: vec![false; width * height] }
    }

    /// `r` clipped to the mask.
    fn clipped(&self, r: Rect) -> (usize, usize, usize, usize) {
        let right = usize::from(r.right).min(self.width);
        let bottom = usize::from(r.bottom).min(self.height);
        (usize::from(r.left).min(right), usize::from(r.top).min(bottom), right, bottom)
    }

    fn set(&mut self, r: Rect, value: bool) {
        let (l, t, rr, b) = self.clipped(r);
        for y in t..b {
            self.bits[y * self.width + l..y * self.width + rr].fill(value);
        }
    }

    fn count(&self) -> u64 {
        self.bits.iter().filter(|b| **b).count() as u64
    }
}

/// The output a surface mapped 1:1 at `origin` must show in an output of `output_width` columns:
/// the reference over the stored surface, written into `out`.
fn place(out: &mut [u8], output_width: usize, origin: (usize, usize), shown: &[u8], width: usize) {
    for (row, line) in shown.chunks(width * 4).enumerate() {
        let start = ((origin.1 + row) * output_width + origin.0) * 4;
        out[start..start + line.len()].copy_from_slice(line);
    }
}

fn surface(gpu: &Gpu, compositor: &Compositor, id: u16) -> Vec<u8> {
    read_texture(gpu, compositor.surface_texture(id).unwrap())
}

fn output(gpu: &Gpu, compositor: &Compositor) -> Vec<u8> {
    read_texture(gpu, compositor.output_texture().unwrap())
}

/// A compositor with smoothing at `threshold`, an output of `width` x `height` and surface 1 of
/// that size mapped at its corner.
fn single(gpu: &Gpu, width: u16, height: u16, smoothing: Option<Smoothing>) -> Compositor {
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    compositor.set_smoothing(smoothing);
    compositor.reset(width, height);
    compositor.create_surface(1, width, height).unwrap();
    compositor.map_surface(1, 0, 0).unwrap();
    compositor
}

fn on() -> Option<Smoothing> {
    Some(Smoothing::default())
}

/// The output of a single-surface compositor equals the reference over its stored surface.
fn assert_reference(gpu: &Gpu, compositor: &Compositor, mask: &Mask, context: &str) {
    let stored = surface(gpu, compositor, 1);
    let want = reference(&stored, &mask.bits, mask.width, mask.height, Smoothing::default().threshold);
    assert_same(&output(gpu, compositor), &want, mask.width, context);
    assert_eq!(compositor.smoothing_stats().masked_pixels, mask.count(), "{context}: masked pixels");
}

// ---------------------------------------------------------------------------------------------
// The rule

#[test]
fn the_default_threshold_is_36() {
    assert_eq!(Smoothing::default().threshold, 36);
    assert!(!Smoothing::default().debug);
}

#[test]
fn a_flat_gradient_is_averaged_and_a_sharp_edge_kept() {
    let Some((_turn, gpu)) = gpu("a_flat_gradient_is_averaged_and_a_sharp_edge_kept") else { return };
    let (w, h) = (48u16, 32u16);
    // Left half a gentle gradient (range of eight neighbours 7 or 14), right half two flat
    // areas meeting at a sharp edge (range 120).
    let pic = Pic::grey(w, h, |x, y| if x < 24 { (40 + x * 2 + y) as u8 } else if x < 36 { 60 } else { 180 });
    let mut compositor = single(gpu, w, h, on());
    let mut mask = Mask::new(w, h);
    compositor.avc420(1, &pic.planes(), &[region(rect(0, 0, w, h), 44)]).unwrap();
    mask.set(rect(0, 0, w, h), true);
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "gradient and edge");
    let stored = surface(gpu, &compositor, 1);
    let shown = output(gpu, &compositor);
    let px = |data: &[u8], x: usize, y: usize| data[(y * usize::from(w) + x) * 4];
    // A gradient pixel well inside: smoothed (the horizontal mean of x - 4 ..= x + 3 is half a
    // step lower than the pixel).
    assert_ne!(px(&shown, 10, 10), px(&stored, 10, 10), "the gradient is smoothed");
    // Next to the edge (taps reaching across it): unchanged.
    for x in 33..=39 {
        assert_eq!(px(&shown, x, 10), px(&stored, x, 10), "column {x} at the edge is kept");
    }
}

#[test]
fn range_35_is_smoothed_and_range_36_is_not() {
    let Some((_turn, gpu)) = gpu("range_35_is_smoothed_and_range_36_is_not") else { return };
    let (w, h) = (32u16, 16u16);
    for (range, smoothed) in [(35u8, true), (36, false), (34, true), (37, false)] {
        // Columns alternating between 100 and 100 + range; every row the same.
        let pic = Pic::grey(w, h, |x, _| if x % 2 == 0 { 100 } else { 100 + range });
        let mut compositor = single(gpu, w, h, on());
        let mut mask = Mask::new(w, h);
        compositor.avc420(1, &pic.planes(), &[region(rect(0, 0, w, h), 72)]).unwrap();
        mask.set(rect(0, 0, w, h), true);
        compositor.end_frame();
        assert_reference(gpu, &compositor, &mask, &format!("range {range}"));
        let (stored, shown) = (surface(gpu, &compositor, 1), output(gpu, &compositor));
        let i = (8 * usize::from(w) + 13) * 4;
        assert_eq!(stored[i], 100 + range, "range {range}: the stored pixel");
        let want = if smoothed { ((4 * 100 + 4 * (100 + u32::from(range)) + 4) >> 3) as u8 } else { 100 + range };
        assert_eq!(shown[i], want, "range {range}");
    }
}

#[test]
fn a_threshold_of_14_smooths_range_13_and_keeps_range_14() {
    let Some((_turn, gpu)) = gpu("a_threshold_of_14_smooths_range_13_and_keeps_range_14") else { return };
    let (w, h) = (32u16, 16u16);
    let fourteen = Some(Smoothing { threshold: 14, ..Smoothing::default() });
    for (range, smoothed) in [(13u8, true), (14, false), (12, true), (15, false)] {
        // Columns alternating between 100 and 100 + range; every row the same.
        let pic = Pic::grey(w, h, |x, _| if x % 2 == 0 { 100 } else { 100 + range });
        let mut compositor = single(gpu, w, h, fourteen);
        let mut mask = Mask::new(w, h);
        compositor.avc420(1, &pic.planes(), &[region(rect(0, 0, w, h), 72)]).unwrap();
        mask.set(rect(0, 0, w, h), true);
        compositor.end_frame();
        let stored = surface(gpu, &compositor, 1);
        let shown = output(gpu, &compositor);
        let want = reference(&stored, &mask.bits, mask.width, mask.height, 14);
        assert_same(&shown, &want, mask.width, &format!("threshold 14, range {range}"));
        let i = (8 * usize::from(w) + 13) * 4;
        assert_eq!(stored[i], 100 + range, "range {range}: the stored pixel");
        let expected = if smoothed { ((4 * 100 + 4 * (100 + u32::from(range)) + 4) >> 3) as u8 } else { 100 + range };
        assert_eq!(shown[i], expected, "threshold 14, range {range}");
    }
}

#[test]
fn the_border_of_a_masked_area_is_left_unfiltered_four_pixels_deep() {
    let Some((_turn, gpu)) = gpu("the_border_of_a_masked_area_is_left_unfiltered_four_pixels_deep") else { return };
    let (w, h) = (40u16, 40u16);
    // A checkerboard of 0 and 20: every eight taps have range 20, so every filtered pixel changes.
    let pic = Pic::grey(w, h, |x, y| if (x + y) % 2 == 0 { 0 } else { 20 });
    let mut compositor = single(gpu, w, h, on());
    let mut mask = Mask::new(w, h);
    // 13 x 11 at an odd place: filtered horizontally in columns 9 + 4 ..= 21 - 4, vertically in
    // rows 7 + 4 ..= 17 - 4.
    let area = rect(9, 7, 22, 18);
    compositor.avc420(1, &pic.planes(), &[region(rect(0, 0, w, h), 100), region(area, 44)]).unwrap();
    mask.set(area, true);
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "13 x 11");
    let (stored, shown) = (surface(gpu, &compositor, 1), output(gpu, &compositor));
    let changed = |x: usize, y: usize| stored[(y * 40 + x) * 4] != shown[(y * 40 + x) * 4];
    for y in 0..40 {
        for x in 0..40 {
            let inside_h = (13..=17).contains(&x) && (7..18).contains(&y);
            let inside_v = (11..=13).contains(&y) && (9..22).contains(&x);
            assert_eq!(changed(x, y), inside_h || inside_v, "pixel ({x}, {y})");
        }
    }
}

#[test]
fn a_masked_area_at_the_surface_edges_and_of_odd_sizes_matches_the_reference() {
    let Some((_turn, gpu)) = gpu("a_masked_area_at_the_surface_edges_and_of_odd_sizes_matches_the_reference") else { return };
    let mut rng = Rng::new(7);
    let (w, h) = (37u16, 29u16);
    let pic = Pic::noisy(&mut rng, w, h, 120, 12);
    let mut compositor = single(gpu, w, h, on());
    let mut mask = Mask::new(w, h);
    // Touching the left and top edges, the right and bottom edges, crossing the surface, and a
    // strip narrower than nine pixels (never filtered across).
    let regions = [
        region(rect(0, 0, 13, 11), 44),
        region(rect(20, 15, w, h), 86),
        region(rect(30, 0, 60, 9), 72),
        region(rect(14, 20, 21, 28), 44),
    ];
    compositor.avc420(1, &pic.planes(), &[region(rect(0, 0, w, h), 100)]).unwrap();
    compositor.avc420(1, &pic.planes(), &regions).unwrap();
    for r in &regions {
        mask.set(r.rect, true);
    }
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "edges and odd sizes");
}

#[test]
fn adjacent_masked_rectangles_filter_as_one_area() {
    let Some((_turn, gpu)) = gpu("adjacent_masked_rectangles_filter_as_one_area") else { return };
    let mut rng = Rng::new(8);
    let (w, h) = (48u16, 32u16);
    let pic = Pic::noisy(&mut rng, w, h, 90, 10);
    let mut compositor = single(gpu, w, h, on());
    let mut mask = Mask::new(w, h);
    // Two 16 x 16 rectangles side by side, in two updates of two frames: the pixels next to the
    // shared edge are filtered with taps in both.
    let (a, b) = (rect(8, 8, 24, 24), rect(24, 8, 40, 24));
    compositor.avc420(1, &pic.planes(), &[region(a, 44)]).unwrap();
    mask.set(a, true);
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "first rectangle");
    compositor.avc420(1, &pic.planes(), &[region(b, 44)]).unwrap();
    mask.set(b, true);
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "second rectangle next to it");
    let (stored, shown) = (surface(gpu, &compositor, 1), output(gpu, &compositor));
    let i = (16 * usize::from(w) + 23) * 4;
    assert_ne!(stored[i..i + 3], shown[i..i + 3], "the pixel left of the shared edge is filtered across it");
}

#[test]
fn a_final_rectangle_over_part_of_a_coarse_area_shows_exact_pixels_there_and_smoothed_ones_elsewhere() {
    let Some((_turn, gpu)) = gpu("a_final_rectangle_over_part_of_a_coarse_area_shows_exact_pixels_there_and_smoothed_ones_elsewhere") else { return };
    let mut rng = Rng::new(9);
    let (w, h) = (64u16, 40u16);
    let coarse = Pic::noisy(&mut rng, w, h, 140, 14);
    let fine = Pic::noisy(&mut rng, w, h, 70, 14);
    let mut compositor = single(gpu, w, h, on());
    let mut plain = single(gpu, w, h, None);
    let mut mask = Mask::new(w, h);
    for c in [&mut compositor, &mut plain] {
        c.avc420(1, &coarse.planes(), &[region(rect(0, 0, w, h), 44)]).unwrap();
        c.end_frame();
    }
    mask.set(rect(0, 0, w, h), true);
    assert_reference(gpu, &compositor, &mask, "all coarse");
    let part = rect(20, 10, 45, 31);
    for c in [&mut compositor, &mut plain] {
        c.avc420(1, &fine.planes(), &[region(part, 100)]).unwrap();
        c.end_frame();
    }
    mask.set(part, false);
    assert_reference(gpu, &compositor, &mask, "part final");
    // The stored surface is what it is without smoothing.
    assert_same(&surface(gpu, &compositor, 1), &surface(gpu, &plain, 1), usize::from(w), "stored surface");
    let (stored, shown) = (surface(gpu, &compositor, 1), output(gpu, &compositor));
    for y in 10..31 {
        for x in 20..45 {
            let i = (y * usize::from(w) + x) * 4;
            assert_eq!(shown[i..i + 4], stored[i..i + 4], "final pixel ({x}, {y}) shown exactly");
        }
    }
    let i = (5 * usize::from(w) + 10) * 4;
    assert_ne!(shown[i..i + 3], stored[i..i + 3], "a coarse pixel away from it is still smoothed");
}

// ---------------------------------------------------------------------------------------------
// The mask's life cycle

#[test]
fn coarse_then_final_shows_the_unfiltered_surface() {
    let Some((_turn, gpu)) = gpu("coarse_then_final_shows_the_unfiltered_surface") else { return };
    let mut rng = Rng::new(10);
    let (w, h) = (40u16, 24u16);
    let pic = Pic::noisy(&mut rng, w, h, 100, 10);
    let mut compositor = single(gpu, w, h, on());
    let area = rect(4, 2, 36, 22);
    for quality in [44, 72, 86] {
        compositor.avc420(1, &pic.planes(), &[region(area, quality)]).unwrap();
        compositor.end_frame();
        assert_ne!(output(gpu, &compositor), surface(gpu, &compositor, 1), "quality {quality} is smoothed");
    }
    compositor.avc420(1, &pic.planes(), &[region(area, 100)]).unwrap();
    compositor.end_frame();
    assert_eq!(output(gpu, &compositor), surface(gpu, &compositor, 1), "the final picture is shown as it is");
    assert_eq!(compositor.smoothing_stats().masked_pixels, 0);
}

#[test]
fn fills_uploads_and_cache_pastes_clear_the_mask_and_copies_carry_it() {
    let Some((_turn, gpu)) = gpu("fills_uploads_and_cache_pastes_clear_the_mask_and_copies_carry_it") else { return };
    let mut rng = Rng::new(11);
    let (w, h) = (64u16, 48u16);
    let pic = Pic::noisy(&mut rng, w, h, 128, 12);
    let mut compositor = single(gpu, w, h, on());
    let mut mask = Mask::new(w, h);
    compositor.avc420(1, &pic.planes(), &[region(rect(0, 0, w, h), 44)]).unwrap();
    mask.set(rect(0, 0, w, h), true);
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "coarse");

    compositor.solid_fill(1, Color { r: 1, g: 2, b: 3 }, &[rect(2, 2, 14, 12)]).unwrap();
    mask.set(rect(2, 2, 14, 12), false);
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "after a fill");

    let data: Vec<u8> = (0..20 * 10 * 4).map(|_| rng.byte()).collect();
    compositor.upload_rgba(1, rect(40, 30, 60, 40), &data).unwrap();
    mask.set(rect(40, 30, 60, 40), false);
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "after an upload");

    // A copy of a part that is half coarse, half not, overlapping its source.
    compositor.surface_to_surface(1, rect(8, 6, 30, 26), 1, &[Point { x: 12, y: 10 }, Point { x: 50, y: 40 }]).unwrap();
    let copied: Vec<bool> = (6..26).flat_map(|y| (8..30).map(move |x| (x, y))).map(|(x, y)| mask.bits[y * 64 + x]).collect();
    for (px, py) in [(12usize, 10usize), (50, 40)] {
        for (i, bit) in copied.iter().enumerate() {
            let (x, y) = (px + i % 22, py + i / 22);
            if x < 64 && y < 48 {
                mask.bits[y * 64 + x] = *bit;
            }
        }
    }
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "after a copy within the surface");

    compositor.surface_to_cache(1, rect(30, 0, 50, 20), 3).unwrap();
    compositor.cache_to_surface(3, 1, &[Point { x: 0, y: 28 }]).unwrap();
    mask.set(rect(0, 28, 20, 48), false);
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "after a cache paste");

    // Alpha and invalidation leave the mask alone.
    compositor.write_alpha(1, rect(20, 20, 30, 30), &[255; 100]).unwrap();
    compositor.invalidate(1, rect(0, 0, 64, 48)).unwrap();
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "after alpha and invalidation");
}

#[test]
fn a_copy_to_another_surface_carries_the_mask_and_a_new_surface_has_none() {
    let Some((_turn, gpu)) = gpu("a_copy_to_another_surface_carries_the_mask_and_a_new_surface_has_none") else { return };
    let mut rng = Rng::new(12);
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    compositor.set_smoothing(on());
    compositor.reset(100, 40);
    compositor.create_surface(1, 40, 40).unwrap();
    compositor.create_surface(2, 50, 30).unwrap();
    compositor.map_surface(1, 0, 0).unwrap();
    compositor.map_surface(2, 45, 5).unwrap();
    let pic = Pic::noisy(&mut rng, 40, 40, 100, 12);
    compositor.avc420(1, &pic.planes(), &[region(rect(0, 0, 40, 40), 44)]).unwrap();
    compositor.surface_to_surface(1, rect(5, 5, 35, 25), 2, &[Point { x: 10, y: 5 }]).unwrap();
    compositor.end_frame();
    let mut first = Mask::new(40, 40);
    first.set(rect(0, 0, 40, 40), true);
    let mut second = Mask::new(50, 30);
    second.set(rect(10, 5, 40, 25), true);
    assert_eq!(compositor.smoothing_stats().masked_pixels, first.count() + second.count());
    let mut want = vec![0u8; 100 * 40 * 4];
    let one = reference(&surface(gpu, &compositor, 1), &first.bits, 40, 40, 36);
    let two = reference(&surface(gpu, &compositor, 2), &second.bits, 50, 30, 36);
    place(&mut want, 100, (0, 0), &one, 40);
    place(&mut want, 100, (45, 5), &two, 50);
    assert_same(&output(gpu, &compositor), &want, 100, "two surfaces");
    // Created again: no mask.
    compositor.create_surface(2, 50, 30).unwrap();
    compositor.map_surface(2, 45, 5).unwrap();
    compositor.end_frame();
    assert_eq!(compositor.smoothing_stats().masked_pixels, first.count());
}

#[test]
fn avc444_main_views_set_the_mask_and_chroma_alone_leaves_it() {
    let Some((_turn, gpu)) = gpu("avc444_main_views_set_the_mask_and_chroma_alone_leaves_it") else { return };
    let mut rng = Rng::new(13);
    let (w, h) = (48u16, 32u16);
    let mut compositor = single(gpu, w, h, on());
    let mut mask = Mask::new(w, h);
    let main = Pic::noisy(&mut rng, w, h, 110, 12);
    let aux = Pic::noisy(&mut rng, w, h, 128, 8);
    let coarse = [region(rect(0, 0, 32, 32), 44), region(rect(32, 0, 48, 32), 100)];
    fn view<'a>(pic: &'a Pic, regions: &'a [Region]) -> View<'a, Region> {
        View { picture: pic.planes(), regions }
    }
    compositor.avc444(1, Avc444Variant::V2, Some(view(&main, &coarse)), Some(view(&aux, &[region(rect(0, 0, w, h), 100)]))).unwrap();
    mask.set(rect(0, 0, 32, 32), true);
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "main view coarse on the left");
    // Chroma alone, final quality, over everything: the luma is still coarse.
    compositor.avc444(1, Avc444Variant::V2, None, Some(view(&aux, &[region(rect(0, 0, w, h), 100)]))).unwrap();
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "chroma alone");
    compositor.avc444(1, Avc444Variant::V2, Some(view(&main, &[region(rect(0, 0, 16, 32), 100)])), None).unwrap();
    mask.set(rect(0, 0, 16, 32), false);
    compositor.end_frame();
    assert_reference(gpu, &compositor, &mask, "main view final on part");
}

#[test]
fn without_smoothing_coarse_pictures_are_shown_as_they_are() {
    let Some((_turn, gpu)) = gpu("without_smoothing_coarse_pictures_are_shown_as_they_are") else { return };
    let mut rng = Rng::new(14);
    let (w, h) = (40u16, 30u16);
    let pic = Pic::noisy(&mut rng, w, h, 100, 10);
    let mut compositor = single(gpu, w, h, None);
    compositor.avc420(1, &pic.planes(), &[region(rect(0, 0, w, h), 44)]).unwrap();
    compositor.end_frame();
    assert_eq!(output(gpu, &compositor), surface(gpu, &compositor, 1));
    assert_eq!(compositor.smoothing_stats().masked_pixels, 0);
    // Turned on and off again: the mask goes with it.
    compositor.set_smoothing(on());
    compositor.avc420(1, &pic.planes(), &[region(rect(0, 0, w, h), 44)]).unwrap();
    compositor.end_frame();
    assert!(compositor.smoothing_stats().masked_pixels > 0);
    compositor.set_smoothing(None);
    compositor.invalidate(1, rect(0, 0, w, h)).unwrap();
    compositor.end_frame();
    assert_eq!(compositor.smoothing_stats().masked_pixels, 0);
    assert_eq!(output(gpu, &compositor), surface(gpu, &compositor, 1));
}

#[test]
fn the_debug_tint_marks_masked_pixels() {
    let Some((_turn, gpu)) = gpu("the_debug_tint_marks_masked_pixels") else { return };
    let mut rng = Rng::new(15);
    let (w, h) = (32u16, 24u16);
    let pic = Pic::noisy(&mut rng, w, h, 100, 10);
    let mut compositor = single(gpu, w, h, Some(Smoothing { debug: true, ..Smoothing::default() }));
    let mut mask = Mask::new(w, h);
    compositor.avc420(1, &pic.planes(), &[region(rect(3, 4, 25, 20), 72)]).unwrap();
    mask.set(rect(3, 4, 25, 20), true);
    compositor.end_frame();
    let mut want = reference(&surface(gpu, &compositor, 1), &mask.bits, 32, 24, 36);
    tint(&mut want, &mask.bits);
    assert_same(&output(gpu, &compositor), &want, 32, "tinted");
}

#[test]
fn a_scaled_mapping_shows_the_smoothed_surface_scaled() {
    let Some((_turn, gpu)) = gpu("a_scaled_mapping_shows_the_smoothed_surface_scaled") else { return };
    let mut rng = Rng::new(16);
    let (w, h) = (40u16, 30u16);
    let (tw, th) = (57u32, 23u32);
    let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
    compositor.set_smoothing(on());
    compositor.reset(64, 32);
    compositor.create_surface(1, w, h).unwrap();
    compositor.map_surface_scaled(1, 3, 2, tw, th).unwrap();
    let pic = Pic::noisy(&mut rng, w, h, 100, 10);
    let mut mask = Mask::new(w, h);
    compositor.avc420(1, &pic.planes(), &[region(rect(0, 0, w, h), 100), region(rect(5, 3, 33, 27), 44)]).unwrap();
    mask.set(rect(5, 3, 33, 27), true);
    compositor.end_frame();
    // A small change later: only its neighbourhood is drawn again.
    compositor.avc420(1, &pic.planes(), &[region(rect(18, 12, 21, 15), 100)]).unwrap();
    mask.set(rect(18, 12, 21, 15), false);
    compositor.end_frame();
    let shown = reference(&surface(gpu, &compositor, 1), &mask.bits, 40, 30, 36);
    let mut want = vec![0u8; 64 * 32 * 4];
    for y in 2..(2 + th as usize).min(32) {
        for x in 3..(3 + tw as usize).min(64) {
            let sx = (x - 3) * usize::from(w) / tw as usize;
            let sy = (y - 2) * usize::from(h) / th as usize;
            let from = (sy * usize::from(w) + sx) * 4;
            want[(y * 64 + x) * 4..(y * 64 + x) * 4 + 4].copy_from_slice(&shown[from..from + 4]);
        }
    }
    assert_same(&output(gpu, &compositor), &want, 64, "scaled");
}

// ---------------------------------------------------------------------------------------------
// Random sequences

/// Two surfaces side by side in the output (not overlapping), random commands with random
/// qualities in random frames; after every frame the output equals the reference over the stored
/// surfaces and the expected masks, and the stored surfaces equal a compositor's without
/// smoothing.
fn check_random(gpu: &Gpu, seed: u64) {
    let mut rng = Rng::new(seed);
    let surfaces = [(1u16, 45u16, 37u16, (0usize, 0usize)), (2, 30, 22, (50, 6))];
    let (ow, oh) = (82u16, 40u16);
    let mut smooth = Compositor::new(&gpu.device, &gpu.queue);
    smooth.set_smoothing(on());
    let mut plain = Compositor::new(&gpu.device, &gpu.queue);
    let mut masks: Vec<Mask> = surfaces.iter().map(|&(_, w, h, _)| Mask::new(w, h)).collect();
    for c in [&mut smooth, &mut plain] {
        c.reset(ow, oh);
        for &(id, w, h, (x, y)) in &surfaces {
            c.create_surface(id, w, h).unwrap();
            c.map_surface(id, x as u32, y as u32).unwrap();
        }
    }
    let any_rect = |rng: &mut Rng, w: u16, h: u16| {
        let l = rng.below(u32::from(w)) as u16;
        let t = rng.below(u32::from(h)) as u16;
        let r = l + 1 + rng.below(u32::from(w - l) + 6) as u16;
        let b = t + 1 + rng.below(u32::from(h - t) + 6) as u16;
        rect(l, t, r, b)
    };
    for step in 0..40 {
        let which = rng.below(2) as usize;
        let (id, w, h, _) = surfaces[which];
        match rng.below(10) {
            0..=4 => {
                let (pw, ph) = (w.next_multiple_of(16), h.next_multiple_of(16));
                let amplitude = [3u8, 12, 20, 60][rng.below(4) as usize];
                let base = 60 + rng.below(120) as u8;
                let pic = Pic::noisy(&mut rng, pw, ph, base, amplitude);
                let regions: Vec<Region> = (0..1 + rng.below(3))
                    .map(|_| region(any_rect(&mut rng, w, h), [44, 72, 86, 100][rng.below(4) as usize]))
                    .collect();
                for c in [&mut smooth, &mut plain] {
                    c.avc420(id, &pic.planes(), &regions).unwrap();
                }
                for r in &regions {
                    masks[which].set(r.rect, r.quality < 100);
                }
            }
            5 => {
                let r = any_rect(&mut rng, w, h);
                let color = Color { r: rng.byte(), g: rng.byte(), b: rng.byte() };
                for c in [&mut smooth, &mut plain] {
                    c.solid_fill(id, color, &[r]).unwrap();
                }
                masks[which].set(r, false);
            }
            6 => {
                let r = any_rect(&mut rng, w, h);
                let len = usize::from(r.right - r.left) * usize::from(r.bottom - r.top) * 4;
                let data: Vec<u8> = (0..len).map(|_| rng.byte()).collect();
                for c in [&mut smooth, &mut plain] {
                    c.upload_rgba(id, r, &data).unwrap();
                }
                masks[which].set(r, false);
            }
            _ => {
                // A copy, within the surface or to the other one.
                let to = rng.below(2) as usize;
                let (dst, dw, dh, _) = surfaces[to];
                let r = any_rect(&mut rng, w, h);
                let p = Point { x: rng.below(u32::from(dw)) as u16, y: rng.below(u32::from(dh)) as u16 };
                for c in [&mut smooth, &mut plain] {
                    c.surface_to_surface(id, r, dst, &[p]).unwrap();
                }
                let (l, t, rr, b) = masks[which].clipped(r);
                let src = &masks[which];
                let tile: Vec<bool> = (t..b).flat_map(|y| (l..rr).map(move |x| src.bits[y * src.width + x])).collect();
                let cols = rr - l;
                let dst_mask = &mut masks[to];
                for (i, bit) in tile.iter().enumerate() {
                    let (x, y) = (usize::from(p.x) + i % cols, usize::from(p.y) + i / cols);
                    if x < dst_mask.width && y < dst_mask.height {
                        dst_mask.bits[y * dst_mask.width + x] = *bit;
                    }
                }
            }
        }
        if rng.below(3) == 0 {
            continue;
        }
        smooth.end_frame();
        plain.end_frame();
        let context = format!("{}: seed {seed} step {step}", gpu.name);
        let mut want = vec![0u8; usize::from(ow) * usize::from(oh) * 4];
        for (&(id, w, _, origin), mask) in surfaces.iter().zip(&masks) {
            let stored = surface(gpu, &smooth, id);
            assert_same(&stored, &surface(gpu, &plain, id), usize::from(w), &format!("{context}: stored surface {id}"));
            let shown = reference(&stored, &mask.bits, mask.width, mask.height, 36);
            place(&mut want, usize::from(ow), origin, &shown, mask.width);
        }
        assert_same(&output(gpu, &smooth), &want, usize::from(ow), &context);
        let count: u64 = masks.iter().map(Mask::count).sum();
        assert_eq!(smooth.smoothing_stats().masked_pixels, count, "{context}: masked pixels");
    }
}

#[test]
fn random_sequences_match_the_reference() {
    let Some((_turn, gpu)) = gpu("random_sequences_match_the_reference") else { return };
    for seed in 1..=5 {
        check_random(gpu, seed);
    }
}

#[test]
fn smoothing_exact_on_every_hardware_adapter() {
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
        check_random(&gpu, 100);
        check_random(&gpu, 101);
        tested += 1;
    }
    if tested == 0 {
        println!("SKIPPED smoothing_exact_on_every_hardware_adapter: no hardware adapter");
    }
}
