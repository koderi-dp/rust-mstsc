/// Why a connection attempt did not reach the active state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectFailure {
    Auth,
    Negotiation,
    Network,
    Protocol,
}

/// How one engine run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    /// The local user asked to close.
    UserClosed,
    /// The server ended the session deliberately (logoff, admin disconnect, replaced, policy).
    ServerClosed,
    /// The link failed during an active session.
    TransportLost,
    /// A connection attempt did not reach the active state.
    ConnectFailed(ConnectFailure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    UserClosed,
    ServerClosed,
    AuthFailed,
    NegotiationFailed,
    AttemptsExhausted,
    OutageTooLong,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Stop(StopReason),
    Retry,
}

pub fn verdict(end: SessionEnd) -> Verdict {
    match end {
        SessionEnd::UserClosed => Verdict::Stop(StopReason::UserClosed),
        SessionEnd::ServerClosed => Verdict::Stop(StopReason::ServerClosed),
        SessionEnd::TransportLost => Verdict::Retry,
        SessionEnd::ConnectFailed(ConnectFailure::Auth) => Verdict::Stop(StopReason::AuthFailed),
        SessionEnd::ConnectFailed(ConnectFailure::Negotiation) => {
            Verdict::Stop(StopReason::NegotiationFailed)
        }
        SessionEnd::ConnectFailed(ConnectFailure::Network | ConnectFailure::Protocol) => Verdict::Retry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] fn verdict_table() {
        use ConnectFailure::*; use SessionEnd::*;
        assert_eq!(verdict(UserClosed), Verdict::Stop(StopReason::UserClosed));
        assert_eq!(verdict(ServerClosed), Verdict::Stop(StopReason::ServerClosed));
        assert_eq!(verdict(TransportLost), Verdict::Retry);
        assert_eq!(verdict(ConnectFailed(Auth)), Verdict::Stop(StopReason::AuthFailed));
        assert_eq!(verdict(ConnectFailed(Negotiation)), Verdict::Stop(StopReason::NegotiationFailed));
        assert_eq!(verdict(ConnectFailed(Network)), Verdict::Retry);
        assert_eq!(verdict(ConnectFailed(Protocol)), Verdict::Retry);
    }
}
