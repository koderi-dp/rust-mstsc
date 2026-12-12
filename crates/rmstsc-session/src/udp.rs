//! The UDP side channel as IronRDP reports it (`RdpOutputEvent::UdpTransport`), shared with the
//! window's connection-info panel.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use ironrdp_client::rdp::UdpTransportState;

/// Where the UDP side channel of the current connection stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UdpState {
    /// No connection, or it has not said yet.
    #[default]
    Unknown,
    /// This client did not ask for UDP.
    NotAsked,
    /// The server offered none.
    NotOffered,
    /// Being set up alongside the session.
    SettingUp,
    /// The tunnel is up; nothing has moved onto it yet.
    Established,
    /// The server moved channels (the graphics) onto the tunnel.
    InUse,
    /// Setting it up failed, for this reason ("handshake-timeout", "tls", ...); the session is on
    /// TCP.
    Failed(&'static str),
    /// The tunnel closed before anything moved onto it; the session is on TCP.
    Closed,
}

impl From<UdpTransportState> for UdpState {
    fn from(state: UdpTransportState) -> Self {
        match state {
            UdpTransportState::Disabled => Self::NotAsked,
            UdpTransportState::NotOffered => Self::NotOffered,
            UdpTransportState::SettingUp => Self::SettingUp,
            UdpTransportState::Established => Self::Established,
            UdpTransportState::InUse => Self::InUse,
            UdpTransportState::Failed(failure) => Self::Failed(failure.as_str()),
            UdpTransportState::Closed => Self::Closed,
            // A state added to IronRDP after this was written.
            _ => Self::Unknown,
        }
    }
}

/// The current connection's [`UdpState`], kept by the engine and read by the window.
#[derive(Clone, Default)]
pub struct SharedUdp(Arc<Mutex<UdpState>>);

impl fmt::Debug for SharedUdp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SharedUdp").field(&self.get()).finish()
    }
}

impl SharedUdp {
    pub fn get(&self) -> UdpState {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set(&self, state: UdpState) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_client::rdp::UdpTransportFailure;

    #[test]
    fn every_state_of_ironrdp_has_ours() {
        assert_eq!(UdpState::from(UdpTransportState::Disabled), UdpState::NotAsked);
        assert_eq!(UdpState::from(UdpTransportState::NotOffered), UdpState::NotOffered);
        assert_eq!(UdpState::from(UdpTransportState::SettingUp), UdpState::SettingUp);
        assert_eq!(UdpState::from(UdpTransportState::Established), UdpState::Established);
        assert_eq!(UdpState::from(UdpTransportState::InUse), UdpState::InUse);
        assert_eq!(
            UdpState::from(UdpTransportState::Failed(UdpTransportFailure::HandshakeTimeout)),
            UdpState::Failed("handshake-timeout")
        );
        assert_eq!(UdpState::from(UdpTransportState::Closed), UdpState::Closed);
    }

    #[test]
    fn the_shared_state_starts_unknown_and_keeps_the_last_set() {
        let shared = SharedUdp::default();
        assert_eq!(shared.get(), UdpState::Unknown);
        let window = shared.clone();
        shared.set(UdpState::InUse);
        assert_eq!(window.get(), UdpState::InUse);
    }
}
