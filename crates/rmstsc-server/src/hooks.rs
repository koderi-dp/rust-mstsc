//! The server's connection hooks: logon outcomes, session start and end.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironrdp_server::{ConnectionHandler, ConnectionInfo, PostConnectionAction, ServerError};
use tracing::{debug, info, warn};

use crate::input::SharedInput;
use crate::liveness::Connections;
use crate::stats::ServerStats;
use crate::throttle::LogonThrottle;

pub(crate) struct Hooks {
    /// Under the service's logon rule: asked whether a session resumed with the reconnect cookie
    /// may go on (see `AllowedAccount::may_resume`).
    pub resume: Option<Arc<dyn crate::AllowedAccount>>,
    pub throttle: Arc<Mutex<LogonThrottle>>,
    pub stats: Arc<ServerStats>,
    /// Keys and buttons a client held are released when it goes or another takes its place.
    pub injector: Option<SharedInput>,
    /// Which connection carries the session, for ending it when the client is stuck.
    pub connections: Arc<Connections>,
    /// Real Windows sessions: told of each logon's client, its data, and the end of its
    /// connection (see `crate::sessions`).
    pub handoff: Option<Arc<dyn crate::sessions::LogonHandoff>>,
}

impl ConnectionHandler for Hooks {
    /// Refuses nothing; tells the Windows sessions whose logon comes next.
    fn logon_refusal(&mut self, peer: SocketAddr) -> Option<ironrdp_server::NStatusCode> {
        if let Some(handoff) = &self.handoff {
            handoff.before_logon(peer);
        }
        None
    }

    fn on_client_session_config(
        &mut self,
        flags: ironrdp_pdu::rdp::client_info::ClientInfoFlags,
        performance_flags: ironrdp_pdu::rdp::client_info::PerformanceFlags,
        keyboard_layout: u32,
        keyboard_type: ironrdp_pdu::gcc::KeyboardType,
        keyboard_subtype: u32,
        keyboard_functional_keys_count: u32,
        ime_file_name: &str,
        desktop_size: ironrdp_server::DesktopSize,
    ) -> ironrdp_server::ServerResult<()> {
        if let Some(handoff) = &self.handoff {
            handoff.client_data(crate::sessions::ClientData {
                flags: flags.bits(),
                performance_flags: performance_flags.bits(),
                keyboard_layout,
                keyboard_type: keyboard_type.into(),
                keyboard_subtype,
                keyboard_function_keys: keyboard_functional_keys_count,
                ime_file_name: ime_file_name.to_owned(),
                desktop_width: desktop_size.width,
                desktop_height: desktop_size.height,
            });
        }
        Ok(())
    }

    fn on_authenticated(&mut self, success: bool, _reason: Option<&str>) {
        // The reason is left out of the log: it comes from the authentication crates, whose
        // messages are not audited for what they may contain.
        if success {
            self.connections.replaced_by_a_logon();
        } else {
            ServerStats::bump(&self.stats.logons_failed);
            info!("a logon failed");
        }
    }

    fn on_connection_info(&mut self, info: &ConnectionInfo) {
        ServerStats::bump(&self.stats.sessions_started);
        if info.auto_reconnect {
            ServerStats::bump(&self.stats.sessions_resumed_with_cookie);
        }
        if let Some(peer) = info.peer_addr
            && let Ok(mut throttle) = self.throttle.lock()
        {
            throttle.succeeded(peer.ip());
        }
        // The connection is found by its tag: another one can have the same address and port.
        self.connections.session_started_tagged(info.tag, info.peer_addr);
        info!(peer = ?info.peer_addr, resumed = info.auto_reconnect, "session started");
        let mut refused = false;
        // A verified cookie may have skipped the logon check: the session goes on only if the
        // account it was issued to still owns the served session.
        if info.auto_reconnect
            && let Some(resume) = &self.resume
            && !resume.may_resume()
        {
            warn!(peer = ?info.peer_addr, "a session resumed with the reconnect cookie is ended: its account does not own the served session");
            refused = true;
            if let Some(kill) = self.connections.current() {
                kill.kill(crate::liveness::Ended::ByService);
            }
        }
        // In Windows sessions: the logon handed to Windows, or the dropped link it rejoins.
        if let Some(handoff) = &self.handoff
            && !handoff.session_started(info.peer_addr, info.auto_reconnect)
        {
            refused = true;
            if let Some(kill) = self.connections.current() {
                kill.kill(crate::liveness::Ended::ByService);
            }
        }
        // The logon is accepted: a QUIC connection with this tag (and only it) is no longer held
        // to what a connection may do before its logon. In Windows sessions only once its logon was
        // handed to Windows (or it rejoined its session): a session the handoff does not know of
        // gets nothing beside RDP, and its logon's time ends it. (No TCP connection has a tag
        // that this finds, so TCP is as before.)
        let handed = self.handoff.as_ref().is_none_or(|handoff| handoff.handed_over(info.peer_addr));
        if !refused && handed {
            self.connections.logged_on(info.tag);
        } else if !refused {
            debug!(peer = ?info.peer_addr, "a session started that no logon handed to Windows is known for: nothing beside RDP for it");
        }
        // A client that replaced another starts with nothing held.
        crate::input::release_all(self.injector.as_ref());
    }

    /// The connection ended on purpose when `error` is `None` (the client's Shutdown Request or
    /// MCS disconnect; the server ended it cleanly, as when another client took it over) or when
    /// the client closed its socket in order ([`closed_by_the_client`]); otherwise the link
    /// dropped (the OS gave up on it, a reset, the stall watch).
    fn on_disconnected(&mut self, peer: SocketAddr, duration: Duration, error: Option<&ServerError>) -> PostConnectionAction {
        ServerStats::bump(&self.stats.connections_ended);
        info!(
            %peer,
            seconds = duration.as_secs(),
            keyboard_events = ServerStats::get(&self.stats.keyboard_events),
            mouse_events = ServerStats::get(&self.stats.mouse_events),
            "connection ended"
        );
        crate::input::release_all(self.injector.as_ref());
        // A client inside QUIC that went silent: its connection ends at the idle time, and a
        // Windows session's grace period counts from when it went silent.
        let silent_since = self.connections.take_stall(peer);
        if let Some(handoff) = &self.handoff {
            handoff.connection_ended_after_silence(peer, error.is_some_and(|e| !closed_by_the_client(e)), silent_since);
        }
        PostConnectionAction::Continue
    }
}

/// Whether the connection ended because the client closed it in order (a TCP close, seen as the
/// end of the stream without TLS' close_notify): our client closes that way when the user closes
/// it. A dropped link never ends so: the OS notices it by keepalive or by unacknowledged data
/// (a time-out) or by a reset. A client process that is killed also closes in order, and so
/// counts as leaving on purpose.
pub(crate) fn closed_by_the_client(error: &ServerError) -> bool {
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(cause) = next {
        match cause.downcast_ref::<std::io::Error>() {
            Some(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => return true,
            // An I/O error's `source` skips the error it wraps.
            Some(io) => next = io.get_ref().map(|inner| inner as &(dyn std::error::Error + 'static)).or_else(|| cause.source()),
            None => next = cause.source(),
        }
    }
    false
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::liveness::{Ended, KillSwitch};

    struct Resume(bool);

    impl crate::AllowedAccount for Resume {
        fn allowed(&self) -> Option<rmstsc_platform::session::Sid> {
            None
        }

        fn may_resume(&self) -> bool {
            self.0
        }
    }

    /// The session of a connection from 10.0.0.9 starts, resumed with the cookie or not; how its
    /// connection ended, if it did.
    fn start_session(resume: Option<bool>, with_cookie: bool) -> Option<Ended> {
        let stats = Arc::new(ServerStats::default());
        let connections = Arc::new(Connections::default());
        let peer: SocketAddr = "10.0.0.9:50000".parse().unwrap();
        let kill = Arc::new(KillSwitch::new(stats.clone()));
        connections.opened(peer, &kill);
        let mut hooks = Hooks {
            resume: resume.map(|r| Arc::new(Resume(r)) as Arc<dyn crate::AllowedAccount>),
            throttle: Arc::new(Mutex::new(LogonThrottle::new(crate::ThrottlePolicy::default()))),
            stats,
            injector: None,
            connections,
            handoff: None,
        };
        let mut info = ConnectionInfo::new(0x409, ironrdp_pdu::gcc::KeyboardType::IBM_ENHANCED, String::new());
        info.peer_addr = Some(peer);
        info.auto_reconnect = with_cookie;
        hooks.on_connection_info(&info);
        kill.ended()
    }

    #[test]
    fn only_an_orderly_close_by_the_client_counts_as_leaving_on_purpose() {
        use ironrdp_server::ServerErrorExt as _;
        use std::io::{Error, ErrorKind};
        let ended = |kind| ServerError::io("read", Error::new(kind, "test"));
        assert!(closed_by_the_client(&ended(ErrorKind::UnexpectedEof)));
        for dropped in [ErrorKind::TimedOut, ErrorKind::ConnectionReset, ErrorKind::ConnectionAborted, ErrorKind::BrokenPipe] {
            assert!(!closed_by_the_client(&ended(dropped)), "{dropped:?}");
        }
        // Wrapped in another error, as the connector's read wraps rustls' end of stream.
        let wrapped = ServerError::io("read", Error::other(Error::new(ErrorKind::UnexpectedEof, "peer closed connection without sending TLS close_notify")));
        assert!(closed_by_the_client(&wrapped));
    }

    fn hooks(connections: Arc<Connections>) -> Hooks {
        Hooks {
            resume: None,
            throttle: Arc::new(Mutex::new(LogonThrottle::new(crate::ThrottlePolicy::default()))),
            stats: Arc::new(ServerStats::default()),
            injector: None,
            connections,
            handoff: None,
        }
    }

    fn logon(hooks: &mut Hooks, tag: u64, peer: SocketAddr) {
        let mut info = ConnectionInfo::new(0x409, ironrdp_pdu::gcc::KeyboardType::IBM_ENHANCED, String::new());
        info.peer_addr = Some(peer);
        info.tag = tag;
        hooks.on_connection_info(&info);
    }

    /// Plan 7: a TCP session logged on, and a QUIC connection from the same address with the same
    /// port number waiting before its logon. The TCP logon does not let the QUIC connection go;
    /// only its own logon, found by its tag, does. (The kill switch of the session is found by the
    /// tag too.)
    #[test]
    fn a_quic_connection_is_never_unlocked_by_another_connections_logon() {
        let stats = Arc::new(ServerStats::default());
        let connections = Arc::new(Connections::default());
        let peer: SocketAddr = "10.0.0.9:50000".parse().unwrap();
        let (tcp, quic) = (Arc::new(KillSwitch::new(stats.clone())), Arc::new(KillSwitch::new(stats)));
        connections.opened_tagged(peer, 1, &tcp);
        let link = Arc::new(crate::quic::LinkState::new(2));
        connections.quic_opened(&link);
        connections.opened_tagged(peer, 2, &quic);
        link.handed();
        let mut hooks = hooks(connections.clone());

        logon(&mut hooks, 1, peer);
        assert_eq!(link.phase(), crate::quic::Phase::Handed, "still held to the limits");
        assert!(Arc::ptr_eq(&connections.current().unwrap(), &tcp), "the TCP connection carries the session");
        // An untagged logon from that address does not reach it either.
        logon(&mut hooks, 0, peer);
        assert_eq!(link.phase(), crate::quic::Phase::Handed);

        logon(&mut hooks, 2, peer);
        assert_eq!(link.phase(), crate::quic::Phase::LoggedOn);
        assert!(Arc::ptr_eq(&connections.current().unwrap(), &quic));
    }

    #[test]
    fn a_quic_connection_whose_logon_the_service_refuses_stays_locked() {
        struct Refuse;
        impl crate::sessions::LogonHandoff for Refuse {
            fn delegated(&self, _credentials: crate::sessions::DelegatedCredentials) -> std::io::Result<()> {
                Ok(())
            }

            fn session_started(&self, _peer: Option<SocketAddr>, _resumed: bool) -> bool {
                false
            }
        }
        let stats = Arc::new(ServerStats::default());
        let connections = Arc::new(Connections::default());
        let peer: SocketAddr = "10.0.0.9:50000".parse().unwrap();
        let kill = Arc::new(KillSwitch::new(stats));
        let link = Arc::new(crate::quic::LinkState::new(5));
        connections.quic_opened(&link);
        connections.opened_tagged(peer, 5, &kill);
        let mut hooks = Hooks { handoff: Some(Arc::new(Refuse)), ..hooks(connections) };
        logon(&mut hooks, 5, peer);
        assert_eq!(kill.ended(), Some(Ended::ByService));
        assert_ne!(link.phase(), crate::quic::Phase::LoggedOn);
    }

    #[test]
    fn a_session_resumed_with_the_cookie_is_ended_unless_its_account_still_owns_the_session() {
        assert_eq!(start_session(Some(false), true), Some(Ended::ByService), "resumed, account gone: ended");
        assert_eq!(start_session(Some(true), true), None, "resumed by the account that owns the session");
        assert_eq!(start_session(Some(false), false), None, "a logon checked as usual is not touched");
        assert_eq!(start_session(None, true), None, "plan 5's rule: one account, the cookie is kept as it was");
    }

    /// Plan 7: the end of a connection whose client inside QUIC had gone silent is reported with
    /// the moment it went silent (a Windows session's grace counts from then); one that had not,
    /// without.
    #[test]
    fn the_end_of_a_stalled_connection_says_since_when_its_client_was_silent() {
        use ironrdp_server::ServerErrorExt as _;
        #[derive(Default)]
        struct Record(Mutex<Vec<(bool, Option<std::time::Instant>)>>);
        impl crate::sessions::LogonHandoff for Record {
            fn delegated(&self, _credentials: crate::sessions::DelegatedCredentials) -> std::io::Result<()> {
                Ok(())
            }

            fn connection_ended_after_silence(&self, _peer: SocketAddr, dropped: bool, silent_since: Option<std::time::Instant>) {
                self.0.lock().unwrap().push((dropped, silent_since));
            }
        }
        let stats = Arc::new(ServerStats::default());
        let connections = Arc::new(Connections::default());
        let released = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = released.clone();
        connections.set_on_stall(Arc::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let peer: SocketAddr = "10.0.0.9:50000".parse().unwrap();
        let kill = Arc::new(KillSwitch::new(stats));
        connections.opened_tagged(peer, 3, &kill);
        let record = Arc::new(Record::default());
        let mut hooks = Hooks { handoff: Some(record.clone()), ..hooks(connections.clone()) };

        let since = std::time::Instant::now();
        connections.stall_began(3, Some(&kill), since);
        assert!(kill.stalled(), "nothing is encoded for it");
        assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 1, "what it held is let go at once");
        let timed_out = ServerError::io("read", std::io::Error::new(std::io::ErrorKind::TimedOut, "idle"));
        hooks.on_disconnected(peer, Duration::from_secs(80), Some(&timed_out));
        // Heard again before its end: no silence to report.
        connections.stall_began(3, Some(&kill), since);
        connections.stall_ended(3, Some(&kill));
        assert!(!kill.stalled());
        hooks.on_disconnected(peer, Duration::from_secs(80), Some(&timed_out));
        assert_eq!(*record.0.lock().unwrap(), [(true, Some(since)), (true, None)]);
    }
}
