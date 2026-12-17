//! How long an attempt waits for QUIC before it connects by TCP (recommendation 10), and what the
//! client remembers about each server for that: whether it answered QUIC in this run of the
//! program, and whether its handshake went unanswered recently (the sticky fallback).

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The wait for a server that has not answered QUIC in this run of the program.
pub(crate) const FIRST_WAIT: Duration = Duration::from_millis(400);
/// The wait for a server that answered QUIC earlier in this run: it most likely still does, and
/// landing on TCP there costs a reconnect later.
pub(crate) const KNOWN_WAIT: Duration = Duration::from_millis(1500);
/// How long an unanswered handshake keeps the client on TCP for that server, unless the route
/// changes first.
pub(crate) const STICKY_FOR: Duration = Duration::from_secs(5 * 60);

/// How long to wait for the QUIC handshake, or `None` to connect by TCP without trying it.
pub(crate) fn wait_for(server_answered_before: bool, sticky: bool) -> Option<Duration> {
    match (sticky, server_answered_before) {
        (true, _) => None,
        (false, true) => Some(KNOWN_WAIT),
        (false, false) => Some(FIRST_WAIT),
    }
}

/// The route as an attempt saw it: which network signal it read (by identity) and its count.
/// A sticky fallback ends when the same signal has counted a change since.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Route {
    pub(crate) signal: usize,
    pub(crate) count: u64,
}

#[derive(Debug, Default)]
struct Server {
    answered: bool,
    /// When the last handshake went unanswered, and on which route.
    unanswered: Option<(Instant, Route)>,
}

/// What the client knows about each server's QUIC, keyed by name and QUIC port.
#[derive(Debug, Default)]
pub(crate) struct Memory {
    servers: HashMap<(String, u16), Server>,
}

impl Memory {
    /// The wait for the next attempt to `server` (see [`wait_for`]). An unanswered handshake stops
    /// counting once [`STICKY_FOR`] has passed or the route has changed since.
    pub(crate) fn wait(&mut self, server: &(String, u16), now: Instant, route: Route) -> Option<Duration> {
        let entry = self.servers.entry(server.clone()).or_default();
        let sticky = entry.unanswered.is_some_and(|(since, seen)| {
            let route_changed = seen.signal == route.signal && seen.count != route.count;
            now.saturating_duration_since(since) < STICKY_FOR && !route_changed
        });
        if !sticky {
            entry.unanswered = None;
        }
        wait_for(entry.answered, sticky)
    }

    /// The server completed a handshake.
    pub(crate) fn answered(&mut self, server: &(String, u16)) {
        let entry = self.servers.entry(server.clone()).or_default();
        entry.answered = true;
        entry.unanswered = None;
    }

    /// The server's handshake got no answer within the wait.
    pub(crate) fn unanswered(&mut self, server: &(String, u16), now: Instant, route: Route) {
        self.servers.entry(server.clone()).or_default().unanswered = Some((now, route));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> (String, u16) {
        ("host".to_owned(), 4390)
    }

    const ROUTE: Route = Route { signal: 1, count: 0 };

    #[test]
    fn the_wait_is_short_for_a_new_server_longer_for_a_known_one_and_none_while_sticky() {
        assert_eq!(wait_for(false, false), Some(Duration::from_millis(400)));
        assert_eq!(wait_for(true, false), Some(Duration::from_millis(1500)));
        assert_eq!(wait_for(false, true), None);
        assert_eq!(wait_for(true, true), None);
    }

    #[test]
    fn a_server_that_answered_gets_the_longer_wait() {
        let mut memory = Memory::default();
        let now = Instant::now();
        assert_eq!(memory.wait(&server(), now, ROUTE), Some(FIRST_WAIT));
        memory.answered(&server());
        assert_eq!(memory.wait(&server(), now, ROUTE), Some(KNOWN_WAIT));
        assert_eq!(memory.wait(&("other".to_owned(), 4390), now, ROUTE), Some(FIRST_WAIT), "per server");
        assert_eq!(memory.wait(&("host".to_owned(), 4391), now, ROUTE), Some(FIRST_WAIT), "per port");
    }

    #[test]
    fn an_unanswered_handshake_is_sticky_for_five_minutes() {
        let mut memory = Memory::default();
        let now = Instant::now();
        memory.unanswered(&server(), now, ROUTE);
        assert_eq!(memory.wait(&server(), now + Duration::from_secs(1), ROUTE), None);
        assert_eq!(memory.wait(&server(), now + Duration::from_secs(299), ROUTE), None);
        assert_eq!(memory.wait(&server(), now + Duration::from_secs(300), ROUTE), Some(FIRST_WAIT));
        // Once over, it stays over.
        assert_eq!(memory.wait(&server(), now + Duration::from_secs(301), ROUTE), Some(FIRST_WAIT));
    }

    #[test]
    fn a_route_change_ends_the_sticky_fallback() {
        let mut memory = Memory::default();
        let now = Instant::now();
        memory.answered(&server());
        memory.unanswered(&server(), now, ROUTE);
        assert_eq!(memory.wait(&server(), now, ROUTE), None);
        // Another signal's count says nothing about this route.
        assert_eq!(memory.wait(&server(), now, Route { signal: 2, count: 5 }), None);
        assert_eq!(memory.wait(&server(), now, Route { signal: 1, count: 1 }), Some(KNOWN_WAIT));
        assert_eq!(memory.wait(&server(), now, Route { signal: 1, count: 0 }), Some(KNOWN_WAIT));
    }

    #[test]
    fn a_handshake_that_completes_ends_the_sticky_fallback() {
        let mut memory = Memory::default();
        let now = Instant::now();
        memory.unanswered(&server(), now, ROUTE);
        memory.answered(&server());
        assert_eq!(memory.wait(&server(), now, ROUTE), Some(KNOWN_WAIT));
    }
}
