//! The agent link on in-memory pipes: the service's side, the agent's loop, and the capture loop
//! driving a graphics pipeline as a client would (as in `screen`'s test), so these run on every OS.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ironrdp_server::DesktopSize;
use rmstsc_platform::capture::{CaptureError, OutputInfo, Rect};
use rmstsc_platform::inject::{Button, Held, Input, ScreenMap};
use rmstsc_platform::power::DisplayState;
use tokio::sync::mpsc;

use super::protocol::{self, HEADER, LinkError, Message, kind};
use super::*;
use crate::gfx::EventSlot;
use crate::h264::{EncodeError, Encoded, EncoderDescription, EncoderPreference, ScreenEncoder};
use crate::input::InputSink;
use crate::pattern::PatternScreen;
use crate::refine::Quality;
use crate::screen::{ScreenAccess, ScreenShared, ScreenSource, SessionLinks, SourceEvent, capture_loop};
use crate::stats::ServerStats;

const WIDTH: u16 = 320;
const HEIGHT: u16 = 240;

/// Messages by kind, with their bytes, as they pass a writer.
#[derive(Default)]
struct Tally(Mutex<BTreeMap<u8, (u64, u64)>>);

impl Tally {
    fn count(&self, kind: u8) -> u64 {
        self.0.lock().unwrap().get(&kind).map_or(0, |c| c.0)
    }

    fn kinds(&self) -> Vec<u8> {
        self.0.lock().unwrap().keys().copied().collect()
    }

    /// Bytes of every kind but `except`, headers included.
    fn bytes_except(&self, except: u8) -> u64 {
        self.0.lock().unwrap().iter().filter(|(k, _)| **k != except).map(|(_, c)| c.1).sum()
    }
}

/// A writer that tallies the messages written through it.
struct Tap {
    inner: Box<dyn Write + Send>,
    tally: Arc<Tally>,
    header: Vec<u8>,
    rest: usize,
}

impl Tap {
    fn wrap(inner: Box<dyn Write + Send>, tally: Arc<Tally>) -> Box<dyn Write + Send> {
        Box::new(Self { inner, tally, header: Vec::new(), rest: 0 })
    }
}

impl Write for Tap {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        let mut bytes = &buf[..n];
        while !bytes.is_empty() {
            if self.rest > 0 {
                let skip = self.rest.min(bytes.len());
                self.rest -= skip;
                bytes = &bytes[skip..];
                continue;
            }
            self.header.push(bytes[0]);
            bytes = &bytes[1..];
            if self.header.len() == HEADER {
                let len = u32::from_le_bytes([self.header[0], self.header[1], self.header[2], self.header[3]]) as usize;
                let mut tally = self.tally.0.lock().unwrap();
                let entry = tally.entry(self.header[4]).or_default();
                entry.0 += 1;
                entry.1 += (HEADER + len) as u64;
                self.rest = len;
                self.header.clear();
            }
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Agents on threads, one per connection, each on its own in-memory pipe, with what crosses
/// each direction tallied.
struct TestAgents {
    make: Box<dyn Fn() -> AgentServer + Send + Sync>,
    /// What the service wrote (requests, input), over every connection.
    requests: Arc<Tally>,
    /// What each agent wrote, by connection.
    answers: Mutex<Vec<Arc<Tally>>>,
    cuts: Mutex<Vec<memory::Cut>>,
    served: Mutex<Vec<JoinHandle<Result<(), LinkError>>>>,
}

impl TestAgents {
    fn new(make: impl Fn() -> AgentServer + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            make: Box::new(make),
            requests: Arc::default(),
            answers: Mutex::default(),
            cuts: Mutex::default(),
            served: Mutex::default(),
        })
    }

    fn pattern() -> Arc<Self> {
        Self::new(|| AgentServer::new(Arc::new(PatternScreen::new(WIDTH, HEIGHT))))
    }

    fn connector(self: &Arc<Self>) -> impl AgentConnector {
        let agents = self.clone();
        move || agents.connect()
    }

    fn connect(&self) -> io::Result<Streams> {
        let (service, agent, cut) = memory::duplex();
        let answers = Arc::new(Tally::default());
        let agent = Streams { reader: agent.reader, writer: Tap::wrap(agent.writer, answers.clone()) };
        let server = (self.make)();
        self.served.lock().unwrap().push(std::thread::spawn(move || server.serve(agent)));
        self.answers.lock().unwrap().push(answers);
        self.cuts.lock().unwrap().push(cut);
        Ok(Streams { reader: service.reader, writer: Tap::wrap(service.writer, self.requests.clone()) })
    }

    fn connections(&self) -> usize {
        self.cuts.lock().unwrap().len()
    }

    fn answers(&self, connection: usize) -> Arc<Tally> {
        self.answers.lock().unwrap()[connection].clone()
    }

    /// Of every connection, by kind.
    fn answered(&self, kind: u8) -> u64 {
        self.answers.lock().unwrap().iter().map(|t| t.count(kind)).sum()
    }

    fn cut(&self, connection: usize) {
        self.cuts.lock().unwrap()[connection].cut();
    }
}

pub(crate) fn wait_until(what: &str, within: Duration, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + within;
    while !condition() {
        assert!(Instant::now() < deadline, "not within {within:?}: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The capture loop of one session against a graphics pipeline driven here as a client would
/// drive it: it advertises AVC420, and acknowledges frames only when told to.
pub(crate) struct Session {
    stats: Arc<ServerStats>,
    pipeline: ironrdp_server::GfxServerHandle,
    events: mpsc::UnboundedReceiver<ironrdp_server::ServerEvent>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    drain: Option<JoinHandle<()>>,
    acknowledged: u32,
}

impl Session {
    pub(crate) fn start(access: Arc<dyn ScreenAccess>) -> Self {
        use ironrdp_dvc::DvcProcessor as _;
        use ironrdp_egfx::pdu::{CapabilitiesAdvertisePdu, CapabilitiesV107Flags, CapabilitySet, GfxPdu};

        let stats = Arc::new(ServerStats::default());
        let slot: EventSlot = Arc::default();
        let (events_tx, events) = mpsc::unbounded_channel();
        *slot.lock().unwrap() = Some(events_tx);
        let factory = crate::gfx::GfxFactory {
            events: slot.clone(),
            stats: stats.clone(),
            desktop: Arc::new(|| (u32::from(WIDTH), u32::from(HEIGHT))),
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
            access,
            redraw: AtomicBool::new(false),
            echo: Arc::default(),
            injector: None,
            last_size: Mutex::new(DesktopSize { width: WIDTH, height: HEIGHT }),
            gfx_events: Some(slot.clone()),
            encoder: EncoderPreference::Auto,
            stats: stats.clone(),
            connections: Arc::default(),
        });
        let (tx, mut rx) = mpsc::channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, pipeline) = (stop.clone(), pipeline.clone());
            std::thread::spawn(move || {
                let suppressed = AtomicBool::new(false);
                let links = SessionLinks { pipeline: Some((slot, pipeline)), autodetect: Default::default(), kill: None };
                capture_loop(&tx, &stop, &shared, DesktopSize { width: WIDTH, height: HEIGHT }, &suppressed, links);
            })
        };
        let drain = std::thread::spawn(move || while rx.blocking_recv().is_some() {});
        Self { stats, pipeline, events, stop, thread: Some(thread), drain: Some(drain), acknowledged: 0 }
    }

    fn get(&self, counter: impl Fn(&ServerStats) -> &AtomicU64) -> u64 {
        ServerStats::get(counter(&self.stats))
    }

    pub(crate) fn frames(&self) -> u64 {
        self.get(|s| &s.h264_frames)
    }

    pub(crate) fn key_frames(&self) -> u64 {
        self.get(|s| &s.h264_key_frames)
    }

    /// Whether the capture loop still runs (it ends only when the session would end).
    pub(crate) fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Acknowledges every frame sent so far (frame numbers count from 0).
    fn acknowledge(&mut self) {
        use ironrdp_dvc::DvcProcessor as _;
        use ironrdp_egfx::pdu::{FrameAcknowledgePdu, GfxPdu, QueueDepth};
        let sent = u32::try_from(self.frames()).unwrap();
        while self.acknowledged < sent {
            let ack = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
                queue_depth: QueueDepth::Unavailable,
                frame_id: self.acknowledged,
                total_frames_decoded: self.acknowledged + 1,
            });
            let bytes = ironrdp_pdu::ironrdp_core::encode_vec(&ack).unwrap();
            self.pipeline.lock().unwrap().process(7, &bytes).unwrap();
            self.acknowledged += 1;
        }
    }

    /// Waits for `condition`, acknowledging frames meanwhile if `acknowledging`.
    pub(crate) fn wait(&mut self, what: &str, acknowledging: bool, mut condition: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !condition(self) {
            assert!(Instant::now() < deadline, "not within 20 s: {what}");
            if acknowledging {
                self.acknowledge();
            }
            while self.events.try_recv().is_ok() {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(drain) = self.drain.take() {
            let _ = drain.join();
        }
    }
}

/// What reaches an agent's input sink, and what it holds.
#[derive(Default)]
pub(crate) struct RecordingSink {
    pub(crate) sent: Vec<(Instant, Input)>,
    held: Held,
}

impl InputSink for RecordingSink {
    fn send(&mut self, input: Input) -> io::Result<()> {
        self.held.note(&input);
        self.sent.push((Instant::now(), input));
        Ok(())
    }

    fn holds_any(&self) -> bool {
        !self.held.is_empty()
    }

    fn release_all(&mut self) -> io::Result<()> {
        let releases = self.held.take_releases();
        self.sent.extend(releases.into_iter().map(|r| (Instant::now(), r)));
        Ok(())
    }

    fn set_screen_map(&mut self, _map: ScreenMap) {}
}

pub(crate) fn inputs(sink: &Mutex<RecordingSink>) -> Vec<Input> {
    sink.lock().unwrap().sent.iter().map(|(_, i)| *i).collect()
}

/// A screen whose capture waits the whole time it is given and reports nothing.
struct SlowScreen;

struct SlowSource;

fn slow_output() -> OutputInfo {
    OutputInfo { name: "SLOW".into(), width: 64, height: 64, left: 0, top: 0, desktop: (0, 0, 64, 64) }
}

impl ScreenAccess for SlowScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(slow_output())
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(SlowSource))
    }

    fn display_state(&self) -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    fn wake_display(&self) -> io::Result<()> {
        Ok(())
    }

    fn keep_display_on(&self) -> io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
}

impl ScreenSource for SlowSource {
    fn output(&self) -> OutputInfo {
        slow_output()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        std::thread::sleep(timeout);
        Ok(SourceEvent::NoChange)
    }

    fn has_image(&self) -> bool {
        false
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        Ok(rects.iter().map(|r| vec![0; (r.width * r.height * 4) as usize]).collect())
    }
}

/// The pattern whose capture gives its first picture and then nothing: each later wait for a
/// frame takes the whole time it is given (the picture stays still), so a frame request stays
/// waiting on the agent.
struct HoldingScreen(PatternScreen);

struct HoldingSource {
    inner: Box<dyn ScreenSource>,
}

impl ScreenAccess for HoldingScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        self.0.primary_output()
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(HoldingSource { inner: self.0.open()? }))
    }

    fn display_state(&self) -> Option<DisplayState> {
        self.0.display_state()
    }

    fn wake_display(&self) -> io::Result<()> {
        self.0.wake_display()
    }

    fn keep_display_on(&self) -> io::Result<Box<dyn std::any::Any>> {
        self.0.keep_display_on()
    }
}

impl ScreenSource for HoldingSource {
    fn output(&self) -> OutputInfo {
        self.inner.output()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        if !self.inner.has_image() {
            return self.inner.next_event(timeout);
        }
        std::thread::sleep(timeout);
        Ok(SourceEvent::NoChange)
    }

    fn has_image(&self) -> bool {
        self.inner.has_image()
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        self.inner.copy_to_memory(rects)
    }
}

#[test]
fn a_key_stroke_arrives_while_a_frame_wait_is_pending() {
    let sink = Arc::new(Mutex::new(RecordingSink::default()));
    let agents = {
        let sink = sink.clone();
        TestAgents::new(move || AgentServer::new(Arc::new(SlowScreen)).with_input(sink.clone()))
    };
    let agent = Agent::connect(agents.connector()).unwrap();
    let screen = agent.screen();
    let (opened_tx, opened) = std::sync::mpsc::channel();
    let waited = Arc::new(AtomicBool::new(false));
    let waiting = {
        let waited = waited.clone();
        std::thread::spawn(move || {
            let mut source = screen.open().unwrap();
            opened_tx.send(()).unwrap();
            let event = source.next_event(Duration::from_secs(2));
            waited.store(true, Ordering::SeqCst);
            event
        })
    };
    opened.recv().unwrap();
    // The agent now holds the wait for the next frame.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(agents.requests.count(kind::NEXT_EVENT), 1);

    let mut input = agent.input();
    let key = Input::Key { scancode: 0x1E, extended: false, down: true };
    let sent = Instant::now();
    input.send(key).unwrap();
    wait_until("the key reaches the agent's sink", Duration::from_secs(1), || !sink.lock().unwrap().sent.is_empty());
    let took = sink.lock().unwrap().sent[0].0.saturating_duration_since(sent);
    println!("a key stroke took {} µs while a frame wait was pending", took.as_micros());
    assert!(!waited.load(Ordering::SeqCst), "the frame wait is still pending");
    assert!(took < Duration::from_millis(50), "the key arrived after {took:?}");
    assert_eq!(inputs(&sink), vec![key]);
    assert!(matches!(waiting.join().unwrap(), Ok(SourceEvent::NoChange)), "the wait ends with its own answer");
}

#[test]
fn no_pixels_cross_the_link_for_h264() {
    let agents = TestAgents::pattern();
    let agent = Agent::connect(agents.connector()).unwrap();
    let mut session = Session::start(Arc::new(agent.screen()));
    session.wait("20 frames", true, |s| s.frames() >= 20);
    drop(session);

    assert_eq!(agents.requests.count(kind::COPY), 0, "no copy was asked for");
    let answers = agents.answers(0);
    let allowed = [kind::HELLO, kind::OUTPUT, kind::EVENT, kind::ENCODER_OPENED, kind::FRAME, kind::DONE, kind::CURSOR_STATE, kind::DISPLAY];
    for kind in answers.kinds() {
        assert!(allowed.contains(&kind), "the agent sent a message of kind {kind}");
    }
    assert!(answers.count(kind::FRAME) >= 20);
    // The 320 x 240 picture is 300 KiB; descriptions are a few dozen bytes each.
    let other = answers.bytes_except(kind::FRAME);
    println!("{} frames; everything else the agent sent: {other} bytes", answers.count(kind::FRAME));
    assert!(other < 32 * 1024, "only descriptions besides the frames: {other} bytes");
}

#[test]
fn a_full_acknowledgement_window_stops_encode_requests() {
    let agents = TestAgents::pattern();
    let agent = Agent::connect(agents.connector()).unwrap();
    let mut session = Session::start(Arc::new(agent.screen()));
    // Nothing acknowledged: the window (3 frames) fills.
    session.wait("the window is full", false, |s| s.get(|st| &st.h264_window_full) >= 1);
    std::thread::sleep(Duration::from_millis(300));
    let encodes = agents.requests.count(kind::ENCODE);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(agents.requests.count(kind::ENCODE), encodes, "no encode is asked for while the window is full");
    assert_eq!(encodes, session.frames(), "every encode request was a frame");
    assert!(encodes <= 3, "at most the window's 3 frames: {encodes}");

    session.wait("encodes are asked for again", true, |_| agents.requests.count(kind::ENCODE) > encodes + 3);
}

/// An encoder that fails its next encode when told to.
struct Failing {
    inner: Box<dyn ScreenEncoder>,
    fail: Arc<AtomicBool>,
}

impl ScreenEncoder for Failing {
    fn size(&self) -> (u32, u32) {
        self.inner.size()
    }
    fn describe(&self) -> EncoderDescription {
        self.inner.describe()
    }
    fn update(&mut self, rect: Rect, bgra: &[u8]) -> bool {
        self.inner.update(rect, bgra)
    }
    fn request_key_frame(&mut self) {
        self.inner.request_key_frame();
    }
    fn step_change_needs_key_frame(&self) -> bool {
        self.inner.step_change_needs_key_frame()
    }
    fn encode(&mut self, quality: Quality, timestamp: Duration) -> Result<Encoded, EncodeError> {
        if self.fail.swap(false, Ordering::SeqCst) {
            return Err(EncodeError("the device was removed".into()));
        }
        self.inner.encode(quality, timestamp)
    }
}

#[test]
fn an_encode_error_reopens_the_encoder_on_the_agent_and_no_pixels_cross() {
    let fail = Arc::new(AtomicBool::new(false));
    let opened = Arc::new(AtomicU64::new(0));
    let agents = {
        let (fail, opened) = (fail.clone(), opened.clone());
        TestAgents::new(move || {
            let (fail, opened) = (fail.clone(), opened.clone());
            AgentServer::new(Arc::new(PatternScreen::new(WIDTH, HEIGHT))).with_encoders(move |w, h, device, preference| {
                opened.fetch_add(1, Ordering::SeqCst);
                let inner = crate::h264::open_encoder(w, h, device, preference)?;
                Ok(Box::new(Failing { inner, fail: fail.clone() }) as Box<dyn ScreenEncoder>)
            })
        })
    };
    let agent = Agent::connect(agents.connector()).unwrap();
    let mut session = Session::start(Arc::new(agent.screen()));
    session.wait("5 frames", true, |s| s.frames() >= 5);
    assert_eq!(opened.load(Ordering::SeqCst), 1);
    let keys = session.key_frames();

    fail.store(true, Ordering::SeqCst);
    session.wait("a second encoder on the agent and a key frame", true, |s| opened.load(Ordering::SeqCst) == 2 && s.key_frames() > keys);
    let (frames, encodes) = (session.frames(), agents.requests.count(kind::ENCODE));
    session.wait("frames flow again", true, |s| s.frames() >= frames + 10);
    drop(session);

    assert_eq!(opened.load(Ordering::SeqCst), 2, "the encoder was opened again on the agent, once");
    assert_eq!(agents.requests.count(kind::OPEN_ENCODER), 2);
    let after = agents.requests.count(kind::ENCODE) - encodes;
    assert!(after >= 10, "every frame since came from the agent: {after} encodes");
    assert_eq!(agents.answered(kind::ENCODE_FAILED), 1);
    assert_eq!(agents.requests.count(kind::COPY), 0, "no copy was asked for");
    assert_eq!(agents.answered(kind::COPIED), 0, "no pixels crossed");
}

#[test]
fn a_broken_link_is_reported_as_lost_and_a_new_agent_gets_a_key_frame() {
    // The capture as the capture loop sees it. The link breaks while the service waits for the
    // next frame: the first agent holds that request (its picture stays still), and the cut
    // comes once the request has been written, so the wait ends with the break and not with an
    // answer, and not before the request was sent (that order is the next test's).
    let made = AtomicUsize::new(0);
    let agents = TestAgents::new(move || {
        let screen = PatternScreen::new(WIDTH, HEIGHT);
        if made.fetch_add(1, Ordering::SeqCst) == 0 {
            AgentServer::new(Arc::new(HoldingScreen(screen)))
        } else {
            AgentServer::new(Arc::new(screen))
        }
    });
    let agent = Agent::connect(agents.connector()).unwrap();
    let screen = agent.screen();
    let mut source = screen.open().unwrap();
    assert!(matches!(source.next_event(Duration::from_millis(100)), Ok(SourceEvent::Frame(_))));
    let asked = agents.requests.count(kind::NEXT_EVENT);
    let cutter = {
        let agents = agents.clone();
        std::thread::spawn(move || {
            wait_until("the next frame is asked for", Duration::from_secs(5), || agents.requests.count(kind::NEXT_EVENT) > asked);
            agents.cut(0);
            Instant::now()
        })
    };
    let lost = source.next_event(Duration::from_secs(5));
    let cut_at = cutter.join().unwrap();
    assert!(matches!(lost, Ok(SourceEvent::Unavailable(CaptureError::Lost))), "{lost:?}");
    assert!(cut_at.elapsed() < Duration::from_millis(500), "reported at once: {:?}", cut_at.elapsed());
    assert!(!agent.is_linked());
    let restarted = source.next_event(Duration::from_millis(100));
    assert!(matches!(restarted, Ok(SourceEvent::Restarted { size_changed: false, .. })), "{restarted:?}");
    assert_eq!(agents.connections(), 2, "a new agent");
    assert!(!source.has_image());
    let Ok(SourceEvent::Frame(first)) = source.next_event(Duration::from_millis(100)) else { panic!("a frame from the new agent") };
    assert_eq!(first.dirty, vec![Rect::new(0, 0, u32::from(WIDTH), u32::from(HEIGHT))], "the new agent's whole picture");
    drop(source);

    // The capture loop: the new agent opens its own encoder and starts with a key frame. The
    // pattern is held still around the cut, so no change of quality step makes a key frame then.
    let screen = Arc::new(PatternScreen::new(WIDTH, HEIGHT));
    let agents = {
        let screen = screen.clone();
        TestAgents::new(move || AgentServer::new(screen.clone()))
    };
    let agent = Agent::connect(agents.connector()).unwrap();
    let mut session = Session::start(Arc::new(agent.screen()));
    session.wait("5 frames", true, |s| s.frames() >= 5);
    screen.motion().store(false, Ordering::SeqCst);
    let mut last = (session.frames(), Instant::now());
    session.wait("the still picture is sent (the sharp pass done)", true, |s| {
        if s.frames() != last.0 {
            last = (s.frames(), Instant::now());
        }
        last.1.elapsed() > Duration::from_millis(500)
    });
    let (keys, frames) = (session.key_frames(), session.frames());
    agents.cut(0);
    session.wait("a key frame from a new agent", true, |s| agents.connections() == 2 && s.key_frames() > keys);
    std::thread::sleep(Duration::from_millis(300));
    let second = agents.answers(1);
    assert_eq!(second.count(kind::ENCODER_OPENED), 1, "the new agent opened an encoder");
    assert!(second.count(kind::FRAME) >= 1);
    assert_eq!(session.frames() - frames, second.count(kind::FRAME), "every frame since came from the new agent");
    screen.motion().store(true, Ordering::SeqCst);
    let frames = session.frames();
    session.wait("frames flow from the new agent", true, |s| s.frames() >= frames + 5);
    drop(session);
    assert_eq!(agents.requests.count(kind::COPY), 0);
}

#[test]
fn a_link_seen_broken_before_the_next_frame_is_asked_for_restarts_on_a_new_agent() {
    let agents = TestAgents::pattern();
    let agent = Agent::connect(agents.connector()).unwrap();
    let mut source = agent.screen().open().unwrap();
    assert!(matches!(source.next_event(Duration::from_millis(100)), Ok(SourceEvent::Frame(_))));
    agents.cut(0);
    wait_until("the link is seen as broken", Duration::from_secs(1), || !agent.is_linked());
    let restarted = source.next_event(Duration::from_millis(100));
    assert!(matches!(restarted, Ok(SourceEvent::Restarted { size_changed: false, .. })), "{restarted:?}");
    assert_eq!(agents.connections(), 2, "a new agent");
    assert!(agent.is_linked());
    assert!(!source.has_image());
}

/// The service's half of a link, written by hand: hellos exchanged.
fn raw_service(agent: AgentServer) -> (Streams, JoinHandle<Result<(), LinkError>>) {
    let (mut service, for_agent, _cut) = memory::duplex();
    let served = std::thread::spawn(move || agent.serve(for_agent));
    protocol::write_message(&mut *service.writer, &Message::Hello { version: protocol::VERSION }).unwrap();
    assert!(matches!(protocol::read_message(&mut *service.reader), Ok(Message::Hello { version: protocol::VERSION })));
    (service, served)
}

#[test]
fn an_oversized_or_unknown_message_ends_the_link() {
    // At the agent: each ends its loop with the error, and what the service's client held is let go.
    for (header, expected) in [
        ((u32::MAX, kind::INPUT), "oversized"),
        ((0, 99), "unknown"),
        ((u32::try_from(protocol::MAX_FRAME_BYTES).unwrap() + 1, kind::FRAME), "oversized"),
    ] {
        let sink = Arc::new(Mutex::new(RecordingSink::default()));
        let (mut service, served) = raw_service(AgentServer::new(Arc::new(PatternScreen::new(WIDTH, HEIGHT))).with_input(sink.clone()));
        let key = Input::Key { scancode: 0x2A, extended: false, down: true };
        protocol::write_message(&mut *service.writer, &Message::Input(protocol::InputEvent::Input(key))).unwrap();
        let mut bytes = Vec::from(header.0.to_le_bytes());
        bytes.push(header.1);
        service.writer.write_all(&bytes).unwrap();
        let result = served.join().unwrap();
        match expected {
            "oversized" => assert!(matches!(result, Err(LinkError::Oversized { .. })), "{result:?}"),
            _ => assert!(matches!(result, Err(LinkError::UnknownKind(99))), "{result:?}"),
        }
        let mut rest = Vec::new();
        service.reader.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty(), "the agent closed the link without answering");
        assert_eq!(inputs(&sink), vec![key, Input::Key { scancode: 0x2A, extended: false, down: false }], "the held key is let go");
        assert!(!sink.lock().unwrap().holds_any());
    }

    // At the service: an agent that answers with an oversized or unknown message breaks the link.
    for header in [(u32::try_from(protocol::MAX_FRAME_BYTES).unwrap() + 1, kind::FRAME), (0, 77)] {
        let connector = move || -> io::Result<Streams> {
            let (service, mut agent, _cut) = memory::duplex();
            std::thread::spawn(move || {
                protocol::write_message(&mut *agent.writer, &Message::Hello { version: protocol::VERSION }).unwrap();
                let _ = protocol::read_message(&mut *agent.reader);
                let _ = protocol::read_message(&mut *agent.reader);
                let mut bytes = Vec::from(header.0.to_le_bytes());
                bytes.push(header.1);
                let _ = agent.writer.write_all(&bytes);
                // Stays connected: the service must end the link itself.
                let _ = protocol::read_message(&mut *agent.reader);
            });
            Ok(service)
        };
        let started = Instant::now();
        let result = Agent::connect(connector);
        assert!(matches!(result, Err(LinkError::Lost)), "{:?}", result.err());
        assert!(started.elapsed() < Duration::from_secs(1), "at once, not after a time limit");
    }
}

#[test]
fn versions_that_differ_are_refused() {
    let agents = TestAgents::new(|| AgentServer::new(Arc::new(PatternScreen::new(WIDTH, HEIGHT))).with_version(protocol::VERSION + 1));
    let refused = Agent::connect(agents.connector());
    assert!(
        matches!(refused, Err(LinkError::Version { ours, theirs }) if ours == protocol::VERSION && theirs == protocol::VERSION + 1),
        "{:?}",
        refused.err()
    );
    let served = agents.served.lock().unwrap().pop().unwrap().join().unwrap();
    assert!(
        matches!(served, Err(LinkError::Version { ours, theirs }) if ours == protocol::VERSION + 1 && theirs == protocol::VERSION),
        "{served:?}"
    );
    assert_eq!(agents.requests.count(kind::PRIMARY_OUTPUT), 0, "nothing but the hello was sent");
}

#[test]
fn input_reaches_the_agents_sink_in_order_and_held_keys_are_released_when_the_link_ends() {
    let sink = Arc::new(Mutex::new(RecordingSink::default()));
    let agents = {
        let sink = sink.clone();
        TestAgents::new(move || AgentServer::new(Arc::new(PatternScreen::new(WIDTH, HEIGHT))).with_input(sink.clone()))
    };
    let agent = Agent::connect(agents.connector()).unwrap();
    let mut input = agent.input();
    let sent = [
        Input::Key { scancode: 0x1D, extended: true, down: true },
        Input::Unicode { unit: 0xE9, down: true },
        Input::MoveTo { x: 10, y: 20 },
        Input::Button { button: Button::Left, down: true, at: Some((10, 20)) },
        Input::Wheel { delta: 120, horizontal: false },
        Input::Unicode { unit: 0xE9, down: false },
        Input::MoveBy { dx: -3, dy: 4 },
    ];
    for event in sent {
        input.send(event).unwrap();
    }
    assert!(input.holds_any(), "the service knows what is held without asking");
    wait_until("every event reaches the agent", Duration::from_secs(2), || inputs(&sink).len() == sent.len());
    assert_eq!(inputs(&sink), sent, "in order");
    assert!(sink.lock().unwrap().holds_any());

    // The link ends: the agent lets go of the key and the button.
    agents.cut(0);
    wait_until("the held key and button are let go", Duration::from_secs(2), || !sink.lock().unwrap().holds_any());
    let releases = &inputs(&sink)[sent.len()..];
    assert!(releases.contains(&Input::Key { scancode: 0x1D, extended: true, down: false }), "{releases:?}");
    assert!(releases.contains(&Input::Button { button: Button::Left, down: false, at: None }), "{releases:?}");
    wait_until("the service sees the link broken", Duration::from_secs(1), || !agent.is_linked());
    assert!(input.send(Input::MoveTo { x: 1, y: 1 }).is_err(), "input over a broken link is an error");
    input.release_all().unwrap();
    assert!(!input.holds_any());
}

/// The time one frame request adds over a real named pipe (task 3's), between two threads: an
/// encode request answered with 30 KB, 2000 times. The limit is 0.5 ms at the median.
#[cfg(windows)]
#[test]
#[ignore = "a measurement over a real named pipe; run with --ignored --nocapture"]
fn one_frame_request_over_a_named_pipe() {
    use rmstsc_platform::pipe::{Instances, PipeClientEnd, PipeListener};

    struct Fixed;
    impl ScreenEncoder for Fixed {
        fn size(&self) -> (u32, u32) {
            (1920, 1080)
        }
        fn describe(&self) -> EncoderDescription {
            EncoderDescription { name: "fixed".into(), hardware: false, gpu_input: false }
        }
        fn update(&mut self, _rect: Rect, _bgra: &[u8]) -> bool {
            true
        }
        fn request_key_frame(&mut self) {}
        fn step_change_needs_key_frame(&self) -> bool {
            false
        }
        fn encode(&mut self, _quality: Quality, _timestamp: Duration) -> Result<Encoded, EncodeError> {
            Ok(Encoded { data: vec![0x5A; 30 * 1024], key: false, took: Duration::ZERO })
        }
    }

    let name = format!("rmstsc-link-measure-{}", std::process::id());
    let mut listener = PipeListener::create(&name, &[], Instances::Single).unwrap();
    let agent_thread = {
        let name = name.clone();
        std::thread::spawn(move || {
            let client = PipeClientEnd::connect(&name, Duration::from_secs(5)).unwrap();
            let reader = client.try_clone().unwrap();
            AgentServer::new(Arc::new(PatternScreen::new(1920, 1080)))
                .with_encoders(|_, _, _, _| Ok(Box::new(Fixed) as Box<dyn ScreenEncoder>))
                .serve(Streams::new(reader, client))
        })
    };
    let server = listener.accept_timeout(Duration::from_secs(5)).unwrap();
    let reader = server.try_clone().unwrap();
    let streams = Mutex::new(Some(Streams::new(reader, server)));
    let agent = Agent::connect(move || streams.lock().unwrap().take().ok_or_else(|| io::Error::other("one connection only"))).unwrap();
    let screen = agent.screen();
    let source = screen.open().unwrap();
    let mut encoder = source.source_encoder(1920, 1080, EncoderPreference::Auto).unwrap().unwrap();
    for _ in 0..100 {
        encoder.encode(Quality::Motion, Duration::ZERO).unwrap();
    }
    let mut micros: Vec<u128> = (0..2000)
        .map(|_| {
            let started = Instant::now();
            let frame = encoder.encode(Quality::Motion, Duration::ZERO).unwrap();
            assert_eq!(frame.data.len(), 30 * 1024);
            started.elapsed().as_micros()
        })
        .collect();
    micros.sort_unstable();
    let (median, p99, max) = (micros[micros.len() / 2], micros[micros.len() * 99 / 100], micros[micros.len() - 1]);
    println!("one frame request over a named pipe, 30 KB answer, 2000 round trips: median {median} µs, 99th percentile {p99} µs, max {max} µs");
    drop(encoder);
    drop(source);
    drop(screen);
    drop(agent);
    assert!(agent_thread.join().unwrap().is_ok(), "the agent ended with the service's goodbye");
    assert!(median < 500, "the median is under 0.5 ms: {median} µs");
}

/// A session with two desktops for the tests of following the input desktop: which desktop takes
/// the input, which desktop each thread is attached to, and what the capture sees from there.
#[derive(Default)]
pub(crate) struct Desktops {
    input: Mutex<Option<rmstsc_platform::session::desktop::InputDesktop>>,
    /// Every attach, as (thread name, desktop).
    attaches: Mutex<Vec<(String, rmstsc_platform::session::desktop::InputDesktop)>>,
    /// Desktop Duplication is refused on the secure desktop even from a thread on it.
    pub(crate) duplication_refused_on_secure: AtomicBool,
    /// The display is asleep: capture is refused on whatever desktop.
    pub(crate) asleep: AtomicBool,
    /// Captures opened (Desktop Duplication), and fallback captures opened.
    pub(crate) opens: AtomicU64,
    pub(crate) fallbacks: AtomicU64,
}

std::thread_local! {
    /// The desktop the calling thread is attached to.
    static ON: std::cell::RefCell<Option<rmstsc_platform::session::desktop::InputDesktop>> = const { std::cell::RefCell::new(None) };
}

impl Desktops {
    pub(crate) fn new() -> Arc<Self> {
        let desktops = Self::default();
        *desktops.input.lock().unwrap() = Some(rmstsc_platform::session::desktop::InputDesktop::User);
        Arc::new(desktops)
    }

    pub(crate) fn switch_to(&self, desktop: rmstsc_platform::session::desktop::InputDesktop) {
        *self.input.lock().unwrap() = Some(desktop);
    }

    fn input(&self) -> Option<rmstsc_platform::session::desktop::InputDesktop> {
        self.input.lock().unwrap().clone()
    }

    /// The attaches of threads named `thread`.
    pub(crate) fn attaches_of(&self, thread: &str) -> Vec<rmstsc_platform::session::desktop::InputDesktop> {
        self.attaches.lock().unwrap().iter().filter(|(t, _)| t == thread).map(|(_, d)| d.clone()).collect()
    }

    /// Why the calling thread cannot capture now, as the platform would say it: another desktop
    /// than the thread's takes the input, the display is asleep, or duplication is refused on the
    /// secure desktop.
    fn refusal(&self) -> Option<CaptureError> {
        use rmstsc_platform::capture::Refusal;
        use rmstsc_platform::session::desktop::InputDesktop;
        let on = ON.with(|on| on.borrow().clone());
        let input = self.input();
        let elsewhere = on != input;
        if elsewhere || self.asleep.load(Ordering::SeqCst) {
            let display_off = Some(self.asleep.load(Ordering::SeqCst));
            return Some(CaptureError::Refused(Refusal { display_off, secure_desktop: Some(elsewhere) }));
        }
        if input == Some(InputDesktop::Secure) && self.duplication_refused_on_secure.load(Ordering::SeqCst) {
            return Some(CaptureError::Refused(Refusal { display_off: Some(false), secure_desktop: Some(false) }));
        }
        None
    }

    /// A fallback capture: reports the same refusal as the platform's copies do when another
    /// desktop takes the input.
    pub(crate) fn fallback(self: &Arc<Self>) -> super::agent_side::SecureFallback {
        let desktops = self.clone();
        Box::new(move || {
            desktops.fallbacks.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(DesktopSource { desktops: desktops.clone(), copies: true }) as Box<dyn ScreenSource>)
        })
    }
}

impl super::agent_side::InputDesktops for Desktops {
    fn attach(&self) -> io::Result<rmstsc_platform::session::desktop::InputDesktop> {
        let desktop = self.input().ok_or_else(|| io::Error::other("no input desktop"))?;
        ON.with(|on| *on.borrow_mut() = Some(desktop.clone()));
        let thread = std::thread::current().name().unwrap_or("").to_owned();
        self.attaches.lock().unwrap().push((thread, desktop.clone()));
        Ok(desktop)
    }
}

/// The screen as seen through [`Desktops`].
pub(crate) struct DesktopScreen(pub(crate) Arc<Desktops>);

struct DesktopSource {
    desktops: Arc<Desktops>,
    /// GDI copies: refused only while another desktop takes the input.
    copies: bool,
}

impl ScreenAccess for DesktopScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(slow_output())
    }

    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        if let Some(refusal) = self.0.refusal() {
            return Err(refusal);
        }
        self.0.opens.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(DesktopSource { desktops: self.0.clone(), copies: false }))
    }

    fn display_state(&self) -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    fn wake_display(&self) -> io::Result<()> {
        Ok(())
    }

    fn keep_display_on(&self) -> io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
}

impl ScreenSource for DesktopSource {
    fn output(&self) -> OutputInfo {
        slow_output()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        let refusal = self.desktops.refusal().filter(|r| !self.copies || matches!(r, CaptureError::Refused(x) if x.secure_desktop == Some(true)));
        if let Some(refusal) = refusal {
            // Like the platform's capture: it keeps retrying by itself, about once a second.
            std::thread::sleep(timeout.min(Duration::from_millis(5)));
            return Ok(SourceEvent::Unavailable(refusal));
        }
        std::thread::sleep(timeout.min(Duration::from_millis(1)));
        Ok(SourceEvent::Frame(rmstsc_platform::capture::FrameInfo { desktop_updated: true, dirty: vec![Rect::new(0, 0, 8, 8)], ..Default::default() }))
    }

    fn has_image(&self) -> bool {
        true
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        Ok(rects.iter().map(|r| vec![0; (r.width * r.height * 4) as usize]).collect())
    }
}

fn following_agent(desktops: &Arc<Desktops>, sink: Option<Arc<Mutex<RecordingSink>>>, fallback: bool) -> AgentServer {
    let mut server = AgentServer::new(Arc::new(DesktopScreen(desktops.clone()))).following(desktops.clone());
    if let Some(sink) = sink {
        server = server.with_input(sink);
    }
    if fallback {
        server = server.with_secure_fallback(desktops.fallback());
    }
    server
}

#[test]
fn the_agent_reattaches_when_another_desktop_takes_the_input() {
    use rmstsc_platform::session::desktop::InputDesktop;
    let desktops = Desktops::new();
    let sink = Arc::new(Mutex::new(RecordingSink::default()));
    let agents = {
        let (desktops, sink) = (desktops.clone(), sink.clone());
        TestAgents::new(move || following_agent(&desktops, Some(sink.clone()), false))
    };
    let agent = Agent::connect(agents.connector()).unwrap();
    // The agent attached at its start and said where it is.
    wait_until("the agent reports the user's desktop", Duration::from_secs(2), || agent.desktop_in_front() == Some(InputDesktop::User));
    let screen = agent.screen();
    let mut source = screen.open().unwrap();
    assert!(matches!(source.next_event(Duration::from_millis(50)), Ok(SourceEvent::Frame(_))));
    let serving = || desktops.attaches_of("").len() + desktops.attaches_of("main").len();
    let opens = || desktops.opens.load(Ordering::SeqCst);
    let (attached, opened) = (serving(), opens());
    assert_eq!((attached, opened), (1, 1), "attached once at the start, opened once");

    // The lock screen comes: the capture is refused, the agent attaches to the secure desktop,
    // reports it, and opens the capture again, once; the service sees the capture restarted.
    desktops.switch_to(InputDesktop::Secure);
    let restarted = source.next_event(Duration::from_millis(50));
    assert!(matches!(restarted, Ok(SourceEvent::Restarted { size_changed: false, .. })), "{restarted:?}");
    assert_eq!((serving(), opens()), (2, 2), "one attach, one open");
    wait_until("the agent reports the secure desktop", Duration::from_secs(2), || agent.desktop_in_front() == Some(InputDesktop::Secure));
    for _ in 0..20 {
        assert!(matches!(source.next_event(Duration::from_millis(5)), Ok(SourceEvent::Frame(_))));
    }
    assert_eq!((serving(), opens()), (2, 2), "no further attach or open while frames flow");

    // Input after the switch: the input thread attaches to the secure desktop first.
    let mut input = agent.input();
    let key = Input::Key { scancode: 0x1E, extended: false, down: true };
    input.send(key).unwrap();
    wait_until("the key reaches the agent", Duration::from_secs(2), || inputs(&sink) == vec![key]);
    assert_eq!(desktops.attaches_of("rmstsc-agent-reader"), vec![InputDesktop::Secure], "the input thread followed before injecting");

    // A refusal with another cause (the display asleep): no attach, no open, however often.
    desktops.asleep.store(true, Ordering::SeqCst);
    for _ in 0..20 {
        let event = source.next_event(Duration::from_millis(5));
        assert!(matches!(event, Ok(SourceEvent::Unavailable(CaptureError::Refused(_)))), "{event:?}");
    }
    assert_eq!((serving(), opens()), (2, 2), "not followed: the desktop did not change");
    desktops.asleep.store(false, Ordering::SeqCst);

    // Back to the user's desktop: followed once more.
    desktops.switch_to(InputDesktop::User);
    let restarted = source.next_event(Duration::from_millis(50));
    assert!(matches!(restarted, Ok(SourceEvent::Restarted { .. })), "{restarted:?}");
    assert_eq!((serving(), opens()), (3, 3));
    wait_until("the agent reports the user's desktop again", Duration::from_secs(2), || agent.desktop_in_front() == Some(InputDesktop::User));
    input.send(Input::Key { scancode: 0x1E, extended: false, down: false }).unwrap();
    wait_until("the release reaches the agent", Duration::from_secs(2), || inputs(&sink).len() == 2);
    assert_eq!(desktops.attaches_of("rmstsc-agent-reader"), vec![InputDesktop::Secure, InputDesktop::User]);
    drop(source);
}

#[test]
fn a_capture_opened_while_another_desktop_takes_the_input_follows_it_first() {
    use rmstsc_platform::session::desktop::InputDesktop;
    let desktops = Desktops::new();
    let agents = {
        let desktops = desktops.clone();
        TestAgents::new(move || following_agent(&desktops, None, false))
    };
    let agent = Agent::connect(agents.connector()).unwrap();
    wait_until("the agent reports the user's desktop", Duration::from_secs(2), || agent.desktop_in_front() == Some(InputDesktop::User));
    // The lock screen comes before the client's session opens the capture.
    desktops.switch_to(InputDesktop::Secure);
    let mut source = agent.screen().open().expect("opened on the secure desktop");
    assert!(matches!(source.next_event(Duration::from_millis(50)), Ok(SourceEvent::Frame(_))));
    assert_eq!(desktops.opens.load(Ordering::SeqCst), 1);
    wait_until("the agent reports the secure desktop", Duration::from_secs(2), || agent.desktop_in_front() == Some(InputDesktop::Secure));
}

#[test]
fn the_secure_desktop_falls_back_to_copies_where_duplication_is_refused() {
    use rmstsc_platform::session::desktop::InputDesktop;
    let desktops = Desktops::new();
    desktops.duplication_refused_on_secure.store(true, Ordering::SeqCst);
    let agents = {
        let desktops = desktops.clone();
        TestAgents::new(move || following_agent(&desktops, None, true))
    };
    let agent = Agent::connect(agents.connector()).unwrap();
    let mut source = agent.screen().open().unwrap();
    assert!(matches!(source.next_event(Duration::from_millis(50)), Ok(SourceEvent::Frame(_))));
    assert_eq!(desktops.fallbacks.load(Ordering::SeqCst), 0, "Desktop Duplication on the user's desktop");

    desktops.switch_to(InputDesktop::Secure);
    let restarted = source.next_event(Duration::from_millis(50));
    assert!(matches!(restarted, Ok(SourceEvent::Restarted { .. })), "{restarted:?}");
    assert_eq!(desktops.fallbacks.load(Ordering::SeqCst), 1, "copies, after duplication was refused there");
    for _ in 0..5 {
        assert!(matches!(source.next_event(Duration::from_millis(5)), Ok(SourceEvent::Frame(_))));
    }
    // The pixels come over the link for the copies' bitmaps (or the agent's encoder).
    assert_eq!(source.copy_to_memory(&[Rect::new(0, 0, 4, 4)]).unwrap()[0].len(), 64);

    // The user's desktop returns: the copies report it, and Desktop Duplication takes over again.
    desktops.switch_to(InputDesktop::User);
    let back = source.next_event(Duration::from_millis(50));
    assert!(matches!(back, Ok(SourceEvent::Restarted { .. })), "{back:?}");
    assert_eq!((desktops.opens.load(Ordering::SeqCst), desktops.fallbacks.load(Ordering::SeqCst)), (2, 1));

    // Without a fallback, a refused secure desktop stays unavailable, tried again about once a
    // second, never in a loop of attaches.
    let desktops = Desktops::new();
    desktops.duplication_refused_on_secure.store(true, Ordering::SeqCst);
    let agents = {
        let desktops = desktops.clone();
        TestAgents::new(move || following_agent(&desktops, None, false))
    };
    let agent = Agent::connect(agents.connector()).unwrap();
    let mut source = agent.screen().open().unwrap();
    desktops.switch_to(InputDesktop::Secure);
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(1500) {
        let event = source.next_event(Duration::from_millis(20));
        assert!(matches!(event, Ok(SourceEvent::Unavailable(_) | SourceEvent::NoChange)), "{event:?}");
    }
    let serving = desktops.attaches_of("").len() + desktops.attaches_of("main").len();
    assert_eq!(serving, 2, "attached at the start and once for the switch");
    // The desktop returns: the next try opens there (after attaching once more).
    desktops.switch_to(InputDesktop::User);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < deadline, "the capture did not come back");
        if let Ok(SourceEvent::Restarted { .. }) = source.next_event(Duration::from_millis(50)) {
            break;
        }
    }
}

// ---- The user agent (plan 6 task 8) ---------------------------------------------------------------
//
// Fakes on both ends: on the agent's side a fake user clipboard (each share records the calls its
// backend gets and keeps its way to the client, so the test can copy and answer as the user's
// clipboard would) and a fake sound; on the service's side the test drives the share's backend as
// the session's clipboard channel would, and records what reaches the client.

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest,
    FileContentsResponse, FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId,
};
use rmstsc_platform::session::Sid;
use rmstsc_platform::sound::{LoopbackEvent, LoopbackFormat, Packet, SampleType, SoundError};

use crate::clipboard::{ClipboardAccess, ClipboardShare};
use crate::sound::{SoundAccess, SoundSource};

pub(crate) fn user_sid(n: u8) -> Sid {
    Sid::from_bytes(vec![1, 2, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, n, 0, 0, 0]).unwrap()
}

/// What a backend was told.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Clip {
    Capabilities(u32),
    Ready,
    RemoteCopy(Vec<u32>),
    DataRequest(u32),
    DataResponse(Option<Vec<u8>>),
    FileRequest { stream: u32, index: i32 },
    FileResponse { stream: u32, data: Option<Vec<u8>> },
    Lock(u32),
    Unlock(u32),
    RemoteFiles(Vec<String>),
}

/// The user's clipboard as the agent's fake: share `n` is the `n`-th started.
#[derive(Clone, Default)]
pub(crate) struct FakeUserClipboard(Arc<Mutex<FakeUserClipboardState>>);

#[derive(Default)]
pub(crate) struct FakeUserClipboardState {
    to_client: Vec<Box<dyn ClipboardMessageProxy>>,
    calls: Vec<(usize, Clip)>,
    stopped: usize,
    /// How long starting a share takes (a clipboard whose thread is slow to come up).
    share_delay: Duration,
}

impl FakeUserClipboard {
    pub(crate) fn started(&self) -> usize {
        self.0.lock().unwrap().to_client.len()
    }

    pub(crate) fn stopped(&self) -> usize {
        self.0.lock().unwrap().stopped
    }

    /// What share `n`'s backend was told, in order.
    pub(crate) fn calls(&self, n: usize) -> Vec<Clip> {
        self.0.lock().unwrap().calls.iter().filter(|(share, _)| *share == n).map(|(_, c)| c.clone()).collect()
    }

    pub(crate) fn told(&self, n: usize, clip: &Clip) -> bool {
        self.calls(n).contains(clip)
    }

    /// The user's clipboard of share `n` sends `message` towards the client.
    pub(crate) fn send(&self, n: usize, message: ClipboardMessage) {
        self.0.lock().unwrap().to_client[n].send_clipboard_message(message);
    }

    /// Starting a share takes `delay` from now on.
    pub(crate) fn slow_to_share(&self, delay: Duration) {
        self.0.lock().unwrap().share_delay = delay;
    }
}

impl ClipboardAccess for FakeUserClipboard {
    fn share(&self, to_client: Box<dyn ClipboardMessageProxy>) -> anyhow::Result<Box<dyn ClipboardShare>> {
        let delay = self.0.lock().unwrap().share_delay;
        std::thread::sleep(delay);
        let mut state = self.0.lock().unwrap();
        state.to_client.push(to_client);
        Ok(Box::new(FakeUserShare { n: state.to_client.len() - 1, clipboard: self.clone() }))
    }
}

struct FakeUserShare {
    n: usize,
    clipboard: FakeUserClipboard,
}

impl ClipboardShare for FakeUserShare {
    fn backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(RecordingBackend { n: self.n, clipboard: self.clipboard.clone() })
    }
}

impl Drop for FakeUserShare {
    fn drop(&mut self) {
        self.clipboard.0.lock().unwrap().stopped += 1;
    }
}

struct RecordingBackend {
    n: usize,
    clipboard: FakeUserClipboard,
}

ironrdp_svc::impl_as_any!(RecordingBackend);

impl std::fmt::Debug for RecordingBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecordingBackend")
    }
}

impl RecordingBackend {
    fn note(&self, clip: Clip) {
        self.clipboard.0.lock().unwrap().calls.push((self.n, clip));
    }
}

fn names(files: &[FileDescriptor]) -> Vec<String> {
    files.iter().map(|f| f.name.clone()).collect()
}

impl CliprdrBackend for RecordingBackend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::empty()
    }
    fn on_ready(&mut self) {
        self.note(Clip::Ready);
    }
    fn on_request_format_list(&mut self) {}
    fn on_process_negotiated_capabilities(&mut self, capabilities: ClipboardGeneralCapabilityFlags) {
        self.note(Clip::Capabilities(capabilities.bits()));
    }
    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.note(Clip::RemoteCopy(available_formats.iter().map(|f| f.id.0).collect()));
    }
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.note(Clip::DataRequest(request.format.0));
    }
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.note(Clip::DataResponse((!response.is_error()).then(|| response.data().to_vec())));
    }
    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.note(Clip::FileRequest { stream: request.stream_id, index: request.index });
    }
    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.note(Clip::FileResponse { stream: response.stream_id(), data: (!response.is_error()).then(|| response.data().to_vec()) });
    }
    fn on_lock(&mut self, data_id: LockDataId) {
        self.note(Clip::Lock(data_id.0));
    }
    fn on_unlock(&mut self, data_id: LockDataId) {
        self.note(Clip::Unlock(data_id.0));
    }
    fn on_remote_file_list(&mut self, files: &[FileDescriptor], _clip_data_id: Option<u32>) {
        self.note(Clip::RemoteFiles(names(files)));
    }
}

/// What reached the client through a share's proxy.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToClient {
    Offer(Vec<u32>),
    Data(Option<Vec<u8>>),
    Paste(u32),
    FileRequest { stream: u32, index: i32 },
    FileResponse { stream: u32, data: Option<Vec<u8>> },
    OfferFiles(Vec<String>),
}

/// The client's end of a share, as the connection's proxy: records what reaches it.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClientEnd(Arc<Mutex<Vec<ToClient>>>);

impl ClientEnd {
    pub(crate) fn got(&self) -> Vec<ToClient> {
        self.0.lock().unwrap().clone()
    }

    pub(crate) fn has(&self, what: &ToClient) -> bool {
        self.got().contains(what)
    }
}

impl ClipboardMessageProxy for ClientEnd {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        let got = match message {
            ClipboardMessage::SendInitiateCopy(formats) => ToClient::Offer(formats.iter().map(|f| f.id.0).collect()),
            ClipboardMessage::SendFormatData(r) => ToClient::Data((!r.is_error()).then(|| r.data().to_vec())),
            ClipboardMessage::SendInitiatePaste(format) => ToClient::Paste(format.0),
            ClipboardMessage::SendFileContentsRequest(r) => ToClient::FileRequest { stream: r.stream_id, index: r.index },
            ClipboardMessage::SendFileContentsResponse(r) => ToClient::FileResponse { stream: r.stream_id(), data: (!r.is_error()).then(|| r.data().to_vec()) },
            ClipboardMessage::SendInitiateFileCopy(files) => ToClient::OfferFiles(names(&files)),
            ClipboardMessage::Error(_) => return,
        };
        self.0.lock().unwrap().push(got);
    }
}

/// The user's sound as the agent's fake: each open plays a packet of `level` every 10 ms, until
/// the test makes it fail. An open takes `open_delay` (a device that is only just appearing).
#[derive(Clone, Default)]
pub(crate) struct FakeUserSound {
    pub(crate) opened: Arc<AtomicU64>,
    pub(crate) live: Arc<AtomicU64>,
    pub(crate) refuse: Arc<AtomicBool>,
    pub(crate) open_delay: Arc<Mutex<Duration>>,
}

pub(crate) fn sound_format() -> LoopbackFormat {
    LoopbackFormat { sample_rate: 48_000, channels: 2, sample: SampleType::F32, channel_mask: 3 }
}

/// The sample the fake plays.
pub(crate) const LEVEL: f32 = 0.25;

struct FakeUserSoundSource {
    live: Arc<AtomicU64>,
    next_due: Instant,
}

impl Drop for FakeUserSoundSource {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SoundSource for FakeUserSoundSource {
    fn format(&self) -> LoopbackFormat {
        sound_format()
    }

    fn next(&mut self, timeout: Duration) -> Result<LoopbackEvent, SoundError> {
        let now = Instant::now();
        if self.next_due > now + timeout {
            std::thread::sleep(timeout);
            return Ok(LoopbackEvent::Nothing);
        }
        std::thread::sleep(self.next_due.saturating_duration_since(now));
        self.next_due += Duration::from_millis(10);
        let data = LEVEL.to_le_bytes().repeat(480 * 2);
        Ok(LoopbackEvent::Audio(Packet { data, silent: false, discontinuity: false, age: Some(Duration::from_millis(10)) }))
    }
}

impl SoundAccess for FakeUserSound {
    fn open(&self) -> Result<Box<dyn SoundSource>, SoundError> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        let delay = *self.open_delay.lock().unwrap();
        std::thread::sleep(delay);
        if self.refuse.load(Ordering::SeqCst) {
            return Err(SoundError::NoDevice);
        }
        self.live.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeUserSoundSource { live: self.live.clone(), next_due: Instant::now() }))
    }
}

/// A user agent on a thread, over an in-memory pipe, linked to `link` as `user`'s.
pub(crate) fn linked_user_agent(
    link: &UserAgentLink,
    clipboard: &FakeUserClipboard,
    sound: &FakeUserSound,
    user: Sid,
) -> (JoinHandle<Result<(), LinkError>>, memory::Cut) {
    let (service, agent, cut) = memory::duplex();
    let server = UserAgentServer::new(Arc::new(clipboard.clone()), Arc::new(sound.clone()));
    let served = std::thread::spawn(move || server.serve(agent));
    link.attach(service, user).unwrap();
    (served, cut)
}

const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
const IMAGE: ClipboardFormatId = ClipboardFormatId::CF_DIB;
const FILE_LIST: ClipboardFormatId = ClipboardFormatId(0xC0F0);
const WAIT: Duration = Duration::from_secs(5);

fn utf16z(text: &str) -> Vec<u8> {
    text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// A tiny 2 x 2 32-bit DIB, as an image copy carries.
fn dib(seed: u8) -> Vec<u8> {
    let mut data = Vec::new();
    for v in [40u32, 2, 2] {
        data.extend_from_slice(&v.to_le_bytes());
    }
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&32u16.to_le_bytes());
    data.extend_from_slice(&[0; 24]);
    data.extend((0..16).map(|i| seed.wrapping_add(i)));
    data
}

fn file_request(stream: u32, index: i32, flags: FileContentsFlags, size: u32) -> FileContentsRequest {
    FileContentsRequest { stream_id: stream, index, flags, position: 0, requested_size: size, data_id: Some(1) }
}

#[test]
fn text_images_and_files_are_copied_both_ways_through_the_user_agent() {
    let link = UserAgentLink::new();
    let (clipboard, sound) = (FakeUserClipboard::default(), FakeUserSound::default());
    let (served, _cut) = linked_user_agent(&link, &clipboard, &sound, user_sid(1));
    assert!(link.is_linked());

    // The client's connection: its share starts on the agent, and its channel comes up.
    let client = ClientEnd::default();
    let share = link.clipboard().share(Box::new(client.clone())).unwrap();
    let mut backend = share.backend();
    assert_eq!(backend.client_capabilities(), CLIPBOARD_CAPABILITIES, "what the user's machine clipboard announces");
    let negotiated = ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES | CLIPBOARD_CAPABILITIES;
    backend.on_process_negotiated_capabilities(negotiated);
    backend.on_ready();
    wait_until("the agent's share is told the channel's state", WAIT, || {
        clipboard.started() == 1 && clipboard.calls(0) == [Clip::Capabilities(negotiated.bits()), Clip::Ready]
    });

    // From the client to the user: text, then an image.
    backend.on_remote_copy(&[ClipboardFormat::new(TEXT), ClipboardFormat::new(IMAGE)]);
    wait_until("the client's offer reaches the user", WAIT, || clipboard.told(0, &Clip::RemoteCopy(vec![TEXT.0, IMAGE.0])));
    for (format, data) in [(TEXT, utf16z("Grüße from the client")), (IMAGE, dib(7))] {
        clipboard.send(0, ClipboardMessage::SendInitiatePaste(format));
        wait_until("the user's paste reaches the client", WAIT, || client.has(&ToClient::Paste(format.0)));
        backend.on_format_data_response(FormatDataResponse::new_data(data.clone()));
        wait_until("the client's data reaches the user", WAIT, || clipboard.told(0, &Clip::DataResponse(Some(data.clone()))));
    }

    // From the user to the client.
    clipboard.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(IMAGE), ClipboardFormat::new(TEXT)]));
    wait_until("the user's offer reaches the client", WAIT, || client.has(&ToClient::Offer(vec![IMAGE.0, TEXT.0])));
    for (format, data) in [(IMAGE, dib(99)), (TEXT, utf16z("and back from the user"))] {
        backend.on_format_data_request(FormatDataRequest { format });
        wait_until("the client's paste reaches the user", WAIT, || clipboard.told(0, &Clip::DataRequest(format.0)));
        clipboard.send(0, ClipboardMessage::SendFormatData(FormatDataResponse::new_data(data.clone())));
        wait_until("the user's data reaches the client", WAIT, || client.has(&ToClient::Data(Some(data.clone()))));
    }

    // Files from the user to the client: the list, a lock, the size and the contents of a file.
    let files = vec![FileDescriptor::new("report.txt").with_file_size(5), FileDescriptor::new("b.bin").with_relative_path("folder")];
    clipboard.send(0, ClipboardMessage::SendInitiateFileCopy(files.clone()));
    wait_until("the user's files are offered to the client", WAIT, || client.has(&ToClient::OfferFiles(names(&files))));
    backend.on_lock(LockDataId(1));
    backend.on_file_contents_request(file_request(4, 0, FileContentsFlags::SIZE, 8));
    wait_until("the client's file request reaches the user", WAIT, || {
        clipboard.told(0, &Clip::Lock(1)) && clipboard.told(0, &Clip::FileRequest { stream: 4, index: 0 })
    });
    clipboard.send(0, ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_size_response(4, 5)));
    wait_until("the size reaches the client", WAIT, || client.has(&ToClient::FileResponse { stream: 4, data: Some(5u64.to_le_bytes().to_vec()) }));
    backend.on_file_contents_request(file_request(5, 0, FileContentsFlags::RANGE, 5));
    wait_until("the client's range request reaches the user", WAIT, || clipboard.told(0, &Clip::FileRequest { stream: 5, index: 0 }));
    clipboard.send(0, ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_data_response(5, b"hello".to_vec())));
    wait_until("the contents reach the client", WAIT, || client.has(&ToClient::FileResponse { stream: 5, data: Some(b"hello".to_vec()) }));
    backend.on_unlock(LockDataId(1));
    wait_until("the unlock reaches the user", WAIT, || clipboard.told(0, &Clip::Unlock(1)));

    // Files from the client to the user: the client offers its file list, the user pastes it and
    // reads a file.
    let files = vec![FileDescriptor::new("photo.jpg").with_file_size(3)];
    backend.on_remote_copy(&[ClipboardFormat::new(FILE_LIST).with_name(ClipboardFormatName::FILE_LIST)]);
    wait_until("the client's file offer reaches the user", WAIT, || clipboard.told(0, &Clip::RemoteCopy(vec![FILE_LIST.0])));
    clipboard.send(0, ClipboardMessage::SendInitiatePaste(FILE_LIST));
    wait_until("the user's paste of the file list reaches the client", WAIT, || client.has(&ToClient::Paste(FILE_LIST.0)));
    backend.on_remote_file_list(&files, Some(3));
    wait_until("the client's file list reaches the user", WAIT, || clipboard.told(0, &Clip::RemoteFiles(names(&files))));
    clipboard.send(0, ClipboardMessage::SendFileContentsRequest(file_request(9, 0, FileContentsFlags::RANGE, 3)));
    wait_until("the user's file request reaches the client", WAIT, || client.has(&ToClient::FileRequest { stream: 9, index: 0 }));
    backend.on_file_contents_response(FileContentsResponse::new_data_response(9, vec![0xFF, 0xD8, 0xFF]));
    wait_until("the file's contents reach the user", WAIT, || clipboard.told(0, &Clip::FileResponse { stream: 9, data: Some(vec![0xFF, 0xD8, 0xFF]) }));

    // The connection ends: its share stops on the agent; the agent ends with the goodbye.
    drop(backend);
    drop(share);
    wait_until("the share stops on the agent", WAIT, || clipboard.stopped() == 1);
    assert!(link.detach());
    assert!(matches!(served.join().unwrap(), Ok(())), "the agent's loop ended with the goodbye");
}

#[test]
fn a_user_agent_of_another_version_is_refused() {
    let link = UserAgentLink::new();
    let (service, agent, _cut) = memory::duplex();
    let server = UserAgentServer::new(Arc::new(FakeUserClipboard::default()), Arc::new(FakeUserSound::default())).with_version(protocol::VERSION + 1);
    let served = std::thread::spawn(move || server.serve(agent));
    let error = link.attach(service, user_sid(1)).unwrap_err();
    assert!(matches!(error, LinkError::Version { theirs, .. } if theirs == protocol::VERSION + 1), "{error}");
    assert!(!link.is_linked());
    assert!(matches!(served.join().unwrap(), Err(LinkError::Version { .. } | LinkError::Closed)));
}

// ---- The pause while the secure desktop is in front (plan 6 task 7) --------------------------------

/// A share of `link`'s clipboard for one client connection, its channel brought up.
fn paused_test_share(link: &UserAgentLink, client: &ClientEnd) -> (Box<dyn ClipboardShare>, Box<dyn CliprdrBackend>) {
    let share = link.clipboard().share(Box::new(client.clone())).unwrap();
    let mut backend = share.backend();
    backend.on_process_negotiated_capabilities(CLIPBOARD_CAPABILITIES);
    backend.on_ready();
    (share, backend)
}

#[test]
fn a_clients_data_request_during_a_pause_fails_at_once_and_requests_in_flight_fail() {
    let link = UserAgentLink::new();
    let (clipboard, sound) = (FakeUserClipboard::default(), FakeUserSound::default());
    let (_served, _cut) = linked_user_agent(&link, &clipboard, &sound, user_sid(1));
    let client = ClientEnd::default();
    let (_share, mut backend) = paused_test_share(&link, &client);
    wait_until("the agent's share is ready", WAIT, || clipboard.told(0, &Clip::Ready));

    // The client offers an image, then the user copies text: the user's offer reaches the client.
    // The client asks for the text and the user pastes the client's image: neither is answered.
    backend.on_remote_copy(&[ClipboardFormat::new(IMAGE)]);
    wait_until("the client's offer reaches the user", WAIT, || clipboard.told(0, &Clip::RemoteCopy(vec![IMAGE.0])));
    clipboard.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]));
    wait_until("the user's offer reaches the client", WAIT, || client.has(&ToClient::Offer(vec![TEXT.0])));
    backend.on_format_data_request(FormatDataRequest { format: TEXT });
    backend.on_file_contents_request(file_request(3, 0, FileContentsFlags::RANGE, 4));
    clipboard.send(0, ClipboardMessage::SendInitiatePaste(IMAGE));
    wait_until("the requests cross", WAIT, || {
        clipboard.told(0, &Clip::DataRequest(TEXT.0)) && clipboard.told(0, &Clip::FileRequest { stream: 3, index: 0 }) && client.has(&ToClient::Paste(IMAGE.0))
    });

    // The secure desktop comes: the client loses the offer, its requests in flight fail, and the
    // user's paste in flight fails on the agent.
    let seen = client.got().len();
    assert!(!link.is_paused());
    link.set_paused(true);
    assert!(link.is_paused());
    let after: Vec<ToClient> = client.got()[seen..].to_vec();
    assert!(after.contains(&ToClient::Offer(Vec::new())), "the user's offer is withdrawn: {after:?}");
    assert!(after.contains(&ToClient::Data(None)), "the client's paste in flight fails: {after:?}");
    assert!(after.contains(&ToClient::FileResponse { stream: 3, data: None }), "the file transfer in flight fails: {after:?}");
    wait_until("the user's paste in flight fails", WAIT, || clipboard.told(0, &Clip::DataResponse(None)));

    // A request of the client during the pause is answered with a failure at once, and reaches
    // nobody.
    let seen = client.got().len();
    backend.on_format_data_request(FormatDataRequest { format: TEXT });
    backend.on_file_contents_request(file_request(7, 0, FileContentsFlags::RANGE, 4));
    assert_eq!(client.got()[seen..].to_vec(), vec![ToClient::Data(None), ToClient::FileResponse { stream: 7, data: None }], "failed at once");
    // The client's late answer to the failed paste does not reach the user.
    backend.on_format_data_response(FormatDataResponse::new_data(b"late image".to_vec()));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!clipboard.told(0, &Clip::FileRequest { stream: 7, index: 0 }), "nothing of the pause's requests reaches the user");
    assert!(!clipboard.told(0, &Clip::DataResponse(Some(b"late image".to_vec()))), "the late answer is dropped");
    assert_eq!(clipboard.calls(0).iter().filter(|c| **c == Clip::DataRequest(TEXT.0)).count(), 1, "one request reached the user");

    // The user's desktop is back: the offer is the client's again.
    let seen = client.got().len();
    link.set_paused(false);
    assert!(!link.is_paused());
    wait_until("the user's offer is announced again", WAIT, || client.got()[seen..].contains(&ToClient::Offer(vec![TEXT.0])));

    // The user's clipboard answers the requests failed at the pause, late: dropped. A new request
    // gets the new answer, not a late one.
    clipboard.send(0, ClipboardMessage::SendFormatData(FormatDataResponse::new_data(b"old".to_vec())));
    clipboard.send(0, ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_data_response(3, b"old!".to_vec())));
    backend.on_format_data_request(FormatDataRequest { format: TEXT });
    wait_until("the new request reaches the user", WAIT, || clipboard.calls(0).iter().filter(|c| **c == Clip::DataRequest(TEXT.0)).count() == 2);
    clipboard.send(0, ClipboardMessage::SendFormatData(FormatDataResponse::new_data(b"new".to_vec())));
    wait_until("the new answer reaches the client", WAIT, || client.has(&ToClient::Data(Some(b"new".to_vec()))));
    assert!(!client.has(&ToClient::Data(Some(b"old".to_vec()))), "the answer to a failed request is dropped");
    assert!(!client.has(&ToClient::FileResponse { stream: 3, data: Some(b"old!".to_vec()) }), "the late file contents are dropped");
    link.detach();
}

#[test]
fn a_pause_that_ends_after_another_users_agent_does_not_replay_the_first_users_offer() {
    let link = UserAgentLink::new();
    let sound = FakeUserSound::default();
    let (first, second) = (FakeUserClipboard::default(), FakeUserClipboard::default());
    let (_served, _cut) = linked_user_agent(&link, &first, &sound, user_sid(1));
    let client = ClientEnd::default();
    let (_share, mut backend) = paused_test_share(&link, &client);
    wait_until("the first user's share is ready", WAIT, || first.told(0, &Clip::Ready));
    first.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]));
    wait_until("the first user's offer reaches the client", WAIT, || client.has(&ToClient::Offer(vec![TEXT.0])));

    // The lock screen: the first user copies again (held back), the client offers something.
    link.set_paused(true);
    first.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(IMAGE)]));
    backend.on_remote_copy(&[ClipboardFormat::new(FILE_LIST)]);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!client.has(&ToClient::Offer(vec![IMAGE.0])), "an offer during the pause is held back");
    assert!(!first.told(0, &Clip::RemoteCopy(vec![FILE_LIST.0])), "the client's offer during the pause is held back");

    // Another user logs on while the secure desktop is in front.
    link.detach();
    let (_served2, _cut2) = linked_user_agent(&link, &second, &sound, user_sid(2));
    wait_until("the second user's share is ready", WAIT, || second.told(0, &Clip::Ready));
    let seen = client.got().len();
    link.set_paused(false);
    std::thread::sleep(Duration::from_millis(300));
    let after: Vec<ToClient> = client.got()[seen..].to_vec();
    assert!(after.is_empty(), "nothing of the first user's is offered again: {after:?}");
    assert_eq!(second.calls(0), vec![Clip::Capabilities(CLIPBOARD_CAPABILITIES.bits()), Clip::Ready], "the client's offer to the first user does not reach the second");

    // The second user's clipboard works.
    second.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(IMAGE)]));
    wait_until("the second user's offer reaches the client", WAIT, || client.got()[seen..].contains(&ToClient::Offer(vec![IMAGE.0])));
    link.detach();
}

#[test]
fn a_held_offer_is_announced_when_the_pause_ends_and_the_newest_copy_wins() {
    let link = UserAgentLink::new();
    let (clipboard, sound) = (FakeUserClipboard::default(), FakeUserSound::default());
    let (_served, _cut) = linked_user_agent(&link, &clipboard, &sound, user_sid(1));
    let client = ClientEnd::default();
    let (_share, mut backend) = paused_test_share(&link, &client);
    wait_until("the agent's share is ready", WAIT, || clipboard.told(0, &Clip::Ready));

    // During a pause the session copies: its offer reaches the client only at the end.
    link.set_paused(true);
    clipboard.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(IMAGE)]));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!client.has(&ToClient::Offer(vec![IMAGE.0])));
    link.set_paused(false);
    wait_until("the held offer reaches the client", WAIT, || client.has(&ToClient::Offer(vec![IMAGE.0])));

    // During the next pause the client copies after the session: the client's offer reaches the
    // session at the end, and the session's older one is not offered to the client again.
    link.set_paused(true);
    clipboard.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]));
    std::thread::sleep(Duration::from_millis(200));
    backend.on_remote_copy(&[ClipboardFormat::new(FILE_LIST)]);
    let seen = client.got().len();
    link.set_paused(false);
    wait_until("the client's offer reaches the session", WAIT, || clipboard.told(0, &Clip::RemoteCopy(vec![FILE_LIST.0])));
    std::thread::sleep(Duration::from_millis(200));
    assert!(client.got()[seen..].is_empty(), "the session's older offer is not announced: {:?}", client.got());

    // The client's copy is the newest: a pause does not tell the client the clipboard is empty,
    // which would wipe its own copy.
    link.set_paused(true);
    assert!(client.got()[seen..].is_empty(), "the client's own copy is left alone: {:?}", client.got());
    link.set_paused(false);
    link.detach();
}

#[test]
fn no_sound_passes_while_paused_and_it_resumes_by_itself() {
    let link = UserAgentLink::new();
    let (clipboard, sound) = (FakeUserClipboard::default(), FakeUserSound::default());
    let (_served, _cut) = linked_user_agent(&link, &clipboard, &sound, user_sid(1));
    let mut source = link.sound().open().unwrap();
    let audio_within = |source: &mut Box<dyn SoundSource>, within: Duration| {
        let end = Instant::now() + within;
        let mut packets = 0;
        while Instant::now() < end {
            if let Ok(LoopbackEvent::Audio(_)) = source.next(Duration::from_millis(20)) {
                packets += 1;
            }
        }
        packets
    };
    assert!(audio_within(&mut source, Duration::from_millis(200)) > 0, "the user's sound passes");
    link.set_paused(true);
    assert_eq!(audio_within(&mut source, Duration::from_millis(300)), 0, "nothing passes while paused");
    link.set_paused(false);
    let first = loop {
        if let Ok(LoopbackEvent::Audio(packet)) = source.next(Duration::from_millis(100)) {
            break packet;
        }
    };
    assert!(first.discontinuity, "the first packet after the pause starts afresh");
    assert!(audio_within(&mut source, Duration::from_millis(200)) > 0, "the sound passes again");
    drop(source);
    link.detach();
}

// ---- A slow start of the sound or the clipboard (a logon into a new session) -----------------------

/// Opens `link`'s sound as the server's sound thread does: on a failure it tries again a second
/// later. Every failure must leave the link up. The errors seen on the way, and the source.
fn open_sound_retrying(link: &UserAgentLink, within: Duration) -> (Vec<SoundError>, Box<dyn SoundSource>) {
    let started = Instant::now();
    let mut seen = Vec::new();
    loop {
        let asked = Instant::now();
        let opened = link.sound().open();
        assert!(asked.elapsed() < REQUEST_TIMEOUT, "the agent answers within the link's limit: {:?}", asked.elapsed());
        assert!(link.is_linked(), "the link stays up while the sound opens (after {seen:?})");
        match opened {
            Ok(source) => return (seen, source),
            Err(error) => seen.push(error),
        }
        assert!(started.elapsed() < within, "the sound did not open within {within:?}: {seen:?}");
        std::thread::sleep(crate::sound::RETRY_INTERVAL);
    }
}

/// Whether `source` gives sound within `within`.
fn plays(source: &mut Box<dyn SoundSource>, within: Duration) -> bool {
    let end = Instant::now() + within;
    while Instant::now() < end {
        if let Ok(LoopbackEvent::Audio(_)) = source.next(Duration::from_millis(20)) {
            return true;
        }
    }
    false
}

/// Right after a logon the session's sound device is only just appearing: opening the capture
/// takes longer than the link's limit for an answer. The agent still answers in time ("not yet"),
/// the link stays up, the requests made meanwhile start no second open, and the capture that
/// opened is the one used.
#[test]
fn a_sound_device_that_opens_slowly_does_not_make_the_user_agents_link_look_dead() {
    let link = UserAgentLink::new();
    let (clipboard, sound) = (FakeUserClipboard::default(), FakeUserSound::default());
    let slow = REQUEST_TIMEOUT + Duration::from_secs(1);
    *sound.open_delay.lock().unwrap() = slow;
    let (served, _cut) = linked_user_agent(&link, &clipboard, &sound, user_sid(1));

    let (seen, mut source) = open_sound_retrying(&link, slow + WAIT);
    assert!(!seen.is_empty() && seen.iter().all(|e| *e == SoundError::NotReady), "answered \"not yet\" meanwhile: {seen:?}");
    assert_eq!(sound.opened.load(Ordering::SeqCst), 1, "the requests made while it opened started no second open");
    assert!(plays(&mut source, WAIT), "the capture that opened plays");
    assert_eq!(sound.live.load(Ordering::SeqCst), 1);

    // The clipboard works through the same agent.
    let client = ClientEnd::default();
    let (_share, _backend) = paused_test_share(&link, &client);
    wait_until("the agent's share is ready", WAIT, || clipboard.told(0, &Clip::Ready));
    drop(source);
    assert!(link.detach());
    assert!(matches!(served.join().unwrap(), Ok(())), "the agent's loop ended with the goodbye");
    wait_until("the capture ends with the link", WAIT, || sound.live.load(Ordering::SeqCst) == 0);
}

/// A slow open that then fails: the failure reaches the request waiting for it, nothing is
/// remembered (the next request opens again), and once the device works the sound opens.
#[test]
fn a_slow_open_that_fails_is_tried_again_by_the_next_request() {
    let link = UserAgentLink::new();
    let (clipboard, sound) = (FakeUserClipboard::default(), FakeUserSound::default());
    *sound.open_delay.lock().unwrap() = REQUEST_TIMEOUT + Duration::from_secs(1);
    sound.refuse.store(true, Ordering::SeqCst);
    let (_served, _cut) = linked_user_agent(&link, &clipboard, &sound, user_sid(1));

    let started = Instant::now();
    loop {
        let error = link.sound().open().err().expect("the device refuses");
        assert!(link.is_linked(), "the link stays up");
        if error == SoundError::NoDevice {
            break;
        }
        assert_eq!(error, SoundError::NotReady);
        assert_eq!(sound.opened.load(Ordering::SeqCst), 1, "one open while it is slow");
        // Only the open in flight is slow.
        *sound.open_delay.lock().unwrap() = Duration::ZERO;
        assert!(started.elapsed() < REQUEST_TIMEOUT * 4, "the open's failure arrives");
        std::thread::sleep(crate::sound::RETRY_INTERVAL);
    }
    // The failure reached a request waiting for it, or (if it came between two requests) the
    // next request opened again and failed at once.
    let opened = sound.opened.load(Ordering::SeqCst);
    assert!(opened == 1 || opened == 2, "{opened}");
    assert_eq!(link.sound().open().err(), Some(SoundError::NoDevice), "a failure is not remembered: opened again");
    assert_eq!(sound.opened.load(Ordering::SeqCst), opened + 1);
    sound.refuse.store(false, Ordering::SeqCst);
    let mut source = link.sound().open().unwrap();
    assert!(plays(&mut source, WAIT));
    drop(source);
    link.detach();
}

/// A clipboard that is slow to start a share (its thread comes up slowly in a new session) holds
/// up neither the sound nor the link; the share's calls reach it in order once it is there.
#[test]
fn a_clipboard_that_is_slow_to_share_does_not_hold_up_the_user_agent() {
    let link = UserAgentLink::new();
    let (clipboard, sound) = (FakeUserClipboard::default(), FakeUserSound::default());
    clipboard.slow_to_share(REQUEST_TIMEOUT + Duration::from_secs(1));
    let (_served, _cut) = linked_user_agent(&link, &clipboard, &sound, user_sid(1));
    let client = ClientEnd::default();
    let (_share, _backend) = paused_test_share(&link, &client);
    std::thread::sleep(Duration::from_millis(100));

    let (seen, mut source) = open_sound_retrying(&link, WAIT);
    assert!(seen.is_empty(), "the sound opens at once: {seen:?}");
    assert!(plays(&mut source, WAIT));
    wait_until("the share starts and is told the channel's state in order", REQUEST_TIMEOUT + WAIT, || {
        clipboard.calls(0) == [Clip::Capabilities(CLIPBOARD_CAPABILITIES.bits()), Clip::Ready]
    });
    assert!(link.is_linked());
    drop(source);
    link.detach();
}
