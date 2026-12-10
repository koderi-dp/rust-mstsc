//! Renders into an offscreen texture on a software adapter (WARP on Windows, llvmpipe or lavapipe
//! on Linux) and compares the pixels read back. Without any adapter the tests print `SKIPPED` and
//! return, unless `RMSTSC_REQUIRE_GPU_ADAPTER` is set (as in CI), where they fail instead.
#![allow(clippy::unwrap_used)]

use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use rmstsc_render::{DirtyRect, Renderer, Viewport};

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

/// One device for all tests, used by one test at a time. Creating and dropping a device per test,
/// on parallel test threads, crashed the software adapter (WARP) on GitHub's Windows ARM64 runner
/// with an access violation inside the driver (CI run 48443558746).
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

fn create_gpu() -> Result<Gpu, String> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        force_fallback_adapter: true,
        ..Default::default()
    }))
    .map_err(|e| e.to_string())?;
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).map_err(|e| e.to_string())?;
    Ok(Gpu { device, queue })
}

fn gpu(test: &str) -> Option<GpuTurn> {
    // A test that failed while holding the turn must not block the others.
    let turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    match SHARED.get_or_init(create_gpu) {
        Ok(gpu) => Some(GpuTurn { _turn: turn, gpu }),
        // CI sets this, so a runner without an adapter fails instead of passing silently (test
        // output is captured, so a SKIPPED line would not be seen there).
        Err(e) if std::env::var_os("RMSTSC_REQUIRE_GPU_ADAPTER").is_some() => {
            panic!("{test}: no wgpu fallback adapter, and RMSTSC_REQUIRE_GPU_ADAPTER is set ({e})")
        }
        Err(e) => {
            println!("SKIPPED {test}: no wgpu fallback adapter ({e})");
            None
        }
    }
}

/// Draws the whole desktop into `viewport`; see `render_part`.
fn render(gpu: &Gpu, renderer: &Renderer, format: wgpu::TextureFormat, size: (u32, u32), viewport: Viewport) -> Vec<u32> {
    let (w, h) = renderer.desktop_size().map_or((0.0, 0.0), |(w, h)| (f32::from(w), f32::from(h)));
    render_part(gpu, renderer, format, size, viewport, Viewport { x: 0.0, y: 0.0, width: w, height: h }, 0.0)
}

/// Clears a `width` x `height` target of `format` to black, draws the `source` part of the desktop
/// into `viewport`, and returns the target's pixels as BGRA bytes packed into `u32` (0xAARRGGBB).
fn render_part(
    gpu: &Gpu,
    renderer: &Renderer,
    format: wgpu::TextureFormat,
    (width, height): (u32, u32),
    viewport: Viewport,
    source: Viewport,
    dim: f32,
) -> Vec<u32> {
    let size = wgpu::Extent3d { width, height, depth_or_array_layers: 1 };
    let target = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test target"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    // Buffer copies need rows padded to 256 bytes.
    let padded_row = (width * 4).div_ceil(256) * 256;
    let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: u64::from(padded_row * height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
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
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded_row), rows_per_image: Some(height) },
        },
        size,
    );
    gpu.queue.submit([encoder.finish()]);
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
    gpu.device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let bytes = slice.get_mapped_range().unwrap();
    let mut pixels = Vec::new();
    for row in bytes.chunks(padded_row as usize).take(height as usize) {
        let (whole_pixels, _) = row[..(width * 4) as usize].as_chunks::<4>();
        pixels.extend(whole_pixels.iter().map(|px| u32::from_le_bytes(*px)));
    }
    pixels
}

fn full(width: u32, height: u32) -> DirtyRect {
    DirtyRect { x: 0, y: 0, width, height }
}

/// Framebuffer pixels (0x00RRGGBB) as the target shows them: alpha forced to opaque.
fn opaque(pixels: &[u32]) -> Vec<u32> {
    pixels.iter().map(|p| p | 0xFF00_0000).collect()
}

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

#[test]
fn bgra_pixels_render_unchanged_at_native_size() {
    let Some(gpu) = gpu("bgra_pixels_render_unchanged_at_native_size") else { return };
    let desktop: Vec<u32> = (0..16u32).map(|i| (i * 0x0F) << 16 | (255 - i * 0x0F) << 8 | (i * 7)).collect();
    let mut renderer = Renderer::new(&gpu.device, FORMAT);
    renderer.upload(&gpu.device, &gpu.queue, 4, 4, &desktop, full(4, 4));
    assert_eq!(renderer.desktop_size(), Some((4, 4)));
    let shown = render(&gpu, &renderer, FORMAT, (4, 4), Viewport { x: 0.0, y: 0.0, width: 4.0, height: 4.0 });
    assert_eq!(shown, opaque(&desktop));
}

#[test]
fn partial_upload_changes_only_the_dirty_rect() {
    let Some(gpu) = gpu("partial_upload_changes_only_the_dirty_rect") else { return };
    let mut renderer = Renderer::new(&gpu.device, FORMAT);
    assert_eq!(renderer.upload(&gpu.device, &gpu.queue, 4, 4, &[0x00FF_0000; 16], full(4, 4)), 16);
    // The whole framebuffer turned green, but only the 2x2 centre is reported as changed: the
    // renderer must upload exactly that rectangle.
    let uploaded =
        renderer.upload(&gpu.device, &gpu.queue, 4, 4, &[0x0000_FF00; 16], DirtyRect { x: 1, y: 1, width: 2, height: 2 });
    assert_eq!(uploaded, 4, "pixels uploaded");
    let shown = render(&gpu, &renderer, FORMAT, (4, 4), Viewport { x: 0.0, y: 0.0, width: 4.0, height: 4.0 });
    for y in 0..4 {
        for x in 0..4 {
            let inside = (1..3).contains(&x) && (1..3).contains(&y);
            let expected = if inside { 0xFF00_FF00 } else { 0xFFFF_0000 };
            assert_eq!(shown[y * 4 + x], expected, "pixel ({x}, {y})");
        }
    }
}

#[test]
fn a_new_desktop_size_replaces_the_texture() {
    let Some(gpu) = gpu("a_new_desktop_size_replaces_the_texture") else { return };
    let mut renderer = Renderer::new(&gpu.device, FORMAT);
    renderer.upload(&gpu.device, &gpu.queue, 4, 4, &[0x00FF_0000; 16], full(4, 4));
    // A resize arrives with only part marked dirty; the new texture must still be filled entirely.
    let uploaded =
        renderer.upload(&gpu.device, &gpu.queue, 2, 2, &[0x0000_00FF; 4], DirtyRect { x: 0, y: 0, width: 1, height: 1 });
    assert_eq!(uploaded, 4, "the whole new texture is uploaded");
    assert_eq!(renderer.desktop_size(), Some((2, 2)));
    let shown = render(&gpu, &renderer, FORMAT, (2, 2), Viewport { x: 0.0, y: 0.0, width: 2.0, height: 2.0 });
    assert_eq!(shown, [0xFF00_00FF; 4]);
}

#[test]
fn letterbox_bars_stay_as_cleared() {
    let Some(gpu) = gpu("letterbox_bars_stay_as_cleared") else { return };
    let mut renderer = Renderer::new(&gpu.device, FORMAT);
    renderer.upload(&gpu.device, &gpu.queue, 2, 2, &[0x00FF_FFFF; 4], full(2, 2));
    let shown = render(&gpu, &renderer, FORMAT, (4, 2), Viewport { x: 1.0, y: 0.0, width: 2.0, height: 2.0 });
    assert_eq!(shown, [0xFF00_0000, 0xFFFF_FFFF, 0xFFFF_FFFF, 0xFF00_0000, 0xFF00_0000, 0xFFFF_FFFF, 0xFFFF_FFFF, 0xFF00_0000]);
}

#[test]
fn srgb_targets_keep_the_colours() {
    // Window surfaces are often sRGB. The desktop's bytes are already sRGB-encoded, so they must
    // reach the screen unchanged, not be encoded a second time.
    let Some(gpu) = gpu("srgb_targets_keep_the_colours") else { return };
    let format = wgpu::TextureFormat::Bgra8UnormSrgb;
    let desktop = [0x0020_4080, 0x00C0_8040, 0x0000_0000, 0x00FF_FFFF];
    let mut renderer = Renderer::new(&gpu.device, format);
    renderer.upload(&gpu.device, &gpu.queue, 2, 2, &desktop, full(2, 2));
    let shown = render(&gpu, &renderer, format, (2, 2), Viewport { x: 0.0, y: 0.0, width: 2.0, height: 2.0 });
    for (got, want) in shown.iter().zip(opaque(&desktop)) {
        let distance = (0..3).map(|i| ((got >> (8 * i)) & 0xFF).abs_diff((want >> (8 * i)) & 0xFF)).max().unwrap();
        assert!(distance <= 1, "got {got:08x}, want {want:08x}");
    }
}

#[test]
fn nothing_is_drawn_before_the_first_upload() {
    let Some(gpu) = gpu("nothing_is_drawn_before_the_first_upload") else { return };
    let renderer = Renderer::new(&gpu.device, FORMAT);
    assert_eq!(renderer.desktop_size(), None);
    let shown = render(&gpu, &renderer, FORMAT, (2, 2), Viewport { x: 0.0, y: 0.0, width: 2.0, height: 2.0 });
    assert_eq!(shown, [0xFF00_0000; 4]);
}

#[test]
fn a_cropped_source_shows_that_part_unscaled() {
    // Native mode in a small window: a 2x2 part of a 4x4 desktop fills a 2x2 target, 1:1.
    let Some(gpu) = gpu("a_cropped_source_shows_that_part_unscaled") else { return };
    let desktop: Vec<u32> = (0..16u32).map(|i| i * 0x0001_0101).collect();
    let mut renderer = Renderer::new(&gpu.device, FORMAT);
    renderer.upload(&gpu.device, &gpu.queue, 4, 4, &desktop, full(4, 4));
    let full_view = Viewport { x: 0.0, y: 0.0, width: 2.0, height: 2.0 };
    let shown = render_part(&gpu, &renderer, FORMAT, (2, 2), full_view, Viewport { x: 1.0, y: 2.0, width: 2.0, height: 2.0 }, 0.0);
    // Pixels (1,2), (2,2), (1,3), (2,3) of the desktop, i.e. indices 9, 10, 13, 14.
    assert_eq!(shown, opaque(&[desktop[9], desktop[10], desktop[13], desktop[14]]));
}

#[test]
fn dimming_darkens_the_picture() {
    // Behind the reconnect card the frozen picture is drawn darker, so it is clear input is paused.
    let Some(gpu) = gpu("dimming_darkens_the_picture") else { return };
    let mut renderer = Renderer::new(&gpu.device, FORMAT);
    renderer.upload(&gpu.device, &gpu.queue, 1, 1, &[0x00C8_6432], full(1, 1));
    let whole = Viewport { x: 0.0, y: 0.0, width: 1.0, height: 1.0 };
    let shown = render_part(&gpu, &renderer, FORMAT, (1, 1), whole, whole, 0.5);
    // 0xC8, 0x64, 0x32 at half brightness: 0x64, 0x32, 0x19 (rounding may differ by one).
    let got = shown[0];
    let channels = [(got >> 16) & 0xFF, (got >> 8) & 0xFF, got & 0xFF];
    for (c, want) in channels.into_iter().zip([0x64u32, 0x32, 0x19]) {
        assert!(c.abs_diff(want) <= 1, "got {got:08x}");
    }
}
