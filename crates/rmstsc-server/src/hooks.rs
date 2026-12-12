//! The server's connection hooks: logon outcomes, session start and end.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironrdp_server::{ConnectionHandler, ConnectionInfo, PostConnectionAction, ServerError};
use tracing::info;

use crate::input::SharedInput;
use crate::liveness::Connections;
use crate::stats::ServerStats;
use crate::throttle::LogonThrottle;

pub(crate) struct Hooks {
    pub throttle: Arc<Mutex<LogonThrottle>>,
    pub stats: Arc<ServerStats>,
    /// Keys and buttons a client held are released when it goes or another takes its place.
    pub injector: Option<SharedInput>,
    /// Which connection carries the session, for ending it when the client is stuck.
    pub connections: Arc<Connections>,
}

impl ConnectionHandler for Hooks {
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
        PostConnectionAction::Continue
    }
}
