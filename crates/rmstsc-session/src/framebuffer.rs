use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_client::rdp::DesktopUpdate;

/// A rectangle in framebuffer pixels; `width` and `height` are at least 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    /// The smallest rectangle covering both.
    fn union(self, other: Rect) -> Rect {
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        Rect { x: left, y: top, width: right - left, height: bottom - top }
    }
}

/// What the window reads: the whole framebuffer (row-major, `width` pixels per row, packed
/// `0x00RRGGBB`) and the rectangle that changed since the last read.
#[derive(Debug)]
pub struct FrameSnapshot<'a> {
    pub width: u16,
    pub height: u16,
    pub pixels: &'a [u32],
    pub dirty: Rect,
}

#[derive(Default)]
struct Inner {
    width: u16,
    height: u16,
    pixels: Vec<u32>,
    dirty: Option<Rect>,
    generation: u64,
}

/// The remote desktop as the window should show it. The session side applies every desktop update
/// to it; the window reads it when it redraws. Updates are never dropped, however slowly the window
/// reads: they accumulate in the pixels and in one dirty rectangle, so a late read still gets every
/// change. Clones share the same framebuffer. It outlives reconnects; a new desktop size resets it.
#[derive(Clone, Default)]
pub struct SharedFramebuffer(Arc<Mutex<Inner>>);

impl std::fmt::Debug for SharedFramebuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("SharedFramebuffer")
            .field("width", &inner.width)
            .field("height", &inner.height)
            .field("dirty", &inner.dirty)
            .field("generation", &inner.generation)
            .finish_non_exhaustive()
    }
}

impl SharedFramebuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// The pixels are plain data, so a panic in another holder cannot leave them unsafe to read.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Copies the update's region into place and grows the dirty rectangle. A different desktop size
    /// resets the framebuffer to black and marks all of it dirty.
    pub fn apply(&self, update: &DesktopUpdate) {
        let width = update.width().get();
        let height = update.height().get();
        let region = update.region();
        let mut inner = self.lock();
        if (inner.width, inner.height) != (width, height) {
            inner.width = width;
            inner.height = height;
            inner.pixels = vec![0; usize::from(width) * usize::from(height)];
            inner.dirty = Some(Rect { x: 0, y: 0, width, height });
        }
        // `DesktopUpdate::new` guarantees the region lies inside the framebuffer and that the buffer
        // holds exactly its pixels, row by row.
        let region_width = usize::from(region.right - region.left + 1);
        let stride = usize::from(width);
        for (row, source) in update.buffer().chunks_exact(region_width).enumerate() {
            let start = (usize::from(region.top) + row) * stride + usize::from(region.left);
            if let Some(target) = inner.pixels.get_mut(start..start + region_width) {
                target.copy_from_slice(source);
            }
        }
        let changed = Rect {
            x: region.left,
            y: region.top,
            width: region.right - region.left + 1,
            height: region.bottom - region.top + 1,
        };
        inner.dirty = Some(inner.dirty.map_or(changed, |d| d.union(changed)));
        inner.generation += 1;
    }

    /// If anything changed since the last call, gives `read` the framebuffer and the changed
    /// rectangle, clears the rectangle, and returns `read`'s result. The framebuffer is locked while
    /// `read` runs, so it should only copy (for example, upload the dirty rows to a texture).
    pub fn take_dirty<R>(&self, read: impl FnOnce(FrameSnapshot<'_>) -> R) -> Option<R> {
        let mut inner = self.lock();
        let dirty = inner.dirty.take()?;
        Some(read(FrameSnapshot { width: inner.width, height: inner.height, pixels: &inner.pixels, dirty }))
    }

    /// Marks the whole framebuffer as changed, so the next [`Self::take_dirty`] reads all of it,
    /// for example into the texture of a graphics device that replaced a lost one. Does nothing
    /// before the first update.
    pub fn invalidate(&self) {
        let mut inner = self.lock();
        if inner.width > 0 && inner.height > 0 {
            inner.dirty = Some(Rect { x: 0, y: 0, width: inner.width, height: inner.height });
        }
    }

    /// Counts applied updates; useful to tell whether anything arrived.
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }
}
