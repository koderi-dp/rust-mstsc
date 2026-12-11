//! Shared NV12 textures and fences opened in wgpu on DirectX 12 (see `crate::gpu_share`).

use wgpu::hal::api::Dx12;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_DIMENSION_TEXTURE2D, ID3D12Fence, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

use crate::gpu_share::{AdapterLuid, GpuShareError, ImportedNv12, RecentById, SharedFenceValue, SharedNv12Texture};

/// Textures kept open: a decoder's pool holds at most eight, and a connection has a decoder per
/// surface, of which there are rarely more than a few.
const TEXTURES_KEPT: usize = 32;
/// Fences kept open: one per decoder.
const FENCES_KEPT: usize = 8;

fn error(what: &str, error: impl std::fmt::Display) -> GpuShareError {
    GpuShareError(format!("{what}: {error}"))
}

fn handle(value: usize) -> HANDLE {
    HANDLE(std::ptr::without_provenance_mut(value))
}

pub fn adapter_luid(device: &wgpu::Device) -> Option<AdapterLuid> {
    // SAFETY: the guard is only used to read the adapter's LUID and dropped at once; nothing is
    // destroyed through it.
    let hal = unsafe { device.as_hal::<Dx12>() }?;
    // SAFETY: valid device; `GetAdapterLuid` has no preconditions.
    let luid = unsafe { hal.raw_device().GetAdapterLuid() };
    Some(AdapterLuid { low_part: luid.LowPart, high_part: luid.HighPart })
}

pub struct Importer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter: AdapterLuid,
    textures: RecentById<ImportedNv12>,
    fences: RecentById<ID3D12Fence>,
}

impl Importer {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Result<Self, GpuShareError> {
        let adapter = adapter_luid(device).ok_or_else(|| GpuShareError("the device does not run on DirectX 12".to_owned()))?;
        if !device.features().contains(wgpu::Features::TEXTURE_FORMAT_NV12) {
            return Err(GpuShareError("the device was opened without NV12 textures".to_owned()));
        }
        // SAFETY: the guard is only checked for presence and dropped at once.
        if unsafe { queue.as_hal::<Dx12>() }.is_none() {
            return Err(GpuShareError("the queue does not run on DirectX 12".to_owned()));
        }
        Ok(Self {
            device: device.clone(),
            queue: queue.clone(),
            adapter,
            textures: RecentById::new(TEXTURES_KEPT),
            fences: RecentById::new(FENCES_KEPT),
        })
    }

    pub fn adapter(&self) -> AdapterLuid {
        self.adapter
    }

    pub fn import(&mut self, shared: &SharedNv12Texture) -> Result<ImportedNv12, GpuShareError> {
        if shared.width == 0 || shared.height == 0 {
            return Err(GpuShareError("an empty picture".to_owned()));
        }
        let device = &self.device;
        self.textures.get_or_open(shared.id, || open_texture(device, shared))
    }

    pub fn wait_before_next_submit(&mut self, fence: &SharedFenceValue) -> Result<(), GpuShareError> {
        let device = &self.device;
        let opened = self.fences.get_or_open(fence.id, || open_shared::<ID3D12Fence>(device, fence.handle))?;
        // SAFETY: the guard is only used to stage a wait and dropped at once; nothing is destroyed
        // through it. The wait is on a fence of this adapter that its maker signals.
        let queue = unsafe { self.queue.as_hal::<Dx12>() }.ok_or_else(|| GpuShareError("the queue does not run on DirectX 12".to_owned()))?;
        queue.add_wait_fence(opened, fence.value);
        Ok(())
    }
}

/// Opens an NT handle of a shared resource or fence on `device`.
fn open_shared<T: windows::core::Interface>(device: &wgpu::Device, value: usize) -> Result<T, GpuShareError> {
    // SAFETY: the guard is only used to open the handle and dropped at once; nothing is destroyed
    // through it.
    let hal = unsafe { device.as_hal::<Dx12>() }.ok_or_else(|| GpuShareError("the device does not run on DirectX 12".to_owned()))?;
    let mut opened: Option<T> = None;
    // SAFETY: valid device; the runtime checks the handle (a value that is not an open shared NT
    // handle of a `T` fails), and the out pointer is a valid local.
    unsafe { hal.raw_device().OpenSharedHandle(handle(value), &mut opened) }.map_err(|e| error("cannot open the shared handle", e))?;
    opened.ok_or_else(|| GpuShareError("opening the shared handle returned nothing".to_owned()))
}

/// Opens `shared` and wraps it into wgpu, after checking it is what wgpu will be told it is.
fn open_texture(device: &wgpu::Device, shared: &SharedNv12Texture) -> Result<ImportedNv12, GpuShareError> {
    let resource: ID3D12Resource = open_shared(device, shared.handle)?;
    // SAFETY: valid resource.
    let description = unsafe { resource.GetDesc() };
    let width = u32::try_from(description.Width).map_err(|e| error("texture too wide", e))?;
    let is_nv12_picture = description.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && description.Format == DXGI_FORMAT_NV12
        && description.MipLevels == 1
        && description.DepthOrArraySize == 1
        && description.SampleDesc.Count == 1
        && width >= shared.width
        && description.Height >= shared.height;
    if !is_nv12_picture {
        return Err(GpuShareError(format!(
            "the shared texture is not a {} x {} NV12 picture: {:?} {:?}, {} x {}, {} mips, {} layers, {} samples",
            shared.width,
            shared.height,
            description.Dimension,
            description.Format,
            description.Width,
            description.Height,
            description.MipLevels,
            description.DepthOrArraySize,
            description.SampleDesc.Count
        )));
    }
    let size = wgpu::Extent3d { width, height: description.Height, depth_or_array_layers: 1 };
    // SAFETY: the description matches the resource, as checked above: a 2D NV12 texture of `size`
    // with one mip level, one array layer and one sample.
    let hal_texture = unsafe { wgpu::hal::dx12::Device::texture_from_raw(resource, wgpu::TextureFormat::NV12, wgpu::TextureDimension::D2, size, 1, 1) };
    let descriptor = wgpu::TextureDescriptor {
        label: Some("rmstsc shared NV12 picture"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::NV12,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    };
    // SAFETY: the texture was opened on this device's `ID3D12Device` and is described by
    // `descriptor` (checked above). Its maker initialized it, and every read waits for its fence
    // (`wait_before_next_submit`). Its real state is `COMMON`, as a resource opened from a shared
    // handle is; declaring the shader-read state `RESOURCE`, the only one wgpu will use it in
    // (usage `TEXTURE_BINDING`), makes wgpu record no barrier: D3D12 promotes a texture from
    // `COMMON` to a shader-read state at its first read in an `ExecuteCommandLists` and decays it
    // back to `COMMON` at the end, which is the state the other device expects to write it in.
    let texture = unsafe { device.create_texture_from_hal::<Dx12>(hal_texture, &descriptor, wgpu::TextureUses::RESOURCE) };
    let plane = |format, aspect| texture.create_view(&wgpu::TextureViewDescriptor { format: Some(format), aspect, ..Default::default() });
    Ok(ImportedNv12 {
        luma: plane(wgpu::TextureFormat::R8Unorm, wgpu::TextureAspect::Plane0),
        chroma: plane(wgpu::TextureFormat::Rg8Unorm, wgpu::TextureAspect::Plane1),
        texture,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "gpu_share_tests.rs"]
mod tests;
