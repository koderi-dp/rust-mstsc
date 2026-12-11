//! Pictures another device leaves on the GPU, opened in a wgpu device: an NV12 texture shared by NT
//! handle, as a hardware H.264 decoder makes it, and the shared fence that says when it is written.
//!
//! Windows with wgpu on DirectX 12 only (the texture is opened with `ID3D12Device::OpenSharedHandle`
//! and wrapped into wgpu, the fence waited on by the queue). Elsewhere [`Nv12Importer::new`]
//! reports that it is not supported, so a caller decides once and decodes pictures to memory.

use std::fmt;

/// Identifies a graphics adapter until the system restarts (a Windows `LUID`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AdapterLuid {
    pub low_part: u32,
    pub high_part: i32,
}

/// An NV12 texture another device created shareable with an NT handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedNv12Texture {
    /// The NT handle's value. Borrowed: whoever made it keeps it open during the call that passes
    /// it, and closes it.
    pub handle: usize,
    /// Names the texture: the same id is the same texture (holding a later picture), so it is
    /// opened once.
    pub id: u64,
    /// The picture's size, at the texture's top left corner; the texture may be larger.
    pub width: u32,
    pub height: u32,
}

/// A value of a fence another device signals once it has written a [`SharedNv12Texture`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedFenceValue {
    /// The NT handle's value, borrowed like [`SharedNv12Texture::handle`].
    pub handle: usize,
    /// Names the fence, which is opened once.
    pub id: u64,
    /// Reads of the texture must wait until the fence reaches this value.
    pub value: u64,
}

/// A [`SharedNv12Texture`] in wgpu: the texture (format `NV12`, usage `TEXTURE_BINDING`) and views
/// of its planes, `luma` as `R8Unorm` and `chroma` as `Rg8Unorm` (U in red, V in green), usable as
/// non-filtered float textures.
#[derive(Clone, Debug)]
pub struct ImportedNv12 {
    pub texture: wgpu::Texture,
    pub luma: wgpu::TextureView,
    pub chroma: wgpu::TextureView,
}

/// Why a shared texture or fence cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuShareError(pub String);

impl fmt::Display for GpuShareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GpuShareError {}

/// The adapter a wgpu device is on, when it runs on DirectX 12 (`None` otherwise).
pub fn adapter_luid(device: &wgpu::Device) -> Option<AdapterLuid> {
    #[cfg(windows)]
    {
        crate::windows::gpu_share::adapter_luid(device)
    }
    #[cfg(not(windows))]
    {
        let _ = device;
        None
    }
}

/// Opens shared NV12 textures and fences in one wgpu device, each once: textures are kept by id
/// (the most recent 32), fences too (the most recent 8).
///
/// # Ordering
///
/// [`Nv12Importer::wait_before_next_submit`] makes the queue's next submission, from any thread,
/// wait on the GPU for the fence value, and with it every later submission (a queue runs its work
/// in order). Call it before recording the work that reads the texture; that work is then in that
/// submission or a later one. Keep the picture's maker from writing the texture again until the
/// GPU has finished that work (for example with `wgpu::Queue::on_submitted_work_done`).
pub struct Nv12Importer {
    #[cfg(windows)]
    inner: crate::windows::gpu_share::Importer,
    #[cfg(not(windows))]
    inner: Never,
}

#[cfg(not(windows))]
enum Never {}

impl Nv12Importer {
    /// An importer for `device` and its `queue`. Fails unless the device runs on DirectX 12 with
    /// `wgpu::Features::TEXTURE_FORMAT_NV12`.
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Result<Self, GpuShareError> {
        #[cfg(windows)]
        {
            crate::windows::gpu_share::Importer::new(device, queue).map(|inner| Self { inner })
        }
        #[cfg(not(windows))]
        {
            let _ = (device, queue);
            Err(GpuShareError("shared GPU pictures are only supported on Windows".to_owned()))
        }
    }

    /// The adapter of the device; shared textures must come from a device on it.
    pub fn adapter(&self) -> AdapterLuid {
        #[cfg(windows)]
        {
            self.inner.adapter()
        }
        #[cfg(not(windows))]
        match self.inner {}
    }

    /// The texture in wgpu, opened at its first use. Fails when the handle cannot be opened on this
    /// device or is not an NV12 texture of at least the picture's size.
    pub fn import(&mut self, texture: &SharedNv12Texture) -> Result<ImportedNv12, GpuShareError> {
        #[cfg(windows)]
        {
            self.inner.import(texture)
        }
        #[cfg(not(windows))]
        {
            let _ = texture;
            match self.inner {}
        }
    }

    /// Makes the queue's next submission wait for `fence` on the GPU (see the type's ordering
    /// rules). The fence is opened at its first use.
    pub fn wait_before_next_submit(&mut self, fence: &SharedFenceValue) -> Result<(), GpuShareError> {
        #[cfg(windows)]
        {
            self.inner.wait_before_next_submit(fence)
        }
        #[cfg(not(windows))]
        {
            let _ = fence;
            match self.inner {}
        }
    }
}

impl fmt::Debug for Nv12Importer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Nv12Importer").finish_non_exhaustive()
    }
}

/// Keeps the most recent `capacity` values by id.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct RecentById<T> {
    entries: Vec<(u64, T)>,
    capacity: usize,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl<T: Clone> RecentById<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self { entries: Vec::new(), capacity }
    }

    /// The value with `id`, made by `open` if it is not kept; it becomes the most recent.
    pub(crate) fn get_or_open<E>(&mut self, id: u64, open: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let value = match self.entries.iter().position(|(key, _)| *key == id) {
            Some(index) => self.entries.remove(index).1,
            None => open()?,
        };
        if self.entries.len() >= self.capacity {
            self.entries.remove(0);
        }
        self.entries.push((id, value.clone()));
        Ok(value)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_values_are_kept_by_id_and_the_oldest_goes_first() {
        let mut recent = RecentById::new(2);
        let mut opened = Vec::new();
        let mut get = |recent: &mut RecentById<u64>, id| {
            recent
                .get_or_open(id, || {
                    opened.push(id);
                    Ok::<_, ()>(id * 10)
                })
                .unwrap_or_default()
        };
        assert_eq!(get(&mut recent, 1), 10);
        assert_eq!(get(&mut recent, 2), 20);
        assert_eq!(get(&mut recent, 1), 10, "kept");
        // 2 is now the oldest and makes room for 3.
        assert_eq!(get(&mut recent, 3), 30);
        assert_eq!(get(&mut recent, 1), 10, "still kept");
        assert_eq!(get(&mut recent, 2), 20, "opened again");
        assert_eq!(opened, vec![1, 2, 3, 2]);
        assert_eq!(recent.len(), 2);
    }

    #[test]
    fn a_failed_open_keeps_nothing() {
        let mut recent = RecentById::<u64>::new(2);
        assert_eq!(recent.get_or_open(1, || Err("no")), Err("no"));
        assert_eq!(recent.len(), 0);
    }
}
