//! Notices when the network returns, so a reconnect does not sit out its backoff wait.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// How often the route to the server is looked at.
const ROUTE_POLL: Duration = Duration::from_secs(1);
/// A name lookup that takes longer than this is tried again on the next poll.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(2);

/// Counts network changes and wakes whoever waits for one. Cloneable; all clones share one count.
#[derive(Clone, Debug, Default)]
pub struct NetworkChanges(Arc<Shared>);

#[derive(Debug, Default)]
struct Shared {
    count: AtomicU64,
    notify: Notify,
}

impl NetworkChanges {
    /// Records that the network changed in a way that makes a new connection attempt worthwhile.
    pub fn signal(&self) {
        self.0.count.fetch_add(1, Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }

    /// Tells this signal (and its clones) apart from others.
    pub(crate) fn id(&self) -> usize {
        Arc::as_ptr(&self.0).addr()
    }

    pub(crate) fn count(&self) -> u64 {
        self.0.count.load(Ordering::SeqCst)
    }

    /// Returns once the count differs from `seen`; at once if it already does.
    pub(crate) async fn changed_since(&self, seen: u64) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            // Register before looking at the count, so a signal in between is not missed.
            notified.as_mut().enable();
            if self.count() != seen {
                return;
            }
            notified.await;
        }
    }
}

/// Whether a new local address is a reason to try connecting now: a route that appeared, or a
/// different address. A route that disappeared is not: there is nothing to connect over.
pub(crate) fn route_changed(before: Option<IpAddr>, after: Option<IpAddr>) -> bool {
    after.is_some() && after != before
}

/// The local address the OS would use to reach `server`, or `None` without a route. Connecting a
/// UDP socket only selects the route; nothing is sent.
pub(crate) fn local_address_towards(server: SocketAddr) -> Option<IpAddr> {
    let any: SocketAddr = if server.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = UdpSocket::bind(any).ok()?;
    socket.connect(server).ok()?;
    let local = socket.local_addr().ok()?.ip();
    // Without a network some systems answer with no address or with loopback.
    let usable = !local.is_unspecified() && (!local.is_loopback() || server.ip().is_loopback());
    usable.then_some(local)
}

/// Remembers the last local address and says when it changed in a way worth a new attempt.
#[derive(Debug, Default)]
pub(crate) struct RouteTracker {
    last: Option<Option<IpAddr>>,
}

impl RouteTracker {
    /// The first observation only sets the starting point.
    pub(crate) fn observe(&mut self, now: Option<IpAddr>) -> bool {
        let changed = self.last.is_some_and(|before| route_changed(before, now));
        self.last = Some(now);
        changed
    }
}

/// Watches the route to `host` and signals `changes` when it appears or moves to another local
/// address. The server's address is looked up once and kept, so the watch needs no name lookup
/// while the network is down. Runs until aborted or until its runtime ends.
pub fn watch_route(host: String, port: u16, changes: NetworkChanges) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut server: Option<SocketAddr> = None;
        let mut tracker = RouteTracker::default();
        let mut tick = tokio::time::interval(ROUTE_POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if server.is_none() {
                let lookup = tokio::net::lookup_host((host.as_str(), port));
                server = match tokio::time::timeout(RESOLVE_TIMEOUT, lookup).await {
                    Ok(Ok(mut addresses)) => addresses.next(),
                    _ => None,
                };
            }
            if tracker.observe(server.and_then(local_address_towards)) {
                tracing::info!("the route to the server appeared or changed; retrying now");
                changes.signal();
            }
        }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn ip(last: u8) -> Option<IpAddr> {
        Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, last)))
    }

    #[test] fn a_route_that_appears_or_moves_is_a_change() {
        assert!(route_changed(None, ip(7)));
        assert!(route_changed(ip(7), ip(8)));
    }
    #[test] fn a_route_that_stays_or_disappears_is_not_a_change() {
        assert!(!route_changed(ip(7), ip(7)));
        assert!(!route_changed(ip(7), None));
        assert!(!route_changed(None, None));
    }
    #[test] fn the_first_observation_is_only_the_starting_point() {
        let mut tracker = RouteTracker::default();
        assert!(!tracker.observe(ip(7)));
        assert!(!tracker.observe(ip(7)));
        assert!(!tracker.observe(None));
        assert!(tracker.observe(ip(7)), "the route came back");
        assert!(tracker.observe(ip(8)), "the address changed");
    }
    #[test] fn starting_without_a_route_and_gaining_one_is_a_change() {
        let mut tracker = RouteTracker::default();
        assert!(!tracker.observe(None));
        assert!(tracker.observe(ip(7)));
    }
    #[test] fn a_loopback_server_is_reached_from_a_loopback_address() {
        let server: SocketAddr = (Ipv4Addr::LOCALHOST, 3389).into();
        assert_eq!(local_address_towards(server), Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }
    #[tokio::test] async fn a_signal_wakes_a_waiter_and_is_seen_by_a_later_one() {
        let changes = NetworkChanges::default();
        let seen = changes.count();
        let waiter = tokio::spawn({
            let changes = changes.clone();
            async move { changes.changed_since(seen).await }
        });
        tokio::task::yield_now().await;
        changes.signal();
        waiter.await.unwrap();
        // Already changed: returns without another signal.
        changes.changed_since(seen).await;
    }
}
