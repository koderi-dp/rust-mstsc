//! The test pattern shown until screen capture exists: a solid background with a bar that moves
//! across it, sent as bitmap updates about 30 times a second.

use core::num::{NonZeroU16, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayContext, DisplayUpdate, PixelFormat, RdpServerDisplay, RdpServerDisplayUpdates,
    ServerResult,
};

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
}

#[async_trait::async_trait]
impl RdpServerDisplay for PatternDisplay {
    async fn size(&mut self) -> DesktopSize {
        self.size
    }

    async fn updates(&mut self, _ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Ok(Box::new(PatternUpdates::new(self.size, self.redraw.clone())))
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

#[cfg(test)]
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
}
