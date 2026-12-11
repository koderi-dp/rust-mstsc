//! The server's connection hooks (logon outcomes, session start and end) and its input handler.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironrdp_server::{
    ConnectionHandler, ConnectionInfo, KeyboardEvent, MouseEvent, PostConnectionAction, RdpServerInputHandler,
    ServerError,
};
use tracing::info;

use crate::stats::ServerStats;
use crate::throttle::LogonThrottle;

pub(crate) struct Hooks {
    pub throttle: Arc<Mutex<LogonThrottle>>,
    pub stats: Arc<ServerStats>,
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
        info!(peer = ?info.peer_addr, resumed = info.auto_reconnect, "session started");
    }

    fn on_disconnected(&mut self, peer: SocketAddr, duration: Duration, _error: Option<&ServerError>) -> PostConnectionAction {
        info!(
            %peer,
            seconds = duration.as_secs(),
            keyboard_events = ServerStats::get(&self.stats.keyboard_events),
            mouse_events = ServerStats::get(&self.stats.mouse_events),
            "connection ended"
        );
        PostConnectionAction::Continue
    }
}

/// Counts input; never looks at what was typed or where the pointer went (task 2 injects it).
pub(crate) struct InputCounter {
    pub stats: Arc<ServerStats>,
}

impl RdpServerInputHandler for InputCounter {
    fn keyboard(&mut self, _event: KeyboardEvent) {
        ServerStats::bump(&self.stats.keyboard_events);
    }

    fn mouse(&mut self, _event: MouseEvent) {
        ServerStats::bump(&self.stats.mouse_events);
    }
}
