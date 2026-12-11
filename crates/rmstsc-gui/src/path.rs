//! The window's display path: whether H.264 is asked for, where the desktop is composed, and where
//! H.264 is decoded, with the reason for every piece that is not the fast one. Pure.
//!
//! The fast path is the default, as in mstsc: H.264 asked for, the desktop composed on the GPU
//! (`crate::compose`), and on Windows with DirectX 12 the pictures decoded on the GPU and kept
//! there. `--no-h264`, `--no-gpu-compose` and `--no-gpu-decode` turn pieces off. A piece that
//! cannot work falls back on its own, and the window logs the path in use once per connection:
//!
//! - the compositor cannot be created at start-up: the framebuffer composes on the CPU and is
//!   uploaded, as before GPU composition existed;
//! - GPU decode cannot work (another OS, another backend than DirectX 12, no NV12 textures, the
//!   decoder's shared textures cannot be opened): H.264 is decoded on the CPU and composed on the
//!   GPU;
//! - GPU decode fails during a session, or the device keeps being lost (`crate::display`): the
//!   connection is resumed with H.264 decoded on the CPU, and the run stays so.

/// What the command line asks for; everything is on unless turned off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Asked {
    /// Ask the server for H.264 (off with `--no-h264`).
    pub h264: bool,
    /// Compose on the GPU (off with `--no-gpu-compose`).
    pub gpu_compose: bool,
    /// Decode H.264 on the GPU where it can work (off with `--no-gpu-decode`).
    pub gpu_decode: bool,
}

impl Asked {
    /// Everything on: what a double click gets.
    #[cfg(test)]
    pub const DEFAULT: Asked = Asked { h264: true, gpu_compose: true, gpu_decode: true };

    /// From the negative flags. Without GPU composition there is no GPU decode: a picture decoded on
    /// the GPU would be copied back to memory, which is slower than CPU decode (measured
    /// 2026-12-10). Without H.264 there is nothing to decode.
    pub fn from_flags(no_h264: bool, no_gpu_compose: bool, no_gpu_decode: bool) -> Self {
        Asked { h264: !no_h264, gpu_compose: !no_gpu_compose, gpu_decode: !no_h264 && !no_gpu_compose && !no_gpu_decode }
    }

    /// H.264 pictures are to be decoded on the GPU and kept there, where that can work.
    pub fn gpu_pictures(&self) -> bool {
        self.h264 && self.gpu_compose && self.gpu_decode
    }
}

/// Why H.264 pictures are decoded on the CPU instead of on the GPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CpuDecode {
    /// `--no-h264`: there are no H.264 pictures.
    NoH264,
    /// `--no-gpu-compose`.
    NoGpuCompose,
    /// `--no-gpu-decode`.
    NoGpuDecode,
    /// The compositor cannot be created, so the framebuffer composes.
    CompositorUnavailable,
    /// Pictures stay on the GPU only on Windows.
    NotWindows,
    /// The window draws with this backend; only DirectX 12 opens the decoder's textures.
    Backend(wgpu::Backend),
    /// DirectX 12, but the import cannot be set up (no NV12 textures, or the importer failed).
    Unavailable(String),
    /// The GPU decoder's pictures could not be used during a session.
    FailedInSession(String),
    /// The graphics device was lost repeatedly (`crate::display::StepDown::GpuPicturesOff`).
    SteppedDown,
}

impl CpuDecode {
    pub fn describe(&self) -> String {
        match self {
            CpuDecode::NoH264 => "no H.264 asked for (--no-h264)".to_owned(),
            CpuDecode::NoGpuCompose => "--no-gpu-compose".to_owned(),
            CpuDecode::NoGpuDecode => "--no-gpu-decode".to_owned(),
            CpuDecode::CompositorUnavailable => "the desktop is not composed on the GPU".to_owned(),
            CpuDecode::NotWindows => "pictures stay on the GPU only on Windows".to_owned(),
            CpuDecode::Backend(backend) => format!("the window draws with {backend:?}, and only DirectX 12 opens the decoder's pictures"),
            CpuDecode::Unavailable(why) => format!("pictures on the GPU cannot be opened: {why}"),
            CpuDecode::FailedInSession(why) => format!("the GPU decoder's pictures failed during the session: {why}"),
            CpuDecode::SteppedDown => "the graphics device was lost repeatedly".to_owned(),
        }
    }
}

/// Whether the window's device takes pictures that stay on the GPU: on Windows, on DirectX 12, when
/// `import` (NV12 textures and the importer) worked.
pub fn gpu_pictures(windows: bool, backend: wgpu::Backend, import: Result<(), String>) -> Result<(), CpuDecode> {
    if !windows {
        return Err(CpuDecode::NotWindows);
    }
    if backend != wgpu::Backend::Dx12 {
        return Err(CpuDecode::Backend(backend));
    }
    import.map_err(CpuDecode::Unavailable)
}

/// The display path in use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Path {
    /// H.264 is asked for.
    pub h264: bool,
    /// `None`: composed on the GPU. Otherwise why the framebuffer composes on the CPU.
    pub cpu_compose: Option<String>,
    /// `None`: H.264 decoded on the GPU, the pictures staying there. Otherwise why the CPU decodes.
    pub cpu_decode: Option<CpuDecode>,
}

impl Path {
    /// The path for what was `asked`, given whether the compositor could be created and whether the
    /// device takes pictures on the GPU (see [`gpu_pictures`]; a reason decided earlier in the run,
    /// such as a failure during a session, is passed here and stays).
    pub fn resolve(asked: Asked, compositor: &Result<(), String>, pictures: &Result<(), CpuDecode>) -> Path {
        let cpu_compose = if !asked.gpu_compose {
            Some("--no-gpu-compose".to_owned())
        } else {
            compositor.as_ref().err().map(|why| format!("the GPU compositor cannot be created: {why}"))
        };
        let cpu_decode = if !asked.h264 {
            Some(CpuDecode::NoH264)
        } else if !asked.gpu_compose {
            Some(CpuDecode::NoGpuCompose)
        } else if !asked.gpu_decode {
            Some(CpuDecode::NoGpuDecode)
        } else if cpu_compose.is_some() {
            Some(CpuDecode::CompositorUnavailable)
        } else {
            pictures.as_ref().err().cloned()
        };
        Path { h264: asked.h264, cpu_compose, cpu_decode }
    }

    /// The desktop is composed on the GPU.
    pub fn gpu_compose(&self) -> bool {
        self.cpu_compose.is_none()
    }

    /// H.264 pictures are decoded on the GPU and stay there.
    pub fn gpu_pictures(&self) -> bool {
        self.cpu_decode.is_none()
    }

    /// The log line's values: the codec request, the composition, the decode.
    pub fn describe(&self) -> (String, String, String) {
        let h264 = if self.h264 { "asked for".to_owned() } else { "not asked for (--no-h264)".to_owned() };
        let composition = match &self.cpu_compose {
            None => "GPU".to_owned(),
            Some(why) => format!("CPU ({why})"),
        };
        let decode = match &self.cpu_decode {
            None => "GPU, pictures stay on the GPU".to_owned(),
            Some(CpuDecode::NoH264) => "none (no H.264)".to_owned(),
            Some(why) => format!("CPU ({})", why.describe()),
        };
        (h264, composition, decode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::Backend::{Dx12, Gl, Vulkan};

    const OK: Result<(), String> = Ok(());

    #[test]
    fn a_double_click_asks_for_everything() {
        assert_eq!(Asked::from_flags(false, false, false), Asked::DEFAULT);
        assert_eq!(Asked::DEFAULT, Asked { h264: true, gpu_compose: true, gpu_decode: true });
    }

    #[test]
    fn no_gpu_compose_or_no_h264_implies_no_gpu_decode() {
        assert_eq!(Asked::from_flags(false, true, false), Asked { h264: true, gpu_compose: false, gpu_decode: false });
        assert_eq!(Asked::from_flags(true, false, false), Asked { h264: false, gpu_compose: true, gpu_decode: false });
        assert_eq!(Asked::from_flags(false, false, true), Asked { h264: true, gpu_compose: true, gpu_decode: false });
    }

    #[test]
    fn the_default_on_windows_with_directx_12_is_the_fast_path() {
        let path = Path::resolve(Asked::DEFAULT, &OK, &gpu_pictures(true, Dx12, Ok(())));
        assert_eq!(path, Path { h264: true, cpu_compose: None, cpu_decode: None });
        assert!(path.gpu_compose() && path.gpu_pictures());
        let (h264, composition, decode) = path.describe();
        assert_eq!((h264.as_str(), composition.as_str(), decode.as_str()), ("asked for", "GPU", "GPU, pictures stay on the GPU"));
    }

    #[test]
    fn gpu_decode_falls_back_to_the_cpu_elsewhere_and_composition_stays_on_the_gpu() {
        for (pictures, why) in [
            (gpu_pictures(false, Vulkan, Ok(())), CpuDecode::NotWindows),
            (gpu_pictures(true, Vulkan, Ok(())), CpuDecode::Backend(Vulkan)),
            (gpu_pictures(true, Gl, Ok(())), CpuDecode::Backend(Gl)),
            (gpu_pictures(true, Dx12, Err("no NV12".to_owned())), CpuDecode::Unavailable("no NV12".to_owned())),
        ] {
            let path = Path::resolve(Asked::DEFAULT, &OK, &pictures);
            assert_eq!(path, Path { h264: true, cpu_compose: None, cpu_decode: Some(why.clone()) }, "{why:?}");
            assert!(path.describe().2.starts_with("CPU ("), "{:?}", path.describe());
        }
    }

    #[test]
    fn a_compositor_that_cannot_be_created_falls_back_to_the_framebuffer_and_cpu_decode() {
        let path = Path::resolve(Asked::DEFAULT, &Err("shader failed".to_owned()), &gpu_pictures(true, Dx12, Ok(())));
        assert!(!path.gpu_compose() && !path.gpu_pictures());
        assert_eq!(path.cpu_compose.as_deref(), Some("the GPU compositor cannot be created: shader failed"));
        assert_eq!(path.cpu_decode, Some(CpuDecode::CompositorUnavailable));
        assert_eq!(path.describe().1, "CPU (the GPU compositor cannot be created: shader failed)");
    }

    #[test]
    fn the_negative_flags_turn_their_piece_off() {
        let fast = gpu_pictures(true, Dx12, Ok(()));
        let no_compose = Path::resolve(Asked::from_flags(false, true, false), &OK, &fast);
        assert_eq!(no_compose, Path { h264: true, cpu_compose: Some("--no-gpu-compose".to_owned()), cpu_decode: Some(CpuDecode::NoGpuCompose) });
        let no_decode = Path::resolve(Asked::from_flags(false, false, true), &OK, &fast);
        assert_eq!(no_decode, Path { h264: true, cpu_compose: None, cpu_decode: Some(CpuDecode::NoGpuDecode) });
        let no_h264 = Path::resolve(Asked::from_flags(true, false, false), &OK, &fast);
        assert_eq!(no_h264, Path { h264: false, cpu_compose: None, cpu_decode: Some(CpuDecode::NoH264) });
        assert_eq!(no_h264.describe(), ("not asked for (--no-h264)".to_owned(), "GPU".to_owned(), "none (no H.264)".to_owned()));
    }

    #[test]
    fn a_failure_during_the_session_keeps_decode_on_the_cpu() {
        let failed = Err(CpuDecode::FailedInSession("cannot open".to_owned()));
        let path = Path::resolve(Asked::DEFAULT, &OK, &failed);
        assert!(path.gpu_compose() && !path.gpu_pictures());
        assert_eq!(path.describe().2, "CPU (the GPU decoder's pictures failed during the session: cannot open)");
    }
}
