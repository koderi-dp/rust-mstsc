//! The protocol beside RDP on the server's side (plan 7, "The protocol beside RDP"), from the
//! logon of a QUIC connection until it ends: the hellos, and the client's input stream.
//!
//! Once the logon is accepted the connection may open unidirectional streams (before it, any
//! stream but the session stream closes it). The server sends its hello at once; the client
//! answers with its own. A client whose hello does not come within [`HELLO_WAIT`] gets RDP for
//! everything (from task 9 this decides the picture's path; input is read on whichever path the
//! client sends it, and the client sends each event on exactly one).
//!
//! When both hellos offer it, the client opens the input stream: its fast-path input events are
//! decoded with `ironrdp-pdu` and given to the same input handler RDP's input reaches, while this
//! connection carries the session. Anything this protocol does not allow (a malformed or
//! oversized message, a second hello, an input stream the hellos did not agree on, a stream of a
//! kind not in use, a bidirectional stream) closes the connection with
//! [`CloseCode::BrokenProtocol`].
//!
//! When both hellos offer own frames, the capture thread's frames go on streams of their own
//! (`carrier::StreamCarrier`): this side opens one per frame and writes it, resets the ones still
//! in flight when the carrier gives them up, reads the connection's figures for the carrier, and
//! reads the client's feedback stream, whose reports and key frame requests reach the carrier.
//!
//! Nothing here logs what was typed: only kinds, sizes and counts.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::BytesMut;
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use rmstsc_wire::{
    Agreement, Codecs, Feedback, Features, Hello, InputMessage, MAX_HELLO, MAX_INPUT, Message, StreamKind, WireError, agree, decode_all,
    end_of_stream,
};
use tokio::task::JoinSet;
use tracing::{debug, info};

use super::{CloseCode, LinkState, Shared};
use crate::carrier::{GIVEN_UP, OwnFrames, Outgoing};
use crate::stats::ServerStats;

/// How long after its own hello the server waits for the client's.
pub(crate) const HELLO_WAIT: Duration = Duration::from_secs(5);
/// The hello's priority: above the session stream.
const HELLO_PRIORITY: i32 = 50;
/// A frame stream's priority: the session stream's, so a large file and the picture share.
const FRAME_PRIORITY: i32 = 0;
/// How often the connection's figures are read for the frame carrier.
const PATH_POLL: Duration = Duration::from_millis(10);
/// Unidirectional streams a logged-on client may have open at once: its hello, its input, its
/// feedback (task 9) and one more.
const UNI_STREAMS_AFTER_LOGON: u32 = 4;

/// Why the exchange stopped.
enum Stop {
    /// The connection went.
    Gone,
    /// The client broke the protocol.
    Broken(WireError),
}

fn broken(what: &'static str) -> Stop {
    Stop::Broken(WireError::Malformed { what })
}

/// What a task reading one of the client's streams found.
enum Read {
    /// A new stream of this kind.
    Kind(StreamKind, quinn::RecvStream),
    Hello(Hello),
    /// A stream ended in order.
    Done,
}

/// The protocol beside RDP on a logged-on `connection`, until it ends.
pub(super) async fn run(connection: quinn::Connection, peer: SocketAddr, link: Arc<LinkState>, shared: Arc<Shared>) {
    if let Err(Stop::Broken(error)) = exchange(&connection, &link, &shared).await {
        ServerStats::bump(&shared.stats.quic_protocol_errors);
        info!(%peer, %error, "closing a QUIC connection that broke the protocol beside RDP");
        link.close_with(CloseCode::BrokenProtocol);
        connection.close(CloseCode::BrokenProtocol.varint(), CloseCode::BrokenProtocol.reason().as_bytes());
    }
}

async fn exchange(connection: &quinn::Connection, link: &Arc<LinkState>, shared: &Arc<Shared>) -> Result<(), Stop> {
    connection.set_max_concurrent_uni_streams(quinn::VarInt::from_u32(UNI_STREAMS_AFTER_LOGON));
    let ours = Hello::ours(Features::OWN_INPUT.with(Features::OWN_FRAMES), Codecs::AVC420);
    let mut send = connection.open_uni().await.map_err(|_| Stop::Gone)?;
    drop(send.set_priority(HELLO_PRIORITY));
    let mut bytes = BytesMut::from(&[StreamKind::Hello.byte()][..]);
    ours.encode(&mut bytes);
    send.write_all(&bytes).await.map_err(|_| Stop::Gone)?;
    drop(send.finish());
    ServerStats::bump(&shared.stats.quic_hellos_sent);
    let sent = tokio::time::Instant::now();

    let mut readers: JoinSet<Result<Read, Stop>> = JoinSet::new();
    let mut agreed: Option<Agreement> = None;
    let mut waiting_input: Option<quinn::RecvStream> = None;
    let mut input_open = false;
    let mut feedback_open = false;
    let mut waiting_feedback: Option<quinn::RecvStream> = None;
    let mut missing_noted = false;
    loop {
        tokio::select! {
            stream = connection.accept_uni() => {
                let Ok(recv) = stream else { return Err(Stop::Gone) };
                readers.spawn(kind_of(recv));
            }
            stream = connection.accept_bi() => {
                return match stream {
                    Ok(_) => Err(broken("a bidirectional stream after the logon")),
                    Err(_) => Err(Stop::Gone),
                };
            }
            Some(done) = readers.join_next() => {
                let Ok(read) = done else { continue };
                match read? {
                    Read::Done => {}
                    Read::Kind(StreamKind::Hello, recv) => {
                        if agreed.is_some() {
                            return Err(broken("a second hello"));
                        }
                        readers.spawn(read_hello(recv));
                    }
                    Read::Hello(theirs) => {
                        if agreed.is_some() {
                            return Err(broken("a second hello"));
                        }
                        let agreement = agree(&ours, &theirs);
                        ServerStats::bump(&shared.stats.quic_hellos_received);
                        let own_input = agreement.features.contains(Features::OWN_INPUT);
                        let late = sent.elapsed() > HELLO_WAIT;
                        let frames = own_frames(agreement);
                        info!(tag = link.tag, version = agreement.version, own_input, own_frames = frames, late, "hellos exchanged with the client");
                        agreed = Some(agreement);
                        if own_frames(agreement) {
                            start_frames(connection, link, shared);
                        }
                        if let Some(recv) = waiting_input.take() {
                            start_input(recv, agreement, &mut input_open, &mut readers, link, shared)?;
                        }
                        if let Some(recv) = waiting_feedback.take() {
                            start_feedback(recv, agreement, &mut feedback_open, &mut readers, link, shared)?;
                        }
                    }
                    Read::Kind(StreamKind::Input, recv) => match agreed {
                        Some(agreement) => start_input(recv, agreement, &mut input_open, &mut readers, link, shared)?,
                        // Its bytes may come before the hello's.
                        None if waiting_input.is_none() && !input_open => waiting_input = Some(recv),
                        None => return Err(broken("a second input stream")),
                    },
                    Read::Kind(StreamKind::Feedback, recv) => match agreed {
                        Some(agreement) => start_feedback(recv, agreement, &mut feedback_open, &mut readers, link, shared)?,
                        None if waiting_feedback.is_none() && !feedback_open => waiting_feedback = Some(recv),
                        None => return Err(broken("a second feedback stream")),
                    },
                    Read::Kind(StreamKind::Frame, _) => return Err(broken("a frame stream from the client")),
                }
            }
            () = tokio::time::sleep_until(sent + HELLO_WAIT), if agreed.is_none() && !missing_noted => {
                missing_noted = true;
                ServerStats::bump(&shared.stats.quic_hellos_missing);
                info!(tag = link.tag, "no hello from the client within 5 s; RDP carries everything");
            }
            _ = connection.closed() => return Err(Stop::Gone),
        }
    }
}

/// The input stream, if the hellos agreed on it and it is the first.
fn start_input(
    recv: quinn::RecvStream,
    agreement: Agreement,
    input_open: &mut bool,
    readers: &mut JoinSet<Result<Read, Stop>>,
    link: &Arc<LinkState>,
    shared: &Arc<Shared>,
) -> Result<(), Stop> {
    if !agreement.features.contains(Features::OWN_INPUT) {
        return Err(broken("an input stream the hellos did not agree on"));
    }
    if *input_open {
        return Err(broken("a second input stream"));
    }
    *input_open = true;
    ServerStats::bump(&shared.stats.quic_input_streams);
    info!(tag = link.tag, "the client's keyboard and mouse come on the input stream");
    readers.spawn(read_input(recv, link.tag, shared.clone()));
    Ok(())
}

/// Whether the hellos agree on frames on streams of their own.
fn own_frames(agreement: Agreement) -> bool {
    agreement.features.contains(Features::OWN_FRAMES) && agreement.codecs.contains(Codecs::AVC420)
}

/// Frames go on streams from now on: the capture thread finds them through the connection's
/// frame link, and each frame it hands over is written here on a stream of its own. A stream is
/// kept until the client has received it whole; when the carrier gives up the frames (they went
/// stale), every stream still kept is reset. The connection's congestion window, round trip (and
/// its lowest), lost packets and the time of the client's last packet are read for the carrier
/// every [`PATH_POLL`].
fn start_frames(connection: &quinn::Connection, link: &Arc<LinkState>, shared: &Arc<Shared>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Outgoing>();
    let own = OwnFrames::new(tx, shared.stats.clone());
    let path = own.path();
    let first = connection.stats().path;
    path.update(first.cwnd, connection.rtt());
    path.update_loss(first.min_rtt, first.lost_packets);
    path.heard(std::time::Instant::now());
    link.frames().set_own(own);
    info!(tag = link.tag, "the screen's frames go on streams of their own");
    let watched = connection.clone();
    drop(tokio::spawn(async move {
        let mut tick = tokio::time::interval(PATH_POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut datagrams = watched.stats().udp_rx.datagrams;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = watched.closed() => return,
            }
            let stats = watched.stats();
            if stats.udp_rx.datagrams != datagrams {
                datagrams = stats.udp_rx.datagrams;
                path.heard(std::time::Instant::now());
            }
            path.update(stats.path.cwnd, stats.path.rtt);
            path.update_loss(stats.path.min_rtt, stats.path.lost_packets);
        }
    }));
    let connection = connection.clone();
    let stats = shared.stats.clone();
    let tag = link.tag;
    drop(tokio::spawn(async move {
        // Counts the times the frames were given up; a stream resets when it changes.
        let (given_up, _) = tokio::sync::watch::channel(0u64);
        while let Some(item) = rx.recv().await {
            let bytes = match item {
                Outgoing::Frame(bytes) => bytes,
                Outgoing::GiveUp => {
                    debug!(tag, "the frames in flight went stale: their streams are reset");
                    given_up.send_modify(|count| *count += 1);
                    continue;
                }
            };
            let Ok(mut send) = connection.open_uni().await else { return };
            drop(send.set_priority(FRAME_PRIORITY));
            let length = bytes.len();
            let mut later = given_up.subscribe();
            let stats_here = stats.clone();
            drop(tokio::spawn(async move {
                let reset = tokio::select! {
                    () = async {
                        if send.write_all(&bytes).await.is_ok() && send.finish().is_ok() {
                            drop(send.stopped().await);
                        }
                    } => false,
                    changed = later.changed() => changed.is_ok(),
                };
                if reset && send.reset(quinn::VarInt::from_u32(GIVEN_UP)).is_ok() {
                    ServerStats::bump(&stats_here.stream_frames_reset);
                }
            }));
            ServerStats::bump(&stats.h264_stream_frames);
            stats.h264_stream_bytes.fetch_add(length as u64, Ordering::Relaxed);
        }
    }));
}

/// The feedback stream, if the hellos agreed on own frames and it is the first.
fn start_feedback(
    recv: quinn::RecvStream,
    agreement: Agreement,
    feedback_open: &mut bool,
    readers: &mut JoinSet<Result<Read, Stop>>,
    link: &Arc<LinkState>,
    shared: &Arc<Shared>,
) -> Result<(), Stop> {
    if !own_frames(agreement) {
        return Err(broken("a feedback stream the hellos did not agree on"));
    }
    if *feedback_open {
        return Err(broken("a second feedback stream"));
    }
    *feedback_open = true;
    ServerStats::bump(&shared.stats.quic_feedback_streams);
    debug!(tag = link.tag, "the client's feedback stream is open");
    readers.spawn(read_feedback(recv, link.clone(), shared.clone()));
    Ok(())
}

/// The feedback stream until it ends: each report and key frame request to the frame carrier.
async fn read_feedback(mut recv: quinn::RecvStream, link: Arc<LinkState>, shared: Arc<Shared>) -> Result<Read, Stop> {
    let mut buffer = BytesMut::new();
    loop {
        let chunk = match recv.read_chunk(64 * 1024, true).await {
            Ok(Some(chunk)) => chunk.bytes,
            Ok(None) => {
                end_of_stream::<Feedback>(&buffer).map_err(Stop::Broken)?;
                return Ok(Read::Done);
            }
            Err(_) => return Err(Stop::Gone),
        };
        buffer.extend_from_slice(&chunk);
        while let Some(message) = Feedback::decode(&mut buffer).map_err(Stop::Broken)? {
            // Before the frames are agreed nothing is reported; such a report is dropped.
            let Some(own) = link.frames().own() else { continue };
            let reports = own.reports();
            let Ok(mut reports) = reports.lock() else { continue };
            match message {
                Feedback::Frame(report) => {
                    ServerStats::bump(if report.shown { &shared.stats.stream_frames_shown } else { &shared.stats.stream_frames_dropped });
                    reports.report(report);
                }
                Feedback::KeyFrameNeeded => {
                    ServerStats::bump(&shared.stats.stream_key_frames_asked);
                    debug!(tag = link.tag, "the client asks for a key frame");
                    reports.key_wanted();
                }
            }
        }
    }
}

/// A stream's first byte: its kind.
async fn kind_of(mut recv: quinn::RecvStream) -> Result<Read, Stop> {
    let mut kind = [0u8; 1];
    recv.read_exact(&mut kind).await.map_err(|_| Stop::Gone)?;
    let kind = StreamKind::from_byte(kind[0]).map_err(Stop::Broken)?;
    debug!(?kind, "a stream from the client");
    Ok(Read::Kind(kind, recv))
}

/// The rest of a hello stream: exactly one hello.
async fn read_hello(mut recv: quinn::RecvStream) -> Result<Read, Stop> {
    let body = match recv.read_to_end(MAX_HELLO).await {
        Ok(body) => body,
        Err(quinn::ReadToEndError::TooLong) => return Err(Stop::Broken(WireError::Oversized { what: "a hello", size: MAX_HELLO + 1, limit: MAX_HELLO })),
        Err(_) => return Err(Stop::Gone),
    };
    match decode_all::<Hello>(&body).map_err(Stop::Broken)?.as_slice() {
        [hello] => Ok(Read::Hello(*hello)),
        _ => Err(broken("a hello stream without exactly one hello")),
    }
}

/// The input stream until it ends: each message's events to the input handler, in order.
async fn read_input(mut recv: quinn::RecvStream, tag: u64, shared: Arc<Shared>) -> Result<Read, Stop> {
    let mut buffer = BytesMut::new();
    loop {
        let chunk = match recv.read_chunk(4 * MAX_INPUT, true).await {
            Ok(Some(chunk)) => chunk.bytes,
            Ok(None) => {
                end_of_stream::<InputMessage>(&buffer).map_err(Stop::Broken)?;
                return Ok(Read::Done);
            }
            Err(_) => return Err(Stop::Gone),
        };
        buffer.extend_from_slice(&chunk);
        while let Some(message) = InputMessage::decode(&mut buffer).map_err(Stop::Broken)? {
            let events = decode_events(&message.events).map_err(Stop::Broken)?;
            shared.stats.stream_input_events.fetch_add(events.len() as u64, Ordering::Relaxed);
            shared.connections.stream_input(tag, events);
        }
    }
}

/// The fast-path input events of one message, all of them.
fn decode_events(bytes: &[u8]) -> Result<Vec<FastPathInputEvent>, WireError> {
    let mut cursor = ironrdp_pdu::ReadCursor::new(bytes);
    let mut events = Vec::new();
    while !cursor.is_empty() {
        let event = ironrdp_pdu::decode_cursor::<FastPathInputEvent>(&mut cursor).map_err(|_| WireError::Malformed { what: "a fast-path input event" })?;
        events.push(event);
    }
    Ok(events)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ironrdp_pdu::input::fast_path::KeyboardFlags;

    #[test]
    fn a_message_holds_whole_events_or_is_malformed() {
        let events = [FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1E), FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, 0xE9)];
        let mut bytes = Vec::new();
        for e in &events {
            bytes.extend(ironrdp_pdu::encode_vec(e).unwrap());
        }
        assert_eq!(decode_events(&bytes).unwrap(), events);
        assert!(decode_events(&bytes[..bytes.len() - 1]).is_err(), "an event cut off");
        assert!(decode_events(&[0xFF]).is_err(), "no such event");
    }
}
