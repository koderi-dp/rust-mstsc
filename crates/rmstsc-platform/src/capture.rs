//! Screen capture for the standalone server: the primary display, frame by frame, with what
//! changed in each frame. Windows: DXGI Desktop Duplication. Every other OS: [`CaptureError::NotSupported`].
//!
//! The types here are OS-neutral. Frames stay on the GPU. A [`Frame`] says which rectangles
//! changed, which moved and where the pointer is, and gives its picture as a [`GpuFrame`], whose
//! OS-specific content (a Direct3D 11 texture on Windows) only an OS-gated accessor reaches.
//! Copying pixels to memory is a separate, explicit step ([`ScreenCapture::copy_to_memory`]),
//! used only by the bitmap path.

use std::fmt;
use std::time::Duration;

/// A rectangle in the output's pixels: `x..x + width`, `y..y + height`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub fn right(&self) -> u32 {
        self.x.saturating_add(self.width)
    }

    pub fn bottom(&self) -> u32 {
        self.y.saturating_add(self.height)
    }

    /// The part of `self` inside `0..width` x `0..height`; empty when none is.
    pub fn clip(&self, width: u32, height: u32) -> Rect {
        let x = self.x.min(width);
        let y = self.y.min(height);
        Rect { x, y, width: self.right().min(width) - x, height: self.bottom().min(height) - y }
    }

    /// From a rectangle given by its edges (exclusive right and bottom), cut to `width` x
    /// `height`. Negative or inverted edges give an empty rectangle.
    pub fn from_edges(left: i32, top: i32, right: i32, bottom: i32, width: u32, height: u32) -> Rect {
        let clamp = |v: i32, max: u32| u32::try_from(v.max(0)).unwrap_or(0).min(max);
        let (l, t) = (clamp(left, width), clamp(top, height));
        let (r, b) = (clamp(right, width).max(l), clamp(bottom, height).max(t));
        Rect { x: l, y: t, width: r - l, height: b - t }
    }
}

/// An area that moved on the screen (a window dragged, a page scrolled): the pixels now at
/// `destination` were at `source_x, source_y` in the previous frame. A copy of the desktop that
/// is kept up to date must apply moves before dirty rectangles. Whoever copies the area from the
/// current frame instead (as the bitmap path does) can treat `destination` as one more dirty
/// rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MoveRect {
    pub source_x: u32,
    pub source_y: u32,
    pub destination: Rect,
}

/// The pointer's position, when it changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PointerPosition {
    /// The top-left corner of the pointer shape (not its hot spot), in the output's pixels. It
    /// can be negative when the shape reaches past the top or left edge.
    pub x: i32,
    pub y: i32,
    /// `false` when the pointer is hidden or on another display; the position is then meaningless.
    pub visible: bool,
}

/// Whether the system draws the pointer, as the system itself says (on Windows `GetCursorInfo`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorVisibility {
    /// The system shows the pointer.
    Showing,
    /// The system does not draw the pointer because it takes the input to come from touch or a
    /// pen, or from no pointing device at all: no program asked for it to be hidden.
    Suppressed,
    /// The pointer is hidden: a program hid it, or the system has no mouse and hides it from the
    /// start.
    Hidden,
}

/// What the system says about its pointer, beyond the capture's "visible or not": enough to tell
/// a pointer that a program hid on purpose from one the system merely does not draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorState {
    pub visibility: CursorVisibility,
    /// The pointer has a shape (a program may set none, which hides it as well).
    pub has_shape: bool,
    /// The system counts a mouse as installed.
    pub mouse_present: bool,
}

/// What the system says about its pointer now; `None` where it cannot be told (no interactive
/// desktop, or an OS without the question).
pub fn cursor_state() -> Option<CursorState> {
    #[cfg(windows)]
    {
        crate::windows::capture::cursor_state()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// How a pointer shape's pixels are stored (on Windows `DXGI_OUTDUPL_POINTER_SHAPE_TYPE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerShapeKind {
    /// 1 bit per pixel: an AND mask of `height` rows followed by an XOR mask of `height` rows
    /// (the buffer holds `2 * height` rows of `pitch` bytes), most significant bit first.
    Monochrome,
    /// 32-bit BGRA with alpha, `height` rows of `pitch` bytes, top row first.
    Color,
    /// 32-bit BGRA whose alpha is a mask: 0 puts the colour on the screen, 0xFF XORs the colour
    /// with the screen.
    MaskedColor,
}

/// A new pointer shape. Rows are top row first.
#[derive(Clone, PartialEq, Eq)]
pub struct PointerShape {
    pub kind: PointerShapeKind,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels (for [`PointerShapeKind::Monochrome`], of one mask: the buffer holds two).
    pub height: u32,
    /// Bytes per row in `data`.
    pub pitch: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub data: Vec<u8>,
}

impl fmt::Debug for PointerShape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PointerShape")
            .field("kind", &self.kind)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pitch", &self.pitch)
            .field("hot_x", &self.hot_x)
            .field("hot_y", &self.hot_y)
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// The display being captured, and where it lies on the desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputInfo {
    /// The display's name, such as `\\.\DISPLAY1`.
    pub name: String,
    /// The captured picture's size in pixels.
    pub width: u32,
    pub height: u32,
    /// The display's top-left corner on the virtual desktop.
    pub left: i32,
    pub top: i32,
    /// The virtual desktop (every display together): left, top, width, height. Absolute mouse
    /// input is given in this space.
    pub desktop: (i32, i32, u32, u32),
}

/// Why capture cannot run, or why it stopped, as conditions the server can act on. Each case says
/// what happened; where the cause is specific to one OS, the case's documentation (and its
/// message) names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    /// This OS has no screen capture here.
    NotSupported,
    /// No display is attached to the desktop.
    NoDisplay,
    /// The process does not run in an interactive session with a desktop the user sees. On
    /// Windows: started from SSH, as a service, or in session 0.
    NotInteractive,
    /// The session has no screen for now, and gets one back when it is in front again. On
    /// Windows: the session is disconnected (someone else's Remote Desktop client took it over,
    /// or it was left without one).
    SessionInactive,
    /// The system refuses capture for now; [`Refusal`] says what could be found out about why.
    /// On Windows: `E_ACCESSDENIED`, the same code whether the display is asleep or a secure
    /// desktop (the lock screen, a UAC prompt, Ctrl+Alt+Del, which only a SYSTEM process may
    /// capture) is showing.
    Refused(Refusal),
    /// The display's current mode cannot be captured (it may change). On Windows: the mode cannot
    /// be duplicated, for example 8 bits per pixel, or no DWM.
    ModeNotCapturable,
    /// Other programs already use every capture the system allows. On Windows: four duplications
    /// per session.
    Busy,
    /// The display is rotated; rotated pictures are not supported yet.
    Rotated,
    /// The capture was lost (mode change, desktop switch, full-screen program). It is recreated
    /// by itself.
    Lost,
    /// Any other OS error: what failed, the OS's code and its message.
    Os { what: &'static str, code: i32, message: String },
}

/// What was found out when the system refused capture; `None` where it could not be told.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refusal {
    /// The console display is off (asleep). Unknown outside the console session.
    pub display_off: Option<bool>,
    /// A desktop other than this process's is taking the input: the lock screen, or on Windows a
    /// UAC prompt or Ctrl+Alt+Del (the secure desktop), or a screen saver's.
    pub secure_desktop: Option<bool>,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const SECURE: &str = "a secure desktop (the lock screen, a UAC prompt or Ctrl+Alt+Del) is in front";
        match (self.display_off, self.secure_desktop) {
            (Some(true), Some(true)) => write!(f, "the display is off (asleep), and {SECURE}"),
            (Some(true), Some(false)) => write!(f, "the display is off (asleep)"),
            (Some(true), None) => write!(f, "the display is off (asleep); whether the lock screen shows as well is unknown"),
            (Some(false) | None, Some(true)) => write!(f, "{SECURE}, which only a SYSTEM process may capture"),
            (Some(false), Some(false)) => {
                write!(f, "the reason is unknown: the display is on and the normal desktop is in front")
            }
            (Some(false), None) => write!(f, "the display is on; the lock screen or a UAC prompt may be showing"),
            (None, Some(false)) => write!(f, "the normal desktop is in front; the display may be off (asleep)"),
            (None, None) => write!(f, "the display may be off (asleep), or the lock screen or a UAC prompt may be showing"),
        }
    }
}

impl CaptureError {
    /// Whether the error can pass by itself, so that trying again later may succeed: the display
    /// asleep, the lock screen or a UAC prompt, a mode change or desktop switch in progress, other
    /// programs' captures, a disconnected session. Not transient: another OS, no display at all,
    /// not an interactive session (session 0, SSH, a service), a rotated display (a setting), and
    /// unexplained OS errors.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Refused(_) | Self::Lost | Self::ModeNotCapturable | Self::Busy | Self::SessionInactive => true,
            Self::NotSupported | Self::NoDisplay | Self::NotInteractive | Self::Rotated | Self::Os { .. } => false,
        }
    }

    /// Whether the error means that this machine or process cannot capture at all here (no
    /// display, not an interactive session, another OS), as opposed to a fault.
    pub fn is_unavailable_here(&self) -> bool {
        matches!(
            self,
            Self::NotSupported | Self::NoDisplay | Self::NotInteractive | Self::SessionInactive | Self::ModeNotCapturable
        )
    }
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSupported => write!(f, "screen capture is not supported on this operating system"),
            Self::NoDisplay => write!(f, "no display is attached to the desktop"),
            Self::NotInteractive => write!(
                f,
                "this program does not run in an interactive session (started from SSH, as a service or in session 0); \
                 start it in the logged-on user's desktop session"
            ),
            Self::SessionInactive => write!(f, "the session is disconnected, so it has no screen to capture"),
            Self::Refused(refusal) => write!(f, "Windows refused to duplicate the screen: {refusal}"),
            Self::ModeNotCapturable => write!(f, "the current display mode cannot be duplicated"),
            Self::Busy => write!(f, "too many programs are capturing the screen already"),
            Self::Rotated => write!(f, "the display is rotated, which screen capture does not support yet"),
            Self::Lost => write!(f, "the screen duplication was lost (mode change or desktop switch)"),
            Self::Os { what, code, message } => write!(f, "{what} failed: {message} (0x{code:08X})"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// What waiting for the next frame gave.
pub enum CaptureEvent<'a> {
    /// Nothing changed within the time-out (or capture is waiting to retry after a loss).
    NoChange,
    /// A new frame. It is released when dropped; no other frame can be taken until then.
    Frame(Frame<'a>),
    /// Capture is unavailable for now (the lock screen, a UAC prompt, a mode change in progress).
    /// It is retried by itself, about once a second; the error says why it failed this time.
    Unavailable(CaptureError),
    /// Capture works again after a loss. The picture is new: send all of it. `size_changed` says
    /// whether the display's resolution is not the one before.
    Restarted { output: OutputInfo, size_changed: bool },
}

/// What a frame changed.
#[derive(Clone, Debug, Default)]
pub struct FrameInfo {
    /// The desktop picture changed (otherwise only the pointer did).
    pub desktop_updated: bool,
    /// Areas that changed, clipped to the output.
    pub dirty: Vec<Rect>,
    /// Areas that moved; apply them before `dirty` (see [`MoveRect`]).
    pub moves: Vec<MoveRect>,
    /// The pointer's position, if it changed.
    pub pointer_position: Option<PointerPosition>,
    /// The pointer's new shape, if it changed.
    pub pointer_shape: Option<PointerShape>,
}

/// A captured frame. Dropping it gives it back to the OS (on Windows `ReleaseFrame`).
pub struct Frame<'a> {
    info: FrameInfo,
    #[cfg(windows)]
    held: crate::windows::capture::HeldFrame<'a>,
    #[cfg(not(windows))]
    _never: (std::convert::Infallible, std::marker::PhantomData<&'a ()>),
}

impl<'a> Frame<'a> {
    pub fn info(&self) -> &FrameInfo {
        &self.info
    }

    /// The frame's metadata, giving the frame back to the OS.
    pub fn into_info(self) -> FrameInfo {
        self.info
    }

    /// The desktop picture of this frame on the GPU, valid while the frame is held.
    pub fn gpu(&self) -> GpuFrame<'_> {
        #[cfg(windows)]
        {
            GpuFrame { texture: self.held.texture() }
        }
        #[cfg(not(windows))]
        {
            match self._never.0 {}
        }
    }

    #[cfg(windows)]
    pub(crate) fn new(info: FrameInfo, held: crate::windows::capture::HeldFrame<'a>) -> Self {
        Self { info, held }
    }
}

/// A frame's picture on the GPU: BGRA, the display's size, valid while its [`Frame`] is held.
/// What it is made of depends on the OS, and only an accessor for that OS reaches it: on Windows
/// [`GpuFrame::d3d11_texture`] (a Linux capture would give a DMA-BUF). Code above capture and
/// encode passes it on without looking inside.
#[derive(Clone, Copy)]
pub struct GpuFrame<'f> {
    #[cfg(windows)]
    texture: &'f ::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    #[cfg(not(windows))]
    _never: (std::convert::Infallible, std::marker::PhantomData<&'f ()>),
}

impl<'f> GpuFrame<'f> {
    #[cfg(all(windows, test))]
    pub(crate) fn from_texture(texture: &'f ::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D) -> Self {
        Self { texture }
    }

    /// Windows: the picture as a Direct3D 11 texture on the capture's device, always
    /// `DXGI_FORMAT_B8G8R8A8_UNORM`.
    #[cfg(windows)]
    pub fn d3d11_texture(&self) -> &'f ::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D {
        self.texture
    }
}

impl fmt::Debug for GpuFrame<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GpuFrame(..)")
    }
}

/// The GPU device a capture's pictures are on, for code that works on them there (the encoder).
/// What it is made of depends on the OS, and only an accessor for that OS reaches it: on Windows
/// [`GpuDevice::d3d11_device`].
#[derive(Clone)]
pub struct GpuDevice {
    #[cfg(windows)]
    device: ::windows::Win32::Graphics::Direct3D11::ID3D11Device,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl GpuDevice {
    #[cfg(all(windows, test))]
    pub(crate) fn from_device(device: ::windows::Win32::Graphics::Direct3D11::ID3D11Device) -> Self {
        Self { device }
    }

    /// Windows: the Direct3D 11 device, created with video support where the driver has it.
    #[cfg(windows)]
    pub fn d3d11_device(&self) -> &::windows::Win32::Graphics::Direct3D11::ID3D11Device {
        &self.device
    }

    /// Whether both are the same device.
    pub fn same_as(&self, other: &GpuDevice) -> bool {
        #[cfg(windows)]
        {
            self.device == other.device
        }
        #[cfg(not(windows))]
        {
            let _ = other;
            match self._never {}
        }
    }
}

impl fmt::Debug for GpuDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GpuDevice(..)")
    }
}

/// Capture of the primary display. One per process and display at a time (Windows refuses a
/// second duplication of the same display), so drop the old one first. Windows: DXGI Desktop
/// Duplication.
pub struct ScreenCapture {
    #[cfg(windows)]
    inner: crate::windows::capture::Duplication,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl ScreenCapture {
    /// Starts capturing the primary display. On Windows this also makes the process aware of
    /// per-monitor DPI (if nothing else did so first), so that sizes and positions are in real pixels.
    pub fn open() -> Result<Self, CaptureError> {
        #[cfg(windows)]
        {
            Ok(Self { inner: crate::windows::capture::Duplication::open()? })
        }
        #[cfg(not(windows))]
        {
            Err(CaptureError::NotSupported)
        }
    }

    /// The display being captured.
    pub fn output(&self) -> &OutputInfo {
        #[cfg(windows)]
        {
            self.inner.output()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// Waits up to `timeout` for the next frame. Recovers from a lost capture by itself
    /// ([`CaptureEvent::Unavailable`] while it cannot, [`CaptureEvent::Restarted`] when it can).
    /// An error is returned only for a failure that retrying cannot fix.
    pub fn next_frame(&mut self, timeout: Duration) -> Result<CaptureEvent<'_>, CaptureError> {
        #[cfg(windows)]
        {
            self.inner.next_frame(timeout)
        }
        #[cfg(not(windows))]
        {
            let _ = timeout;
            match self._never {}
        }
    }

    /// Whether a desktop picture has been captured since the capture (re)started, so that
    /// [`Self::copy_to_memory`] has something to copy.
    pub fn has_image(&self) -> bool {
        #[cfg(windows)]
        {
            self.inner.has_image()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// The latest desktop picture on the GPU, kept by the capture (so it stays valid after its
    /// frame was given back) until the next frame replaces it. `None` before the first picture
    /// and while capture is lost.
    pub fn latest_gpu(&self) -> Option<GpuFrame<'_>> {
        #[cfg(windows)]
        {
            self.inner.latest().map(|texture| GpuFrame { texture })
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// The GPU device the pictures are on, while capture works. It changes when capture is
    /// recreated (after a loss), so whatever uses the pictures on the GPU must follow.
    pub fn gpu_device(&self) -> Option<GpuDevice> {
        #[cfg(windows)]
        {
            self.inner.device().map(|device| GpuDevice { device: device.clone() })
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// Copies `rects` of the latest desktop picture to memory: one buffer per rectangle, BGRA,
    /// `width * 4` bytes per row, top row first. Rectangles are clipped to the output first (an
    /// empty one gives an empty buffer). Fails if there is no picture yet ([`Self::has_image`]).
    pub fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        #[cfg(windows)]
        {
            self.inner.copy_to_memory(rects)
        }
        #[cfg(not(windows))]
        {
            let _ = rects;
            match self._never {}
        }
    }
}

/// Whole copies of the primary display through the CPU, for the screen agent's secure desktop
/// when Desktop Duplication is refused there (plan 6 task 7). Slow; nothing else uses it. Windows:
/// GDI (`BitBlt` from the calling thread's desktop, `GetDIBits`). Every other OS:
/// [`CaptureError::NotSupported`].
pub struct ScreenCopy {
    #[cfg(windows)]
    inner: crate::windows::screen_copy::Copier,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl ScreenCopy {
    pub fn open() -> Result<Self, CaptureError> {
        #[cfg(windows)]
        {
            Ok(Self { inner: crate::windows::screen_copy::Copier::open()? })
        }
        #[cfg(not(windows))]
        {
            Err(CaptureError::NotSupported)
        }
    }

    /// The display copied.
    pub fn output(&self) -> &OutputInfo {
        #[cfg(windows)]
        {
            self.inner.output()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// The whole display now: BGRA, `width * 4` bytes per row, top row first. Refused
    /// ([`CaptureError::Refused`] with `secure_desktop: Some(true)`) while a desktop other than
    /// the calling thread's takes the input.
    pub fn grab(&mut self) -> Result<Vec<u8>, CaptureError> {
        #[cfg(windows)]
        {
            self.inner.grab()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }
}

/// The primary display, without capturing it (cheap: for the desktop size a client is told).
pub fn primary_output() -> Result<OutputInfo, CaptureError> {
    #[cfg(windows)]
    {
        crate::windows::capture::primary_output()
    }
    #[cfg(not(windows))]
    {
        Err(CaptureError::NotSupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipping_keeps_the_inside_part() {
        assert_eq!(Rect::new(10, 10, 20, 20).clip(25, 100), Rect::new(10, 10, 15, 20));
        assert!(Rect::new(30, 0, 5, 5).clip(25, 100).is_empty());
        assert_eq!(Rect::new(0, 0, 100, 100).clip(50, 40), Rect::new(0, 0, 50, 40));
    }

    #[test]
    fn edges_are_clamped_to_the_output() {
        assert_eq!(Rect::from_edges(-5, -5, 10, 10, 100, 100), Rect::new(0, 0, 10, 10));
        assert_eq!(Rect::from_edges(90, 90, 120, 130, 100, 100), Rect::new(90, 90, 10, 10));
        assert!(Rect::from_edges(50, 50, 40, 60, 100, 100).is_empty(), "inverted");
        assert!(Rect::from_edges(-20, 0, -10, 10, 100, 100).is_empty(), "entirely left of the output");
    }

    #[test]
    fn only_missing_capability_counts_as_unavailable_here() {
        assert!(CaptureError::NotInteractive.is_unavailable_here());
        assert!(CaptureError::NoDisplay.is_unavailable_here());
        assert!(!CaptureError::Refused(Refusal::default()).is_unavailable_here());
        assert!(!CaptureError::Os { what: "x", code: 1, message: String::new() }.is_unavailable_here());
    }

    #[test]
    fn only_conditions_that_can_pass_are_transient() {
        let transient = [
            CaptureError::Refused(Refusal::default()),
            CaptureError::Refused(Refusal { display_off: Some(true), secure_desktop: Some(false) }),
            CaptureError::Lost,
            CaptureError::ModeNotCapturable,
            CaptureError::Busy,
            CaptureError::SessionInactive,
        ];
        for error in transient {
            assert!(error.is_transient(), "{error:?} can pass");
        }
        let lasting = [
            CaptureError::NotSupported,
            CaptureError::NoDisplay,
            CaptureError::NotInteractive,
            CaptureError::Rotated,
            CaptureError::Os { what: "x", code: 1, message: String::new() },
        ];
        for error in lasting {
            assert!(!error.is_transient(), "{error:?} does not pass by itself");
        }
    }

    #[test]
    fn a_refusal_claims_only_what_was_found_out() {
        let text = |display_off, secure_desktop| CaptureError::Refused(Refusal { display_off, secure_desktop }).to_string();
        // Nothing known: both causes are named as possible, neither is claimed.
        let unknown = text(None, None);
        assert!(unknown.contains("may be off") && unknown.contains("may be showing"), "{unknown}");
        // The display known off and the normal desktop in front: the display is asleep.
        let asleep = text(Some(true), Some(false));
        assert!(asleep.contains("display is off") && !asleep.contains("lock screen"), "{asleep}");
        // Off, desktop unknown: off is claimed, the lock screen is not.
        let off_only = text(Some(true), None);
        assert!(off_only.contains("display is off") && off_only.contains("unknown"), "{off_only}");
        // Both known.
        let both = text(Some(true), Some(true));
        assert!(both.contains("display is off") && both.contains("secure desktop"), "{both}");
        // A secure desktop with the display on or unknown: no claim about sleep.
        for display_off in [Some(false), None] {
            let secure = text(display_off, Some(true));
            assert!(secure.contains("secure desktop") && !secure.contains("asleep"), "{secure}");
        }
        // The display on: sleep is not offered as a reason.
        let on = text(Some(false), None);
        assert!(!on.contains("asleep") && on.contains("may be showing"), "{on}");
        let neither = text(Some(false), Some(false));
        assert!(neither.contains("unknown") && !neither.contains("asleep"), "{neither}");
        // The normal desktop in front, display unknown: sleep is possible, not claimed.
        let normal = text(None, Some(false));
        assert!(normal.contains("may be off") && !normal.contains("lock screen"), "{normal}");
    }

    #[cfg(not(windows))]
    #[test]
    fn other_systems_say_capture_is_not_supported() {
        assert_eq!(ScreenCapture::open().err(), Some(CaptureError::NotSupported));
        assert_eq!(ScreenCopy::open().err(), Some(CaptureError::NotSupported));
        assert_eq!(primary_output().err(), Some(CaptureError::NotSupported));
    }
}
