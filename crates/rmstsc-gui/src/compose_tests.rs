//! GPU composition against IronRDP's own compositor: the same graphics pipeline PDUs go into two
//! IronRDP pipelines, one composing on the CPU as without `--gpu-compose`, one in external
//! composition through the session's adapter into [`GpuSink`]. After every frame the texture the
//! window would show must equal, byte for byte, the output IronRDP's compositor drained.
//!
//! The PDUs are random but reproducible (each failure names its seed): every surface command,
//! uncompressed pixels (some shorter than their rectangle), alpha, AVC420 with and without region
//! rectangles, AVC444 and AVC444v2 with each LC value, scaled mappings, surfaces deleted and
//! created again, and resets to another size. A fake decoder returns known YUV planes.
//!
//! The colour channels must be equal; alpha is not compared. Neither the window nor the session's
//! framebuffer shows it (the renderer ignores it, the framebuffer is `0x00RRGGBB`), and no colour
//! the compositor computes depends on it. It can differ: IronRDP's compositor makes a surface opaque
//! on its first Alpha command even when the command's rectangle misses the surface, and in external
//! composition such a command reaches no handler, so the sink never hears of it.
//!
//! Like `rmstsc-render`'s compositor tests, they run on a software adapter (WARP, llvmpipe or
//! lavapipe) and print `SKIPPED` without one, unless `RMSTSC_REQUIRE_GPU_ADAPTER` is set (as in CI);
//! `equal_on_every_hardware_adapter` repeats them on each hardware adapter found.
#![allow(clippy::unwrap_used)]

use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use ironrdp_dvc::DvcProcessor as _;
use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{
    Avc420BitmapStream, Avc420Region, Avc444BitmapStream, CacheToSurfacePdu, CapabilitiesConfirmPdu, CapabilitiesV107Flags,
    CapabilitySet, Codec1Type, Color, CreateSurfacePdu, DeleteSurfacePdu, Encoding, EndFramePdu, EvictCacheEntryPdu, GfxPdu,
    MapSurfaceToOutputPdu, MapSurfaceToScaledOutputPdu, PixelFormat, Point, QuantQuality, ResetGraphicsPdu, SolidFillPdu,
    StartFramePdu, SurfaceToCachePdu, SurfaceToSurfacePdu, Timestamp, WireToSurface1Pdu, encode_avc420_bitmap_stream,
};
use ironrdp_graphics::zgfx::wrap_uncompressed;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::ironrdp_core::encode_vec;

use super::{ComposedOutput, GpuSink, Shown};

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

fn software_gpu() -> Result<Gpu, String> {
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
    match SHARED.get_or_init(software_gpu) {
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

/// Reads an RGBA8 texture back, rows tightly packed.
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

// ---------------------------------------------------------------------------------------------
// Inputs

/// xorshift64*, so every failure names a reproducible seed.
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

/// A decoder returning known planes: the H.264 data is a seed and the picture's size; luma and
/// chroma are random, with values around the clamps and the reverse filter's threshold.
struct PlanesDecoder;

fn h264_data(seed: u8, width: u16, height: u16) -> Vec<u8> {
    let [w0, w1] = width.to_le_bytes();
    let [h0, h1] = height.to_le_bytes();
    vec![seed, w0, w1, h0, h1]
}

fn planes(data: &[u8]) -> DecoderResult<Yuv420Frame> {
    let [seed, w0, w1, h0, h1] = data else { return Err(DecoderError::msg("not test data")) };
    let (width, height) = (u16::from_le_bytes([*w0, *w1]), u16::from_le_bytes([*h0, *h1]));
    let mut rng = Rng::new(u64::from(*seed) + 1000);
    let (w, h) = (usize::from(width), usize::from(height));
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let y: Vec<u8> = (0..w * h).map(|_| { let any = rng.byte(); rng.pick(&[0, 255, 16, 235, any, any]) }).collect();
    let mut chroma = || -> Vec<u8> {
        (0..cw * ch).map(|_| { let any = rng.byte(); rng.pick(&[128, 137, 138, 139, 119, 118, 117, 0, 255, any, any]) }).collect()
    };
    let (u, v) = (chroma(), chroma());
    Yuv420Frame::new(width, height, y, w, u, v, cw)
}

impl H264Decoder for PlanesDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        Ok(planes(data)?.to_rgba())
    }
    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        planes(data)
    }
    fn supports_yuv420(&self) -> bool {
        true
    }
}

/// The built-in compositor's handler needs nothing.
struct Nothing;
impl GraphicsPipelineHandler for Nothing {}

fn r(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
    ExclusiveRectangle { left, top, right, bottom }
}

/// A rectangle for a `w` x `h` surface, ordered (the pipeline refuses others in some commands):
/// inside, touching or crossing the edges, single pixels, odd-aligned strips, whole, or empty.
fn rect_in(rng: &mut Rng, w: u16, h: u16) -> ExclusiveRectangle {
    let any = |rng: &mut Rng, n: u16| rng.below(u32::from(n) + 1) as u16;
    match rng.below(7) {
        0 | 1 => {
            let (l, t) = (any(rng, w - 1), any(rng, h - 1));
            r(l, t, l + 1 + any(rng, w - 1 - l), t + 1 + any(rng, h - 1 - t))
        }
        2 => {
            let (l, t) = (any(rng, w), any(rng, h));
            r(l, t, w + 1 + any(rng, 12), h + 1 + any(rng, 12))
        }
        3 => {
            let (l, t) = (any(rng, w - 1), any(rng, h - 1));
            r(l, t, l + 1, t + 1)
        }
        4 => {
            let (l, t) = (any(rng, w - 1) | 1, any(rng, h - 1) | 1);
            r(l, t, (l + 2 + any(rng, 7)) | 1, (t + 2 + any(rng, 7)) | 1)
        }
        5 => r(0, 0, w, h),
        _ => {
            let (l, t) = (any(rng, w), any(rng, h));
            r(l, t, l, t + any(rng, 3))
        }
    }
}

fn point_in(rng: &mut Rng, w: u16, h: u16) -> Point {
    Point { x: rng.below(u32::from(w) + 6) as u16, y: rng.below(u32::from(h) + 6) as u16 }
}

fn wire(surface_id: u16, codec_id: Codec1Type, destination_rectangle: ExclusiveRectangle, bitmap_data: Vec<u8>) -> GfxPdu {
    GfxPdu::WireToSurface1(WireToSurface1Pdu { surface_id, codec_id, pixel_format: PixelFormat::XRgb, destination_rectangle, bitmap_data })
}

fn quality(n: usize) -> Vec<QuantQuality> {
    vec![QuantQuality { quantization_parameter: 22, progressive: false, quality: 100 }; n]
}

/// The pictures of a surface: its size padded to whole macroblocks, as decoders deliver them.
fn picture_size((w, h): (u16, u16)) -> (u16, u16) {
    (w.next_multiple_of(16), h.next_multiple_of(16))
}

/// One random graphics command for one of `surfaces` (id, width, height).
fn command(rng: &mut Rng, surfaces: &[(u16, u16, u16)], tags: &mut u8) -> GfxPdu {
    let (id, w, h) = surfaces[rng.below(surfaces.len() as u32) as usize];
    let mut tag = || {
        *tags = tags.wrapping_add(1);
        *tags
    };
    match rng.below(13) {
        0 | 1 => {
            let rects = (0..1 + rng.below(3)).map(|_| rect_in(rng, w, h)).collect();
            let fill_pixel = Color { b: rng.byte(), g: rng.byte(), r: rng.byte(), xa: 0 };
            GfxPdu::SolidFill(SolidFillPdu { surface_id: id, fill_pixel, rectangles: rects })
        }
        2 => {
            let dest = rect_in(rng, w, h);
            let mut len = usize::from(dest.right - dest.left) * usize::from(dest.bottom - dest.top) * 4;
            if rng.below(4) == 0 {
                // Shorter than its rectangle: IronRDP paints the rows the data covers.
                len = rng.below(len as u32 + 1) as usize & !3;
            }
            wire(id, Codec1Type::Uncompressed, dest, (0..len).map(|_| rng.byte()).collect())
        }
        3 => {
            let (dst, dw, dh) = surfaces[rng.below(surfaces.len() as u32) as usize];
            let points = (0..1 + rng.below(3)).map(|_| point_in(rng, dw, dh)).collect();
            GfxPdu::SurfaceToSurface(SurfaceToSurfacePdu { source_surface_id: id, destination_surface_id: dst, source_rectangle: rect_in(rng, w, h), destination_points: points })
        }
        4 => GfxPdu::SurfaceToCache(SurfaceToCachePdu { surface_id: id, cache_key: rng.next(), cache_slot: 1 + rng.below(4) as u16, source_rectangle: rect_in(rng, w, h) }),
        5 => {
            let points = (0..1 + rng.below(3)).map(|_| point_in(rng, w, h)).collect();
            GfxPdu::CacheToSurface(CacheToSurfacePdu { cache_slot: 1 + rng.below(5) as u16, surface_id: id, destination_points: points })
        }
        6 => GfxPdu::EvictCacheEntry(EvictCacheEntryPdu { cache_slot: 1 + rng.below(5) as u16 }),
        7 => {
            let dest = rect_in(rng, w, h);
            let n = usize::from(dest.right - dest.left) * usize::from(dest.bottom - dest.top);
            let values: Vec<u8> = (0..n).map(|_| rng.pick(&[0, 255, 128, 7])).collect();
            wire(id, Codec1Type::Alpha, dest, ironrdp_graphics::alpha::encode(&values))
        }
        8 | 9 => {
            // AVC420 with regions, some crossing the surface's and the picture's edges.
            let (pw, ph) = picture_size((w, h));
            let regions: Vec<Avc420Region> = (0..1 + rng.below(4))
                .map(|_| {
                    let rect = rect_in(rng, w, h);
                    Avc420Region { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom, quantization_parameter: 22, quality: 100 }
                })
                .collect();
            wire(id, Codec1Type::Avc420, r(0, 0, w, h), encode_avc420_bitmap_stream(&regions, &h264_data(tag(), pw, ph)))
        }
        10 => {
            // AVC420 without regions: the destination, anywhere, from the picture's corner. The
            // picture is at least the destination's size, as the pipeline requires.
            let dest = rect_in(rng, w, h);
            let (dw, dh) = (dest.right - dest.left, dest.bottom - dest.top);
            let picture = (dw.max(1).next_multiple_of(16), dh.max(1).next_multiple_of(16));
            wire(id, Codec1Type::Avc420, dest, encode_avc420_bitmap_stream(&[], &h264_data(tag(), picture.0, picture.1)))
        }
        _ => {
            // AVC444 or AVC444v2, LC 0, 1 or 2.
            let codec = rng.pick(&[Codec1Type::Avc444, Codec1Type::Avc444v2]);
            let encoding = rng.pick(&[Encoding::LUMA_AND_CHROMA, Encoding::LUMA_AND_CHROMA, Encoding::LUMA, Encoding::CHROMA]);
            let (pw, ph) = picture_size((w, h));
            let rects = |rng: &mut Rng| -> Vec<ExclusiveRectangle> { (0..1 + rng.below(3)).map(|_| rect_in(rng, w, h)).collect() };
            let (rects1, rects2) = (rects(rng), rects(rng));
            let (data1, data2) = (h264_data(tag(), pw, ph), h264_data(tag(), pw, ph));
            let stream = Avc444BitmapStream {
                encoding,
                stream1: Avc420BitmapStream { quant_qual_vals: quality(rects1.len()), rectangles: rects1, data: &data1 },
                stream2: (encoding == Encoding::LUMA_AND_CHROMA).then(|| Avc420BitmapStream {
                    quant_qual_vals: quality(rects2.len()),
                    rectangles: rects2.clone(),
                    data: &data2,
                }),
            };
            wire(id, codec, r(0, 0, w, h), encode_vec(&stream).unwrap())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The two pipelines

fn send(client: &mut GraphicsPipelineClient, pdus: &[GfxPdu]) {
    let mut payload = Vec::new();
    for pdu in pdus {
        payload.extend(encode_vec(pdu).unwrap());
    }
    client.process(0, &wrap_uncompressed(&payload)).expect("the pipeline takes the PDUs");
}

/// IronRDP's built-in compositor and the output it drained, as the session's framebuffer holds
/// it (before a reset's size is known: empty).
struct Reference {
    client: GraphicsPipelineClient,
    width: usize,
    pixels: Vec<u8>,
}

impl Reference {
    fn send(&mut self, pdus: &[GfxPdu]) {
        send(&mut self.client, pdus);
        if let Some((w, h)) = self.client.take_output_reset() {
            self.width = usize::from(w);
            self.pixels = vec![0; usize::from(w) * usize::from(h) * 4];
        }
        for update in self.client.drain_output() {
            let region = update.region;
            let row = usize::from(region.right - region.left) * 4;
            for (i, source) in update.data.chunks_exact(row).enumerate() {
                let start = ((usize::from(region.top) + i) * self.width + usize::from(region.left)) * 4;
                self.pixels[start..start + row].copy_from_slice(source);
            }
        }
    }
}

fn confirm() -> GfxPdu {
    GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::empty() }))
}

fn reset(width: u16, height: u16) -> GfxPdu {
    GfxPdu::ResetGraphics(ResetGraphicsPdu { width: u32::from(width), height: u32::from(height), monitors: vec![] })
}

fn create(surface_id: u16, width: u16, height: u16) -> GfxPdu {
    GfxPdu::CreateSurface(CreateSurfacePdu { surface_id, width, height, pixel_format: PixelFormat::XRgb })
}

fn map(surface_id: u16, x: u32, y: u32) -> GfxPdu {
    GfxPdu::MapSurfaceToOutput(MapSurfaceToOutputPdu { surface_id, output_origin_x: x, output_origin_y: y })
}

fn map_scaled(surface_id: u16, x: u32, y: u32, target_width: u32, target_height: u32) -> GfxPdu {
    GfxPdu::MapSurfaceToScaledOutput(MapSurfaceToScaledOutputPdu { surface_id, output_origin_x: x, output_origin_y: y, target_width, target_height })
}

fn frame(id: u32, commands: Vec<GfxPdu>) -> Vec<GfxPdu> {
    let start = GfxPdu::StartFrame(StartFramePdu { timestamp: Timestamp { milliseconds: 0, seconds: 0, minutes: 0, hours: 0 }, frame_id: id });
    std::iter::once(start).chain(commands).chain([GfxPdu::EndFrame(EndFramePdu { frame_id: id })]).collect()
}

/// Asserts two RGBA pictures have equal colours, naming the first differing pixel.
fn assert_same(got: &[u8], want: &[u8], width: usize, context: &str) {
    assert_eq!(got.len(), want.len(), "{context}: sizes differ");
    let mut differing = 0;
    let mut max = 0u8;
    let mut first = None;
    for (i, (g, w)) in got.as_chunks::<4>().0.iter().zip(want.as_chunks::<4>().0).enumerate() {
        let d = g[..3].iter().zip(&w[..3]).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        if d > 0 {
            differing += 1;
            max = max.max(d);
            first.get_or_insert((i % width, i / width, g.to_vec(), w.to_vec()));
        }
    }
    assert!(differing == 0, "{context}: {differing} pixels differ, max channel difference {max}, first (x, y, got, want) {first:?}");
}

/// Runs a random session of `seed` through both pipelines, comparing after every frame.
fn check_equal(gpu: &Gpu, seed: u64) {
    check_equal_with(gpu, seed, None);
}

/// [`check_equal`] with the sink's smoothing set; the random sessions send only final qualities.
fn check_equal_with(gpu: &Gpu, seed: u64, smoothing: Option<rmstsc_render::compositor::Smoothing>) {
    let mut rng = Rng::new(seed);
    let mut reference = Reference {
        client: GraphicsPipelineClient::new(Box::new(Nothing), Some(Box::new(PlanesDecoder))),
        width: 0,
        pixels: Vec::new(),
    };
    let output = ComposedOutput::default();
    let mut sink = GpuSink::new(&gpu.device, &gpu.queue, output.clone(), false);
    sink.set_smoothing(smoothing);
    let mut composed = GraphicsPipelineClient::new(rmstsc_session::test_support::graphics_handler(Box::new(sink)), Some(Box::new(PlanesDecoder)))
        .with_external_composition();
    reference.client.start(0).unwrap();
    composed.start(0).unwrap();
    fn both(reference: &mut Reference, composed: &mut GraphicsPipelineClient, pdus: &[GfxPdu]) {
        reference.send(pdus);
        send(composed, pdus);
    }

    let mut shown = Shown::default();
    let mut texture: Option<wgpu::Texture> = None;
    let mut frame_id = 0;
    let mut tags = 0u8;
    // Two output sizes in turn; each time surfaces of odd and even sizes, one mapped 1:1 at an
    // offset (partly off the output), one scaled.
    for (round, (ow, oh)) in [(96u16, 72u16), (70, 41)].into_iter().enumerate() {
        let surfaces = [(1u16, 80u16, 60u16), (2, 33, 21), (3, 17, 30)];
        let mut setup = vec![];
        if round == 0 {
            setup.push(confirm());
        }
        setup.push(reset(ow, oh));
        for (id, w, h) in surfaces {
            setup.push(create(id, w, h));
        }
        setup.extend([map(1, 8, 6), map_scaled(2, 50, 40, 40, 25), map_scaled(3, 3, 30, 11, 50)]);
        both(&mut reference, &mut composed, &setup);
        for step in 0..14 {
            let mut commands: Vec<GfxPdu> = (0..1 + rng.below(9)).map(|_| command(&mut rng, &surfaces, &mut tags)).collect();
            match step {
                // A surface deleted and created again: forgets its pixels and its AVC444 picture.
                5 => commands.extend([GfxPdu::DeleteSurface(DeleteSurfacePdu { surface_id: 3 }), create(3, 17, 30), map(3, 60, 2)]),
                // Mapped somewhere else, scaled the other way.
                9 => commands.push(map_scaled(1, 2, 1, 61, 77)),
                _ => {}
            }
            frame_id += 1;
            both(&mut reference, &mut composed, &frame(frame_id, commands));
            // What the window does: take the news, show a new texture.
            let news = output.take_news(&mut shown);
            if let Some(new) = news.show {
                texture = Some(new);
            }
            assert!(shown.composing, "seed {seed}: the composed output is shown after a frame");
            assert_eq!(news.frames, 1, "seed {seed}: one frame announced per frame");
            let texture = texture.as_ref().expect("a texture after the first frame");
            assert_eq!((texture.width(), texture.height()), (u32::from(ow), u32::from(oh)));
            let context = format!("{}: seed {seed} round {round} step {step}", gpu.name);
            assert_same(&read_texture(gpu, texture), &reference.pixels, usize::from(ow), &context);
        }
    }
}

#[test]
fn the_gpu_composes_exactly_what_ironrdps_compositor_composes() {
    let Some((_turn, gpu)) = gpu("the_gpu_composes_exactly_what_ironrdps_compositor_composes") else { return };
    for seed in 1..=6 {
        check_equal(gpu, seed);
    }
}

#[test]
fn with_smoothing_on_final_pictures_compose_exactly_as_ironrdp() {
    let Some((_turn, gpu)) = gpu("with_smoothing_on_final_pictures_compose_exactly_as_ironrdp") else { return };
    for seed in 7..=8 {
        check_equal_with(gpu, seed, Some(rmstsc_render::compositor::Smoothing::default()));
    }
}

/// Coarse AVC420 regions through IronRDP's pipeline and the adapter: with smoothing the output
/// differs from IronRDP's where the picture is coarse, and equals it once the final picture came.
#[test]
fn coarse_regions_are_smoothed_until_the_final_picture() {
    let Some((_turn, gpu)) = gpu("coarse_regions_are_smoothed_until_the_final_picture") else { return };
    let (w, h) = (64u16, 48u16);
    let mut reference = Reference {
        client: GraphicsPipelineClient::new(Box::new(Nothing), Some(Box::new(SmoothDecoder))),
        width: 0,
        pixels: Vec::new(),
    };
    let output = ComposedOutput::default();
    let mut sink = GpuSink::new(&gpu.device, &gpu.queue, output.clone(), false);
    sink.set_smoothing(Some(rmstsc_render::compositor::Smoothing::default()));
    let mut composed = GraphicsPipelineClient::new(rmstsc_session::test_support::graphics_handler(Box::new(sink)), Some(Box::new(SmoothDecoder)))
        .with_external_composition();
    reference.client.start(0).unwrap();
    composed.start(0).unwrap();
    let setup = [confirm(), reset(w, h), create(1, w, h), map(1, 0, 0)];
    reference.send(&setup);
    send(&mut composed, &setup);
    let mut shown = Shown::default();
    let mut texture = None;
    for (id, quality) in [(1u32, 44u8), (2, 86), (3, 100)] {
        let region = Avc420Region { left: 0, top: 0, right: w, bottom: h, quantization_parameter: 22, quality };
        let pdu = wire(1, Codec1Type::Avc420, r(0, 0, w, h), encode_avc420_bitmap_stream(&[region], &h264_data(9, w, h)));
        let pdus = frame(id, vec![pdu]);
        reference.send(&pdus);
        send(&mut composed, &pdus);
        if let Some(new) = output.take_news(&mut shown).show {
            texture = Some(new);
        }
        let got = read_texture(gpu, texture.as_ref().unwrap());
        let differing = got.as_chunks::<4>().0.iter().zip(reference.pixels.as_chunks::<4>().0).filter(|(a, b)| a[..3] != b[..3]).count();
        if quality < 100 {
            assert!(differing > 100, "quality {quality}: smoothed ({differing} pixels differ)");
        } else {
            assert_eq!(differing, 0, "the final picture is shown as IronRDP shows it");
        }
    }
}

/// A decoder returning gentle gradients with a little noise (the content smoothing averages).
struct SmoothDecoder;

impl H264Decoder for SmoothDecoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        Ok(H264Decoder::decode_yuv420(self, data)?.to_rgba())
    }
    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let [seed, w0, w1, h0, h1] = data else { return Err(DecoderError::msg("not test data")) };
        let (width, height) = (u16::from_le_bytes([*w0, *w1]), u16::from_le_bytes([*h0, *h1]));
        let mut rng = Rng::new(u64::from(*seed));
        let (w, h) = (usize::from(width), usize::from(height));
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let y = (0..w * h).map(|i| (60 + (i % w) + (i / w) + rng.below(6) as usize) as u8).collect();
        let chroma = |rng: &mut Rng| -> Vec<u8> { (0..cw * ch).map(|_| 126 + rng.below(5) as u8).collect() };
        let (u, v) = (chroma(&mut rng), chroma(&mut rng));
        Yuv420Frame::new(width, height, y, w, u, v, cw)
    }
    fn supports_yuv420(&self) -> bool {
        true
    }
}

#[test]
fn a_new_connection_keeps_the_old_picture_until_its_first_frame() {
    let Some((_turn, gpu)) = gpu("a_new_connection_keeps_the_old_picture_until_its_first_frame") else { return };
    let output = ComposedOutput::default();
    let mut shown = Shown::default();
    let mut first = GpuSink::new(&gpu.device, &gpu.queue, output.clone(), false);
    let news = output.take_news(&mut shown);
    assert!(news.show.is_none() && !shown.composing, "nothing composed yet: the framebuffer shows");
    use rmstsc_session::GraphicsSink as _;
    first.reset(16, 8);
    // Not published before a frame was drawn into it.
    assert!(output.take_news(&mut shown).show.is_none());
    first.start_frame();
    first.end_frame();
    let news = output.take_news(&mut shown);
    let texture = news.show.expect("the new output, after its first frame");
    assert!(shown.composing && news.frames == 1);
    first.start_frame();
    first.end_frame();
    let news = output.take_news(&mut shown);
    assert!(news.show.is_none() && news.frames == 1, "same texture, one more frame");
    // A reconnect: the window goes back to the framebuffer, which keeps the old picture shown
    // until something new arrives.
    let mut second = GpuSink::new(&gpu.device, &gpu.queue, output.clone(), false);
    drop(first);
    let news = output.take_news(&mut shown);
    assert!(news.show.is_none() && !shown.composing);
    second.reset(16, 8);
    second.end_frame();
    let news = output.take_news(&mut shown);
    assert!(news.show.is_some_and(|t| t != texture), "a new texture for the new connection");
    assert!(shown.composing);
}

#[test]
fn refused_commands_and_gpu_errors_do_not_panic() {
    let Some((_turn, gpu)) = gpu("refused_commands_and_gpu_errors_do_not_panic") else { return };
    use rmstsc_session::GraphicsSink as _;
    use rmstsc_session::graphics::{Color as SinkColor, Rect};
    let output = ComposedOutput::default();
    let mut sink = GpuSink::new(&gpu.device, &gpu.queue, output.clone(), false);
    sink.reset(8, 8);
    // Unknown surfaces and short data are refused and logged, as IronRDP ignores them.
    sink.solid_fill(9, SinkColor { r: 1, g: 2, b: 3 }, &[Rect { left: 0, top: 0, right: 2, bottom: 2 }]);
    sink.create_surface(1, 8, 8);
    sink.upload_rgba(1, Rect { left: 0, top: 0, right: 2, bottom: 2 }, &[0; 3]);
    sink.end_frame();
    assert!(!sink.failed, "refusals are not GPU errors");
    // A surface beyond the device's textures is refused before any GPU call.
    sink.create_surface(2, u16::MAX, 1);
    assert!(!sink.failed);
    let mut shown = Shown::default();
    assert!(output.take_news(&mut shown).show.is_some());
}

/// The equivalence on every hardware adapter of the machine; software adapters are covered above.
#[test]
fn equal_on_every_hardware_adapter() {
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
        check_equal(&gpu, 100);
        check_equal(&gpu, 101);
        tested += 1;
    }
    if tested == 0 {
        println!("SKIPPED equal_on_every_hardware_adapter: no hardware adapter");
    }
}

/// Real H.264 through the whole path on DirectX 12: the Windows decoder keeps its pictures on the
/// GPU (shared textures and fence), the session's adapter passes them on, the sink opens them and
/// the compositor converts them. The output must equal that of the same stream decoded on the CPU
/// and composed from planes, after every frame, for AVC420 and for AVC444v2 pairs of pictures.
/// Skipped without a DirectX 12 hardware adapter with NV12 textures whose GPU decodes H.264.
#[cfg(windows)]
mod gpu_pictures {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ironrdp_egfx::decode::DecodedPicture;
    use ironrdp_egfx_native::test_support::encode_test_stream;
    use ironrdp_egfx_native::{AdapterLuid, HardwareDecode, MediaFoundationH264Decoder, MediaFoundationOptions, PictureOutput, YuvMatrix};

    use super::*;

    /// A wgpu device on a DirectX 12 hardware adapter with NV12 textures, as the window opens it
    /// for `--gpu-compose --gpu-decode`.
    fn dx12_gpu() -> Option<Gpu> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::DX12;
        let instance = wgpu::Instance::new(descriptor);
        let options = wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::HighPerformance, ..Default::default() };
        let adapter = pollster::block_on(instance.request_adapter(&options)).ok()?;
        let nv12 = wgpu::Features::TEXTURE_FORMAT_NV12;
        if adapter.get_info().device_type == wgpu::DeviceType::Cpu || !adapter.features().contains(nv12) {
            return None;
        }
        let descriptor = wgpu::DeviceDescriptor { required_features: nv12, ..Default::default() };
        let (device, queue) = pollster::block_on(adapter.request_device(&descriptor)).ok()?;
        let info = adapter.get_info();
        Some(Gpu { device, queue, name: format!("{} ({:?})", info.name, info.backend) })
    }

    /// Counts the decoder's pictures that stayed on the GPU and those that came as planes.
    struct Counting {
        inner: Box<dyn H264Decoder>,
        on_gpu: Arc<AtomicUsize>,
        planes: Arc<AtomicUsize>,
    }

    impl H264Decoder for Counting {
        fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
            self.inner.decode(data)
        }
        fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
            self.planes.fetch_add(1, Ordering::SeqCst);
            self.inner.decode_yuv420(data)
        }
        fn decode_yuv420_into(&mut self, data: &[u8], out: &mut Yuv420Frame) -> DecoderResult<()> {
            self.planes.fetch_add(1, Ordering::SeqCst);
            self.inner.decode_yuv420_into(data, out)
        }
        fn supports_yuv420(&self) -> bool {
            self.inner.supports_yuv420()
        }
        fn decode_picture(&mut self, data: &[u8]) -> DecoderResult<DecodedPicture> {
            let picture = self.inner.decode_picture(data)?;
            let counter = if matches!(picture, DecodedPicture::Opaque(_)) { &self.on_gpu } else { &self.planes };
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(picture)
        }
        fn supports_opaque_pictures(&self) -> bool {
            self.inner.supports_opaque_pictures()
        }
        fn reset(&mut self) {
            self.inner.reset();
        }
    }

    /// Composes `frames` on a `width` x `height` surface mapped at the output's corner, returning
    /// the output after each frame.
    fn compose(gpu: &Gpu, decoder: Box<dyn H264Decoder>, gpu_pictures: bool, (width, height): (u16, u16), frames: &[Vec<GfxPdu>]) -> Vec<Vec<u8>> {
        let output = ComposedOutput::default();
        let sink = GpuSink::new(&gpu.device, &gpu.queue, output.clone(), gpu_pictures);
        let mut client =
            GraphicsPipelineClient::new(rmstsc_session::test_support::graphics_handler(Box::new(sink)), Some(decoder)).with_external_composition();
        client.start(0).unwrap();
        send(&mut client, &[confirm(), reset(width, height), create(1, width, height), map(1, 0, 0)]);
        let mut shown = Shown::default();
        let mut texture = None;
        let mut outputs = Vec::new();
        for pdus in frames {
            send(&mut client, pdus);
            if let Some(new) = output.take_news(&mut shown).show {
                texture = Some(new);
            }
            outputs.push(read_texture(gpu, texture.as_ref().expect("a composed output")));
        }
        outputs
    }

    fn whole(width: u16, height: u16) -> Avc420Region {
        Avc420Region { left: 0, top: 0, right: width, bottom: height, quantization_parameter: 22, quality: 100 }
    }

    /// One frame per access unit, each an AVC420 update of the whole surface.
    fn avc420_frames(units: &[Vec<u8>], (width, height): (u16, u16)) -> Vec<Vec<GfxPdu>> {
        units
            .iter()
            .enumerate()
            .map(|(index, unit)| {
                let stream = encode_avc420_bitmap_stream(&[whole(width, height)], unit);
                frame(index as u32 + 1, vec![wire(1, Codec1Type::Avc420, r(0, 0, width, height), stream)])
            })
            .collect()
    }

    /// One frame per pair of access units, each an AVC444v2 update with both views (LC 0): the main
    /// view from the first, the auxiliary from the second, which are consecutive pictures of one
    /// stream showing two different contents, as AVC444 sends them.
    fn avc444_frames(units: &[Vec<u8>], (width, height): (u16, u16)) -> Vec<Vec<GfxPdu>> {
        units
            .as_chunks::<2>()
            .0
            .iter()
            .enumerate()
            .map(|(index, pair)| {
                let regions = vec![r(0, 0, width, height)];
                let view = |data| Avc420BitmapStream { quant_qual_vals: quality(1), rectangles: regions.clone(), data };
                let stream = Avc444BitmapStream { encoding: Encoding::LUMA_AND_CHROMA, stream1: view(&pair[0]), stream2: Some(view(&pair[1])) };
                frame(index as u32 + 1, vec![wire(1, Codec1Type::Avc444v2, r(0, 0, width, height), encode_vec(&stream).unwrap())])
            })
            .collect()
    }

    /// The stream composed from pictures on the GPU and from CPU-decoded planes; returns the
    /// largest colour difference over all frames, after checking every picture stayed on the GPU.
    fn compare(gpu: &Gpu, units: &[Vec<u8>], size: (u16, u16), frames: &[Vec<GfxPdu>], what: &str) {
        let luid = rmstsc_platform::adapter_luid(&gpu.device).expect("a DirectX 12 device");
        let options = MediaFoundationOptions {
            hardware: HardwareDecode::Auto,
            output: PictureOutput::SharedTexture,
            adapter: Some(AdapterLuid { low_part: luid.low_part, high_part: luid.high_part }),
        };
        let shared = MediaFoundationH264Decoder::with_options(YuvMatrix::Bt709Full, options).unwrap();
        assert!(shared.supports_opaque_pictures(), "{what}: the decoder shares pictures on {}", gpu.name);
        let (on_gpu, in_memory) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let counting = Counting { inner: Box::new(shared), on_gpu: on_gpu.clone(), planes: in_memory.clone() };
        let from_gpu = compose(gpu, Box::new(counting), true, size, frames);
        assert_eq!((on_gpu.load(Ordering::SeqCst), in_memory.load(Ordering::SeqCst)), (units.len(), 0), "{what}: every picture stayed on the GPU");

        let cpu = MediaFoundationH264Decoder::new(YuvMatrix::Bt709Full).unwrap();
        let from_planes = compose(gpu, Box::new(cpu), false, size, frames);
        assert_eq!(from_gpu.len(), frames.len());
        let mut max = 0u8;
        for (index, (got, want)) in from_gpu.iter().zip(&from_planes).enumerate() {
            let difference = got.iter().zip(want).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
            max = max.max(difference);
            assert_same(got, want, usize::from(size.0), &format!("{what} on {}: frame {index}", gpu.name));
        }
        // The pictures differ from frame to frame, so a stale picture would have been noticed.
        assert!(from_planes.windows(2).all(|pair| pair[0] != pair[1]), "{what}: consecutive frames differ");
        println!("{what} on {}: {} frames from pictures on the GPU equal the CPU-decoded planes, largest difference {max}", gpu.name, frames.len());
    }

    fn setup(test: &str) -> Option<(MutexGuard<'static, ()>, Gpu)> {
        let turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(gpu) = dx12_gpu() else {
            println!("SKIPPED {test}: no DirectX 12 hardware adapter with NV12 textures");
            return None;
        };
        let luid = rmstsc_platform::adapter_luid(&gpu.device)?;
        let probe = MediaFoundationOptions {
            hardware: HardwareDecode::Auto,
            output: PictureOutput::SharedTexture,
            adapter: Some(AdapterLuid { low_part: luid.low_part, high_part: luid.high_part }),
        };
        if !MediaFoundationH264Decoder::with_options(YuvMatrix::Bt709Full, probe).is_ok_and(|d| d.supports_opaque_pictures()) {
            println!("SKIPPED {test}: the GPU of {} does not decode H.264 into shared textures", gpu.name);
            return None;
        }
        Some((turn, gpu))
    }

    #[test]
    fn avc420_from_pictures_on_the_gpu_equals_the_planes_path() {
        let Some((_turn, gpu)) = setup("avc420_from_pictures_on_the_gpu_equals_the_planes_path") else { return };
        // 1366 columns are not whole macroblocks: the surface is smaller than the pictures.
        let size = (1366, 768);
        let units = encode_test_stream(u32::from(size.0), u32::from(size.1), 12).unwrap();
        compare(&gpu, &units, size, &avc420_frames(&units, size), "AVC420 1366 x 768");
    }

    #[test]
    fn avc444v2_from_pairs_of_pictures_on_the_gpu_equals_the_planes_path() {
        let Some((_turn, gpu)) = setup("avc444v2_from_pairs_of_pictures_on_the_gpu_equals_the_planes_path") else { return };
        // Whole macroblocks: the auxiliary view's chroma comes from all of its picture, and the
        // padding of a picture is not defined, so decoders may differ there.
        let size = (1280, 720);
        let units = encode_test_stream(u32::from(size.0), u32::from(size.1), 12).unwrap();
        compare(&gpu, &units, size, &avc444_frames(&units, size), "AVC444v2 1280 x 720");
    }
}

/// What a connection draws in [`a_sink_on_a_lost_device_stops_and_a_sink_on_the_new_device_composes_the_same_picture`].
fn draw_a_desktop(sink: &mut dyn rmstsc_session::GraphicsSink) {
    use rmstsc_session::graphics::{Color as SinkColor, Rect};
    sink.reset(32, 16);
    sink.start_frame();
    sink.create_surface(1, 20, 12);
    sink.map_surface(1, 4, 2);
    sink.solid_fill(1, SinkColor { r: 10, g: 200, b: 90 }, &[Rect { left: 0, top: 0, right: 20, bottom: 12 }]);
    let rgba: Vec<u8> = (0..8u32 * 4 * 4).map(|i| (i * 13 % 256) as u8).collect();
    sink.upload_rgba(1, Rect { left: 2, top: 3, right: 10, bottom: 7 }, &rgba);
    sink.end_frame();
}

#[test]
fn a_sink_on_a_lost_device_stops_and_a_sink_on_the_new_device_composes_the_same_picture() {
    use rmstsc_render::DeviceLoss;

    use super::{DisplayDevice, DisplaySlot, sink_factory};

    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: true, ..Default::default() })) {
        Ok(adapter) => adapter,
        Err(e) if std::env::var_os("RMSTSC_REQUIRE_GPU_ADAPTER").is_some() => panic!("no wgpu fallback adapter ({e})"),
        Err(e) => return println!("SKIPPED a_sink_on_a_lost_device_stops_and_a_sink_on_the_new_device_composes_the_same_picture: {e}"),
    };
    let display = || {
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
        let loss = DeviceLoss::watch(&device, |_| {});
        DisplayDevice { device, queue, loss, gpu_pictures: None }
    };
    let read = |display: &DisplayDevice, texture: &wgpu::Texture| {
        read_texture(&Gpu { device: display.device.clone(), queue: display.queue.clone(), name: String::new() }, texture)
    };
    let first_display = display();
    let slot = DisplaySlot::new(first_display.clone());
    let output = ComposedOutput::default();
    let factory = sink_factory(slot.clone(), output.clone(), None, false);
    let mut shown = Shown::default();

    let mut first = factory.create();
    draw_a_desktop(first.as_mut());
    let texture = output.take_news(&mut shown).show.expect("the first connection's picture");
    let before = read(&first_display, &texture);
    assert!(output.stale_sink().is_none(), "a sink on a working device is not stale");

    first_display.device.destroy();
    let _ = first_display.device.poll(wgpu::PollType::Poll);
    assert!(output.stale_sink().is_some(), "the window learns that the connection draws on a dead device");
    // The session thread goes on calling the sink until the connection is replaced: nothing
    // panics, nothing reaches the dead device, and no frame counts as composed.
    let frames = output.take_news(&mut shown).frames;
    assert_eq!(frames, 0);
    draw_a_desktop(first.as_mut());
    assert_eq!(output.take_news(&mut shown).frames, 0, "nothing is composed on a lost device");

    // The window rebuilt its device: it drops the dead texture and offers the new device.
    output.display_lost();
    let news = output.take_news(&mut shown);
    assert!(news.show.is_none() && !shown.composing, "the dead texture is never shown");
    let second_display = display();
    slot.set(second_display.clone());
    // The resumed connection gets a sink on the new device, and the server sends everything again.
    let mut second = factory.create();
    drop(first);
    assert!(output.stale_sink().is_none());
    draw_a_desktop(second.as_mut());
    let texture = output.take_news(&mut shown).show.expect("the resumed connection's picture");
    assert_eq!(read(&second_display, &texture), before, "the same commands make the same picture");
}

/// A GPU picture with handles nothing can open.
fn unopenable_gpu_picture(width: u16, height: u16) -> rmstsc_session::graphics::GpuPicture {
    use rmstsc_session::graphics::{AdapterLuid, GpuPicture, SharedFenceValue, SharedNv12Texture};
    let texture = SharedNv12Texture { handle: 0, id: 1, width: u32::from(width), height: u32::from(height) };
    let fence = SharedFenceValue { handle: 0, id: 2, value: 1 };
    GpuPicture::new(texture, fence, AdapterLuid { low_part: 1, high_part: 0 }, ()).unwrap()
}

#[test]
fn a_gpu_picture_the_sink_cannot_use_marks_the_connection_for_a_resume_with_cpu_decode() {
    let Some((_turn, gpu)) = gpu("a_gpu_picture_the_sink_cannot_use_marks_the_connection_for_a_resume_with_cpu_decode") else { return };
    use rmstsc_session::GraphicsSink as _;
    use rmstsc_session::graphics::{Picture, Rect, Region};
    let output = ComposedOutput::default();
    let mut sink = GpuSink::new(&gpu.device, &gpu.queue, output.clone(), false);
    assert!(output.gpu_pictures_failure().is_none() && output.stale_sink().is_none());
    sink.reset(16, 16);
    sink.start_frame();
    sink.create_surface(1, 16, 16);
    sink.map_surface(1, 0, 0);
    let picture = unopenable_gpu_picture(16, 16);
    let region = Region { rect: Rect { left: 0, top: 0, right: 16, bottom: 16 }, quality: None };
    sink.avc420(1, Picture::Gpu(&picture), &[region]);
    sink.avc420(1, Picture::Gpu(&picture), &[region]);
    sink.end_frame();
    assert!(!sink.failed, "the connection goes on composing everything else");
    let (number, why) = output.gpu_pictures_failure().expect("the window learns that GPU pictures failed");
    assert!(why.contains("does not take pictures on the GPU"), "{why}");
    assert_eq!(output.stale_sink(), Some(number), "the connection is to be replaced");
    // The resumed connection gets a new sink, which has not failed.
    let _next = GpuSink::new(&gpu.device, &gpu.queue, output.clone(), false);
    assert!(output.gpu_pictures_failure().is_none() && output.stale_sink().is_none());
}

#[test]
fn a_sink_that_cannot_open_gpu_pictures_on_its_device_reports_it_at_once() {
    let Some((_turn, gpu)) = gpu("a_sink_that_cannot_open_gpu_pictures_on_its_device_reports_it_at_once") else { return };
    // The software device has no NV12 textures, so no importer can be made for it.
    let output = ComposedOutput::default();
    let _sink = GpuSink::new(&gpu.device, &gpu.queue, output.clone(), true);
    let (number, _why) = output.gpu_pictures_failure().expect("the failure is reported before any picture arrives");
    assert_eq!(output.stale_sink(), Some(number));
}

#[test]
fn the_compositor_probe_passes_on_a_working_device() {
    let Some((_turn, gpu)) = gpu("the_compositor_probe_passes_on_a_working_device") else { return };
    assert_eq!(super::probe_compositor(&gpu.device, &gpu.queue), Ok(()));
}
