//! The test pattern: a solid background with a bar that moves across it about 30 times a second.
//!
//! [`PatternDisplay`] sends it as bitmap updates itself (task 1; used when H.264 is off).
//! [`PatternScreen`] stands in for the screen instead, so the pattern goes the screen's way: through
//! the capture thread, as bitmaps or as H.264 over the graphics pipeline. It also has a still block
//! of 1-pixel stripes, the finest detail text has, to see whether H.264 keeps it sharp.

use core::num::{NonZeroU16, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayContext, DisplayUpdate, PixelFormat, RdpServerDisplay, RdpServerDisplayUpdates,
    ServerResult,
};
use rmstsc_platform::capture::{CaptureError, FrameInfo, OutputInfo, Rect};
use rmstsc_platform::power::DisplayState;

use crate::screen::{ScreenAccess, ScreenSource, SourceEvent};

/// The background, as `0x00RRGGBB`.
pub const BACKGROUND: u32 = 0x0020_4080;
/// The moving bar, as `0x00RRGGBB`.
pub const BAR: u32 = 0x00F0_D030;
/// The bar's width in pixels.
pub const BAR_WIDTH: u16 = 32;
/// How far the bar moves per frame, in pixels.
pub const STEP: u16 = 8;
/// Time between frames.
pub const FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// The still block of [`PatternScreen`]: left, top, width, height. Its columns alternate between
/// [`DETAIL_DARK`] and [`DETAIL_LIGHT`], one pixel each.
pub const DETAIL: (u16, u16, u16, u16) = (16, 16, 96, 48);
pub const DETAIL_DARK: u32 = 0x0000_0000;
pub const DETAIL_LIGHT: u32 = 0x00FF_FFFF;

/// The colour of [`PatternScreen`]'s pixel `(x, y)` when the bar's left edge is at `bar`, as
/// `0x00RRGGBB`. The bar is drawn over the still block.
pub fn screen_pixel(bar: u16, x: u16, y: u16) -> u32 {
    let (left, top, width, height) = DETAIL;
    if (bar..bar.saturating_add(BAR_WIDTH)).contains(&x) {
        BAR
    } else if (left..left + width).contains(&x) && (top..top + height).contains(&y) {
        if x.is_multiple_of(2) { DETAIL_DARK } else { DETAIL_LIGHT }
    } else {
        BACKGROUND
    }
}

/// The desktop the server shows: the test pattern at a fixed size.
pub struct PatternDisplay {
    size: DesktopSize,
    /// Set when the server asks for the picture again; the next update is a full frame.
    redraw: Arc<AtomicBool>,
}

impl PatternDisplay {
    pub fn new(width: u16, height: u16) -> Self {
        Self { size: DesktopSize { width, height }, redraw: Arc::new(AtomicBool::new(false)) }
    }

    /// A session's updates, as [`RdpServerDisplay::updates`] gives them but known to be `Send`.
    pub(crate) fn start_updates(&mut self, _ctx: DisplayContext) -> Box<dyn RdpServerDisplayUpdates + Send> {
        Box::new(PatternUpdates::new(self.size, self.redraw.clone()))
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for PatternDisplay {
    async fn size(&mut self) -> DesktopSize {
        self.size
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Ok(self.start_updates(ctx) as Box<dyn RdpServerDisplayUpdates>)
    }

    fn request_redraw(&mut self, _area: ironrdp_pdu::geometry::InclusiveRectangle) {
        self.redraw.store(true, Ordering::Relaxed);
    }
}

/// The bar's left edge in frame `frame` of a desktop `width` pixels wide.
pub fn bar_x(frame: u64, width: u16) -> u16 {
    let span = u64::from(width.saturating_sub(BAR_WIDTH)).max(1);
    let x = (frame * u64::from(STEP)) % span;
    u16::try_from(x).unwrap_or(0)
}

/// Pixels of the area `x..x+width` (full height) of frame `frame`, as BGRA bytes.
fn paint(size: DesktopSize, frame: u64, x: u16, width: u16) -> Vec<u8> {
    let bar_start = bar_x(frame, size.width);
    let bar_end = bar_start + BAR_WIDTH;
    let bgra = |rgb: u32| {
        let [_, r, g, b] = rgb.to_be_bytes();
        [b, g, r, 0xFF]
    };
    let row: Vec<u8> = (x..x + width)
        .flat_map(|column| bgra(if (bar_start..bar_end).contains(&column) { BAR } else { BACKGROUND }))
        .collect();
    row.repeat(usize::from(size.height))
}

struct PatternUpdates {
    size: DesktopSize,
    frame: u64,
    full_frame_next: bool,
    redraw: Arc<AtomicBool>,
    ticks: tokio::time::Interval,
}

impl PatternUpdates {
    fn new(size: DesktopSize, redraw: Arc<AtomicBool>) -> Self {
        let mut ticks = tokio::time::interval(FRAME_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Self { size, frame: 0, full_frame_next: true, redraw, ticks }
    }

    fn bitmap(&self, x: u16, width: u16) -> Option<DisplayUpdate> {
        let data = paint(self.size, self.frame, x, width);
        Some(DisplayUpdate::Bitmap(BitmapUpdate {
            x,
            y: 0,
            width: NonZeroU16::new(width)?,
            height: NonZeroU16::new(self.size.height)?,
            format: PixelFormat::BgrA32,
            data: data.into(),
            stride: NonZeroUsize::new(usize::from(width) * 4)?,
        }))
    }
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for PatternUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        if self.full_frame_next || self.redraw.swap(false, Ordering::Relaxed) {
            self.full_frame_next = false;
            return Ok(self.bitmap(0, self.size.width));
        }
        self.ticks.tick().await;
        let before = bar_x(self.frame, self.size.width);
        self.frame += 1;
        let after = bar_x(self.frame, self.size.width);
        if after < before {
            // Wrapped around: repaint everything.
            return Ok(self.bitmap(0, self.size.width));
        }
        // The old bar's area and the new one's, in one strip.
        let end = (after + BAR_WIDTH).min(self.size.width);
        Ok(self.bitmap(before, end - before))
    }
}

/// The pattern in place of the screen: what the capture thread gets from it is what it would get
/// from the display. Frames follow the clock, so a frame taken late is the newest picture and its
/// changed areas add up everything since the last one, as with the OS's screen capture.
pub struct PatternScreen {
    width: u16,
    height: u16,
    moving: Arc<AtomicBool>,
}

impl PatternScreen {
    pub fn new(width: u16, height: u16) -> Self {
        Self { width, height, moving: Arc::new(AtomicBool::new(true)) }
    }

    /// The switch that moves the bar (on at first); off, the picture stays as it is.
    pub fn motion(&self) -> Arc<AtomicBool> {
        self.moving.clone()
    }

    fn output(&self) -> OutputInfo {
        let (width, height) = (u32::from(self.width), u32::from(self.height));
        OutputInfo { name: "PATTERN".to_owned(), width, height, left: 0, top: 0, desktop: (0, 0, width, height) }
    }
}

impl ScreenAccess for PatternScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(self.output())
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(PatternSource {
            output: self.output(),
            moving: self.moving.clone(),
            frame: 0,
            next_at: Instant::now(),
            has_image: false,
        }))
    }

    fn display_state(&self) -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    fn wake_display(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn keep_display_on(&self) -> std::io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
}

struct PatternSource {
    output: OutputInfo,
    moving: Arc<AtomicBool>,
    /// The frame whose picture the capture has.
    frame: u64,
    /// When the next frame is due.
    next_at: Instant,
    has_image: bool,
}

impl PatternSource {
    fn width(&self) -> u16 {
        u16::try_from(self.output.width).unwrap_or(u16::MAX)
    }

    fn bar_rect(&self, frame: u64) -> Rect {
        let x = u32::from(bar_x(frame, self.width()));
        Rect::new(x, 0, u32::from(BAR_WIDTH), self.output.height).clip(self.output.width, self.output.height)
    }
}

impl ScreenSource for PatternSource {
    fn output(&self) -> OutputInfo {
        self.output.clone()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        if !self.has_image {
            self.has_image = true;
            self.next_at = Instant::now() + FRAME_INTERVAL;
            let whole = Rect::new(0, 0, self.output.width, self.output.height);
            return Ok(SourceEvent::Frame(FrameInfo { desktop_updated: true, dirty: vec![whole], ..FrameInfo::default() }));
        }
        let now = Instant::now();
        if !self.moving.load(Ordering::Relaxed) {
            std::thread::sleep(timeout.min(FRAME_INTERVAL));
            self.next_at = Instant::now() + FRAME_INTERVAL;
            return Ok(SourceEvent::NoChange);
        }
        if now < self.next_at {
            std::thread::sleep((self.next_at - now).min(timeout));
            if Instant::now() < self.next_at {
                return Ok(SourceEvent::NoChange);
            }
        }
        // Every frame due since the last one taken: the newest picture wins.
        let late = Instant::now().saturating_duration_since(self.next_at);
        let frames = 1 + u64::try_from(late.as_millis() / FRAME_INTERVAL.as_millis()).unwrap_or(0);
        let before = self.bar_rect(self.frame);
        self.frame += frames;
        self.next_at += FRAME_INTERVAL * u32::try_from(frames).unwrap_or(1);
        let dirty = vec![before, self.bar_rect(self.frame)];
        Ok(SourceEvent::Frame(FrameInfo { desktop_updated: true, dirty, ..FrameInfo::default() }))
    }

    fn has_image(&self) -> bool {
        self.has_image
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        let bar = bar_x(self.frame, self.width());
        Ok(rects
            .iter()
            .map(|r| r.clip(self.output.width, self.output.height))
            .map(|r| {
                (r.y..r.bottom())
                    .flat_map(|y| (r.x..r.right()).map(move |x| (x, y)))
                    .flat_map(|(x, y)| {
                        let pixel = screen_pixel(bar, u16::try_from(x).unwrap_or(u16::MAX), u16::try_from(y).unwrap_or(u16::MAX));
                        let [_, r, g, b] = pixel.to_be_bytes();
                        [b, g, r, 0xFF]
                    })
                    .collect()
            })
            .collect())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn pixel(data: &[u8], width: u16, x: u16, y: u16) -> u32 {
        let at = (usize::from(y) * usize::from(width) + usize::from(x)) * 4;
        u32::from_be_bytes([0, data[at + 2], data[at + 1], data[at]])
    }

    #[test]
    fn the_bar_moves_and_wraps_inside_the_desktop() {
        assert_eq!(bar_x(0, 800), 0);
        assert_eq!(bar_x(1, 800), STEP);
        let max = (0..1000).map(|f| bar_x(f, 800)).max().unwrap_or(0);
        assert!(max + BAR_WIDTH <= 800);
        assert!((1..1000).any(|f| bar_x(f, 800) < bar_x(f - 1, 800)), "it wraps");
    }

    #[test]
    fn a_full_frame_has_the_bar_on_the_background() {
        let size = DesktopSize { width: 200, height: 10 };
        let data = paint(size, 3, 0, 200);
        assert_eq!(data.len(), 200 * 10 * 4);
        let bar = bar_x(3, 200);
        assert_eq!(pixel(&data, 200, bar, 5), BAR);
        assert_eq!(pixel(&data, 200, bar + BAR_WIDTH - 1, 9), BAR);
        assert_eq!(pixel(&data, 200, bar + BAR_WIDTH, 0), BACKGROUND);
        assert_eq!(pixel(&data, 200, 0, 0), BACKGROUND);
    }

    #[tokio::test(start_paused = true)]
    async fn updates_start_with_the_whole_desktop_then_strips_around_the_bar() {
        let size = DesktopSize { width: 320, height: 20 };
        let mut updates = PatternUpdates::new(size, Arc::new(AtomicBool::new(false)));
        let Ok(Some(DisplayUpdate::Bitmap(first))) = updates.next_update().await else {
            panic!("a bitmap first");
        };
        assert_eq!((first.x, first.width.get(), first.height.get()), (0, 320, 20));
        let Ok(Some(DisplayUpdate::Bitmap(second))) = updates.next_update().await else {
            panic!("a bitmap next");
        };
        assert_eq!((second.x, second.width.get()), (0, BAR_WIDTH + STEP));
        assert_eq!(second.data.len(), usize::from(BAR_WIDTH + STEP) * 20 * 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_redraw_request_sends_the_whole_desktop_again() {
        let size = DesktopSize { width: 320, height: 20 };
        let redraw = Arc::new(AtomicBool::new(false));
        let mut updates = PatternUpdates::new(size, redraw.clone());
        let _ = updates.next_update().await;
        let _ = updates.next_update().await;
        redraw.store(true, Ordering::Relaxed);
        let Ok(Some(DisplayUpdate::Bitmap(again))) = updates.next_update().await else {
            panic!("a bitmap");
        };
        assert_eq!((again.x, again.width.get()), (0, 320));
    }

    #[test]
    fn the_screen_pattern_has_the_bar_over_the_still_block_of_stripes() {
        let (left, top, width, height) = DETAIL;
        assert_eq!(screen_pixel(400, left, top), DETAIL_DARK);
        assert_eq!(screen_pixel(400, left + 1, top + height - 1), DETAIL_LIGHT);
        assert_eq!(screen_pixel(400, left + width, top), BACKGROUND);
        assert_eq!(screen_pixel(left, left + 1, top), BAR, "the bar is drawn over the block");
        assert_eq!(screen_pixel(400, 300, 300), BACKGROUND);
        assert_eq!(screen_pixel(400, 400 + BAR_WIDTH - 1, 599), BAR);
    }

    #[test]
    fn the_screen_source_starts_whole_then_reports_the_bars_old_and_new_place() {
        let screen = PatternScreen::new(320, 20);
        let mut source = screen.open().unwrap();
        assert!(!source.has_image());
        let SourceEvent::Frame(first) = source.next_event(Duration::from_secs(1)).unwrap() else { panic!("a frame") };
        assert_eq!(first.dirty, vec![Rect::new(0, 0, 320, 20)]);
        assert!(source.has_image());
        let SourceEvent::Frame(second) = source.next_event(Duration::from_secs(1)).unwrap() else { panic!("a frame") };
        assert_eq!(second.dirty[0], Rect::new(0, 0, u32::from(BAR_WIDTH), 20), "where the bar was");
        assert!(second.dirty[1].x >= u32::from(STEP), "where it is now: {:?}", second.dirty[1]);
        let [pixels] = &source.copy_to_memory(&[Rect::new(0, 0, 320, 1)]).unwrap()[..] else { panic!("one buffer") };
        let bar = second.dirty[1].x as usize;
        assert_eq!(&pixels[bar * 4..bar * 4 + 4], &[0x30, 0xD0, 0xF0, 0xFF], "the bar's colour as BGRA");
    }

    #[test]
    fn a_late_frame_is_the_newest_picture_and_a_stopped_pattern_reports_no_change() {
        let screen = PatternScreen::new(800, 10);
        let mut source = screen.open().unwrap();
        let _ = source.next_event(Duration::ZERO);
        std::thread::sleep(FRAME_INTERVAL * 4);
        let SourceEvent::Frame(late) = source.next_event(Duration::ZERO).unwrap() else { panic!("a frame") };
        assert!(late.dirty[1].x >= u32::from(STEP) * 3, "skipped to the newest frame: bar at {}", late.dirty[1].x);
        screen.motion().store(false, Ordering::Relaxed);
        assert!(matches!(source.next_event(Duration::from_millis(50)).unwrap(), SourceEvent::NoChange));
    }
}
