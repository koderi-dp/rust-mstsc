//! The real screen as the server's desktop: the primary display is captured (plan 5 task 2) and
//! sent as H.264 over the client's graphics pipeline (task 3, see `gfx`), or as bitmap updates of
//! the areas that changed when the client has no pipeline for H.264, with the pointer as pointer
//! updates either way.
//!
//! Capture runs on a thread of its own, started when a client's session starts and stopped when
//! it ends, so nothing is captured while no client is connected. The thread takes a frame only
//! when the server has room for the next updates (and, with H.264, when the client's
//! acknowledgement window has room): the OS keeps adding up what changed meanwhile, so the newest
//! picture always wins and no stale frame waits in a queue. H.264 is encoded on this thread too,
//! never on the server's async runtime.
//!
//! The same thread holds a request that keeps the display on for as long as the session lasts,
//! and wakes the display when the session starts (and again while the screen stays unavailable).
//! When the screen cannot be captured (the display asleep, the lock screen, a UAC prompt), the
//! session stays up and capture is tried again every second; the client keeps what it last got
//! (black before the first picture) until the screen comes back.
//!
//! The machine's screen is reached through [`ScreenAccess`], so tests can put a fake in its place.

use core::num::{NonZeroU16, NonZeroUsize};
use std::any::Any;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayContext, DisplayUpdate, PixelFormat, RdpServerDisplay, RdpServerDisplayUpdates,
    ServerResult,
};
use rmstsc_platform::capture::{CaptureError, CaptureEvent, CursorState, FrameInfo, GpuDevice, GpuFrame, OutputInfo, Rect, ScreenCapture};
use rmstsc_platform::inject::ScreenMap;
use rmstsc_platform::power::DisplayState;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::gfx::{EventSlot, H264Stream, SendError};
use crate::h264::{EncodeError, EncoderPreference, ScreenEncoder};
use crate::input::{PointerEcho, SharedInput};
use crate::liveness::{Connections, KillSwitch};
use crate::outage::{Outage, Report, seconds};
use crate::pointer::PointerTracker;
use crate::stats::ServerStats;

/// How long to wait for a frame before looking at the stop flag and redraw requests again.
const FRAME_WAIT: Duration = Duration::from_millis(100);
/// How often to try again while the screen cannot be captured at all.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// How long a client must have asked for no output before capture pauses (mstsc pulses the
/// request during its connect; see `DisplayContext::display_suppressed`).
const SUPPRESS_AFTER: Duration = Duration::from_secs(1);
/// How often a stalled client's capture loop looks whether it is heard again.
const STALL_WAIT: Duration = Duration::from_millis(50);
/// More rectangles than this in one frame are sent as their bounding box.
pub(crate) const MAX_RECTS: usize = 16;
/// How often to wake the display again while it is not on and the screen cannot be captured.
pub const WAKE_REPEAT: Duration = Duration::from_secs(10);

/// What waiting for the next frame gave (the OS frame itself already given back).
#[derive(Debug)]
pub enum SourceEvent {
    NoChange,
    Frame(FrameInfo),
    /// Capture is unavailable for now; it is retried by the source.
    Unavailable(CaptureError),
    /// Capture works again; send the whole picture.
    Restarted { output: OutputInfo, size_changed: bool },
}

/// An open capture of the display. Used on the thread that opened it only.
pub trait ScreenSource {
    fn output(&self) -> OutputInfo;
    /// Waits up to `timeout` for the next frame; an error ends the capture.
    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError>;
    /// Whether a picture has been captured since the capture (re)started.
    fn has_image(&self) -> bool;
    /// `rects` of the latest picture, one tight BGRA buffer each.
    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError>;
    /// The GPU device the pictures are on, for an encoder that takes them there. `None` for a
    /// source whose pictures are only in memory (the test pattern, fakes).
    fn gpu_device(&self) -> Option<GpuDevice> {
        None
    }
    /// The latest picture on the GPU, while there is one.
    fn gpu_picture(&self) -> Option<GpuFrame<'_>> {
        None
    }
    /// What the system says about its pointer (see `pointer`), asked when the capture reports
    /// the pointer not visible. `None` where it cannot be told.
    fn cursor_state(&self) -> Option<CursorState> {
        None
    }
    /// An encoder that lives with the source rather than here (an agent's, across the agent
    /// link: see `link`), for a desktop of `width` x `height`. `None` (the default): the encoder
    /// is opened here with [`crate::h264::open_encoder`].
    fn source_encoder(&self, width: u32, height: u32, preference: EncoderPreference) -> Option<Result<Box<dyn ScreenEncoder>, EncodeError>> {
        let _ = (width, height, preference);
        None
    }
    /// Whether the agent this source captures through is gone (it captures again through the
    /// next one, which reports [`SourceEvent::Restarted`]). Never for a capture on this machine.
    fn agent_gone(&self) -> bool {
        false
    }
}

/// The encoder for `capture`'s pictures of `output`: the one that lives with the source if it has
/// one (see [`ScreenSource::source_encoder`]), else one opened here on the capture's device.
fn open_encoder(capture: &dyn ScreenSource, output: &OutputInfo, preference: EncoderPreference) -> Result<Box<dyn ScreenEncoder>, EncodeError> {
    capture
        .source_encoder(output.width, output.height, preference)
        .unwrap_or_else(|| crate::h264::open_encoder(output.width, output.height, capture.gpu_device().as_ref(), preference))
}

impl ScreenSource for ScreenCapture {
    fn output(&self) -> OutputInfo {
        ScreenCapture::output(self).clone()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        Ok(match self.next_frame(timeout)? {
            CaptureEvent::NoChange => SourceEvent::NoChange,
            CaptureEvent::Frame(frame) => SourceEvent::Frame(frame.into_info()),
            CaptureEvent::Unavailable(error) => SourceEvent::Unavailable(error),
            CaptureEvent::Restarted { output, size_changed } => SourceEvent::Restarted { output, size_changed },
        })
    }

    fn has_image(&self) -> bool {
        ScreenCapture::has_image(self)
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        ScreenCapture::copy_to_memory(self, rects)
    }

    fn gpu_device(&self) -> Option<GpuDevice> {
        ScreenCapture::gpu_device(self)
    }

    fn gpu_picture(&self) -> Option<GpuFrame<'_>> {
        ScreenCapture::latest_gpu(self)
    }

    fn cursor_state(&self) -> Option<CursorState> {
        rmstsc_platform::capture::cursor_state()
    }
}

/// The machine's screen and its display's power, as the server uses them.
pub trait ScreenAccess: Send + Sync + 'static {
    /// The display, without capturing it.
    fn primary_output(&self) -> Result<OutputInfo, CaptureError>;
    /// Starts capturing the display.
    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError>;
    /// Whether the display is on, if that can be told.
    fn display_state(&self) -> Option<DisplayState>;
    /// Wakes a display that is off.
    fn wake_display(&self) -> io::Result<()>;
    /// Keeps the display on until the returned value is dropped.
    fn keep_display_on(&self) -> io::Result<Box<dyn Any>>;
}

/// The real screen: the platform's capture of the primary display and the OS's display power.
pub(crate) struct RealScreen {
    /// Whether the display may be woken by a mouse nudge: only when the server puts input into
    /// this machine at all (a server that only counts input, as in tests, sends none).
    pub nudge: bool,
}

impl ScreenAccess for RealScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        rmstsc_platform::capture::primary_output()
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(ScreenCapture::open()?))
    }

    fn display_state(&self) -> Option<DisplayState> {
        rmstsc_platform::power::display_state()
    }

    fn wake_display(&self) -> io::Result<()> {
        if self.nudge { rmstsc_platform::power::wake_display() } else { Ok(()) }
    }

    fn keep_display_on(&self) -> io::Result<Box<dyn Any>> {
        Ok(Box::new(rmstsc_platform::power::keep_display_on("A Remote Desktop client is connected to rmstsc-server")?))
    }
}

/// What the server does at start with the outcome of trying to capture the screen: go ahead
/// (`Ok(None)`), go ahead although the screen is unavailable for now (`Ok(Some(why))`), or stop
/// (`Err`) because it cannot pass by itself.
pub fn startup_decision(probe: Result<(), CaptureError>) -> Result<Option<CaptureError>, CaptureError> {
    match probe {
        Ok(()) => Ok(None),
        Err(error) if error.is_transient() => Ok(Some(error)),
        Err(error) => Err(error),
    }
}

/// When to wake the display during a session: at its start unless the display is known to be on,
/// then every [`WAKE_REPEAT`] while the screen cannot be captured and the display is not known to
/// be on (the first nudge may have been refused, or come before the display could react).
#[derive(Debug, Default)]
pub struct WakePlan {
    last: Option<Instant>,
}

impl WakePlan {
    /// Whether to wake the display now; counts as done if so.
    pub fn due(&mut self, now: Instant, display: Option<DisplayState>, capturing: bool) -> bool {
        if display == Some(DisplayState::On) {
            return false;
        }
        let due = match self.last {
            None => true,
            Some(last) => !capturing && now.saturating_duration_since(last) >= WAKE_REPEAT,
        };
        if due {
            self.last = Some(now);
        }
        due
    }
}

fn wake_if_due(access: &dyn ScreenAccess, plan: &mut WakePlan, capturing: bool) {
    if plan.due(Instant::now(), access.display_state(), capturing) {
        match access.wake_display() {
            Ok(()) => debug!("woke the display"),
            Err(error) => debug!(%error, "waking the display was refused"),
        }
    }
}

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
    pub access: Arc<dyn ScreenAccess>,
    pub redraw: AtomicBool,
    pub echo: Arc<Mutex<PointerEcho>>,
    pub injector: Option<SharedInput>,
    /// The display's size when last seen, for when it cannot be asked.
    pub last_size: Mutex<DesktopSize>,
    /// With H.264 on: where the server puts the event sender the frames go through.
    pub gfx_events: Option<EventSlot>,
    /// Which H.264 encoder to use.
    pub encoder: EncoderPreference,
    pub stats: Arc<ServerStats>,
    /// The open connections, for ending the session of a client that stopped acknowledging frames.
    pub connections: Arc<Connections>,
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

    /// Stops the capture of an earlier session and waits for it: a process may capture a display
    /// only once at a time (Windows refuses a second duplication).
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
        match self.shared.access.primary_output() {
            Ok(output) => {
                self.shared.display_found(&output);
                desktop_size(&output)
            }
            Err(error) => {
                // Lost: no agent has described its display yet (the service waits for the
                // session), which is no trouble.
                if error == CaptureError::Lost {
                    debug!(%error, "the display's size is not known yet; using the last one seen");
                } else {
                    warn!(%error, "cannot read the display's size; using the last one seen");
                }
                self.shared.last_size.lock().map(|s| *s).unwrap_or(DesktopSize { width: 1024, height: 768 })
            }
        }
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Ok(self.start_updates(ctx).await? as Box<dyn RdpServerDisplayUpdates>)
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

impl ScreenDisplay {
    /// A session's updates, as [`RdpServerDisplay::updates`] gives them but known to be `Send`.
    pub(crate) async fn start_updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates + Send>> {
        self.stop_capture().await;
        let session_size = self.size().await;
        let (tx, rx) = mpsc::channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let shared = self.shared.clone();
        let thread_stop = stop.clone();
        let suppressed = ctx.display_suppressed.clone();
        let autodetect = ctx.autodetect.clone();
        // The client's graphics pipeline, when H.264 is on and the client asked for the pipeline.
        let pipeline = shared.gfx_events.clone().zip(ctx.gfx_handle.clone());
        // The session asking for updates is the one whose start the hooks saw last.
        let kill = shared.connections.current();
        let thread = std::thread::Builder::new()
            .name("rmstsc-screen-capture".into())
            .spawn(move || capture_loop(&tx, &thread_stop, &shared, session_size, &suppressed, SessionLinks { pipeline, autodetect, kill }))
            .map_err(|e| <ironrdp_server::ServerError as ironrdp_server::ServerErrorExt>::custom("start the screen capture thread", e))?;
        self.current = Some(CaptureThread { stop, thread });
        Ok(Box::new(ScreenUpdates { rx, pending: std::collections::VecDeque::new() }))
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

/// What the capture thread has of its session's connection.
pub(crate) struct SessionLinks {
    /// The client's graphics pipeline, when H.264 is on and the client asked for the pipeline.
    pub pipeline: Option<(EventSlot, ironrdp_server::GfxServerHandle)>,
    pub autodetect: ironrdp_server::autodetect::AutoDetectHandles,
    /// Ends the session when its client stops acknowledging frames.
    pub kill: Option<Arc<KillSwitch>>,
}

pub(crate) fn capture_loop(
    tx: &mpsc::Sender<Vec<DisplayUpdate>>,
    stop: &AtomicBool,
    shared: &ScreenShared,
    session_size: DesktopSize,
    suppressed: &AtomicBool,
    links: SessionLinks,
) {
    let SessionLinks { mut pipeline, autodetect, kill } = links;
    let access = &*shared.access;
    // Held while this thread runs, which is as long as the session (the request is not tied to
    // a thread, but this is where the session's lifetime is). Without an agent yet (the service
    // waits for the session) it is asked for again once the capture opens.
    let mut _awake = match access.keep_display_on() {
        Ok(request) => Some(request),
        Err(error) if error.kind() == std::io::ErrorKind::NotConnected => {
            debug!(%error, "the display is kept on once the session's agent is there");
            None
        }
        Err(error) => {
            warn!(%error, "cannot keep the display on during the session");
            None
        }
    };
    let ask_awake_again = _awake.is_none();
    let mut wake = WakePlan::default();
    wake_if_due(access, &mut wake, false);
    // The screen may be unavailable when the session starts (the display asleep until the wake
    // takes effect, the lock screen, a logon's first seconds): the session stays up and this
    // keeps trying. Logged when that starts and ends, and every half minute while it lasts.
    let mut outage = Outage::default();
    let mut capture = loop {
        if tx.is_closed() {
            return;
        }
        match access.open() {
            Ok(capture) => {
                if let Some(lasted) = outage.ended(Instant::now()) {
                    info!(lasted_s = seconds(lasted), "the screen can be captured now");
                }
                break capture;
            }
            Err(error) => {
                match outage.failed(Instant::now()) {
                    // No agent yet: the service waits for the session.
                    Some(Report::Started) if error == CaptureError::Lost => info!("waiting for the session's agent to capture the screen"),
                    Some(Report::Started) => warn!(%error, "cannot capture the screen yet; trying again every second"),
                    Some(Report::Still(lasted)) => warn!(%error, lasted_s = seconds(lasted), "the screen still cannot be captured; trying again every second"),
                    None => debug!(%error, "cannot capture the screen yet"),
                }
                wake_if_due(access, &mut wake, false);
                if !sleep_unless_stopped(stop, RETRY_INTERVAL) {
                    return;
                }
            }
        }
    };
    if ask_awake_again {
        _awake = match access.keep_display_on() {
            Ok(request) => Some(request),
            Err(error) => {
                warn!(%error, "cannot keep the display on during the session");
                None
            }
        };
    }
    let mut output = capture.output();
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
    let mut stalled = false;
    let mut unavailable = false;
    let mut pointer = PointerTracker::default();
    // While the client's pipeline takes H.264, the picture goes there instead of as bitmaps.
    let mut h264: Option<H264Stream> = None;
    loop {
        // The session ended (its updates are no longer read) or the next one starts: stop at
        // once, whatever the pipeline's state, so that nothing is captured and the display is not
        // kept on for a client that is gone.
        if stop.load(Ordering::Relaxed) || tx.is_closed() {
            return;
        }
        // Pause while the client asks for no output (minimised), once it has a picture.
        if sent_any && suppressed.load(Ordering::Relaxed) {
            if let Some(stream) = h264.as_mut() {
                // A client that shows nothing need not acknowledge anything.
                stream.pause_watch();
            }
            let since = *suppressed_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= SUPPRESS_AFTER {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        } else {
            suppressed_since = None;
        }
        // A stalled client (inside QUIC: no packet from it for a few seconds) gets nothing encoded;
        // when it is heard again its picture restarts with a whole frame (a key frame). On frame
        // streams that is the carrier's restart: the frames in flight are given up now, and the
        // key frame flagged "restart" follows when the carrier hears the client.
        if kill.as_ref().is_some_and(|k| k.stalled()) {
            if let Some(stream) = h264.as_mut() {
                stream.pause_watch();
                stream.give_up();
            }
            if !stalled {
                debug!("the client is silent: nothing is encoded until it is heard again");
            }
            stalled = true;
            if !sleep_unless_stopped(stop, STALL_WAIT) {
                return;
            }
            continue;
        }
        if std::mem::take(&mut stalled) && !h264.as_ref().is_some_and(H264Stream::on_streams) {
            debug!("the client is heard again: the whole picture follows");
            full_frame = true;
        }
        // H.264 once the client's pipeline is ready for it; bitmaps before, and again if it closes.
        if let Some((events, handle)) = &pipeline {
            let ready = H264Stream::pipeline_ready(handle);
            if ready && h264.is_none() {
                let stream = open_encoder(&*capture, &output, shared.encoder)
                    .and_then(|encoder| H264Stream::new(handle.clone(), events.clone(), encoder, shared.stats.clone()))
                    .map(|stream| stream.with_kill_switch(kill.clone()).with_frame_link(kill.as_ref().and_then(|k| shared.connections.frame_link(k))));
                match stream {
                    Ok(stream) => {
                        info!(encoder = %stream.describe().name, "the screen goes as H.264 over the graphics pipeline");
                        h264 = Some(stream.with_autodetect(autodetect.clone()));
                    }
                    Err(error) => {
                        error!(%error, "no H.264 encoder; the screen goes as bitmaps");
                        pipeline = None;
                    }
                }
            } else if !ready && h264.is_some() {
                info!("the graphics pipeline closed; the screen goes as bitmaps");
                h264 = None;
                full_frame = true;
            }
        }
        let mut wait = FRAME_WAIT;
        if let Some(stream) = h264.as_mut() {
            match stream.prepare() {
                Ok(true) => full_frame = true,
                Ok(false) => {}
                Err(error) => {
                    error!(%error, "the graphics surface could not be made; the screen goes as bitmaps");
                    h264 = None;
                    pipeline = None;
                    full_frame = true;
                    continue;
                }
            }
            // Frames move to streams of their own once the connection agrees on them; there the
            // client reports each frame (for the sharp pass) and asks for a key frame when it
            // could not decode one, and a restart after the frames went stale is a whole frame.
            if stream.move_to_streams() || stream.client_feedback() {
                full_frame = true;
            }
            // No frame is encoded while the client's acknowledgement window is full or the frames
            // wait to move; what changes meanwhile adds up, and the next frame has the newest
            // picture.
            if stream.window_full() || stream.waiting_to_move() {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            let now = Instant::now();
            if let Some(due) = stream.next_sharp(now) {
                if due <= now && !full_frame {
                    if let Err(error) = stream.send_sharp(now, capture.gpu_picture()) {
                        debug!(%error, "the sharp pass failed; the whole picture follows");
                        recover_encoder(stream, &error, &*capture, &output, shared);
                        full_frame = true;
                    }
                    continue;
                }
                wait = wait.min(due.saturating_duration_since(now));
            }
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
        match capture.next_event(wait) {
            Ok(SourceEvent::NoChange) => {}
            Ok(SourceEvent::Frame(info)) => {
                changed.extend(info.moves.iter().map(|m| m.destination));
                changed.extend(info.dirty.iter().copied());
                batch.extend(pointer.frame(&info, &shared.echo, (output.width, output.height), Instant::now(), || capture.cursor_state()));
            }
            Ok(SourceEvent::Unavailable(error)) => {
                if !unavailable {
                    warn!(%error, "the screen cannot be captured for now; the client keeps the last picture");
                    unavailable = true;
                }
                wake_if_due(access, &mut wake, false);
            }
            Ok(SourceEvent::Restarted { output: new, size_changed }) => {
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
                // A new capture has a new device: an encoder on the old one cannot read it. An
                // encoder across the agent link is opened again too (the capture may be a new
                // agent's).
                if let Some(stream) = h264.as_mut()
                    && (stream.wants_gpu_picture() || stream.holds_its_picture())
                {
                    match open_encoder(&*capture, &output, shared.encoder) {
                        Ok(encoder) => stream.replace_encoder(encoder),
                        Err(error) => error!(%error, "no H.264 encoder for the new capture"),
                    }
                }
            }
            Err(error) => {
                error!(%error, "screen capture failed");
                return;
            }
        }
        if shared.redraw.swap(false, Ordering::Relaxed) {
            full_frame = true;
        }
        let whole = full_frame && capture.has_image();
        let rects = if whole {
            full_frame = false;
            vec![Rect::new(0, 0, output.width, output.height)]
        } else {
            merge_rects(changed, output.width, output.height, MAX_RECTS)
        };
        match h264.as_mut() {
            Some(stream) => {
                // Whole 2 x 2 colour blocks; a whole picture is a key frame.
                let rects: Vec<Rect> = rects
                    .into_iter()
                    .map(|r| crate::h264::even(r, output.width, output.height))
                    .filter(|r| !r.is_empty())
                    .collect();
                if !rects.is_empty() {
                    // The GPU encoder takes the capture's picture where it is, and one across the
                    // agent link takes it there; the others get the changed areas copied to memory.
                    let copied = if stream.wants_gpu_picture() || stream.holds_its_picture() { Ok(()) } else { capture.copy_to_memory(&rects).map(|data| stream.write(&rects, data)) };
                    match copied {
                        Ok(()) => match stream.send_changes(&rects, whole, capture.gpu_picture()) {
                            Ok(()) => sent_any = true,
                            Err(error) => {
                                debug!(%error, "an H.264 frame was not sent; the whole picture follows");
                                recover_encoder(stream, &error, &*capture, &output, shared);
                                full_frame = true;
                            }
                        },
                        Err(error) => {
                            debug!(%error, "copying the picture failed; the whole picture follows");
                            full_frame = true;
                        }
                    }
                }
            }
            None if !rects.is_empty() => match capture.copy_to_memory(&rects) {
                Ok(data) => batch.extend(bitmaps(&rects, data)),
                Err(error) => {
                    debug!(%error, "copying the picture failed; the whole picture follows");
                    full_frame = true;
                }
            },
            None => {}
        }
        if !batch.is_empty() {
            sent_any = true;
            ServerStats::bump(&shared.stats.screen_batches);
            permit.send(batch);
        }
    }
}

/// After a failed encode, a new encoder: the GPU may have been reset or removed, and an encoder
/// on a lost device fails every frame. The new one is the GPU's again where it works, else the
/// CPU's; across the agent link, the agent's again (never one here). The whole picture follows as
/// a key frame either way.
fn recover_encoder(stream: &mut H264Stream, error: &SendError, capture: &dyn ScreenSource, output: &OutputInfo, shared: &ScreenShared) {
    if !matches!(error, SendError::Encode(_)) {
        return;
    }
    if capture.agent_gone() {
        // The agent ended (the session's connection did, or it is replaced): the encoder is opened
        // again with the next agent's capture.
        debug!(%error, "the agent's encoder is gone with its agent");
        return;
    }
    warn!(%error, "the H.264 encoder failed; making a new one");
    match open_encoder(capture, output, shared.encoder) {
        Ok(encoder) => stream.replace_encoder(encoder),
        Err(error) => error!(%error, "no new H.264 encoder"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_server_starts_unless_the_screen_cannot_come_back_by_itself() {
        assert_eq!(startup_decision(Ok(())), Ok(None));
        let asleep = CaptureError::Refused(rmstsc_platform::capture::Refusal::default());
        assert_eq!(startup_decision(Err(asleep.clone())), Ok(Some(asleep)));
        assert_eq!(startup_decision(Err(CaptureError::Lost)), Ok(Some(CaptureError::Lost)));
        assert_eq!(startup_decision(Err(CaptureError::ModeNotCapturable)), Ok(Some(CaptureError::ModeNotCapturable)));
        assert_eq!(startup_decision(Err(CaptureError::NotInteractive)), Err(CaptureError::NotInteractive));
        assert_eq!(startup_decision(Err(CaptureError::NoDisplay)), Err(CaptureError::NoDisplay));
    }

    #[test]
    fn the_display_is_woken_when_the_session_starts_unless_it_is_on() {
        let now = Instant::now();
        assert!(!WakePlan::default().due(now, Some(DisplayState::On), false), "on: nothing to do");
        for state in [None, Some(DisplayState::Off), Some(DisplayState::Dimmed)] {
            assert!(WakePlan::default().due(now, state, false), "{state:?}: woken at the start");
        }
    }

    #[test]
    fn the_display_is_woken_again_only_while_the_screen_stays_unavailable() {
        let start = Instant::now();
        let mut plan = WakePlan::default();
        assert!(plan.due(start, Some(DisplayState::Off), false));
        // Not again at once, nor just before the repeat interval.
        assert!(!plan.due(start + Duration::from_secs(1), Some(DisplayState::Off), false));
        assert!(!plan.due(start + WAKE_REPEAT - Duration::from_millis(1), Some(DisplayState::Off), false));
        // Capturing: no repeat even when the display reads off.
        assert!(!plan.due(start + WAKE_REPEAT, Some(DisplayState::Off), true));
        // Unavailable and still off after the interval: again.
        assert!(plan.due(start + WAKE_REPEAT, Some(DisplayState::Off), false));
        // Counted from the last nudge.
        assert!(!plan.due(start + WAKE_REPEAT + Duration::from_secs(5), None, false));
        assert!(plan.due(start + WAKE_REPEAT * 2, None, false));
        // Once the display is on, never.
        assert!(!plan.due(start + WAKE_REPEAT * 5, Some(DisplayState::On), false));
    }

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

    /// A graphics pipeline a test drives as a client would, ready for H.264, and `screen` for it.
    struct Driven {
        pipeline: ironrdp_server::GfxServerHandle,
        slot: EventSlot,
        events: mpsc::UnboundedReceiver<ironrdp_server::ServerEvent>,
        shared: Arc<ScreenShared>,
        /// The client's capabilities, encoded.
        advertise: Vec<u8>,
    }

    fn driven(screen: crate::pattern::PatternScreen, width: u16, height: u16, connections: Arc<crate::liveness::Connections>) -> Driven {
        use ironrdp_dvc::DvcProcessor as _;
        use ironrdp_egfx::pdu::{CapabilitiesAdvertisePdu, CapabilitiesV107Flags, CapabilitySet, GfxPdu};

        let stats = Arc::new(ServerStats::default());
        let slot: EventSlot = Arc::default();
        let (events_tx, events) = mpsc::unbounded_channel();
        *slot.lock().unwrap() = Some(events_tx);
        let factory = crate::gfx::GfxFactory {
            events: slot.clone(),
            stats: stats.clone(),
            desktop: Arc::new(move || (u32::from(width), u32::from(height))),
        };
        let pipeline = Arc::new(Mutex::new(ironrdp_egfx::server::GraphicsPipelineServer::new(factory.handler())));
        let advertise = ironrdp_pdu::ironrdp_core::encode_vec(&GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[
            CapabilitySet::V10_7 { flags: CapabilitiesV107Flags::SMALL_CACHE },
        ])))
        .unwrap();
        {
            let mut p = pipeline.lock().unwrap();
            p.start(7).unwrap();
            p.process(7, &advertise).unwrap();
            assert!(p.is_ready() && p.supports_avc420());
        }

        let shared = Arc::new(ScreenShared {
            access: Arc::new(screen),
            redraw: AtomicBool::new(false),
            echo: Arc::default(),
            injector: None,
            last_size: Mutex::new(DesktopSize { width, height }),
            gfx_events: Some(slot.clone()),
            encoder: EncoderPreference::Auto,
            stats,
            connections,
        });
        Driven { pipeline, slot, events, shared, advertise }
    }

    /// The capture thread against a graphics pipeline driven here as a client would drive it: a
    /// redraw request, and a client that resets its pipeline (advertises its capabilities again),
    /// each restart the picture with a key frame, the reset on a new surface. (Our client sends
    /// neither, so the end-to-end tests cannot show them.)
    #[test]
    fn a_redraw_request_and_a_pipeline_reset_each_restart_the_picture_with_a_key_frame() {
        use ironrdp_dvc::DvcProcessor as _;

        let (width, height) = (320u16, 240u16);
        let screen = crate::pattern::PatternScreen::new(width, height);
        screen.motion().store(false, Ordering::SeqCst);
        let Driven { pipeline, slot, mut events, shared, advertise } = driven(screen, width, height, Arc::default());
        let stats = shared.stats.clone();
        let (tx, mut rx) = mpsc::channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, shared, pipeline) = (stop.clone(), shared.clone(), pipeline.clone());
            std::thread::spawn(move || {
                let suppressed = AtomicBool::new(false);
                let size = DesktopSize { width, height };
                let links = SessionLinks { pipeline: Some((slot, pipeline)), autodetect: Default::default(), kill: None };
                capture_loop(&tx, &stop, &shared, size, &suppressed, links);
            })
        };
        let drain = std::thread::spawn(move || while rx.blocking_recv().is_some() {});
        let mut wait = |what: &str, condition: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !condition() {
                assert!(Instant::now() < deadline, "not within 20 s: {what}");
                std::thread::sleep(Duration::from_millis(10));
                while events.try_recv().is_ok() {}
            }
        };
        let keys = || ServerStats::get(&stats.h264_key_frames);
        let surfaces = || ServerStats::get(&stats.h264_surfaces_created);

        wait("the first picture", &|| keys() == 1);
        assert_eq!(surfaces(), 1);
        // A still picture sends nothing more.
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!((keys(), ServerStats::get(&stats.h264_frames)), (1, 1));

        // The client asks for a redraw (Refresh Rect, or the end of Suppress Output).
        shared.redraw.store(true, Ordering::SeqCst);
        wait("a key frame for the redraw", &|| keys() == 2);
        assert_eq!(surfaces(), 1, "on the same surface");

        // The client resets its pipeline: the pipeline forgets its surfaces and frames.
        pipeline.lock().unwrap().process(7, &advertise).unwrap();
        wait("a key frame on a new surface", &|| keys() == 3 && surfaces() == 2);
        assert_eq!(ServerStats::get(&stats.gfx_capabilities_advertised), 2);

        stop.store(true, Ordering::SeqCst);
        thread.join().unwrap();
        drain.join().unwrap();
    }

    /// The hellos agree on frame streams while the screen keeps changing, and the client, slower
    /// than the pictures come, acknowledges a frame only once the next one is there: the frames
    /// move to streams all the same (no new one goes into RDP's channel meanwhile).
    #[test]
    fn frames_move_to_streams_also_when_one_is_always_unacknowledged() {
        use ironrdp_dvc::DvcProcessor as _;
        use ironrdp_egfx::pdu::{FrameAcknowledgePdu, GfxPdu, QueueDepth};

        let (width, height) = (320u16, 240u16);
        let connections = Arc::new(crate::liveness::Connections::default());
        let Driven { pipeline, slot, mut events, shared, .. } = driven(crate::pattern::PatternScreen::new(width, height), width, height, connections.clone());
        let stats = shared.stats.clone();
        let kill = Arc::new(KillSwitch::new(stats.clone()));
        let link = Arc::new(crate::quic::LinkState::new(1));
        connections.quic_opened(&link);
        link.set_kill(&kill);

        let (tx, mut rx) = mpsc::channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, pipeline) = (stop.clone(), pipeline.clone());
            std::thread::spawn(move || {
                let links = SessionLinks { pipeline: Some((slot, pipeline)), autodetect: Default::default(), kill: Some(kill) };
                capture_loop(&tx, &stop, &shared, DesktopSize { width, height }, &AtomicBool::new(false), links);
            })
        };
        let drain = std::thread::spawn(move || while rx.blocking_recv().is_some() {});

        let (frames_tx, mut on_streams) = mpsc::unbounded_channel();
        let sent = || u32::try_from(ServerStats::get(&stats.h264_rdp_frames)).unwrap();
        let (mut acknowledged, mut last_sent, mut agreed) = (0, Instant::now(), false);
        let mut seen = 0;
        let start = Instant::now();
        let moved = loop {
            while events.try_recv().is_ok() {}
            if sent() > seen {
                (seen, last_sent) = (sent(), Instant::now());
            }
            // The last one alone only after a long wait in which nothing followed it.
            if acknowledged + 1 < seen || (acknowledged < seen && last_sent.elapsed() > Duration::from_secs(1)) {
                let ack = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu { queue_depth: QueueDepth::Unavailable, frame_id: acknowledged, total_frames_decoded: acknowledged + 1 });
                pipeline.lock().unwrap().process(7, &ironrdp_pdu::ironrdp_core::encode_vec(&ack).unwrap()).unwrap();
                acknowledged += 1;
            }
            if acknowledged >= 5 && !agreed {
                agreed = true;
                link.frames().set_own(crate::carrier::OwnFrames::new(frames_tx.clone(), stats.clone()));
            }
            if on_streams.try_recv().is_ok() {
                break true;
            }
            if start.elapsed() > Duration::from_secs(10) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        stop.store(true, Ordering::SeqCst);
        thread.join().unwrap();
        drain.join().unwrap();
        assert!(agreed, "frames in RDP's channel first: {seen}");
        assert!(moved, "no frame on a stream within 10 s; {seen} in RDP's channel, {acknowledged} acknowledged");
    }
}
