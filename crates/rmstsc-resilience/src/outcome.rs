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

/// Why the server ended the session deliberately, from its Set Error Info code ([MS-RDPBCGR]
/// 2.2.5.1.1). None of them is retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerEndReason {
    /// The user was logged off (`ERRINFO_LOGOFF_BY_USER`, `ERRINFO_RPC_INITIATED_LOGOFF`).
    LoggedOff,
    /// An administrator or Windows disconnected the session; its user stays logged on
    /// (`ERRINFO_RPC_INITIATED_DISCONNECT`, `ERRINFO_RPC_INITIATED_DISCONNECT_BYUSER`).
    Disconnected,
    /// Another connection took the session over (`ERRINFO_DISCONNECTED_BY_OTHERCONNECTION`).
    Replaced,
    /// The server refused the logon (`ERRINFO_SERVER_DENIED_CONNECTION`,
    /// `ERRINFO_SERVER_INSUFFICIENT_PRIVILEGES`, `ERRINFO_SERVER_FRESH_CREDENTIALS_REQUIRED`).
    LogonRefused,
    /// An idle or logon time limit ended the session (`ERRINFO_IDLE_TIMEOUT`, `ERRINFO_LOGON_TIMEOUT`).
    TimedOut,
    /// Any other deliberate ending (licensing, connection broker, ...), with its code; `None` when
    /// the server sent no code (an MCS disconnect alone).
    Other(Option<u32>),
}

impl ServerEndReason {
    /// A short name for logs and metrics: the variant without its code.
    pub fn name(self) -> &'static str {
        match self {
            Self::LoggedOff => "LoggedOff",
            Self::Disconnected => "Disconnected",
            Self::Replaced => "Replaced",
            Self::LogonRefused => "LogonRefused",
            Self::TimedOut => "TimedOut",
            Self::Other(_) => "Other",
        }
    }
}

/// One plain sentence for the user.
impl std::fmt::Display for ServerEndReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LoggedOff => f.write_str("You were logged off from the remote computer."),
            Self::Disconnected => f.write_str("An administrator or Windows disconnected the session."),
            Self::Replaced => f.write_str("Another connection took over the session."),
            Self::LogonRefused => f.write_str("The remote computer refused the logon."),
            Self::TimedOut => f.write_str("The session timed out on the remote computer."),
            Self::Other(Some(code)) => write!(f, "The remote computer ended the session (code {code:#010x})."),
            Self::Other(None) => f.write_str("The remote computer ended the session."),
        }
    }
}

/// How one engine run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    /// The local user asked to close.
    UserClosed,
    /// The server ended the session deliberately (logoff, admin disconnect, replaced, policy).
    ServerClosed(ServerEndReason),
    /// The link failed during an active session.
    TransportLost,
    /// A connection attempt did not reach the active state.
    ConnectFailed(ConnectFailure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    UserClosed,
    /// The server ended the session deliberately; why, as far as it said.
    ServerClosed(ServerEndReason),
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
        SessionEnd::ServerClosed(reason) => Verdict::Stop(StopReason::ServerClosed(reason)),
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
        assert_eq!(verdict(ServerClosed(ServerEndReason::LoggedOff)), Verdict::Stop(StopReason::ServerClosed(ServerEndReason::LoggedOff)));
        assert_eq!(verdict(TransportLost), Verdict::Retry);
        assert_eq!(verdict(ConnectFailed(Auth)), Verdict::Stop(StopReason::AuthFailed));
        assert_eq!(verdict(ConnectFailed(Negotiation)), Verdict::Stop(StopReason::NegotiationFailed));
        assert_eq!(verdict(ConnectFailed(Network)), Verdict::Retry);
        assert_eq!(verdict(ConnectFailed(Rejected)), Verdict::Stop(StopReason::ConnectRejected));
        assert_eq!(verdict(ConnectFailed(Tls)), Verdict::Stop(StopReason::NegotiationFailed));
        assert_eq!(verdict(ConnectFailed(Certificate)), Verdict::Stop(StopReason::CertificateRejected));
    }

    #[test] fn every_server_ending_stops_with_its_reason() {
        use ServerEndReason as R;
        for reason in [R::LoggedOff, R::Disconnected, R::Replaced, R::LogonRefused, R::TimedOut, R::Other(Some(0x102)), R::Other(None)] {
            assert_eq!(verdict(SessionEnd::ServerClosed(reason)), Verdict::Stop(StopReason::ServerClosed(reason)), "{reason:?}");
        }
    }

    #[test] fn each_server_ending_says_why_in_one_sentence() {
        use ServerEndReason as R;
        assert_eq!(R::LoggedOff.to_string(), "You were logged off from the remote computer.");
        assert_eq!(R::Disconnected.to_string(), "An administrator or Windows disconnected the session.");
        assert_eq!(R::Replaced.to_string(), "Another connection took over the session.");
        assert_eq!(R::LogonRefused.to_string(), "The remote computer refused the logon.");
        assert_eq!(R::TimedOut.to_string(), "The session timed out on the remote computer.");
        assert_eq!(R::Other(Some(0x102)).to_string(), "The remote computer ended the session (code 0x00000102).");
        assert_eq!(R::Other(None).to_string(), "The remote computer ended the session.");
    }

    #[test] fn each_server_ending_has_a_short_name() {
        use ServerEndReason as R;
        let names: Vec<_> = [R::LoggedOff, R::Disconnected, R::Replaced, R::LogonRefused, R::TimedOut, R::Other(Some(7)), R::Other(None)]
            .iter()
            .map(|r| r.name())
            .collect();
        assert_eq!(names, ["LoggedOff", "Disconnected", "Replaced", "LogonRefused", "TimedOut", "Other", "Other"]);
    }
}
