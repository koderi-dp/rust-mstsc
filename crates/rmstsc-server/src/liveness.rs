//! Noticing a client that is gone or stuck, and ending its session (plan 5 task 6).
//!
//! Each mechanism catches what it can honestly see, and no more:
//!
//! - **TCP keepalive and a bound on unacknowledged data** on every accepted socket ([`LIVENESS`],
//!   the same settings as our client's, set through `rmstsc_platform::apply_liveness`). The OS
//!   ends a connection whose peer stopped answering at the TCP level: a client machine that lost
//!   power or its network, a cable pulled, a NAT entry dropped. Idle, that takes 5 s plus 5 probes
//!   1 s apart (10 s); with data in flight, 15 s of no acknowledgement. It cannot see a client
//!   whose OS still answers while the program is stuck, nor anything behind a proxy whose own
//!   kernel answers for the client. On Linux the bound (`TCP_USER_TIMEOUT`) also ends a connection
//!   whose receive window stayed closed for it, although the client's OS answers the window
//!   probes: a client that stopped reading is then ended by the OS, about 15 s after its window
//!   closed, before the stall watch below (which starts only when the send buffer is full) runs
//!   out. Windows' bound does not cover a closed window. Either way the OS's timeout is counted
//!   (`connections_timed_out_by_the_os`).
//! - **A write that makes no progress** for [`STALL_LIMIT`] ends the connection
//!   ([`GuardedStream`]). That is a client whose OS is alive but whose program stopped reading:
//!   its receive window stays closed, which TCP itself waits out for ever where nothing bounds it
//!   (its probes of a closed window are answered). It cannot see a client that reads but stopped doing anything else; an
//!   idle user looks the same.
//! - **Graphics frames that are not acknowledged**: the client's acknowledgement window full for
//!   [`STALL_LIMIT`] ends the session (`gfx::H264Stream`). That is a client that reads but whose
//!   graphics pipeline stopped, and graphics lost on the UDP side channel. It cannot see a stuck
//!   client while the screen is still (no frame is sent, so none is missing).
//!
//! A connection inside QUIC (plan 7) has none of the first three: no TCP, no bound on a write, and
//! the graphics rule does not apply. Its rule is a **stall** (`quic`): no packet from the client
//! for 3 s stops encoding and lets go of every key and button the client held, the session is
//! kept, and the connection's idle time (75 s) ends it. In Windows sessions the grace period of a
//! dropped link is counted from the moment the stall began.
//!
//! The RDP heartbeat the server also sends (when the client asks for it) goes one way: it lets
//! the client notice a dead server, and the server learns nothing from it.
//!
//! Ending a session goes through the connection's [`KillSwitch`]: the connection's reads and
//! writes fail from then on, wherever IronRDP is waiting, so the session ends even when its
//! writes are stuck (IronRDP's own disconnect events are only read while nothing waits to be
//! written).

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use rmstsc_platform::Liveness;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep};

use crate::stats::ServerStats;

/// The socket settings: an idle connection is probed after 5 s and dropped after 5 unanswered
/// probes 1 s apart; data that stays unacknowledged for 15 s drops it. The client's settings
/// (`rmstsc-session`), so both ends notice a dead link in the same time.
pub const LIVENESS: Liveness = Liveness {
    idle: Duration::from_secs(5),
    probe_interval: Duration::from_secs(1),
    probes: 5,
    unacked_limit: Duration::from_secs(15),
};

/// How long a write may make no progress, and the client's graphics acknowledgement window may
/// stay full, before the session is ended.
pub const STALL_LIMIT: Duration = Duration::from_secs(15);

/// Why a session was ended by the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// Nothing written to the client for [`STALL_LIMIT`]: it stopped reading.
    WriteStalled,
    /// No graphics frame acknowledged for [`STALL_LIMIT`] while the window was full.
    FramesUnacknowledged,
    /// The server's service ended it: the account its client logged on as no longer owns the
    /// session the service serves (see `service`).
    ByService,
}

impl Ended {
    fn error(self) -> io::Error {
        match self {
            Self::WriteStalled => io::Error::new(io::ErrorKind::TimedOut, "the client stopped reading"),
            Self::FramesUnacknowledged => {
                io::Error::new(io::ErrorKind::ConnectionAborted, "the client stopped acknowledging graphics frames")
            }
            Self::ByService => io::Error::new(io::ErrorKind::ConnectionAborted, "the service ended the session"),
        }
    }
}

#[derive(Default)]
struct KillState {
    ended: Option<Ended>,
    /// The reason the client was told its session ends (see `SessionEnder::end_current_with`).
    told: Option<crate::EndReason>,
    /// Another client's logon took the session over (see [`Connections::replaced_by_a_logon`]).
    replaced: bool,
    /// The OS ended the connection with a timeout (counted once).
    timed_out: bool,
    /// A connection inside QUIC: its own rules notice a silent client.
    quic: bool,
    /// Since when its client has been silent (the stall), if it is.
    stalled_since: Option<std::time::Instant>,
    read: Option<Waker>,
    write: Option<Waker>,
}

/// Ends one connection from outside: once killed, its reads and writes fail.
pub(crate) struct KillSwitch {
    state: Mutex<KillState>,
    stats: Arc<ServerStats>,
}

impl KillSwitch {
    pub fn new(stats: Arc<ServerStats>) -> Self {
        Self { state: Mutex::new(KillState::default()), stats }
    }

    /// Ends the connection for `why` (the first reason counts) and wakes whatever waits on it.
    pub fn kill(&self, why: Ended) {
        let (read, write) = {
            let Ok(mut state) = self.state.lock() else { return };
            if state.ended.is_some() {
                return;
            }
            state.ended = Some(why);
            (state.read.take(), state.write.take())
        };
        ServerStats::bump(match why {
            Ended::WriteStalled => &self.stats.connections_ended_write_stalled,
            Ended::FramesUnacknowledged => &self.stats.sessions_ended_frames_unacknowledged,
            Ended::ByService => &self.stats.sessions_ended_by_service,
        });
        read.into_iter().chain(write).for_each(Waker::wake);
    }

    /// A read or write failed with a timeout: the OS ended the connection (its bound on
    /// unacknowledged data or on a closed window, or keepalive). Counted once per connection, and
    /// not when the connection was already ended here.
    fn os_timed_out(&self) {
        let Ok(mut state) = self.state.lock() else { return };
        if state.ended.is_some() || state.timed_out {
            return;
        }
        state.timed_out = true;
        ServerStats::bump(&self.stats.connections_timed_out_by_the_os);
    }

    /// The connection runs inside QUIC: the rules for TCP and for unacknowledged frames do not
    /// apply to it.
    pub fn mark_quic(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.quic = true;
        }
    }

    pub fn is_quic(&self) -> bool {
        self.state.lock().is_ok_and(|s| s.quic)
    }

    /// Its client went silent at `since` (`None`: it is heard again).
    pub fn set_stalled(&self, since: Option<std::time::Instant>) {
        if let Ok(mut state) = self.state.lock() {
            state.stalled_since = since;
        }
    }

    /// Whether its client is silent now: nothing is encoded for it.
    pub fn stalled(&self) -> bool {
        self.state.lock().is_ok_and(|s| s.stalled_since.is_some())
    }

    /// Why the connection was ended, if it was.
    pub fn ended(&self) -> Option<Ended> {
        self.state.lock().ok().and_then(|s| s.ended)
    }

    /// Notes the reason the client is being told its session ends (the first counts), for a
    /// transport that can carry it once more when it closes (a QUIC connection's close code).
    pub fn told(&self, reason: crate::EndReason) {
        if let Ok(mut state) = self.state.lock() {
            state.told.get_or_insert(reason);
        }
    }

    /// The reason the client was told, if any.
    pub fn told_reason(&self) -> Option<crate::EndReason> {
        self.state.lock().ok().and_then(|s| s.told)
    }

    /// Another client's logon took its session over.
    pub fn mark_replaced(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.replaced = true;
        }
    }

    pub fn replaced(&self) -> bool {
        self.state.lock().is_ok_and(|s| s.replaced)
    }

    /// The error to fail with when killed; otherwise remembers who to wake.
    fn check(&self, cx: &Context<'_>, write: bool) -> Option<io::Error> {
        let Ok(mut state) = self.state.lock() else {
            return Some(io::Error::other("kill switch poisoned"));
        };
        if let Some(why) = state.ended {
            return Some(why.error());
        }
        let slot = if write { &mut state.write } else { &mut state.read };
        if !slot.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
            *slot = Some(cx.waker().clone());
        }
        None
    }
}

/// A connection's stream with its [`KillSwitch`], ending the connection when a write makes no
/// progress for the stall limit.
pub struct GuardedStream<S> {
    inner: S,
    kill: Arc<KillSwitch>,
    /// `None`: a write may wait as long as the transport lets it (a QUIC connection, whose own
    /// rules notice a silent client).
    write_limit: Option<Duration>,
    /// Since when a write has been waiting without progress.
    stalled_since: Option<Instant>,
    timer: Option<Pin<Box<Sleep>>>,
}

impl<S> GuardedStream<S> {
    pub(crate) fn new(inner: S, kill: Arc<KillSwitch>, write_limit: Duration) -> Self {
        Self { inner, kill, write_limit: Some(write_limit), stalled_since: None, timer: None }
    }

    /// With the kill switch only: no bound on a write that waits.
    pub(crate) fn without_write_limit(inner: S, kill: Arc<KillSwitch>) -> Self {
        Self { inner, kill, write_limit: None, stalled_since: None, timer: None }
    }

    /// The stream inside.
    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// The write made progress, or failed: no stall.
    fn progressed(&mut self) {
        self.stalled_since = None;
    }

    /// Notes an OS timeout in what the inner stream returned.
    fn note<T>(&self, result: &io::Result<T>) {
        if result.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::TimedOut) {
            self.kill.os_timed_out();
        }
    }

    /// The write waits: arms the timer from the first wait, and fails once the limit has passed.
    fn waiting(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let Some(limit) = self.write_limit else { return Poll::Pending };
        let deadline = *self.stalled_since.get_or_insert_with(Instant::now) + limit;
        let timer = self.timer.get_or_insert_with(|| Box::pin(tokio::time::sleep_until(deadline)));
        if timer.deadline() != deadline {
            timer.as_mut().reset(deadline);
        }
        if timer.as_mut().poll(cx).is_ready() {
            self.kill.kill(Ended::WriteStalled);
            return Poll::Ready(Err(Ended::WriteStalled.error()));
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for GuardedStream<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Some(error) = this.kill.check(cx, false) {
            return Poll::Ready(Err(error));
        }
        let polled = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(result) = &polled {
            this.note(result);
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for GuardedStream<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if let Some(error) = this.kill.check(cx, true) {
            return Poll::Ready(Err(error));
        }
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(result) => {
                this.progressed();
                this.note(&result);
                Poll::Ready(result)
            }
            Poll::Pending => this.waiting(cx),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Some(error) = this.kill.check(cx, true) {
            return Poll::Ready(Err(error));
        }
        let polled = Pin::new(&mut this.inner).poll_flush(cx);
        if let Poll::Ready(result) = &polled {
            this.note(result);
        }
        polled
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Whether something has stayed stuck too long. Pure: the caller passes the time.
#[derive(Debug)]
pub struct Stall {
    limit: Duration,
    since: Option<std::time::Instant>,
}

impl Stall {
    pub fn new(limit: Duration) -> Self {
        Self { limit, since: None }
    }

    /// Notes whether it is stuck at `now`; `true` once it has been stuck without a break for the
    /// limit.
    pub fn observe(&mut self, now: std::time::Instant, stuck: bool) -> bool {
        if !stuck {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert(now);
        now.saturating_duration_since(since) >= self.limit
    }

    /// Forgets a stall in progress (the watch pauses, as while the client asks for no output).
    pub fn reset(&mut self) {
        self.since = None;
    }
}

/// An open connection: the client's address and port, the tag the connection source gave it, and
/// its kill switch.
struct Open {
    peer: SocketAddr,
    tag: u64,
    kill: Weak<KillSwitch>,
}

#[derive(Default)]
struct ConnectionsState {
    open: Vec<Open>,
    current: Weak<KillSwitch>,
    /// The QUIC connections, by their tag, until they go.
    links: Vec<Weak<crate::quic::LinkState>>,
    /// Clients silent now, by the address their session started from: since when. Kept until the
    /// end of the connection is reported (see [`Connections::take_stall`]) or the client is heard.
    stalls: Vec<(SocketAddr, std::time::Instant)>,
}

/// What the server does when a client stalls: let go of every key and button it held.
pub(crate) type StallHook = Arc<dyn Fn() + Send + Sync>;

/// The kill switches of the open connections, and which of them carries the session (the one
/// whose session started last); and the QUIC connections, which are allowed more than their
/// session stream only once their own logon is accepted.
///
/// A connection is found by its tag ([`ironrdp_server::IncomingConnection::tag`], unique in this
/// server's run). Only for a session whose connection has none (tag 0: IronRDP's own entry
/// points, which this server does not use) is the client's address and port used, which a TCP
/// and a UDP connection can share; QUIC connections are never found that way.
#[derive(Default)]
pub(crate) struct Connections {
    state: Mutex<ConnectionsState>,
    on_stall: Mutex<Option<StallHook>>,
    /// The input handler RDP's input reaches, for the own transport's input stream.
    input: Mutex<Option<crate::input::SharedHandler>>,
}

impl Connections {
    /// A connection tagged `tag` was accepted from `peer`.
    pub fn opened_tagged(&self, peer: SocketAddr, tag: u64, kill: &Arc<KillSwitch>) {
        if let Ok(mut state) = self.state.lock() {
            state.open.retain(|o| o.kill.strong_count() > 0);
            state.open.push(Open { peer, tag, kill: Arc::downgrade(kill) });
        }
    }

    /// A connection without a tag was accepted from `peer`.
    #[cfg(test)]
    pub fn opened(&self, peer: SocketAddr, kill: &Arc<KillSwitch>) {
        self.opened_tagged(peer, 0, kill);
    }

    /// The session of the connection tagged `tag` (with 0: the untagged one from `peer`) started.
    pub fn session_started_tagged(&self, tag: u64, peer: Option<SocketAddr>) {
        if let Ok(mut state) = self.state.lock() {
            let found = if tag != 0 {
                state.open.iter().find(|o| o.tag == tag).map(|o| o.kill.clone())
            } else {
                peer.and_then(|peer| state.open.iter().find(|o| o.peer == peer).map(|o| o.kill.clone()))
            };
            state.current = found.unwrap_or_default();
        }
    }

    /// The session of the untagged connection from `peer` started.
    #[cfg(test)]
    pub fn session_started(&self, peer: Option<SocketAddr>) {
        self.session_started_tagged(0, peer);
    }

    /// The kill switch of the connection that carries the session.
    pub fn current(&self) -> Option<Arc<KillSwitch>> {
        self.state.lock().ok().and_then(|s| s.current.upgrade())
    }

    /// A logon completed its authentication, result sent
    /// (`ironrdp_server::ConnectionHandler::on_authenticated`). If a session is running, that logon
    /// has just replaced it, so its connection is marked for its close code.
    ///
    /// The mark is never early or stale. The connection of a running session authenticated before
    /// its session started, so this logon is another connection's; and once such a candidate is
    /// authenticated, nothing can fail any more: IronRDP's accept loop gets it in the same poll
    /// (no await, no error path in between), evicts the running session and never goes back to
    /// it. A candidate that fails after its credentials were accepted (its result cannot be sent,
    /// its time runs out) is reported as failed or not at all. If the session ended by itself
    /// meanwhile, its close code is decided already and the mark has no effect.
    ///
    /// A connection replaced before its own session started is not marked: nothing here tells its
    /// own logon from the other one's. Its client sees a lost connection, as before.
    pub fn replaced_by_a_logon(&self) {
        if let Some(kill) = self.current() {
            kill.mark_replaced();
        }
    }

    /// A QUIC connection whose session stream is about to be handed to the server.
    pub fn quic_opened(&self, link: &Arc<crate::quic::LinkState>) {
        if let Ok(mut state) = self.state.lock() {
            state.links.retain(|l| l.strong_count() > 0);
            state.links.push(Arc::downgrade(link));
        }
    }

    /// The state of the QUIC connection tagged `tag`, while it is open.
    #[cfg(test)]
    pub fn quic_link(&self, tag: u64) -> Option<Arc<crate::quic::LinkState>> {
        self.state.lock().ok()?.links.iter().filter_map(Weak::upgrade).find(|l| l.tag() == tag)
    }

    /// The tag of the QUIC connection opened last, 0 without one.
    #[cfg(test)]
    pub fn latest_quic_tag(&self) -> u64 {
        self.state.lock().ok().and_then(|s| s.links.iter().filter_map(Weak::upgrade).map(|l| l.tag()).max()).unwrap_or(0)
    }

    /// What to do when a client stalls (let go of what it holds).
    pub fn set_on_stall(&self, hook: StallHook) {
        if let Ok(mut slot) = self.on_stall.lock() {
            *slot = Some(hook);
        }
    }

    /// The client of the connection tagged `tag` (its kill switch `kill`) went silent at `since`:
    /// nothing is encoded for it, and what it held is let go now.
    pub fn stall_began(&self, tag: u64, kill: Option<&KillSwitch>, since: std::time::Instant) {
        if let Some(kill) = kill {
            kill.set_stalled(Some(since));
        }
        if let Ok(mut state) = self.state.lock()
            && let Some(peer) = state.open.iter().find(|o| o.tag == tag).map(|o| o.peer)
        {
            state.stalls.retain(|(p, _)| *p != peer);
            state.stalls.push((peer, since));
        }
        let hook = self.on_stall.lock().ok().and_then(|h| h.clone());
        if let Some(hook) = hook {
            hook();
        }
    }

    /// The client of the connection tagged `tag` is heard again.
    pub fn stall_ended(&self, tag: u64, kill: Option<&KillSwitch>) {
        if let Some(kill) = kill {
            kill.set_stalled(None);
        }
        if let Ok(mut state) = self.state.lock()
            && let Some(peer) = state.open.iter().find(|o| o.tag == tag).map(|o| o.peer)
        {
            state.stalls.retain(|(p, _)| *p != peer);
        }
    }

    /// Since when the client whose connection from `peer` just ended had been silent, if it was;
    /// forgotten here.
    pub fn take_stall(&self, peer: SocketAddr) -> Option<std::time::Instant> {
        let mut state = self.state.lock().ok()?;
        let index = state.stalls.iter().position(|(p, _)| *p == peer)?;
        Some(state.stalls.remove(index).1)
    }

    /// The input handler RDP's input reaches; the input stream's events go there too.
    pub fn set_input_handler(&self, handler: crate::input::SharedHandler) {
        if let Ok(mut slot) = self.input.lock() {
            *slot = Some(handler);
        }
    }

    /// Events from the input stream of the connection tagged `tag`, in order: given to the input
    /// handler while that connection carries the session, dropped otherwise (a connection another
    /// one replaced). Whether they were given.
    pub fn stream_input(&self, tag: u64, events: Vec<ironrdp_pdu::input::fast_path::FastPathInputEvent>) -> bool {
        let carries = self.state.lock().ok().is_some_and(|state| {
            state.current.strong_count() > 0 && state.open.iter().any(|o| o.tag == tag && Weak::ptr_eq(&o.kill, &state.current))
        });
        if !carries {
            return false;
        }
        let Some(handler) = self.input.lock().ok().and_then(|h| h.clone()) else { return false };
        let Ok(mut handler) = handler.lock() else { return false };
        for event in events {
            crate::input::fast_path_event(&mut *handler, event);
        }
        true
    }

    /// What the frame carriers of the QUIC connection whose kill switch is `kill` share; `None`
    /// for a TCP connection.
    pub fn frame_link(&self, kill: &Arc<KillSwitch>) -> Option<Arc<crate::carrier::FrameLink>> {
        let state = self.state.lock().ok()?;
        state.links.iter().filter_map(Weak::upgrade).find(|l| l.killed_by(kill)).map(|l| l.frames())
    }

    /// The logon of the connection tagged `tag` was accepted: if it is a QUIC connection, that
    /// one (and no other) may now do more than its session stream. Tag 0 matches nothing.
    pub fn logged_on(&self, tag: u64) {
        if tag == 0 {
            return;
        }
        let link = self.state.lock().ok().and_then(|state| state.links.iter().filter_map(Weak::upgrade).find(|l| l.tag() == tag));
        if let Some(link) = link {
            link.logged_on();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[test]
    fn a_stall_counts_only_while_it_lasts_without_a_break() {
        let start = std::time::Instant::now();
        let mut stall = Stall::new(Duration::from_secs(15));
        assert!(!stall.observe(start, true));
        assert!(!stall.observe(start + Duration::from_secs(14), true));
        assert!(stall.observe(start + Duration::from_secs(15), true));
        // A break starts it over.
        assert!(!stall.observe(start + Duration::from_secs(16), false));
        assert!(!stall.observe(start + Duration::from_secs(17), true));
        assert!(!stall.observe(start + Duration::from_secs(31), true));
        assert!(stall.observe(start + Duration::from_secs(32), true));
        stall.reset();
        assert!(!stall.observe(start + Duration::from_secs(40), true));
    }

    #[test]
    fn the_dead_link_is_noticed_within_the_plans_15_seconds() {
        assert!(LIVENESS.dead_idle_link_noticed_after() <= Duration::from_secs(15));
        assert!(LIVENESS.unacked_limit <= Duration::from_secs(15));
        assert_eq!(STALL_LIMIT, Duration::from_secs(15));
    }

    fn guarded(buffer: usize) -> (GuardedStream<tokio::io::DuplexStream>, tokio::io::DuplexStream, Arc<KillSwitch>, Arc<ServerStats>) {
        let (ours, theirs) = tokio::io::duplex(buffer);
        let stats = Arc::new(ServerStats::default());
        let kill = Arc::new(KillSwitch::new(stats.clone()));
        (GuardedStream::new(ours, kill.clone(), STALL_LIMIT), theirs, kill, stats)
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_the_peer_does_not_read_for_the_limit_ends_the_connection() {
        let (mut stream, mut peer, kill, stats) = guarded(64);
        // The peer reads slowly: every write makes some progress, so nothing ends.
        let started = Instant::now();
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 16];
            for _ in 0..40 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                peer.read_exact(&mut buf).await.unwrap();
            }
            peer
        });
        stream.write_all(&[7; 64 + 40 * 16]).await.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(39), "the peer's pace");
        assert_eq!(kill.ended(), None, "a slow reader is not a stuck one");
        let _peer = reader.await.unwrap();

        // Now it stops reading: the write fails after the limit, not before.
        let started = Instant::now();
        let error = stream.write_all(&[7; 1024]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let waited = started.elapsed();
        assert!((STALL_LIMIT..STALL_LIMIT + Duration::from_secs(1)).contains(&waited), "ended after {waited:?}");
        assert_eq!(kill.ended(), Some(Ended::WriteStalled));
        assert_eq!(ServerStats::get(&stats.connections_ended_write_stalled), 1);
        // Reads fail too from then on.
        let mut buf = [0u8; 4];
        assert!(stream.read(&mut buf).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn the_kill_switch_wakes_a_read_that_waits() {
        let (mut stream, _peer, kill, stats) = guarded(64);
        let read = tokio::spawn(async move {
            let mut buf = [0u8; 4];
            stream.read(&mut buf).await
        });
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!read.is_finished(), "a client that sends nothing is not stuck");
        kill.kill(Ended::FramesUnacknowledged);
        kill.kill(Ended::WriteStalled);
        let error = read.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(kill.ended(), Some(Ended::FramesUnacknowledged), "the first reason counts");
        assert_eq!(ServerStats::get(&stats.sessions_ended_frames_unacknowledged), 1);
        assert_eq!(ServerStats::get(&stats.connections_ended_write_stalled), 0);
    }

    /// A stream whose every read and write fails with `kind`, as a socket the OS has ended.
    struct Failing(io::ErrorKind);

    impl AsyncRead for Failing {
        fn poll_read(self: Pin<&mut Self>, _cx: &mut Context<'_>, _buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(self.0.into()))
        }
    }

    impl AsyncWrite for Failing {
        fn poll_write(self: Pin<&mut Self>, _cx: &mut Context<'_>, _buf: &[u8]) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(self.0.into()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(self.0.into()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn failing(kind: io::ErrorKind) -> (GuardedStream<Failing>, Arc<KillSwitch>, Arc<ServerStats>) {
        let stats = Arc::new(ServerStats::default());
        let kill = Arc::new(KillSwitch::new(stats.clone()));
        (GuardedStream::new(Failing(kind), kill.clone(), STALL_LIMIT), kill, stats)
    }

    /// The OS ending the connection with a timeout (on Linux also for a client whose window stayed
    /// closed: a client that stopped reading) is counted, once, and is not the stall watch's end.
    #[tokio::test]
    async fn a_connection_the_os_times_out_is_counted_once() {
        let (mut stream, kill, stats) = failing(io::ErrorKind::TimedOut);
        assert_eq!(stream.write(&[1]).await.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(stream.read(&mut [0u8; 4]).await.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(stream.flush().await.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(ServerStats::get(&stats.connections_timed_out_by_the_os), 1);
        assert_eq!(ServerStats::get(&stats.connections_ended_write_stalled), 0);
        assert_eq!(kill.ended(), None, "the OS ended it, not the server");

        // Other errors are not timeouts.
        let (mut stream, _kill, stats) = failing(io::ErrorKind::ConnectionReset);
        assert!(stream.write(&[1]).await.is_err());
        assert!(stream.read(&mut [0u8; 4]).await.is_err());
        assert_eq!(ServerStats::get(&stats.connections_timed_out_by_the_os), 0);

        // A connection the server already ended is not counted again.
        let (mut stream, kill, stats) = failing(io::ErrorKind::TimedOut);
        kill.kill(Ended::WriteStalled);
        assert!(stream.write(&[1]).await.is_err());
        assert_eq!(ServerStats::get(&stats.connections_timed_out_by_the_os), 0);
        assert_eq!(ServerStats::get(&stats.connections_ended_write_stalled), 1);
    }

    #[test]
    fn the_session_is_the_connection_whose_session_started_last() {
        let stats = Arc::new(ServerStats::default());
        let connections = Connections::default();
        let (a, b) = (Arc::new(KillSwitch::new(stats.clone())), Arc::new(KillSwitch::new(stats)));
        let (pa, pb): (SocketAddr, SocketAddr) = ("192.0.2.1:50000".parse().unwrap(), "192.0.2.1:50001".parse().unwrap());
        connections.opened(pa, &a);
        connections.opened(pb, &b);
        assert!(connections.current().is_none());
        connections.session_started(Some(pa));
        assert!(Arc::ptr_eq(&connections.current().unwrap(), &a));
        connections.session_started(Some(pb));
        assert!(Arc::ptr_eq(&connections.current().unwrap(), &b));
        drop(b);
        assert!(connections.current().is_none(), "a closed connection carries no session");
        connections.session_started(None);
        assert!(connections.current().is_none());
    }
}
