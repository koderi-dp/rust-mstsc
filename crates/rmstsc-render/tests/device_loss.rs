//! A lost graphics device (driver reset or update, `DXGI_ERROR_DEVICE_REMOVED`, Vulkan device
//! lost), provoked with `wgpu::Device::destroy`: it is noticed, nothing panics on the dead device,
//! and a renderer or compositor rebuilt on a new device shows the same picture as before.
//!
//! Each test makes its own devices (a destroyed device cannot be shared). They run on the software
//! adapter and on every hardware adapter found; without any adapter they print `SKIPPED`, unless
//! `RMSTSC_REQUIRE_GPU_ADAPTER` is set (as in CI).
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rmstsc_render::compositor::{Color, Compositor, Picture, Point, Rect, YuvPlanes};
use rmstsc_render::{DeviceLoss, DirtyRect, Renderer, Viewport};

/// One adapter to test on, with a name for messages.
struct Adapter {
    adapter: wgpu::Adapter,
    name: String,
}

impl Adapter {
    fn device(&self) -> (wgpu::Device, wgpu::Queue) {
        pollster::block_on(self.adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap()
    }
}

/// The software adapter and every hardware adapter.
fn adapters(test: &str) -> Vec<Adapter> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let mut found = Vec::new();
    match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: true, ..Default::default() })) {
        Ok(adapter) => found.push(adapter),
        Err(e) if std::env::var_os("RMSTSC_REQUIRE_GPU_ADAPTER").is_some() => {
            panic!("{test}: no wgpu fallback adapter, and RMSTSC_REQUIRE_GPU_ADAPTER is set ({e})")
        }
        Err(e) => println!("SKIPPED {test} on the software adapter: none ({e})"),
    }
    let hardware = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN | wgpu::Backends::DX12 | wgpu::Backends::METAL));
    found.extend(hardware.into_iter().filter(|a| a.get_info().device_type != wgpu::DeviceType::Cpu));
    found
        .into_iter()
        .map(|adapter| {
            let info = adapter.get_info();
            Adapter { name: format!("{} ({:?})", info.name, info.backend), adapter }
        })
        .collect()
}

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
const SIZE: (u16, u16) = (64, 48);

/// A framebuffer with a different value in every pixel.
fn framebuffer() -> Vec<u32> {
    (0..u32::from(SIZE.0) * u32::from(SIZE.1)).map(|i| i.wrapping_mul(0x0001_0307) & 0x00FF_FFFF).collect()
}

fn full() -> DirtyRect {
    DirtyRect { x: 0, y: 0, width: u32::from(SIZE.0), height: u32::from(SIZE.1) }
}

/// Reads back a 4-bytes-per-pixel texture, rows tightly packed.
fn read_texture(device: &wgpu::Device, queue: &wgpu::Queue, texture: &wgpu::Texture) -> Vec<u8> {
    let (width, height) = (texture.width(), texture.height());
    let padded_row = (width * 4).div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: u64::from(padded_row * height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded_row), rows_per_image: Some(height) },
        },
        texture.size(),
    );
    queue.submit([encoder.finish()]);
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let bytes = slice.get_mapped_range().unwrap();
    let mut pixels = Vec::new();
    for row in bytes.chunks(padded_row as usize).take(height as usize) {
        pixels.extend_from_slice(&row[..(width * 4) as usize]);
    }
    pixels
}

/// Draws the whole desktop 1:1 into a target of its size and reads the target back.
fn render(device: &wgpu::Device, queue: &wgpu::Queue, renderer: &Renderer) -> Vec<u8> {
    let target = draw(device, queue, renderer);
    read_texture(device, queue, &target)
}

/// Draws the whole desktop 1:1 into a new target of its size.
fn draw(device: &wgpu::Device, queue: &wgpu::Queue, renderer: &Renderer) -> wgpu::Texture {
    let (w, h) = (u32::from(SIZE.0), u32::from(SIZE.1));
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test target"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let all = Viewport { x: 0.0, y: 0.0, width: f32::from(SIZE.0), height: f32::from(SIZE.1) };
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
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
        renderer.draw(queue, &mut pass, all, all, 0.0);
    }
    queue.submit([encoder.finish()]);
    target
}

/// A session's worth of graphics commands: surfaces, fills, pixels, an H.264 picture as planes,
/// copies and the cache, over two frames.
fn compose(compositor: &mut Compositor) {
    let r = |left, top, right, bottom| Rect { left, top, right, bottom };
    compositor.reset(SIZE.0, SIZE.1);
    compositor.start_frame();
    compositor.create_surface(1, 40, 30).unwrap();
    compositor.create_surface(2, 24, 16).unwrap();
    compositor.map_surface(1, 0, 0).unwrap();
    compositor.map_surface(2, 36, 28).unwrap();
    compositor.solid_fill(1, Color { r: 200, g: 30, b: 90 }, &[r(0, 0, 40, 30)]).unwrap();
    let rgba: Vec<u8> = (0..16u32 * 12 * 4).map(|i| (i * 7 % 251) as u8).collect();
    compositor.upload_rgba(1, r(4, 4, 20, 16), &rgba).unwrap();
    compositor.end_frame();
    compositor.start_frame();
    let (w, h) = (16usize, 16usize);
    let y: Vec<u8> = (0..w * h).map(|i| (16 + i * 3 % 220) as u8).collect();
    let u: Vec<u8> = (0..w * h / 4).map(|i| (100 + i * 5 % 50) as u8).collect();
    let v: Vec<u8> = (0..w * h / 4).map(|i| (140 + i * 2 % 60) as u8).collect();
    let planes = YuvPlanes { width: 16, height: 16, y: &y, y_stride: w, u: &u, v: &v, chroma_stride: w / 2 };
    compositor.avc420_at(2, &Picture::Planes(planes), r(2, 0, 18, 16)).unwrap();
    compositor.surface_to_cache(1, r(4, 4, 12, 12), 3).unwrap();
    compositor.cache_to_surface(3, 2, &[Point { x: 0, y: 8 }]).unwrap();
    compositor.surface_to_surface(1, r(0, 0, 8, 8), 1, &[Point { x: 30, y: 20 }]).unwrap();
    compositor.end_frame();
}

#[test]
fn a_lost_device_is_reported_once_with_its_reason_and_nothing_panics_on_it() {
    for adapter in adapters("a_lost_device_is_reported_once_with_its_reason_and_nothing_panics_on_it") {
        let (device, queue) = adapter.device();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let loss = DeviceLoss::watch(&device, move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        assert!(!loss.is_lost(), "{}", adapter.name);
        let mut renderer = Renderer::new(&device, FORMAT);
        renderer.upload(&device, &queue, SIZE.0, SIZE.1, &framebuffer(), full());
        let mut compositor = Compositor::new(&device, &queue);
        compose(&mut compositor);

        device.destroy();
        // wgpu reports the loss once the work submitted before it has drained, at a poll (the
        // window's next frame, or the session's next graphics frame, polls).
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        assert!(loss.is_lost(), "{}", adapter.name);
        assert!(loss.reason().is_some_and(|r| r.contains("Destroyed")), "{}: {:?}", adapter.name, loss.reason());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{}", adapter.name);
        assert!(loss.clone().is_lost(), "clones share the state");

        // Everything the window and the session thread do with a device, on the dead one. Without
        // the watch, the read-back's mapping error alone would panic (wgpu's default handler).
        renderer.upload(&device, &queue, SIZE.0, SIZE.1, &framebuffer(), full());
        let fresh = Renderer::new(&device, FORMAT);
        let _ = draw(&device, &queue, &fresh);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: 256,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mapped = Arc::new(AtomicUsize::new(0));
        let failed = mapped.clone();
        readback.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            failed.fetch_add(usize::from(r.is_err()), Ordering::SeqCst);
        });
        compose(&mut compositor);
        let mut rebuilt = Compositor::new(&device, &queue);
        compose(&mut rebuilt);
        if let Some(output) = compositor.output_texture() {
            renderer.show_texture(&device, output);
        }
        let _ = device.poll(wgpu::PollType::Poll);
        assert_eq!(mapped.load(Ordering::SeqCst), 1, "{}: the read-back fails instead", adapter.name);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "{}: reported once", adapter.name);
        println!("tested on {}", adapter.name);
    }
}

#[test]
fn a_renderer_rebuilt_on_a_new_device_shows_the_framebuffer_exactly_again() {
    for adapter in adapters("a_renderer_rebuilt_on_a_new_device_shows_the_framebuffer_exactly_again") {
        let (device, queue) = adapter.device();
        let _loss = DeviceLoss::watch(&device, |_| {});
        let mut renderer = Renderer::new(&device, FORMAT);
        renderer.upload(&device, &queue, SIZE.0, SIZE.1, &framebuffer(), full());
        let before = render(&device, &queue, &renderer);
        device.destroy();

        // What the window does: a new device and renderer, and the whole framebuffer uploaded.
        let (device, queue) = adapter.device();
        let _loss = DeviceLoss::watch(&device, |_| {});
        let mut renderer = Renderer::new(&device, FORMAT);
        renderer.upload(&device, &queue, SIZE.0, SIZE.1, &framebuffer(), full());
        assert_eq!(render(&device, &queue, &renderer), before, "{}", adapter.name);
    }
}

#[test]
fn a_compositor_rebuilt_on_a_new_device_composes_the_same_commands_into_the_same_picture() {
    for adapter in adapters("a_compositor_rebuilt_on_a_new_device_composes_the_same_commands_into_the_same_picture") {
        let (device, queue) = adapter.device();
        let _loss = DeviceLoss::watch(&device, |_| {});
        let mut compositor = Compositor::new(&device, &queue);
        compose(&mut compositor);
        let before = read_texture(&device, &queue, compositor.output_texture().unwrap());
        device.destroy();

        // The server sends everything again on the new connection.
        let (device, queue) = adapter.device();
        let _loss = DeviceLoss::watch(&device, |_| {});
        let mut compositor = Compositor::new(&device, &queue);
        compose(&mut compositor);
        let after = read_texture(&device, &queue, compositor.output_texture().unwrap());
        assert_eq!(after, before, "{}", adapter.name);
        assert!(after.chunks(4).any(|px| px[..3] != [0, 0, 0]), "{}: the picture is not empty", adapter.name);
    }
}

#[test]
fn a_device_found_unusable_can_be_marked_lost_before_wgpu_says_so() {
    // wgpu reports a loss only once the device's submitted work has drained; the window may find
    // the device unusable first and must still tell everyone who composes on it.
    for adapter in adapters("a_device_found_unusable_can_be_marked_lost_before_wgpu_says_so") {
        let (device, _queue) = adapter.device();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let loss = DeviceLoss::watch(&device, move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        let seen_by_a_sink = loss.clone();
        assert!(loss.mark_lost("the window found it unusable"));
        assert!(seen_by_a_sink.is_lost(), "{}", adapter.name);
        assert_eq!(seen_by_a_sink.reason(), Some("the window found it unusable"));
        assert!(!loss.mark_lost("again"), "recorded once");
        device.destroy();
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{}: no second report of the same loss", adapter.name);
        assert_eq!(loss.reason(), Some("the window found it unusable"));
    }
}
