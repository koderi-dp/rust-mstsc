//! Times the compositor's AVC444v2 path at 2880 x 1800 on each hardware backend that starts:
//! uploading the two views' planes plus the GPU passes, measured to GPU completion, median of
//! 100 frames. Then the cost of smoothing coarse areas: the same updates with the whole surface
//! coarse, and the whole surface drawn into the output again without any update, with smoothing
//! off and with every pixel masked. No pass or fail; for reading.
//!
//! `cargo run --release -p rmstsc-render --example compositor_bench`

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rmstsc_render::compositor::{Avc444Variant, Compositor, Picture, Rect, Region, Smoothing, View, YuvPlanes};

const WIDTH: u16 = 2880;
const HEIGHT: u16 = 1800;
const FRAMES: usize = 100;

struct Planes {
    width: u16,
    height: u16,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl Planes {
    /// A decoder's picture: whole macroblocks, filled with noise so nothing is uniform.
    fn new(seed: u32) -> Self {
        let (width, height) = (WIDTH.next_multiple_of(16), HEIGHT.next_multiple_of(16));
        let mut state = seed.wrapping_mul(2_654_435_761) | 1;
        let mut noise = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    state.to_le_bytes()[0]
                })
                .collect()
        };
        let (w, h) = (usize::from(width), usize::from(height));
        Self { width, height, y: noise(w * h), u: noise(w / 2 * h / 2), v: noise(w / 2 * h / 2) }
    }

    fn picture(&self) -> Picture<'_> {
        Picture::Planes(YuvPlanes {
            width: self.width,
            height: self.height,
            y: &self.y,
            y_stride: usize::from(self.width),
            u: &self.u,
            v: &self.v,
            chroma_stride: usize::from(self.width / 2),
        })
    }
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

/// One frame: an AVC444v2 update with both views over `regions`, submitted, waited for.
fn frame<R: Copy + Into<Region>>(device: &wgpu::Device, queue: &wgpu::Queue, compositor: &mut Compositor, main: &Planes, aux: &Planes, regions: &[R]) -> Duration {
    let start = Instant::now();
    compositor.start_frame();
    let main_view = View { picture: main.picture(), regions };
    let aux_view = View { picture: aux.picture(), regions };
    compositor.avc444(1, Avc444Variant::V2, Some(main_view), Some(aux_view)).expect("avc444");
    compositor.end_frame();
    wait(device, queue);
    start.elapsed()
}

/// One frame that only draws the whole surface into the output again.
fn redraw(device: &wgpu::Device, queue: &wgpu::Queue, compositor: &mut Compositor) -> Duration {
    let start = Instant::now();
    compositor.start_frame();
    compositor.invalidate(1, Rect { left: 0, top: 0, right: WIDTH, bottom: HEIGHT }).expect("invalidate");
    compositor.end_frame();
    wait(device, queue);
    start.elapsed()
}

fn time(mut one: impl FnMut() -> Duration) -> f64 {
    for _ in 0..10 {
        one();
    }
    median((0..FRAMES).map(|_| one()).collect()).as_secs_f64() * 1000.0
}

/// Waits for the GPU to finish the work submitted so far.
fn wait(device: &wgpu::Device, queue: &wgpu::Queue) {
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    queue.on_submitted_work_done(move || flag.store(true, Ordering::Release));
    device.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    assert!(done.load(Ordering::Acquire), "the frame's work is not done");
}

fn main() {
    let (main, aux) = (Planes::new(1), Planes::new(2));
    let full = [Rect { left: 0, top: 0, right: WIDTH, bottom: HEIGHT }];
    let small = [Rect { left: 1000, top: 600, right: 1200, bottom: 800 }];
    for backends in [wgpu::Backends::VULKAN, wgpu::Backends::DX12, wgpu::Backends::METAL] {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = backends;
        let instance = wgpu::Instance::new(descriptor);
        let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        })) else {
            println!("{backends:?}: no adapter");
            continue;
        };
        let info = adapter.get_info();
        let Ok((device, queue)) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())) else {
            println!("{backends:?}: no device");
            continue;
        };
        let mut compositor = Compositor::new(&device, &queue);
        compositor.reset(WIDTH, HEIGHT);
        compositor.create_surface(1, WIDTH, HEIGHT).expect("surface");
        compositor.map_surface(1, 0, 0).expect("map");
        println!("{} ({:?}, {:?}), {WIDTH} x {HEIGHT}, median of {FRAMES} frames:", info.name, info.backend, info.device_type);
        for (name, regions) in [("full surface", &full[..]), ("200 x 200", &small[..]), ("planes only, no region", &[][..])] {
            // Warm up: pipelines, textures, clocks.
            for _ in 0..10 {
                frame(&device, &queue, &mut compositor, &main, &aux, regions);
            }
            let times: Vec<_> = (0..FRAMES).map(|_| frame(&device, &queue, &mut compositor, &main, &aux, regions)).collect();
            println!("  AVC444v2, both views, {name}: {:.2} ms", median(times).as_secs_f64() * 1000.0);
        }
        println!("  whole surface drawn again, no smoothing: {:.2} ms", time(|| redraw(&device, &queue, &mut compositor)));

        let mut smooth = Compositor::new(&device, &queue);
        smooth.set_smoothing(Some(Smoothing::default()));
        smooth.reset(WIDTH, HEIGHT);
        smooth.create_surface(1, WIDTH, HEIGHT).expect("surface");
        smooth.map_surface(1, 0, 0).expect("map");
        let coarse = [Region { rect: full[0], quality: 44 }];
        let ms = time(|| frame(&device, &queue, &mut smooth, &main, &aux, &coarse));
        println!("  AVC444v2, both views, full surface coarse, smoothing on: {ms:.2} ms");
        let stats = smooth.smoothing_stats();
        assert_eq!(stats.masked_pixels, u64::from(WIDTH) * u64::from(HEIGHT), "every pixel masked");
        let ms = time(|| redraw(&device, &queue, &mut smooth));
        println!("  whole surface drawn again, every pixel masked, smoothing on: {ms:.2} ms");
        let before = smooth.smoothing_stats().cpu_time;
        let frames = 50;
        for _ in 0..frames {
            redraw(&device, &queue, &mut smooth);
        }
        let cpu = (smooth.smoothing_stats().cpu_time - before).as_secs_f64() * 1000.0 / f64::from(frames);
        println!("  of which on the CPU recording the filter: {cpu:.3} ms");
    }
}
