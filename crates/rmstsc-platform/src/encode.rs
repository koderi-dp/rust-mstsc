//! H.264 encoding on the GPU for the standalone server (plan 5 task 4). Windows: a Media
//! Foundation encoder transform (the fork's `ironrdp-egfx-native`), the GPU's own on the picture's
//! adapter, else Microsoft's software one; the picture is converted to NV12 on the GPU and, on the
//! hardware path, never read back to memory. Every other OS: [`EncodeError::NotSupported`] (a
//! VA-API or Vulkan Video encoder would go here).
//!
//! The types are OS-neutral. Pictures come either as a capture's [`GpuFrame`] (on the capture's
//! [`GpuDevice`]) or, for sources without one (the test pattern, tests), as changed areas in
//! memory, which the encoder keeps in a picture of its own on the GPU.

use std::fmt;
use std::time::Duration;

use crate::capture::{GpuDevice, GpuFrame, Rect};

/// Which encoders may be used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EncoderChoice {
    /// The GPU's encoder, else the OS's software encoder.
    #[default]
    Auto,
    /// Only the GPU's encoder.
    HardwareOnly,
    /// Only the OS's software encoder.
    SoftwareOnly,
}

/// What the encoder that was set up can do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderInfo {
    /// The encoder's name, as the OS gives it.
    pub name: String,
    /// The GPU the pictures are on.
    pub adapter: String,
    /// The GPU encodes (otherwise software, on the CPU).
    pub hardware: bool,
    /// Pictures come as a capture's GPU frames (otherwise from memory).
    pub gpu_input: bool,
    /// The quantiser can be chosen per frame.
    pub qp_per_frame: bool,
    /// An unchanged picture sent again at a lower quantiser comes out sharper as an ordinary
    /// frame (measured when the encoder starts), so a change of quality needs no key frame.
    pub refines_still_picture: bool,
    pub low_latency: bool,
    /// Gradual intra refresh is offered (whether it is usable is another matter; see the plan).
    pub intra_refresh: bool,
    /// Regions of interest (a quantiser per area) are offered.
    pub roi: bool,
}

impl fmt::Display for EncoderInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} on {} ({})", self.name, self.adapter, if self.hardware { "GPU" } else { "CPU" })
    }
}

/// One encoded picture.
#[derive(Debug)]
pub struct Encoded {
    /// Annex B, parameter sets before each IDR frame.
    pub data: Vec<u8>,
    pub key: bool,
    /// Converting the picture (and, for the software encoder, reading it back).
    pub convert: Duration,
    /// Encoding it.
    pub encode: Duration,
}

/// Why the GPU encoder cannot be used, or failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// No GPU encoder on this OS.
    NotSupported,
    /// No encoder of the kind asked for could be set up here; the text says why.
    Unavailable(String),
    /// The graphics device the pictures are on cannot process video, so no encoder can convert
    /// its pictures; the text says why. Windows: a Direct3D 11 device without a video device, such
    /// as Direct3D's software rasterizer on a machine without a GPU.
    NoVideoDevice(String),
    /// Encoding failed (the device may have been lost); make a new encoder.
    Failed(String),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSupported => write!(f, "GPU H.264 encoding is not supported on this operating system"),
            Self::Unavailable(why) => write!(f, "no H.264 encoder could be set up: {why}"),
            Self::NoVideoDevice(why) => write!(f, "no H.264 encoder could be set up: the graphics device cannot process video: {why}"),
            Self::Failed(why) => write!(f, "H.264 encoding failed: {why}"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// An H.264 encoder for one desktop's pictures. Use it on the thread that made it.
pub struct GpuEncoder {
    #[cfg(windows)]
    inner: crate::windows::encode::Encoder,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl fmt::Debug for GpuEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GpuEncoder").field("info", self.info()).finish_non_exhaustive()
    }
}

impl GpuEncoder {
    /// An encoder for a capture's pictures of `width` x `height` on `device`, given to
    /// [`GpuEncoder::encode`] as [`GpuFrame`]s.
    pub fn for_capture(device: &GpuDevice, width: u32, height: u32, choice: EncoderChoice) -> Result<Self, EncodeError> {
        #[cfg(windows)]
        {
            Ok(Self { inner: crate::windows::encode::Encoder::for_capture(device, width, height, choice)? })
        }
        #[cfg(not(windows))]
        {
            let _ = (device, width, height, choice);
            Err(EncodeError::NotSupported)
        }
    }

    /// An encoder for pictures of `width` x `height` given as changed areas in memory
    /// ([`GpuEncoder::update`]), kept on the default GPU.
    pub fn for_memory(width: u32, height: u32, choice: EncoderChoice) -> Result<Self, EncodeError> {
        #[cfg(windows)]
        {
            Ok(Self { inner: crate::windows::encode::Encoder::for_memory(width, height, choice)? })
        }
        #[cfg(not(windows))]
        {
            let _ = (width, height, choice);
            Err(EncodeError::NotSupported)
        }
    }

    pub fn info(&self) -> &EncoderInfo {
        #[cfg(windows)]
        {
            self.inner.info()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// The picture's size.
    pub fn size(&self) -> (u32, u32) {
        #[cfg(windows)]
        {
            self.inner.size()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// Puts `rect` of the picture from `bgra` (tight rows of `rect.width` BGRA pixels) into the
    /// encoder's own picture. `false`, changing nothing, for an encoder of a capture's pictures or
    /// when they do not fit.
    pub fn update(&mut self, rect: Rect, bgra: &[u8]) -> bool {
        #[cfg(windows)]
        {
            self.inner.update(rect, bgra)
        }
        #[cfg(not(windows))]
        {
            let _ = (rect, bgra);
            match self._never {}
        }
    }

    /// Encodes `picture` (an encoder of a capture's pictures) or its own picture (an encoder for
    /// memory, `picture` `None`) at quantiser `qp`, as a key frame when `key`.
    pub fn encode(&mut self, picture: Option<GpuFrame<'_>>, key: bool, qp: u8) -> Result<Encoded, EncodeError> {
        #[cfg(windows)]
        {
            self.inner.encode(picture, key, qp)
        }
        #[cfg(not(windows))]
        {
            let _ = (picture, key, qp);
            match self._never {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn other_systems_have_no_gpu_encoder_yet() {
        assert_eq!(GpuEncoder::for_memory(64, 64, EncoderChoice::Auto).err(), Some(EncodeError::NotSupported));
    }

    #[test]
    fn errors_say_what_happened() {
        assert!(EncodeError::Unavailable("no GPU".into()).to_string().contains("no GPU"));
        assert!(EncodeError::Failed("device removed".into()).to_string().contains("device removed"));
        assert!(EncodeError::NoVideoDevice("no video device".into()).to_string().contains("cannot process video: no video device"));
    }
}
