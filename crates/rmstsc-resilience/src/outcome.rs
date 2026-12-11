/// Why a connection attempt did not reach the active state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectFailure {
    Auth,
    Negotiation,
    /// TCP-level failure (refused, timeout, DNS, link error).
    Network,
    /// The server answered but refused or broke the login in a way that is not a clear
    /// authentication error (malformed or unexpected protocol data, connection closed
    /// during the handshake). Retrying is pointless before a first success, because it
    /// would repeat the same rejected login.
    Rejected,
    /// The TLS handshake failed (untrusted or mismatched certificate). Never retried before
    /// a first success; during recovery it may be a link flap in the middle of the handshake.
    Tls,
    /// The server presented its whole certificate and validation turned it down (no trusted root,
    /// no pin that matches). Only reported when the embedder asks for it, so it can ask the user;
    /// never retried, also not after a first success: a reconnect would meet the same certificate.
    Certificate,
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
    /// The server rejected the login without a clear authentication error; see `ConnectFailure::Rejected`.
    ConnectRejected,
    AttemptsExhausted,
    OutageTooLong,
    /// The server's certificate was not accepted (see `ConnectFailure::Certificate`).
    CertificateRejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Stop(StopReason),
    Retry,
}

/// Context-free verdict. `Rejected` and `Tls` stop here; `ReconnectController` retries them
/// once a connection has succeeded before (a flaky link can break any later handshake).
pub fn verdict(end: SessionEnd) -> Verdict {
    match end {
        SessionEnd::UserClosed => Verdict::Stop(StopReason::UserClosed),
        SessionEnd::ServerClosed => Verdict::Stop(StopReason::ServerClosed),
        SessionEnd::TransportLost => Verdict::Retry,
        SessionEnd::ConnectFailed(ConnectFailure::Auth) => Verdict::Stop(StopReason::AuthFailed),
        SessionEnd::ConnectFailed(ConnectFailure::Negotiation) => {
            Verdict::Stop(StopReason::NegotiationFailed)
        }
        SessionEnd::ConnectFailed(ConnectFailure::Tls) => Verdict::Stop(StopReason::NegotiationFailed),
        SessionEnd::ConnectFailed(ConnectFailure::Rejected) => Verdict::Stop(StopReason::ConnectRejected),
        SessionEnd::ConnectFailed(ConnectFailure::Certificate) => Verdict::Stop(StopReason::CertificateRejected),
        SessionEnd::ConnectFailed(ConnectFailure::Network) => Verdict::Retry,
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
        assert_eq!(verdict(ConnectFailed(Rejected)), Verdict::Stop(StopReason::ConnectRejected));
        assert_eq!(verdict(ConnectFailed(Tls)), Verdict::Stop(StopReason::NegotiationFailed));
        assert_eq!(verdict(ConnectFailed(Certificate)), Verdict::Stop(StopReason::CertificateRejected));
    }
}
