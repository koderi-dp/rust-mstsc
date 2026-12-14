//! The server's connection hooks: logon outcomes, session start and end.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironrdp_server::{ConnectionHandler, ConnectionInfo, PostConnectionAction, ServerError};
use tracing::{info, warn};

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
        if !success {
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
        self.connections.session_started(info.peer_addr);
        info!(peer = ?info.peer_addr, resumed = info.auto_reconnect, "session started");
        // A verified cookie may have skipped the logon check: the session goes on only if the
        // account it was issued to still owns the served session.
        if info.auto_reconnect
            && let Some(resume) = &self.resume
            && !resume.may_resume()
        {
            warn!(peer = ?info.peer_addr, "a session resumed with the reconnect cookie is ended: its account does not own the served session");
            if let Some(kill) = self.connections.current() {
                kill.kill(crate::liveness::Ended::ByService);
            }
        }
        // A client that replaced another starts with nothing held.
        crate::input::release_all(self.injector.as_ref());
    }

    fn on_disconnected(&mut self, peer: SocketAddr, duration: Duration, _error: Option<&ServerError>) -> PostConnectionAction {
        info!(
            %peer,
            seconds = duration.as_secs(),
            keyboard_events = ServerStats::get(&self.stats.keyboard_events),
            mouse_events = ServerStats::get(&self.stats.mouse_events),
            "connection ended"
        );
        crate::input::release_all(self.injector.as_ref());
        if let Some(handoff) = &self.handoff {
            handoff.connection_ended(peer);
        }
        PostConnectionAction::Continue
    }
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
    fn a_session_resumed_with_the_cookie_is_ended_unless_its_account_still_owns_the_session() {
        assert_eq!(start_session(Some(false), true), Some(Ended::ByService), "resumed, account gone: ended");
        assert_eq!(start_session(Some(true), true), None, "resumed by the account that owns the session");
        assert_eq!(start_session(Some(false), false), None, "a logon checked as usual is not touched");
        assert_eq!(start_session(None, true), None, "plan 5's rule: one account, the cookie is kept as it was");
    }
}
