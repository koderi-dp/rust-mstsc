use std::time::{Duration, Instant};

use crate::{Backoff, ConnectFailure, SessionEnd, StopReason, Verdict, verdict};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// Attempts allowed per outage once a session has been established.
    pub max_attempts: u32,
    /// Attempts allowed when no connection has ever been established.
    pub initial_attempts: u32,
    /// Total time an outage may last.
    pub max_outage: Duration,
    /// A connection must last this long to count as stable (resets the counter).
    pub stable_after: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_attempts: 20,
            initial_attempts: 3,
            max_outage: Duration::from_secs(300),
            stable_after: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    Stop(StopReason),
    RetryAfter { attempt: u32, delay: Duration },
}

pub struct ReconnectController {
    backoff: Backoff,
    limits: Limits,
    attempts: u32,
    outage_start: Option<Instant>,
    /// Start of the current connection; consumed by `on_end`.
    connected_at: Option<Instant>,
    ever_connected: bool,
}

impl ReconnectController {
    pub fn new(backoff: Backoff, limits: Limits) -> Self {
        Self { backoff, limits, attempts: 0, outage_start: None, connected_at: None, ever_connected: false }
    }

    /// Records a connection. Does not reset the attempt counter; only a stable
    /// connection ending does (see `on_end`).
    pub fn on_connected(&mut self, now: Instant) {
        self.connected_at = Some(now);
        self.ever_connected = true;
    }

    pub fn on_end(&mut self, end: SessionEnd, now: Instant, jitter: f64) -> Decision {
        // Before the first success a rejected login or failed TLS handshake would just repeat
        // (and may lock the account); afterwards the link itself may have broken the handshake.
        let end = match end {
            SessionEnd::ConnectFailed(ConnectFailure::Rejected | ConnectFailure::Tls) if self.ever_connected => {
                SessionEnd::ConnectFailed(ConnectFailure::Network)
            }
            other => other,
        };
        if let Verdict::Stop(r) = verdict(end) {
            return Decision::Stop(r);
        }
        // Consume the connection so a later failure cannot count it as stable again.
        let was_stable = self
            .connected_at
            .take()
            .is_some_and(|at| now.saturating_duration_since(at) >= self.limits.stable_after);
        if was_stable {
            self.attempts = 0;
            self.outage_start = Some(now);
        }
        let outage_start = *self.outage_start.get_or_insert(now);
        if now.saturating_duration_since(outage_start) > self.limits.max_outage {
            return Decision::Stop(StopReason::OutageTooLong);
        }
        let limit = if self.ever_connected { self.limits.max_attempts } else { self.limits.initial_attempts };
        if self.attempts >= limit {
            return Decision::Stop(StopReason::AttemptsExhausted);
        }
        self.attempts += 1;
        Decision::RetryAfter { attempt: self.attempts, delay: self.backoff.delay(self.attempts, jitter) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConnectFailure;
    use std::time::{Duration, Instant};

    fn ctl() -> (ReconnectController, Instant) {
        (ReconnectController::new(Backoff::default(), Limits::default()), Instant::now())
    }
    fn s(n: u64) -> Duration { Duration::from_secs(n) }

    #[test] fn drop_after_stable_session_retries_immediately_then_backs_off() {
        let (mut c, t0) = ctl();
        c.on_connected(t0);
        let t1 = t0 + s(60);
        assert_eq!(c.on_end(SessionEnd::TransportLost, t1, 1.0),
                   Decision::RetryAfter { attempt: 1, delay: Duration::ZERO });
        assert_eq!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Network), t1 + s(1), 1.0),
                   Decision::RetryAfter { attempt: 2, delay: Duration::from_millis(250) });
    }
    #[test] fn stops_after_max_attempts() {
        let (mut c, t0) = ctl();
        c.on_connected(t0);
        let t1 = t0 + s(60);
        for n in 1..=20 {
            assert!(matches!(c.on_end(SessionEnd::TransportLost, t1, 0.0),
                             Decision::RetryAfter { attempt, .. } if attempt == n));
        }
        assert_eq!(c.on_end(SessionEnd::TransportLost, t1, 0.0),
                   Decision::Stop(StopReason::AttemptsExhausted));
    }
    #[test] fn short_connection_does_not_reset_attempts() {
        let (mut c, t0) = ctl();
        c.on_connected(t0);
        let mut t = t0 + s(60);
        assert!(matches!(c.on_end(SessionEnd::TransportLost, t, 0.0), Decision::RetryAfter { attempt: 1, .. }));
        t += s(1); c.on_connected(t);
        t += s(5);
        assert!(matches!(c.on_end(SessionEnd::TransportLost, t, 0.0), Decision::RetryAfter { attempt: 2, .. }));
    }
    #[test] fn stable_reconnection_resets_attempts() {
        let (mut c, t0) = ctl();
        c.on_connected(t0);
        let mut t = t0 + s(60);
        c.on_end(SessionEnd::TransportLost, t, 0.0);
        c.on_end(SessionEnd::TransportLost, t, 0.0);
        t += s(1); c.on_connected(t);
        t += s(30);
        assert!(matches!(c.on_end(SessionEnd::TransportLost, t, 0.0), Decision::RetryAfter { attempt: 1, .. }));
    }
    #[test] fn outage_longer_than_budget_stops() {
        let (mut c, t0) = ctl();
        c.on_connected(t0);
        let t1 = t0 + s(60);
        c.on_end(SessionEnd::TransportLost, t1, 0.0);
        assert_eq!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Network), t1 + s(301), 0.0),
                   Decision::Stop(StopReason::OutageTooLong));
    }
    #[test] fn initial_connect_gives_up_after_three_attempts() {
        let (mut c, t0) = ctl();
        let net = SessionEnd::ConnectFailed(ConnectFailure::Network);
        for n in 1..=3 {
            assert!(matches!(c.on_end(net, t0, 0.0), Decision::RetryAfter { attempt, .. } if attempt == n));
        }
        assert_eq!(c.on_end(net, t0, 0.0), Decision::Stop(StopReason::AttemptsExhausted));
    }
    #[test] fn stop_verdicts_pass_through() {
        let (mut c, t0) = ctl();
        assert_eq!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Auth), t0, 0.0),
                   Decision::Stop(StopReason::AuthFailed));
    }
    #[test] fn rejection_before_first_connection_stops() {
        let (mut c, t0) = ctl();
        assert_eq!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Rejected), t0, 0.0),
                   Decision::Stop(StopReason::ConnectRejected));
        assert_eq!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Tls), t0, 0.0),
                   Decision::Stop(StopReason::NegotiationFailed));
    }
    #[test] fn rejection_after_a_connection_is_retried() {
        let (mut c, t0) = ctl();
        c.on_connected(t0);
        assert!(matches!(c.on_end(SessionEnd::TransportLost, t0 + s(60), 0.0), Decision::RetryAfter { attempt: 1, .. }));
        assert!(matches!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Rejected), t0 + s(61), 0.0),
                         Decision::RetryAfter { attempt: 2, .. }));
        assert!(matches!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Tls), t0 + s(62), 0.0),
                         Decision::RetryAfter { attempt: 3, .. }));
        // A wrong password is never retried, even after a connection.
        assert_eq!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Auth), t0 + s(63), 0.0),
                   Decision::Stop(StopReason::AuthFailed));
    }
    #[test] fn a_rejected_certificate_is_never_retried_even_after_a_connection() {
        // The server's certificate arrived whole and validation turned it down: a decision for the
        // user, not a link that broke during the handshake.
        let (mut c, t0) = ctl();
        let rejected = SessionEnd::ConnectFailed(ConnectFailure::Certificate);
        assert_eq!(c.on_end(rejected, t0, 0.0), Decision::Stop(StopReason::CertificateRejected));
        let (mut c, t0) = ctl();
        c.on_connected(t0);
        assert!(matches!(c.on_end(SessionEnd::TransportLost, t0 + s(60), 0.0), Decision::RetryAfter { attempt: 1, .. }));
        assert_eq!(c.on_end(rejected, t0 + s(61), 0.0), Decision::Stop(StopReason::CertificateRejected));
    }
    #[test] fn a_server_ending_is_never_retried_and_keeps_its_reason() {
        use crate::ServerEndReason as R;
        for reason in [R::LoggedOff, R::Disconnected, R::Replaced, R::LogonRefused, R::TimedOut, R::Other(Some(0x102)), R::Other(None)] {
            let (mut c, t0) = ctl();
            assert_eq!(c.on_end(SessionEnd::ServerClosed(reason), t0, 0.0), Decision::Stop(StopReason::ServerClosed(reason)));
            // Also after a connection and a reconnect.
            let (mut c, t0) = ctl();
            c.on_connected(t0);
            assert!(matches!(c.on_end(SessionEnd::TransportLost, t0 + s(60), 0.0), Decision::RetryAfter { attempt: 1, .. }));
            c.on_connected(t0 + s(61));
            assert_eq!(c.on_end(SessionEnd::ServerClosed(reason), t0 + s(62), 0.0), Decision::Stop(StopReason::ServerClosed(reason)));
        }
    }
    #[test] fn delay_never_exceeds_fifteen_seconds() {
        let (mut c, t0) = ctl();
        c.on_connected(t0);
        for _ in 0..20 {
            if let Decision::RetryAfter { delay, .. } = c.on_end(SessionEnd::TransportLost, t0 + s(60), 1.0) {
                assert!(delay <= s(15));
            }
        }
    }
}
