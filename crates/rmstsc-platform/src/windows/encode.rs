//! The GPU encoder of `crate::encode` on Windows: the fork's Media Foundation encoder
//! (`ironrdp_egfx_native::MediaFoundationH264Encoder`) on the capture's Direct3D 11 device, or on
//! a device of its own for pictures that come from memory.

use ironrdp_egfx_native::{EncoderConfig, EncoderSelection, FrameSettings, MediaFoundationH264Encoder, QpControl};
use windows::Win32::Foundation::{E_NOINTERFACE, HMODULE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::core::Interface as _;

use crate::capture::{GpuDevice, GpuFrame, Rect};
use crate::encode::{EncodeError, Encoded, EncoderChoice, EncoderInfo};

/// The picture of an encoder for memory: a BGRA texture on its own device.
struct OwnPicture {
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
}

pub struct Encoder {
    encoder: MediaFoundationH264Encoder,
    own: Option<OwnPicture>,
    info: EncoderInfo,
}

fn selection(choice: EncoderChoice) -> EncoderSelection {
    match choice {
        EncoderChoice::Auto => EncoderSelection::HardwareThenSoftware,
        EncoderChoice::HardwareOnly => EncoderSelection::HardwareOnly,
        EncoderChoice::SoftwareOnly => EncoderSelection::SoftwareOnly,
    }
}

/// A device that can process video, on the default adapter of `driver`.
fn video_device(driver: D3D_DRIVER_TYPE) -> windows::core::Result<ID3D11Device> {
    let mut device = None;
    // SAFETY: no adapter, so any driver type is allowed; the out pointer is a valid local.
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }?;
    device.ok_or_else(windows::core::Error::empty)
}

/// Whether `device` has the video device every Media Foundation encoder needs: the picture is
/// converted to NV12 with its video processor (also for Microsoft's software encoder). A device
/// without one (Direct3D's software rasterizer, the only device on a machine without a GPU, such
/// as GitHub's hosted runners) answers the query with `E_NOINTERFACE`.
fn has_video(device: &ID3D11Device) -> Result<(), EncodeError> {
    match device.cast::<ID3D11VideoDevice>() {
        Ok(_) => Ok(()),
        // Only the code: the message windows-rs attaches to it can be a stale one of the thread's.
        Err(error) if error.code() == E_NOINTERFACE => {
            Err(EncodeError::NoVideoDevice(format!("the Direct3D 11 device has no video device (E_NOINTERFACE, {:#010X})", error.code().0)))
        }
        Err(error) => Err(EncodeError::Unavailable(format!("the Direct3D 11 video device could not be queried: {error}"))),
    }
}

/// A BGRA texture of `width` x `height` on `device`, black.
fn bgra_texture(device: &ID3D11Device, width: u32, height: u32) -> windows::core::Result<ID3D11Texture2D> {
    let description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: u32::try_from(D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0).unwrap_or(0),
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: valid device; the description and the out pointer are valid locals.
    unsafe { device.CreateTexture2D(&description, None, Some(&mut texture)) }?;
    texture.ok_or_else(windows::core::Error::empty)
}

impl Encoder {
    pub fn for_capture(device: &GpuDevice, width: u32, height: u32, choice: EncoderChoice) -> Result<Self, EncodeError> {
        Self::open(device.d3d11_device(), width, height, choice, None)
    }

    pub fn for_memory(width: u32, height: u32, choice: EncoderChoice) -> Result<Self, EncodeError> {
        let device = match video_device(D3D_DRIVER_TYPE_HARDWARE) {
            Ok(device) => device,
            // Without a GPU the software encoder can still work on the software rasterizer.
            Err(error) if choice != EncoderChoice::HardwareOnly => {
                tracing::debug!(%error, "no hardware Direct3D 11 device; the software rasterizer is used");
                video_device(D3D_DRIVER_TYPE_WARP).map_err(|e| EncodeError::Unavailable(format!("no Direct3D 11 device: {e}")))?
            }
            Err(error) => return Err(EncodeError::Unavailable(format!("no hardware Direct3D 11 device: {error}"))),
        };
        // SAFETY: valid device.
        let context = unsafe { device.GetImmediateContext() }.map_err(|e| EncodeError::Unavailable(e.to_string()))?;
        let texture = bgra_texture(&device, width, height).map_err(|e| EncodeError::Unavailable(format!("no picture texture: {e}")))?;
        Self::open(&device, width, height, choice, Some(OwnPicture { context, texture }))
    }

    fn open(device: &ID3D11Device, width: u32, height: u32, choice: EncoderChoice, own: Option<OwnPicture>) -> Result<Self, EncodeError> {
        has_video(device)?;
        let config = EncoderConfig { selection: selection(choice), ..EncoderConfig::new(width, height) };
        let mut encoder = MediaFoundationH264Encoder::new(device, config).map_err(|e| EncodeError::Unavailable(e.to_string()))?;
        let probe = encoder.probe_refinement().map_err(|e| EncodeError::Unavailable(format!("the first test frames failed: {e}")))?;
        let capabilities = encoder.capabilities();
        let info = EncoderInfo {
            name: capabilities.name.clone(),
            adapter: capabilities.adapter.clone(),
            hardware: capabilities.hardware,
            gpu_input: own.is_none(),
            qp_per_frame: capabilities.qp != QpControl::None,
            refines_still_picture: probe.refines,
            low_latency: capabilities.low_latency,
            intra_refresh: capabilities.intra_refresh.is_some(),
            roi: capabilities.roi,
        };
        tracing::debug!(?capabilities, ?probe, "GPU H.264 encoder set up");
        Ok(Self { encoder, own, info })
    }

    pub fn info(&self) -> &EncoderInfo {
        &self.info
    }

    pub fn size(&self) -> (u32, u32) {
        self.encoder.size()
    }

    pub fn update(&mut self, rect: Rect, bgra: &[u8]) -> bool {
        let Some(own) = &self.own else { return false };
        let (width, height) = self.encoder.size();
        let fits = !rect.is_empty()
            && rect.right() <= width
            && rect.bottom() <= height
            && usize::try_from(u64::from(rect.width) * u64::from(rect.height) * 4).is_ok_and(|len| bgra.len() == len);
        if !fits {
            return rect.is_empty() && bgra.is_empty();
        }
        let area = D3D11_BOX { left: rect.x, top: rect.y, front: 0, right: rect.right(), bottom: rect.bottom(), back: 1 };
        // SAFETY: valid context and texture; the box lies inside the texture (checked above) and
        // `bgra` holds `rect.height` rows of `rect.width * 4` bytes, the pitch given.
        unsafe { own.context.UpdateSubresource(&own.texture, 0, Some(&area), bgra.as_ptr().cast(), rect.width * 4, 0) };
        true
    }

    pub fn encode(&mut self, picture: Option<GpuFrame<'_>>, key: bool, qp: u8) -> Result<Encoded, EncodeError> {
        let texture = match (&self.own, &picture) {
            (Some(own), _) => &own.texture,
            (None, Some(picture)) => picture.d3d11_texture(),
            (None, None) => return Err(EncodeError::Failed("no picture to encode".into())),
        };
        let frame = self
            .encoder
            .encode(texture, FrameSettings { key_frame: key, qp: Some(qp) })
            .map_err(|e| EncodeError::Failed(e.to_string()))?;
        Ok(Encoded { data: frame.data, key: frame.key, convert: frame.convert, encode: frame.encode })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "encode_tests.rs"]
mod tests;
