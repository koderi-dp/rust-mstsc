//! Composition of the graphics pipeline by someone else: the session hands every graphics
//! pipeline command ([MS-RDPEGFX]) to a [`GraphicsSink`] instead of composing the desktop into its
//! framebuffer.
//!
//! Plain data only, so a sink needs nothing from IronRDP: rectangles with exclusive right and
//! bottom edges, decoded H.264 pictures as rows of YUV 4:2:0 planes. The sink reproduces IronRDP's
//! built-in compositor; each method says what that compositor does with the command, and
//! `rmstsc_render::compositor::Compositor` implements all of it on the GPU.
//!
//! With a sink installed ([`crate::Target::graphics`]), the graphics pipeline's pixels no longer
//! reach [`crate::SharedFramebuffer`]; bitmap updates outside the pipeline (a server without it,
//! and the time before it opens) still do. `SessionEvent::FrameReady` follows every completed
//! graphics frame, after [`GraphicsSink::end_frame`].
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/da5c75f9-cd99-450c-98c4-014a496942b0

use std::fmt;
use std::sync::Arc;

use ironrdp_client::config::Yuv420Frame;

/// A rectangle with exclusive right and bottom edges, in pixels, as the server sent it: it may be
/// empty, inverted, or reach past its surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rect {
    pub left: u16,
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
}

/// A pixel position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: u16,
    pub y: u16,
}

/// An opaque colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// How an AVC444 auxiliary view packs its chroma.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Avc444Variant {
    /// `RFX_AVC444_BITMAP_STREAM` (MS-RDPEGFX 3.3.8.3.2).
    V1,
    /// `RFX_AVC444V2_BITMAP_STREAM` (MS-RDPEGFX 3.3.8.3.3).
    V2,
}

/// A decoded YUV 4:2:0 picture, borrowed for the duration of a sink call: chroma planes half the
/// width and height, rounded up. The picture's pixel (x, y) is the surface's pixel (x, y), unless
/// the method says otherwise.
#[derive(Clone, Copy)]
pub struct YuvPicture<'a>(&'a Yuv420Frame);

impl<'a> YuvPicture<'a> {
    pub(crate) fn new(frame: &'a Yuv420Frame) -> Self {
        Self(frame)
    }

    pub fn width(&self) -> u16 {
        self.0.width()
    }

    pub fn height(&self) -> u16 {
        self.0.height()
    }

    /// Luma row `row`, `width` bytes, or `None` past the last row.
    pub fn luma_row(&self, row: usize) -> Option<&'a [u8]> {
        self.0.luma_row(row)
    }

    /// U row `row`, `width / 2` bytes (rounded up), or `None` past the last chroma row.
    pub fn u_row(&self, row: usize) -> Option<&'a [u8]> {
        self.0.u_row(row)
    }

    /// V row `row`, `width / 2` bytes (rounded up), or `None` past the last chroma row.
    pub fn v_row(&self, row: usize) -> Option<&'a [u8]> {
        self.0.v_row(row)
    }
}

impl fmt::Debug for YuvPicture<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("YuvPicture").field("width", &self.width()).field("height", &self.height()).finish()
    }
}

/// One view of an AVC444 update: its picture and its region rectangles as the server sent them.
#[derive(Clone, Copy, Debug)]
pub struct Avc444View<'a> {
    pub picture: YuvPicture<'a>,
    pub regions: &'a [Rect],
}

/// Composes the graphics pipeline's surfaces into the desktop picture.
///
/// One sink serves one connection; a reconnect gets a new one from the [`GraphicsSinkFactory`].
/// It runs on the session's thread, inside IronRDP. Every method is infallible to the caller: a
/// command the sink cannot apply (unknown surface, a bad rectangle) changes nothing, as in IronRDP,
/// and the sink logs it at debug level at most. None may panic or block for long.
///
/// Surfaces start transparent black. Unless a method says otherwise, rectangles are clipped to the
/// surface, and every change reaches the output at the next [`Self::end_frame`] through the
/// surface's mapping as it is then.
pub trait GraphicsSink: Send {
    /// `ResetGraphics`: a new black output of `width` x `height` pixels and no surfaces; the cache
    /// stays.
    fn reset(&mut self, width: u16, height: u16);

    /// The graphics channel started over (a new capability exchange): no surfaces and an empty
    /// cache. The output keeps its pixels.
    fn restart(&mut self);

    /// `CreateSurface`; replaces a surface with the same id.
    fn create_surface(&mut self, surface: u16, width: u16, height: u16);

    /// `DeleteSurface`. What it showed in the output stays until something else is drawn there.
    fn delete_surface(&mut self, surface: u16);

    /// `MapSurfaceToOutput`: the surface is shown 1:1 with its top left corner at (`x`, `y`).
    fn map_surface(&mut self, surface: u16, x: u32, y: u32);

    /// `MapSurfaceToScaledOutput`: the whole surface is shown scaled to `width` x `height`,
    /// nearest neighbour. Follows a [`Self::map_surface`] for the same command.
    fn map_surface_scaled(&mut self, surface: u16, x: u32, y: u32, width: u32, height: u32);

    /// Pixels of a non-H.264 codec: `dest`'s width x height RGBA pixels, row by row, at least that
    /// many bytes.
    fn upload_rgba(&mut self, surface: u16, dest: Rect, rgba: &[u8]);

    /// `rect` counts as changed although its pixels stay: it is drawn into the output again at the
    /// next [`Self::end_frame`], in its place among the frame's changes. IronRDP counts the whole
    /// rectangle of pixel data that was too short to paint it all; where surfaces overlap in the
    /// output, that decides which is on top.
    fn invalidate(&mut self, surface: u16, rect: Rect);

    /// The alpha codec: `dest` (already within the surface) gets these width x height alpha
    /// values, row by row; colours stay. Before a surface's first alpha update all its pixels are
    /// made opaque.
    fn write_alpha(&mut self, surface: u16, dest: Rect, alpha: &[u8]);

    /// `SolidFill`: opaque `color` in each rectangle.
    fn solid_fill(&mut self, surface: u16, color: Color, rects: &[Rect]);

    /// `SurfaceToSurface`: `rect` (clipped to the source) copied to each point of `destination`.
    /// Within one surface every copy reads the pixels from before the command.
    fn surface_to_surface(&mut self, source: u16, rect: Rect, destination: u16, points: &[Point]);

    /// `SurfaceToCache`: `rect` (clipped to the surface) into `slot`, replacing what it held; an
    /// empty rectangle leaves the slot as it was.
    fn surface_to_cache(&mut self, surface: u16, rect: Rect, slot: u16);

    /// `CacheToSurface`: the slot's pixels at each point; an empty slot draws nothing.
    fn cache_to_surface(&mut self, slot: u16, surface: u16, points: &[Point]);

    /// `EvictCacheEntry`.
    fn evict(&mut self, slot: u16);

    /// An AVC420 update with region rectangles: each region, clipped to the surface and to the
    /// picture (an empty one is skipped), converted to RGB from the same coordinates of the picture
    /// with the BT.709 full-range transform of MS-RDPEGFX 3.3.8.3.1.
    fn avc420(&mut self, surface: u16, picture: YuvPicture<'_>, regions: &[Rect]);

    /// An AVC420 update without region rectangles: `dest`, clipped to the surface, converted from
    /// the picture's top left corner (surface pixel (x, y) from picture pixel (x - dest.left,
    /// y - dest.top)). The picture is at least as large as `dest`.
    fn avc420_at(&mut self, surface: u16, picture: YuvPicture<'_>, dest: Rect);

    /// An AVC444 (`V1`) or AVC444v2 (`V2`) update. The sink keeps a full-resolution YUV 4:4:4
    /// picture per surface (IronRDP's `Yuv444Frame`), created black on the first update with a
    /// main view and dropped when the surface is created again or deleted and on a reset: the main
    /// view merges into it within its regions, then the auxiliary view within its own, then every
    /// distinct region of both lists, clipped to the surface, is converted into the surface. The
    /// views have the same size, and a chroma-only update comes only after a main view.
    fn avc444(&mut self, surface: u16, variant: Avc444Variant, main: Option<Avc444View<'_>>, aux: Option<Avc444View<'_>>);

    /// `StartFrame`.
    fn start_frame(&mut self);

    /// `EndFrame`: the frame's changes reach the output, all at once.
    fn end_frame(&mut self);
}

/// Creates the [`GraphicsSink`] of each connection, a reconnect included.
#[derive(Clone)]
pub struct GraphicsSinkFactory(Arc<dyn Fn() -> Box<dyn GraphicsSink> + Send + Sync>);

impl GraphicsSinkFactory {
    pub fn new(create: impl Fn() -> Box<dyn GraphicsSink> + Send + Sync + 'static) -> Self {
        Self(Arc::new(create))
    }

    pub fn create(&self) -> Box<dyn GraphicsSink> {
        (self.0)()
    }
}

impl fmt::Debug for GraphicsSinkFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GraphicsSinkFactory")
    }
}
