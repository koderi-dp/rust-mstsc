//! The protocol beside RDP on the client's side (plan 7, "The protocol beside RDP"): the hellos
//! after the logon, and the input stream.
//!
//! The server sends its hello once the logon is accepted; the client answers it with its own on a
//! stream of its own, so the client never opens a stream before its logon (the server closes a
//! connection that does). A client that does not get the server's hello within [`HELLO_WAIT`] of
//! its logon uses RDP for everything on that connection, as does one whose hello offers nothing.
//!
//! When both hellos offer it, the client opens the input stream at the highest priority, so a key
//! press never waits behind a paste on the session stream. The session's input is routed on the
//! caller's runtime ([`route_input`]), not on IronRDP's thread, which a large paste keeps busy. It
//! switches from RDP to the stream only at a moment nothing is held ([`InputSwitch`]): every
//! event goes on exactly one path, and a key pressed on one path is never released on the
//! other.
//!
//! When both hellos offer own frames (the client offers them only with a graphics sink and an
//! H.264 decoder), the server sends each frame on a stream of its own; the client opens the
//! feedback stream and reports every frame on it ([`super::frames`]).
//!
//! Nothing here logs what was typed: only kinds, sizes and counts.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::input::mouse_rel::PointerRelFlags;
use ironrdp_pdu::input::mouse_x::PointerXFlags;
use quinn::{Connection, VarInt};
use rmstsc_wire::{Codecs, Feedback, Features, Hello, InputMessage, MAX_HELLO, MAX_INPUT, Message, StreamKind, WireError, agree, decode_all};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use super::frames::{self, FrameSetup};
use super::lock;
use crate::input::SessionInput;

/// How long after its logon a side waits for the other's hello before RDP carries everything.
pub(crate) const HELLO_WAIT: Duration = Duration::from_secs(5);
/// The input stream's priority: above every other stream.
pub(crate) const INPUT_PRIORITY: i32 = 100;
/// The hello's priority: above the session stream.
pub(crate) const HELLO_PRIORITY: i32 = 50;
/// The feedback stream's priority: below input, above everything else.
pub(crate) const FEEDBACK_PRIORITY: i32 = 90;
/// The close code for a broken message from the server (the same number the server uses).
const BROKEN_PROTOCOL: VarInt = VarInt::from_u32(20);

/// The input stream of the current connection, for the engine.
#[derive(Clone, Debug)]
pub(crate) struct StreamInput {
    connection: usize,
    tx: mpsc::UnboundedSender<Bytes>,
}

/// What the protocol beside RDP shares with the engine.
pub(crate) struct Media {
    offer_input: AtomicBool,
    /// Offer frames on streams when there is a sink for them (on by default; off, the picture
    /// stays in RDP's graphics channel inside the session stream, as in the plan's first stage).
    offer_frames: AtomicBool,
    reply_delay: Mutex<Duration>,
    /// Counts the engine's logons (each connection's first, a cookie resume).
    logons: watch::Sender<u64>,
    input: Mutex<Option<StreamInput>>,
    on_stream: AtomicU64,
    on_rdp: AtomicU64,
    /// With a graphics sink and a decoder: what showing frames from streams needs.
    frames: Mutex<Option<FrameSetup>>,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            offer_input: AtomicBool::new(true),
            offer_frames: AtomicBool::new(true),
            reply_delay: Mutex::new(Duration::ZERO),
            logons: watch::Sender::new(0),
            input: Mutex::new(None),
            on_stream: AtomicU64::new(0),
            on_rdp: AtomicU64::new(0),
            frames: Mutex::new(None),
        }
    }
}

impl Media {
    pub(crate) fn set_offer_input(&self, on: bool) {
        self.offer_input.store(on, Ordering::SeqCst);
    }

    pub(crate) fn set_offer_frames(&self, on: bool) {
        self.offer_frames.store(on, Ordering::SeqCst);
    }

    /// What this client offers in its hello, and the frame set-up when frames are offered.
    fn offer(&self) -> (Features, Codecs, Option<FrameSetup>) {
        let setup = lock(&self.frames).clone().filter(|_| self.offer_frames.load(Ordering::SeqCst));
        let mut features = if self.offer_input.load(Ordering::SeqCst) { Features::OWN_INPUT } else { Features::empty() };
        if setup.is_some() {
            features = features.with(Features::OWN_FRAMES);
        }
        let codecs = if setup.is_some() { Codecs::AVC420 } else { Codecs::empty() };
        (features, codecs, setup)
    }

    /// The client can show frames from streams: it offers them.
    pub(crate) fn set_frames(&self, setup: FrameSetup) {
        *lock(&self.frames) = Some(setup);
    }

    /// How many sink adapters IronRDP made so far: a new connection's comes after this.
    pub(crate) fn sinks_made(&self) -> u64 {
        lock(&self.frames).as_ref().map_or(0, |f| f.sinks.generation())
    }

    pub(crate) fn set_reply_delay(&self, delay: Duration) {
        *lock(&self.reply_delay) = delay;
    }

    /// The engine's connection logged on.
    pub(crate) fn logged_on(&self) {
        self.logons.send_modify(|n| *n += 1);
    }

    /// The input stream, while the current connection has one.
    pub(crate) fn input_stream(&self) -> Option<StreamInput> {
        lock(&self.input).clone()
    }

    pub(crate) fn input_on_stream(&self) -> bool {
        lock(&self.input).is_some()
    }

    pub(crate) fn counts(&self) -> (u64, u64) {
        (self.on_stream.load(Ordering::SeqCst), self.on_rdp.load(Ordering::SeqCst))
    }

    /// `events` went by RDP.
    pub(crate) fn sent_by_rdp(&self, events: usize) {
        self.on_rdp.fetch_add(events as u64, Ordering::SeqCst);
    }

    /// Sends `events` on `stream`; `false` when the stream is gone (they must go by RDP).
    pub(crate) fn send_on_stream(&self, stream: &StreamInput, events: &[FastPathInputEvent]) -> bool {
        let Some(messages) = encode_input(events) else {
            tracing::warn!(events = events.len(), "input events that cannot be encoded go by RDP");
            return false;
        };
        if messages.into_iter().any(|m| stream.tx.send(m).is_err()) {
            return false;
        }
        self.on_stream.fetch_add(events.len() as u64, Ordering::SeqCst);
        true
    }

    fn publish(&self, stream: StreamInput) {
        *lock(&self.input) = Some(stream);
    }

    /// The connection `id` is done with its input stream.
    fn clear(&self, id: usize) {
        let mut slot = lock(&self.input);
        if slot.as_ref().is_some_and(|s| s.connection == id) {
            *slot = None;
        }
    }
}

/// Fast-path events, encoded as IronRDP encodes them, in messages within [`MAX_INPUT`]; `None`
/// when one cannot be encoded.
fn encode_input(events: &[FastPathInputEvent]) -> Option<Vec<Bytes>> {
    let mut messages = Vec::new();
    let mut batch = BytesMut::new();
    for event in events {
        let encoded = ironrdp_pdu::encode_vec(event).ok()?;
        if !batch.is_empty() && batch.len() + encoded.len() > MAX_INPUT {
            messages.push(InputMessage { events: batch.split().freeze() }.to_bytes().freeze());
        }
        batch.extend_from_slice(&encoded);
    }
    if !batch.is_empty() {
        messages.push(InputMessage { events: batch.freeze() }.to_bytes().freeze());
    }
    Some(messages)
}

/// Why the exchange stopped early.
enum Stop {
    /// The connection went.
    Gone,
    /// The server sent something this protocol does not allow.
    Broken(WireError),
}

/// The protocol beside RDP on `connection`, until it ends (runs on the QUIC thread). Its sink
/// adapter is the first IronRDP makes after the first `sinks_made`.
pub(crate) async fn run(media: Arc<Media>, connection: Connection, sinks_made: u64) {
    let id = connection.stable_id();
    if let Err(Stop::Broken(error)) = exchange(&media, &connection, sinks_made).await {
        tracing::warn!(%error, "the server broke the protocol beside RDP; closing the connection");
        connection.close(BROKEN_PROTOCOL, b"broken protocol");
    }
    media.clear(id);
}

async fn exchange(media: &Media, connection: &Connection, sinks_made: u64) -> Result<(), Stop> {
    let mut logons = media.logons.subscribe();
    logons.mark_unchanged();
    let theirs = tokio::select! {
        hello = read_hello(connection) => hello?,
        () = async {
            if logons.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(HELLO_WAIT).await;
        } => {
            tracing::info!("no hello from the server within 5 s of the logon; RDP carries everything");
            return Ok(());
        }
    };
    let delay = *lock(&media.reply_delay);
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let (features, codecs, setup) = media.offer();
    let ours = Hello::ours(features, codecs);
    let mut send = connection.open_uni().await.map_err(|_| Stop::Gone)?;
    drop(send.set_priority(HELLO_PRIORITY));
    let mut bytes = BytesMut::from(&[StreamKind::Hello.byte()][..]);
    ours.encode(&mut bytes);
    send.write_all(&bytes).await.map_err(|_| Stop::Gone)?;
    drop(send.finish());
    let agreed = agree(&ours, &theirs);
    let own_input = agreed.features.contains(Features::OWN_INPUT);
    let own_frames = agreed.features.contains(Features::OWN_FRAMES) && agreed.codecs.contains(Codecs::AVC420);
    tracing::info!(version = agreed.version, own_input, own_frames, "hellos exchanged with the server");

    // Frames: the feedback stream, and the reader's thread.
    let mut feedback_out: Option<(quinn::SendStream, mpsc::UnboundedReceiver<Feedback>)> = None;
    let mut to_reader: Option<std::sync::mpsc::Sender<frames::Arrived>> = None;
    if let (true, Some(setup)) = (own_frames, setup) {
        let mut send = connection.open_uni().await.map_err(|_| Stop::Gone)?;
        drop(send.set_priority(FEEDBACK_PRIORITY));
        send.write_all(&[StreamKind::Feedback.byte()]).await.map_err(|_| Stop::Gone)?;
        let (frames_tx, frames_rx) = std::sync::mpsc::channel();
        let (feedback_tx, feedback_rx) = mpsc::unbounded_channel();
        if let Err(error) = frames::spawn_reader(setup, sinks_made, frames_rx, feedback_tx) {
            tracing::warn!(%error, "cannot start the frame reader");
            return Err(Stop::Gone);
        }
        feedback_out = Some((send, feedback_rx));
        to_reader = Some(frames_tx);
        tracing::info!("the server's frames come on streams of their own");
    }

    // Input.
    let mut input: Option<(quinn::SendStream, mpsc::UnboundedReceiver<Bytes>)> = None;
    if own_input {
        let mut send = connection.open_uni().await.map_err(|_| Stop::Gone)?;
        drop(send.set_priority(INPUT_PRIORITY));
        send.write_all(&[StreamKind::Input.byte()]).await.map_err(|_| Stop::Gone)?;
        let (tx, rx) = mpsc::unbounded_channel::<Bytes>();
        media.publish(StreamInput { connection: connection.stable_id(), tx });
        input = Some((send, rx));
        tracing::info!("the input stream is open: keyboard and mouse go on it from the next moment nothing is held");
    }
    if input.is_none() && feedback_out.is_none() {
        return Ok(());
    }

    let mut readers: JoinSet<Result<Option<frames::Arrived>, Stop>> = JoinSet::new();
    let mut message = BytesMut::new();
    loop {
        tokio::select! {
            item = next(input.as_mut().map(|(_, rx)| rx)), if input.is_some() => match item {
                Some(item) => {
                    if let Some((send, _)) = input.as_mut() {
                        send.write_all(&item).await.map_err(|_| Stop::Gone)?;
                    }
                }
                None => input = None,
            },
            report = next(feedback_out.as_mut().map(|(_, rx)| rx)), if feedback_out.is_some() => match report {
                Some(report) => {
                    if let Some((send, _)) = feedback_out.as_mut() {
                        report.encode(&mut message);
                        send.write_all(&message.split()).await.map_err(|_| Stop::Gone)?;
                    }
                }
                // The reader's thread ended.
                None => feedback_out = None,
            },
            stream = connection.accept_uni(), if to_reader.is_some() => {
                let mut recv = stream.map_err(|_| Stop::Gone)?;
                readers.spawn(async move {
                    let mut kind = [0u8; 1];
                    if recv.read_exact(&mut kind).await.is_err() {
                        return Ok(None);
                    }
                    if StreamKind::from_byte(kind[0]).map_err(Stop::Broken)? != StreamKind::Frame {
                        return Err(Stop::Broken(WireError::Malformed { what: "a stream from the server that is no frame" }));
                    }
                    frames::read_frame(recv).await.map_err(Stop::Broken)
                });
            }
            Some(done) = readers.join_next() => {
                if let Ok(read) = done
                    && let Some(frame) = read?
                    && let Some(tx) = &to_reader
                    && tx.send(frame).is_err()
                {
                    to_reader = None;
                }
            }
            _ = connection.closed() => return Err(Stop::Gone),
        }
        if input.is_none() && feedback_out.is_none() {
            return Ok(());
        }
    }
}

/// The next item of `rx`; without one, never.
async fn next<T>(rx: Option<&mut mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The server's hello: the first stream it opens must be one.
async fn read_hello(connection: &Connection) -> Result<Hello, Stop> {
    let mut recv = connection.accept_uni().await.map_err(|_| Stop::Gone)?;
    let mut kind = [0u8; 1];
    recv.read_exact(&mut kind).await.map_err(|_| Stop::Gone)?;
    if StreamKind::from_byte(kind[0]).map_err(Stop::Broken)? != StreamKind::Hello {
        return Err(Stop::Broken(WireError::Malformed { what: "a first stream that is no hello" }));
    }
    let body = match recv.read_to_end(MAX_HELLO).await {
        Ok(body) => body,
        Err(quinn::ReadToEndError::TooLong) => {
            return Err(Stop::Broken(WireError::Oversized { what: "a hello", size: MAX_HELLO + 1, limit: MAX_HELLO }));
        }
        Err(_) => return Err(Stop::Gone),
    };
    match decode_all::<Hello>(&body).map_err(Stop::Broken)?.as_slice() {
        [hello] => Ok(*hello),
        _ => Err(Stop::Broken(WireError::Malformed { what: "a hello stream without exactly one hello" })),
    }
}

/// How many items wait for IronRDP's thread behind the router.
const TO_RDP: usize = 1024;

/// Routes the session's input (run on the caller's runtime): keyboard and mouse on the input
/// stream when [`InputSwitch`] says so, everything else, in order, to the returned receiver for
/// IronRDP.
pub(crate) fn route_input(media: Arc<Media>, mut input: mpsc::Receiver<SessionInput>) -> mpsc::Receiver<SessionInput> {
    let (to_rdp, rdp) = mpsc::channel(TO_RDP);
    let mut logons = media.logons.subscribe();
    tokio::spawn(async move {
        let mut switch = InputSwitch::default();
        while let Some(item) = input.recv().await {
            if logons.has_changed().unwrap_or(false) {
                logons.mark_unchanged();
                switch.logged_on();
            }
            if let SessionInput::FastPath(events) = &item {
                let stream = switch.route(media.input_stream());
                switch.note(events);
                if let Some(stream) = stream {
                    if media.send_on_stream(&stream, events) {
                        continue;
                    }
                    switch.stream_failed();
                }
                media.sent_by_rdp(events.len());
            }
            if to_rdp.send(item).await.is_err() {
                return;
            }
        }
    });
    rdp
}

/// A key or button held down, as the client sent it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Held {
    Key { code: u8, extended: bool },
    Unicode(u16),
    Button(u16),
    ExtraButton(u16),
    RelativeButton(u16),
}

/// Which path the client's input takes: RDP until the input stream is open and nothing is held,
/// then the stream for the rest of that connection. Pure apart from the stream it is given.
#[derive(Default)]
pub(crate) struct InputSwitch {
    held: HashSet<Held>,
    on: Option<StreamInput>,
}

impl InputSwitch {
    /// The stream the next batch goes on, given the one the connection has now; `None`: RDP.
    pub(crate) fn route(&mut self, available: Option<StreamInput>) -> Option<StreamInput> {
        let same = matches!((&self.on, &available), (Some(on), Some(av)) if on.connection == av.connection);
        if !same {
            self.on = if self.held.is_empty() { available } else { None };
        }
        self.on.clone()
    }

    /// The stream failed: RDP from now on, until it is offered again.
    pub(crate) fn stream_failed(&mut self) {
        self.on = None;
    }

    /// A new logon: the server holds nothing for this client.
    pub(crate) fn logged_on(&mut self) {
        self.held.clear();
        self.on = None;
    }

    /// Notes what `events` press and release.
    pub(crate) fn note(&mut self, events: &[FastPathInputEvent]) {
        for event in events {
            let (held, down) = match event {
                FastPathInputEvent::KeyboardEvent(flags, code) => {
                    (Held::Key { code: *code, extended: flags.contains(KeyboardFlags::EXTENDED) }, !flags.contains(KeyboardFlags::RELEASE))
                }
                FastPathInputEvent::UnicodeKeyboardEvent(flags, unit) => (Held::Unicode(*unit), !flags.contains(KeyboardFlags::RELEASE)),
                FastPathInputEvent::MouseEvent(pdu) => {
                    if pdu.flags.intersects(PointerFlags::VERTICAL_WHEEL | PointerFlags::HORIZONTAL_WHEEL) {
                        continue;
                    }
                    let buttons = pdu.flags & (PointerFlags::LEFT_BUTTON | PointerFlags::RIGHT_BUTTON | PointerFlags::MIDDLE_BUTTON_OR_WHEEL);
                    if buttons.is_empty() {
                        continue;
                    }
                    (Held::Button(buttons.bits()), pdu.flags.contains(PointerFlags::DOWN))
                }
                FastPathInputEvent::MouseEventEx(pdu) => {
                    let buttons = pdu.flags & (PointerXFlags::BUTTON1 | PointerXFlags::BUTTON2);
                    if buttons.is_empty() {
                        continue;
                    }
                    (Held::ExtraButton(buttons.bits()), pdu.flags.contains(PointerXFlags::DOWN))
                }
                FastPathInputEvent::MouseEventRel(pdu) => {
                    let buttons = pdu.flags
                        & (PointerRelFlags::BUTTON1
                            | PointerRelFlags::BUTTON2
                            | PointerRelFlags::BUTTON3
                            | PointerRelFlags::XBUTTON1
                            | PointerRelFlags::XBUTTON2);
                    if buttons.is_empty() {
                        continue;
                    }
                    (Held::RelativeButton(buttons.bits()), pdu.flags.contains(PointerRelFlags::DOWN))
                }
                FastPathInputEvent::QoeEvent(_) | FastPathInputEvent::SyncEvent(_) => continue,
            };
            if down {
                self.held.insert(held);
            } else {
                self.held.remove(&held);
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ironrdp_pdu::input::MousePdu;

    fn stream(connection: usize) -> (StreamInput, mpsc::UnboundedReceiver<Bytes>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (StreamInput { connection, tx }, rx)
    }

    fn key(code: u8, down: bool) -> FastPathInputEvent {
        FastPathInputEvent::KeyboardEvent(if down { KeyboardFlags::empty() } else { KeyboardFlags::RELEASE }, code)
    }

    fn left(down: bool) -> FastPathInputEvent {
        let flags = if down { PointerFlags::LEFT_BUTTON | PointerFlags::DOWN } else { PointerFlags::LEFT_BUTTON };
        FastPathInputEvent::MouseEvent(MousePdu { flags, number_of_wheel_rotation_units: 0, x_position: 1, y_position: 2 })
    }

    #[test]
    fn the_switch_waits_until_nothing_is_held() {
        let mut switch = InputSwitch::default();
        let (s, _rx) = stream(1);
        assert!(switch.route(None).is_none());
        switch.note(&[key(0x1E, true)]);
        assert!(switch.route(Some(s.clone())).is_none(), "a key is held");
        switch.note(&[left(true)]);
        switch.note(&[key(0x1E, false)]);
        assert!(switch.route(Some(s.clone())).is_none(), "the button is held");
        switch.note(&[left(false)]);
        assert_eq!(switch.route(Some(s.clone())).unwrap().connection, 1);
        // Once on the stream, a held key does not move it back.
        switch.note(&[key(0x30, true)]);
        assert_eq!(switch.route(Some(s.clone())).unwrap().connection, 1);
        // Another connection's stream is not this one's: RDP until nothing is held.
        let (other, _rx2) = stream(2);
        assert!(switch.route(Some(other.clone())).is_none());
        switch.logged_on();
        assert_eq!(switch.route(Some(other)).unwrap().connection, 2, "a new logon holds nothing");
        assert!(switch.route(None).is_none(), "the stream went");
    }

    fn frame_setup() -> FrameSetup {
        FrameSetup { decoders: ironrdp_client::h264::H264DecoderFactory::new(|| None), sinks: frames::SinkSlot::default() }
    }

    #[test]
    fn frames_are_offered_with_a_sink_unless_turned_off() {
        let media = Media::default();
        let (features, codecs, setup) = media.offer();
        assert!(!features.contains(Features::OWN_FRAMES) && codecs == Codecs::empty() && setup.is_none(), "no sink, no frames");
        media.set_frames(frame_setup());
        let (features, codecs, setup) = media.offer();
        assert!(features.contains(Features::OWN_FRAMES) && codecs.contains(Codecs::AVC420) && setup.is_some());
        assert!(features.contains(Features::OWN_INPUT));
        media.set_offer_frames(false);
        let (features, codecs, setup) = media.offer();
        assert!(!features.contains(Features::OWN_FRAMES), "turned off: not offered");
        assert!(codecs == Codecs::empty() && setup.is_none(), "and no reader is set up");
        assert!(features.contains(Features::OWN_INPUT), "input is a choice of its own");
    }

    #[test]
    fn a_wheel_turn_holds_nothing() {
        let mut switch = InputSwitch::default();
        let wheel = PointerFlags::VERTICAL_WHEEL | PointerFlags::MIDDLE_BUTTON_OR_WHEEL | PointerFlags::DOWN;
        switch.note(&[FastPathInputEvent::MouseEvent(MousePdu { flags: wheel, number_of_wheel_rotation_units: 120, x_position: 0, y_position: 0 })]);
        let (s, _rx) = stream(1);
        assert!(switch.route(Some(s)).is_some());
    }

    #[test]
    fn events_are_encoded_as_ironrdp_encodes_them_within_the_limit() {
        let events: Vec<_> = (0..1000u16).map(|i| key((i % 100) as u8, i % 2 == 0)).collect();
        let messages = encode_input(&events).unwrap();
        assert!(messages.len() > 1, "split into messages");
        let mut all = BytesMut::new();
        for m in &messages {
            all.extend_from_slice(m);
        }
        let decoded = decode_all::<InputMessage>(&all).unwrap();
        let mut bytes = Vec::new();
        for m in decoded {
            assert!(m.events.len() <= MAX_INPUT);
            bytes.extend_from_slice(&m.events);
        }
        let mut cursor = ironrdp_pdu::ReadCursor::new(&bytes);
        let mut back = Vec::new();
        while !cursor.is_empty() {
            back.push(ironrdp_pdu::decode_cursor::<FastPathInputEvent>(&mut cursor).unwrap());
        }
        assert_eq!(back, events);
    }
}
