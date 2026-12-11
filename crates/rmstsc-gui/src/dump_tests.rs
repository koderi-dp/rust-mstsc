//! `--dump-frames`: the schedule, and the read-back plus PNG encoding of the textures the window
//! shows. The GPU tests run on a software adapter (WARP, llvmpipe or lavapipe) and print `SKIPPED`
//! without one, unless `RMSTSC_REQUIRE_GPU_ADAPTER` is set (as in CI);
//! `exact_on_every_hardware_adapter` repeats them on each hardware adapter found.
#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rmstsc_render::compositor::{Compositor, Rect};
use rmstsc_render::{DirtyRect, Renderer};

use super::{DumpPlan, encode_png, file_name, parse_seconds, read_rgb};

// ---------------------------------------------------------------------------------------------
// Schedule

#[test]
fn seconds_are_finite_non_negative_numbers() {
    assert_eq!(parse_seconds("5"), Ok(5.0));
    assert_eq!(parse_seconds(" 7.5 "), Ok(7.5));
    assert_eq!(parse_seconds("0"), Ok(0.0));
    for bad in ["", "abc", "-1", "-0.5", "inf", "NaN", "1e12"] {
        assert!(parse_seconds(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn files_are_named_after_the_seconds_as_given() {
    assert_eq!(file_name(5.0), "frame-5.png");
    assert_eq!(file_name(7.5), "frame-7.5.png");
    assert_eq!(file_name(0.0), "frame-0.png");
}

#[test]
fn dumps_fall_due_in_order_after_the_first_connection() {
    let mut plan = DumpPlan::new(PathBuf::from("out"), &[7.5, 2.0, 2.0]);
    assert_eq!(plan.next_due(), None, "nothing is due before the connection is up");
    assert!(!plan.finished());
    let t0 = Instant::now();
    plan.connected(t0);
    assert_eq!(plan.next_due(), Some(t0 + Duration::from_secs(2)));
    assert!(plan.take_due(t0 + Duration::from_secs(1)).is_empty());
    assert_eq!(plan.take_due(t0 + Duration::from_secs(3)), [2.0], "a time given twice is dumped once");
    // A reconnect does not move the schedule.
    plan.connected(t0 + Duration::from_secs(4));
    assert_eq!(plan.next_due(), Some(t0 + Duration::from_millis(7500)));
    assert!(!plan.finished());
    assert_eq!(plan.take_due(t0 + Duration::from_secs(60)), [7.5]);
    assert!(plan.finished());
    assert_eq!(plan.next_due(), None);
    assert!(plan.take_due(t0 + Duration::from_secs(120)).is_empty());
}

#[test]
fn several_times_that_are_due_together_are_all_taken() {
    let mut plan = DumpPlan::new(PathBuf::from("out"), &[0.0, 1.0, 9.0]);
    let t0 = Instant::now();
    plan.connected(t0);
    assert_eq!(plan.take_due(t0 + Duration::from_secs(5)), [0.0, 1.0]);
    assert!(!plan.finished());
}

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
    // As the window does: the adapter's texture size, so 2880 x 1800 fits wherever it would.
    let descriptor = wgpu::DeviceDescriptor {
        required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
        ..Default::default()
    };
    let (device, queue) = pollster::block_on(adapter.request_device(&descriptor)).map_err(|e| e.to_string())?;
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

/// 1001 pixels are 4004 bytes a row, which the read-back pads to 4096; 64 pixels need no padding.
const SIZES: [(u32, u32); 3] = [(1001, 3), (64, 2), (2880, 1800)];

/// A picture where neighbouring pixels and the three channels all differ.
fn pattern(width: u32, height: u32) -> Vec<[u8; 3]> {
    let mut pixels = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        for x in 0..width {
            let r = x.wrapping_mul(7).wrapping_add(y.wrapping_mul(3));
            let g = x.wrapping_mul(13) ^ y.wrapping_mul(5);
            let b = x.wrapping_add(y.wrapping_mul(11)).wrapping_add(x >> 8);
            pixels.push([r as u8, g as u8, b as u8]);
        }
    }
    pixels
}

/// Reads `texture` back, encodes it to PNG and decodes the PNG: the RGB bytes and the size.
fn dump_and_decode(gpu: &Gpu, texture: &wgpu::Texture) -> (Vec<u8>, u32, u32) {
    let image = read_rgb(&gpu.device, &gpu.queue, texture).unwrap();
    assert_eq!((image.width, image.height), (texture.width(), texture.height()));
    let mut png = Vec::new();
    encode_png(&image, &mut png).unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
    let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut decoded).unwrap();
    assert_eq!((info.color_type, info.bit_depth), (png::ColorType::Rgb, png::BitDepth::Eight));
    assert!(reader.info().srgb.is_none() && reader.info().gamma().is_none() && reader.info().icc_profile.is_none(), "no colour management");
    decoded.truncate(info.buffer_size());
    (decoded, info.width, info.height)
}

fn assert_same(got: &[u8], want: &[[u8; 3]], width: u32, context: &str) {
    let want = want.as_flattened();
    assert_eq!(got.len(), want.len(), "{context}: sizes differ");
    if let Some(i) = got.iter().zip(want).position(|(g, w)| g != w) {
        let pixel = i / 3;
        panic!(
            "{context}: first difference at ({}, {}): got {:?}, want {:?}",
            pixel as u32 % width,
            pixel as u32 / width,
            &got[pixel * 3..pixel * 3 + 3],
            &want[pixel * 3..pixel * 3 + 3]
        );
    }
}

/// The window's own desktop texture, filled from framebuffer pixels (`0x00RRGGBB`), for a
/// window surface of `target` format: `Bgra8Unorm`, or `Bgra8UnormSrgb` on an sRGB surface.
fn check_desktop_texture(gpu: &Gpu, target: wgpu::TextureFormat) {
    for (width, height) in SIZES {
        let want = pattern(width, height);
        let pixels: Vec<u32> = want.iter().map(|[r, g, b]| u32::from(*r) << 16 | u32::from(*g) << 8 | u32::from(*b)).collect();
        let mut renderer = Renderer::new(&gpu.device, target);
        let dirty = DirtyRect { x: 0, y: 0, width, height };
        assert!(renderer.upload(&gpu.device, &gpu.queue, width as u16, height as u16, &pixels, dirty) > 0);
        let texture = renderer.shown_texture().unwrap();
        let (got, w, h) = dump_and_decode(gpu, texture);
        let context = format!("{} desktop texture {:?} {width}x{height}", gpu.name, texture.format());
        assert_eq!((w, h), (width, height), "{context}");
        assert_same(&got, &want, width, &context);
    }
}

/// The compositor's output (`Rgba8Unorm`), as the window shows it with `--gpu-compose`.
fn check_compositor_output(gpu: &Gpu, target: wgpu::TextureFormat) {
    for (width, height) in SIZES {
        let want = pattern(width, height);
        // Alpha is not written to the file; vary it to show that it does not leak into RGB.
        let rgba: Vec<u8> = want.iter().enumerate().flat_map(|(i, [r, g, b])| [*r, *g, *b, i as u8]).collect();
        let mut compositor = Compositor::new(&gpu.device, &gpu.queue);
        compositor.reset(width as u16, height as u16);
        compositor.start_frame();
        compositor.create_surface(1, width as u16, height as u16).unwrap();
        compositor.map_surface(1, 0, 0).unwrap();
        let all = Rect { left: 0, top: 0, right: width as u16, bottom: height as u16 };
        compositor.upload_rgba(1, all, &rgba).unwrap();
        compositor.end_frame();
        // Through the renderer, as the window does: the texture it shows is the one dumped.
        let mut renderer = Renderer::new(&gpu.device, target);
        renderer.show_texture(&gpu.device, compositor.output_texture().unwrap());
        let texture = renderer.shown_texture().unwrap();
        assert_eq!(texture, compositor.output_texture().unwrap());
        let (got, w, h) = dump_and_decode(gpu, texture);
        let context = format!("{} compositor output {:?} {width}x{height}", gpu.name, texture.format());
        assert_eq!((w, h), (width, height), "{context}");
        assert_same(&got, &want, width, &context);
    }
}

fn check_all(gpu: &Gpu) {
    for target in [wgpu::TextureFormat::Bgra8Unorm, wgpu::TextureFormat::Bgra8UnormSrgb] {
        check_desktop_texture(gpu, target);
        check_compositor_output(gpu, target);
    }
}

#[test]
fn the_desktop_texture_is_dumped_exactly() {
    let Some((_turn, gpu)) = gpu("the_desktop_texture_is_dumped_exactly") else { return };
    for target in [wgpu::TextureFormat::Bgra8Unorm, wgpu::TextureFormat::Bgra8UnormSrgb] {
        check_desktop_texture(gpu, target);
    }
}

#[test]
fn the_compositor_output_is_dumped_exactly() {
    let Some((_turn, gpu)) = gpu("the_compositor_output_is_dumped_exactly") else { return };
    for target in [wgpu::TextureFormat::Bgra8Unorm, wgpu::TextureFormat::Bgra8UnormSrgb] {
        check_compositor_output(gpu, target);
    }
}

#[test]
fn a_texture_that_is_not_8_bit_colour_is_refused() {
    let Some((_turn, gpu)) = gpu("a_texture_that_is_not_8_bit_colour_is_refused") else { return };
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test r8"),
        size: wgpu::Extent3d { width: 4, height: 4, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    assert!(read_rgb(&gpu.device, &gpu.queue, &texture).is_err());
}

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
        check_all(&gpu);
        tested += 1;
    }
    if tested == 0 {
        println!("SKIPPED exact_on_every_hardware_adapter: no hardware adapter");
    }
}
