//! The real screen as the server's desktop: the primary display is captured (plan 5 task 2) and
//! sent as bitmap updates of the areas that changed, with the pointer as pointer updates.
//!
//! Capture runs on a thread of its own, started when a client's session starts and stopped when
//! it ends, so nothing is captured while no client is connected. The thread takes a frame only
//! when the server has room for the next updates: the OS keeps adding up what changed meanwhile,
//! so the newest picture always wins and no stale frame waits in a queue.

use core::num::{NonZeroU16, NonZeroUsize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayContext, DisplayUpdate, PixelFormat, RdpServerDisplay, RdpServerDisplayUpdates,
    ServerResult,
};
use rmstsc_platform::capture::{CaptureEvent, Duplication, OutputInfo, Rect};
use rmstsc_platform::inject::{Injector, ScreenMap};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::input::PointerEcho;
use crate::pointer::PointerTracker;

/// How long to wait for a frame before looking at the stop flag and redraw requests again.
const FRAME_WAIT: Duration = Duration::from_millis(100);
/// How often to try again while the screen cannot be captured at all.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// How long a client must have asked for no output before capture pauses (mstsc pulses the
/// request during its connect; see `DisplayContext::display_suppressed`).
const SUPPRESS_AFTER: Duration = Duration::from_secs(1);
/// More rectangles than this in one frame are sent as their bounding box.
const MAX_RECTS: usize = 16;

/// Clips `rects` to the desktop, widens them to whole groups of 4 pixels (the bitmap codec's
/// grid), and merges the ones that overlap or touch. With more than `max` left, the result is
/// their bounding box.
pub fn merge_rects(rects: impl IntoIterator<Item = Rect>, width: u32, height: u32, max: usize) -> Vec<Rect> {
    let mut out: Vec<Rect> = rects
        .into_iter()
        .map(|r| r.clip(width, height))
        .filter(|r| !r.is_empty())
        .map(|r| {
            let left = r.x / 4 * 4;
            let right = r.right().next_multiple_of(4).min(width);
            Rect::new(left, r.y, right - left, r.height)
        })
        .collect();
    let bounding = |rects: &[Rect]| {
        rects.iter().copied().reduce(|a, b| {
            let (x, y) = (a.x.min(b.x), a.y.min(b.y));
            Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
        })
    };
    if out.len() > max.max(1) * 8 {
        return bounding(&out).into_iter().collect();
    }
    let touch = |a: &Rect, b: &Rect| a.x <= b.right() && b.x <= a.right() && a.y <= b.bottom() && b.y <= a.bottom();
    'again: loop {
        for i in 0..out.len() {
            for j in i + 1..out.len() {
                if touch(&out[i], &out[j]) {
                    let merged = bounding(&[out[i], out[j]]).unwrap_or(out[i]);
                    out.swap_remove(j);
                    out[i] = merged;
                    continue 'again;
                }
            }
        }
        break;
    }
    if out.len() > max {
        return bounding(&out).into_iter().collect();
    }
    out
}

/// Bitmap updates for `rects` of the picture, copied as `data` (one tight BGRA buffer per rectangle).
fn bitmaps(rects: &[Rect], data: Vec<Vec<u8>>) -> Vec<DisplayUpdate> {
    rects
        .iter()
        .zip(data)
        .filter_map(|(r, data)| {
            let width = NonZeroU16::new(u16::try_from(r.width).ok()?)?;
            Some(DisplayUpdate::Bitmap(BitmapUpdate {
                x: u16::try_from(r.x).ok()?,
                y: u16::try_from(r.y).ok()?,
                width,
                height: NonZeroU16::new(u16::try_from(r.height).ok()?)?,
                format: PixelFormat::BgrX32,
                data: data.into(),
                stride: NonZeroUsize::new(usize::from(width.get()) * 4)?,
            }))
        })
        .collect()
}

fn desktop_size(output: &OutputInfo) -> DesktopSize {
    DesktopSize {
        width: u16::try_from(output.width).unwrap_or(u16::MAX),
        height: u16::try_from(output.height).unwrap_or(u16::MAX),
    }
}

/// What the display, its capture thread and the input handler share.
pub(crate) struct ScreenShared {
    pub redraw: AtomicBool,
    pub echo: Arc<Mutex<PointerEcho>>,
    pub injector: Option<Arc<Mutex<Injector>>>,
    /// The display's size when last seen, for when it cannot be asked.
    pub last_size: Mutex<DesktopSize>,
}

impl ScreenShared {
    fn display_found(&self, output: &OutputInfo) {
        if let Some(injector) = &self.injector
            && let Ok(mut injector) = injector.lock()
        {
            injector.set_screen_map(ScreenMap::from_output(output));
        }
        if let Ok(mut size) = self.last_size.lock() {
            *size = desktop_size(output);
        }
    }
}

struct CaptureThread {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// The server's display: the primary screen.
pub(crate) struct ScreenDisplay {
    shared: Arc<ScreenShared>,
    current: Option<CaptureThread>,
}

impl ScreenDisplay {
    pub fn new(shared: Arc<ScreenShared>) -> Self {
        Self { shared, current: None }
    }

    /// Stops the capture of an earlier session and waits for it: Windows lets a process duplicate
    /// a display only once at a time.
    async fn stop_capture(&mut self) {
        if let Some(capture) = self.current.take() {
            capture.stop.store(true, Ordering::Relaxed);
            let joined = tokio::task::spawn_blocking(move || capture.thread.join()).await;
            if !matches!(joined, Ok(Ok(()))) {
                warn!("the previous screen capture ended with a panic");
            }
        }
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for ScreenDisplay {
    async fn size(&mut self) -> DesktopSize {
        match rmstsc_platform::capture::primary_output() {
            Ok(output) => {
                self.shared.display_found(&output);
                desktop_size(&output)
            }
            Err(error) => {
                warn!(%error, "cannot read the display's size; using the last one seen");
                self.shared.last_size.lock().map(|s| *s).unwrap_or(DesktopSize { width: 1024, height: 768 })
            }
        }
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        self.stop_capture().await;
        let session_size = self.size().await;
        let (tx, rx) = mpsc::channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let shared = self.shared.clone();
        let thread_stop = stop.clone();
        let suppressed = ctx.display_suppressed.clone();
        let thread = std::thread::Builder::new()
            .name("rmstsc-screen-capture".into())
            .spawn(move || capture_loop(&tx, &thread_stop, &shared, session_size, &suppressed))
            .map_err(|e| <ironrdp_server::ServerError as ironrdp_server::ServerErrorExt>::custom("start the screen capture thread", e))?;
        self.current = Some(CaptureThread { stop, thread });
        Ok(Box::new(ScreenUpdates { rx, pending: std::collections::VecDeque::new() }))
    }

    fn request_redraw(&mut self, _area: ironrdp_pdu::geometry::InclusiveRectangle) {
        self.shared.redraw.store(true, Ordering::Relaxed);
    }

    /// The server keeps the display's resolution and the client scales (decision 5), so a layout
    /// request could never be honoured.
    async fn offers_display_control(&mut self) -> bool {
        false
    }
}

struct ScreenUpdates {
    rx: mpsc::Receiver<Vec<DisplayUpdate>>,
    pending: std::collections::VecDeque<DisplayUpdate>,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for ScreenUpdates {
    // Cancel safe: `recv` is, and a received batch is stored before any other await.
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        loop {
            if let Some(update) = self.pending.pop_front() {
                return Ok(Some(update));
            }
            match self.rx.recv().await {
                Some(batch) => self.pending.extend(batch),
                // The capture thread ended without being stopped: end the session, so the client
                // connects again and capture starts afresh.
                None => {
                    error!("the screen capture stopped");
                    return Ok(None);
                }
            }
        }
    }
}

/// Sleeps `duration` in short steps, returning early (with `false`) when told to stop.
fn sleep_unless_stopped(stop: &AtomicBool, duration: Duration) -> bool {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep((end - Instant::now()).min(Duration::from_millis(50)));
    }
    !stop.load(Ordering::Relaxed)
}

fn capture_loop(
    tx: &mpsc::Sender<Vec<DisplayUpdate>>,
    stop: &AtomicBool,
    shared: &ScreenShared,
    session_size: DesktopSize,
    suppressed: &AtomicBool,
) {
    let mut last_error = None;
    let mut duplication = loop {
        if tx.is_closed() {
            return;
        }
        match Duplication::open() {
            Ok(duplication) => break duplication,
            Err(error) => {
                if last_error.as_ref() != Some(&error) {
                    warn!(%error, "cannot capture the screen yet; trying again every second");
                    last_error = Some(error);
                }
                if !sleep_unless_stopped(stop, RETRY_INTERVAL) {
                    return;
                }
            }
        }
    };
    let mut output = duplication.output().clone();
    shared.display_found(&output);
    info!(display = %output.name, width = output.width, height = output.height, "capturing the screen");
    if desktop_size(&output) != session_size {
        // The display changed between the session's start and now.
        let _ = tx.blocking_send(vec![DisplayUpdate::Resize(desktop_size(&output))]);
        return;
    }

    let mut full_frame = true;
    let mut sent_any = false;
    let mut suppressed_since: Option<Instant> = None;
    let mut unavailable = false;
    let mut pointer = PointerTracker::default();
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // Pause while the client asks for no output (minimised), once it has a picture.
        if sent_any && suppressed.load(Ordering::Relaxed) {
            let since = *suppressed_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= SUPPRESS_AFTER {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        } else {
            suppressed_since = None;
        }
        // Take a frame only when the server can take its updates.
        let permit = match tx.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            Err(mpsc::error::TrySendError::Closed(())) => return,
        };
        let mut batch = Vec::new();
        let mut changed = Vec::new();
        match duplication.next_frame(FRAME_WAIT) {
            Ok(CaptureEvent::NoChange) => {}
            Ok(CaptureEvent::Frame(frame)) => {
                let info = frame.into_info();
                changed.extend(info.moves.iter().map(|m| m.destination));
                changed.extend(info.dirty.iter().copied());
                batch.extend(pointer.frame(&info, &shared.echo, (output.width, output.height), Instant::now()));
            }
            Ok(CaptureEvent::Unavailable(error)) => {
                if !unavailable {
                    warn!(%error, "the screen cannot be captured for now; the client keeps the last picture");
                    unavailable = true;
                }
            }
            Ok(CaptureEvent::Restarted { output: new, size_changed }) => {
                info!(width = new.width, height = new.height, size_changed, "capturing the screen again");
                unavailable = false;
                output = new;
                shared.display_found(&output);
                if desktop_size(&output) != session_size {
                    // The server reactivates the session at the new size and asks for updates
                    // again, which starts a new capture.
                    permit.send(vec![DisplayUpdate::Resize(desktop_size(&output))]);
                    return;
                }
                full_frame = true;
                pointer.restart();
            }
            Err(error) => {
                error!(%error, "screen capture failed");
                return;
            }
        }
        if shared.redraw.swap(false, Ordering::Relaxed) {
            full_frame = true;
        }
        let rects = if full_frame && duplication.has_image() {
            full_frame = false;
            vec![Rect::new(0, 0, output.width, output.height)]
        } else {
            merge_rects(changed, output.width, output.height, MAX_RECTS)
        };
        if !rects.is_empty() {
            match duplication.copy_to_memory(&rects) {
                Ok(data) => batch.extend(bitmaps(&rects, data)),
                Err(error) => {
                    debug!(%error, "copying the picture failed; the whole picture follows");
                    full_frame = true;
                }
            }
        }
        if !batch.is_empty() {
            sent_any = true;
            permit.send(batch);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rectangles_are_clipped_and_widened_to_groups_of_four() {
        assert_eq!(merge_rects([Rect::new(5, 2, 3, 4)], 100, 100, 16), vec![Rect::new(4, 2, 4, 4)]);
        assert_eq!(merge_rects([Rect::new(97, 0, 50, 10)], 99, 100, 16), vec![Rect::new(96, 0, 3, 10)], "not past the edge");
        assert!(merge_rects([Rect::new(200, 0, 10, 10), Rect::new(0, 0, 0, 5)], 100, 100, 16).is_empty());
    }

    #[test]
    fn overlapping_and_touching_rectangles_merge_and_apart_ones_stay() {
        let merged = merge_rects([Rect::new(0, 0, 8, 8), Rect::new(4, 4, 8, 8)], 100, 100, 16);
        assert_eq!(merged, vec![Rect::new(0, 0, 12, 12)]);
        let touching = merge_rects([Rect::new(0, 0, 8, 8), Rect::new(8, 0, 8, 8)], 100, 100, 16);
        assert_eq!(touching, vec![Rect::new(0, 0, 16, 8)]);
        let apart = merge_rects([Rect::new(0, 0, 8, 8), Rect::new(40, 40, 8, 8)], 100, 100, 16);
        assert_eq!(apart.len(), 2);
        // A chain merges all the way through.
        let chain = merge_rects([Rect::new(0, 0, 8, 8), Rect::new(40, 0, 8, 8), Rect::new(8, 0, 32, 8)], 100, 100, 16);
        assert_eq!(chain, vec![Rect::new(0, 0, 48, 8)]);
    }

    #[test]
    fn too_many_rectangles_become_their_bounding_box() {
        let many: Vec<Rect> = (0..20).map(|i| Rect::new(i * 20, i * 10, 4, 4)).collect();
        assert_eq!(merge_rects(many.clone(), 1000, 1000, 16), vec![Rect::new(0, 0, 384, 194)]);
        assert_eq!(merge_rects(many, 1000, 1000, 32).len(), 20);
    }

    #[test]
    fn bitmaps_carry_their_rectangle_and_tight_rows() {
        let updates = bitmaps(&[Rect::new(4, 8, 2, 3)], vec![vec![7; 2 * 3 * 4]]);
        let [DisplayUpdate::Bitmap(b)] = &updates[..] else { panic!("one bitmap") };
        assert_eq!((b.x, b.y, b.width.get(), b.height.get(), b.stride.get()), (4, 8, 2, 3, 8));
        assert_eq!(b.format, PixelFormat::BgrX32);
        assert_eq!(b.data.len(), 24);
    }
}
