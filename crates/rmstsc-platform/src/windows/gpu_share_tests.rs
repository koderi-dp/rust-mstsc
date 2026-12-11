//! A Direct3D 11 device made here writes known bytes into a shared NV12 texture and signals a
//! shared fence, as a hardware decoder does; wgpu on DirectX 12 imports both, samples the planes
//! with a small shader, and the bytes are read back. Skipped without a DirectX 12 adapter with NV12.

use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{GENERIC_ALL, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_FLAG, D3D11_FENCE_FLAG_SHARED, D3D11_MAP_WRITE,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11Device5, ID3D11DeviceContext4, ID3D11Fence,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D12::ID3D12Fence;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter, IDXGIFactory1, IDXGIResource1};
use windows::core::Interface as _;

use super::*;
use crate::gpu_share::Nv12Importer;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;

/// A wgpu device on a DirectX 12 hardware adapter with NV12 textures, or `None`.
fn dx12_gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    let instance = wgpu::Instance::new(descriptor);
    let options = wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::HighPerformance, ..Default::default() };
    let adapter = pollster::block_on(instance.request_adapter(&options)).ok()?;
    if adapter.get_info().device_type == wgpu::DeviceType::Cpu || !adapter.features().contains(wgpu::Features::TEXTURE_FORMAT_NV12) {
        return None;
    }
    let descriptor = wgpu::DeviceDescriptor { required_features: wgpu::Features::TEXTURE_FORMAT_NV12, ..Default::default() };
    pollster::block_on(adapter.request_device(&descriptor)).ok()
}

fn flag(value: i32) -> u32 {
    u32::try_from(value).unwrap()
}

/// The test's own picture maker: a Direct3D 11 device on the importer's adapter.
struct Writer {
    device: ID3D11Device,
    context: ID3D11DeviceContext4,
}

impl Writer {
    fn on(luid: AdapterLuid) -> Self {
        // SAFETY: creates a factory; no preconditions.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.unwrap();
        let adapter = (0..)
            .map_while(|index| {
                // SAFETY: valid factory; enumeration ends with an error.
                unsafe { factory.EnumAdapters1(index) }.ok()
            })
            .find(|adapter| {
                // SAFETY: valid adapter.
                let found = unsafe { adapter.GetDesc1() }.unwrap().AdapterLuid;
                (found.LowPart, found.HighPart) == (luid.low_part, luid.high_part)
            })
            .expect("a DXGI adapter with the wgpu device's LUID");
        let adapter: IDXGIAdapter = adapter.cast().unwrap();
        let mut device = None;
        // SAFETY: valid adapter; the out pointer is a valid local.
        unsafe {
            D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_FLAG(0), None, D3D11_SDK_VERSION, Some(&mut device), None, None)
        }
        .unwrap();
        let device = device.unwrap();
        // SAFETY: valid device.
        let context = unsafe { device.GetImmediateContext() }.unwrap().cast().unwrap();
        Self { device, context }
    }

    fn texture(&self, description: &D3D11_TEXTURE2D_DESC) -> ID3D11Texture2D {
        let mut texture = None;
        // SAFETY: valid device; the description and the out pointer are valid locals.
        unsafe { self.device.CreateTexture2D(description, None, Some(&mut texture)) }.unwrap();
        texture.unwrap()
    }

    fn nv12(usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE, bind: u32, cpu: u32, misc: u32) -> D3D11_TEXTURE2D_DESC {
        D3D11_TEXTURE2D_DESC {
            Width: WIDTH,
            Height: HEIGHT,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: misc,
        }
    }

    /// A shareable NV12 texture, as a decoder makes it, and its NT handle.
    fn shared_texture(&self) -> (ID3D11Texture2D, OwnedHandle) {
        let misc = flag(D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0);
        let texture = self.texture(&Self::nv12(D3D11_USAGE_DEFAULT, flag(D3D11_BIND_SHADER_RESOURCE.0), 0, misc));
        let resource: IDXGIResource1 = texture.cast().unwrap();
        // SAFETY: valid resource created shareable with an NT handle.
        let handle = unsafe { resource.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0, None) }.unwrap();
        // SAFETY: the handle was just created and nothing else owns it.
        (texture, unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }

    /// A shared fence at 0 and its NT handle.
    fn shared_fence(&self) -> (ID3D11Fence, OwnedHandle) {
        let device: ID3D11Device5 = self.device.cast().unwrap();
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: valid device; the out pointer is a valid local.
        unsafe { device.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence) }.unwrap();
        let fence = fence.unwrap();
        // SAFETY: valid shared fence.
        let handle = unsafe { fence.CreateSharedHandle(None, GENERIC_ALL.0, None) }.unwrap();
        // SAFETY: the handle was just created and nothing else owns it.
        (fence, unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }

    /// A staging texture holding `pattern`'s picture.
    fn picture(&self, pattern: fn(u32, u32) -> [u8; 3]) -> ID3D11Texture2D {
        let staging = self.texture(&Self::nv12(D3D11_USAGE_STAGING, 0, flag(D3D11_CPU_ACCESS_WRITE.0), 0));
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: valid staging texture with CPU write access; the out pointer is a valid local.
        unsafe { self.context.Map(&staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped)) }.unwrap();
        let pitch = mapped.RowPitch as usize;
        let rows = HEIGHT as usize;
        // NV12 maps as the luma rows, then the chroma rows (U, V pairs) at `pitch * height`.
        // SAFETY: the mapped texture holds `pitch * rows * 3 / 2` writable bytes until `Unmap`.
        let bytes = unsafe { std::slice::from_raw_parts_mut(mapped.pData.cast::<u8>(), pitch * rows * 3 / 2) };
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let [luma, u, v] = pattern(x, y);
                bytes[y as usize * pitch + x as usize] = luma;
                if x % 2 == 0 && y % 2 == 0 {
                    let at = pitch * rows + (y / 2) as usize * pitch + x as usize;
                    bytes[at] = u;
                    bytes[at + 1] = v;
                }
            }
        }
        // SAFETY: balances the `Map` above.
        unsafe { self.context.Unmap(&staging, 0) };
        staging
    }

    /// Queues: wait for `gate` (if given) to reach 1, copy `from` into `to`, signal `fence` with
    /// `value`; then flushes.
    fn copy_and_signal(&self, gate: Option<&ID3D11Fence>, from: &ID3D11Texture2D, to: &ID3D11Texture2D, fence: &ID3D11Fence, value: u64) {
        if let Some(gate) = gate {
            // SAFETY: valid context and fence.
            unsafe { self.context.Wait(gate, 1) }.unwrap();
        }
        // SAFETY: valid textures of the same size and format on this device.
        unsafe { self.context.CopyResource(to, from) };
        // SAFETY: valid context and fence.
        unsafe { self.context.Signal(fence, value) }.unwrap();
        // SAFETY: valid context.
        unsafe { self.context.Flush() };
    }
}

/// Waits on the CPU until `fence` reaches `value`.
fn wait_cpu(fence: &ID3D11Fence, value: u64) {
    let started = Instant::now();
    // SAFETY: valid fence.
    while unsafe { fence.GetCompletedValue() } < value {
        assert!(started.elapsed() < Duration::from_secs(5), "the fence did not reach {value}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn pattern_a(x: u32, y: u32) -> [u8; 3] {
    let (cx, cy) = (x / 2, y / 2);
    [((x * 3 + y * 5) % 256) as u8, ((cx * 7 + cy) % 256) as u8, ((cx + cy * 11 + 50) % 256) as u8]
}

fn pattern_b(x: u32, y: u32) -> [u8; 3] {
    pattern_a(x, y).map(|value| 255 - value)
}

/// `pattern`'s picture as the shader writes it: Y, U, V, 255 per pixel.
fn expected(pattern: fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    let mut rgba = Vec::new();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            // Chroma comes from the top left pixel of each 2 x 2 block, where `picture` wrote it.
            let [_, u, v] = pattern(x & !1, y & !1);
            rgba.extend_from_slice(&[pattern(x, y)[0], u, v, 255]);
        }
    }
    rgba
}

const SHADER: &str = r#"
@group(0) @binding(0) var luma: texture_2d<f32>;
@group(0) @binding(1) var chroma: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    return vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

// k/255 read from an 8-bit plane and written to an 8-bit target is k again.
@fragment
fn fs(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {
    let xy = vec2<i32>(p.xy);
    let uv = textureLoad(chroma, xy / 2, 0).rg;
    return vec4<f32>(textureLoad(luma, xy, 0).r, uv.r, uv.g, 1.0);
}
"#;

/// Draws the imported planes into an RGBA picture and copies it to a buffer, in one submission.
fn submit_read(device: &wgpu::Device, queue: &wgpu::Queue, imported: &ImportedNv12) -> wgpu::Buffer {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: None, source: wgpu::ShaderSource::Wgsl(SHADER.into()) });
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
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: None, entries: &[entry(0), entry(1)] });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(&layout)], immediate_size: 0 });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState { format: wgpu::TextureFormat::Rgba8Unorm, blend: None, write_mask: wgpu::ColorWrites::ALL })],
        }),
        multiview_mask: None,
        cache: None,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&imported.luma) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&imported.chroma) },
        ],
    });
    let size = wgpu::Extent3d { width: WIDTH, height: HEIGHT, depth_or_array_layers: 1 };
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&Default::default());
    // 64 pixels of 4 bytes: rows need no padding.
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(WIDTH * HEIGHT * 4),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(WIDTH * 4), rows_per_image: None },
        },
        size,
    );
    queue.submit([encoder.finish()]);
    buffer
}

fn finish_read(device: &wgpu::Device, buffer: &wgpu::Buffer) -> Vec<u8> {
    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |result| result.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let bytes = slice.get_mapped_range().unwrap().to_vec();
    buffer.unmap();
    bytes
}

fn value(handle: &OwnedHandle) -> usize {
    handle.as_raw_handle().addr()
}

#[test]
fn a_shared_nv12_texture_reads_back_as_written_through_its_planes() {
    let Some((device, queue)) = dx12_gpu() else {
        eprintln!("SKIPPED: no DirectX 12 hardware adapter with NV12 textures");
        return;
    };
    let mut importer = Nv12Importer::new(&device, &queue).unwrap();
    assert_eq!(crate::gpu_share::adapter_luid(&device), Some(importer.adapter()));
    let writer = Writer::on(importer.adapter());
    let (texture, texture_handle) = writer.shared_texture();
    let (fence, fence_handle) = writer.shared_fence();
    writer.copy_and_signal(None, &writer.picture(pattern_a), &texture, &fence, 1);

    let shared = SharedNv12Texture { handle: value(&texture_handle), id: 7, width: WIDTH, height: HEIGHT };
    importer.wait_before_next_submit(&SharedFenceValue { handle: value(&fence_handle), id: 9, value: 1 }).unwrap();
    let imported = importer.import(&shared).unwrap();
    assert_eq!(imported.texture.format(), wgpu::TextureFormat::NV12);
    assert_eq!(finish_read(&device, &submit_read(&device, &queue, &imported)), expected(pattern_a));

    // Kept by id: the same id is not opened again, even with a handle that no longer works.
    let again = importer.import(&SharedNv12Texture { handle: 0, ..shared }).unwrap();
    assert_eq!(again.texture, imported.texture);
}

#[test]
fn handles_that_are_not_an_nv12_picture_of_the_size_are_refused() {
    let Some((device, queue)) = dx12_gpu() else {
        eprintln!("SKIPPED: no DirectX 12 hardware adapter with NV12 textures");
        return;
    };
    let mut importer = Nv12Importer::new(&device, &queue).unwrap();
    let writer = Writer::on(importer.adapter());
    let (_texture, texture_handle) = writer.shared_texture();
    let (_fence, fence_handle) = writer.shared_fence();
    let too_large = SharedNv12Texture { handle: value(&texture_handle), id: 1, width: WIDTH + 2, height: HEIGHT };
    assert!(importer.import(&too_large).unwrap_err().0.contains("not a"), "a picture larger than the texture");
    let fence_as_texture = SharedNv12Texture { handle: value(&fence_handle), id: 2, width: WIDTH, height: HEIGHT };
    assert!(importer.import(&fence_as_texture).is_err());
    let nothing = SharedNv12Texture { handle: 0, id: 3, width: WIDTH, height: HEIGHT };
    assert!(importer.import(&nothing).is_err());
    assert!(importer.wait_before_next_submit(&SharedFenceValue { handle: 0, id: 4, value: 1 }).is_err());
}

/// The writer's copy is held back on its GPU until the test opens a gate. Read without the fence
/// wait, the texture still shows the old picture; read with it, the GPU waits for the copy, which
/// the gate releases only after the read was submitted.
#[test]
fn the_fence_wait_orders_the_read_after_the_write() {
    let Some((device, queue)) = dx12_gpu() else {
        eprintln!("SKIPPED: no DirectX 12 hardware adapter with NV12 textures");
        return;
    };
    let mut importer = Nv12Importer::new(&device, &queue).unwrap();
    let writer = Writer::on(importer.adapter());
    let (texture, texture_handle) = writer.shared_texture();
    let (fence, fence_handle) = writer.shared_fence();
    let (gate, gate_handle) = writer.shared_fence();
    let (old, new) = (writer.picture(pattern_a), writer.picture(pattern_b));
    writer.copy_and_signal(None, &old, &texture, &fence, 1);
    wait_cpu(&fence, 1);
    writer.copy_and_signal(Some(&gate), &new, &texture, &fence, 2);

    let shared = SharedNv12Texture { handle: value(&texture_handle), id: 1, width: WIDTH, height: HEIGHT };
    let imported = importer.import(&shared).unwrap();
    let unordered = finish_read(&device, &submit_read(&device, &queue, &imported));
    assert_eq!(unordered, expected(pattern_a), "without the wait the read comes before the held-back write");

    importer.wait_before_next_submit(&SharedFenceValue { handle: value(&fence_handle), id: 2, value: 2 }).unwrap();
    let pending = submit_read(&device, &queue, &imported);
    // Opens the gate from the CPU, through the fence opened on DirectX 12.
    let gate: ID3D12Fence = {
        // SAFETY: the guard is only used to open the gate's handle in this test.
        let hal = unsafe { device.as_hal::<Dx12>() }.unwrap();
        let mut opened: Option<ID3D12Fence> = None;
        // SAFETY: valid device and shared fence handle; the out pointer is a valid local.
        unsafe { hal.raw_device().OpenSharedHandle(HANDLE(gate_handle.as_raw_handle()), &mut opened) }.unwrap();
        opened.unwrap()
    };
    // SAFETY: valid fence; signalling it from the CPU releases the writer's queued copy.
    unsafe { gate.Signal(1) }.unwrap();
    assert_eq!(finish_read(&device, &pending), expected(pattern_b), "with the wait the read sees the write");
    wait_cpu(&fence, 2);
}
