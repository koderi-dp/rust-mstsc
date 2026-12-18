//! What the service knows of each logon it hands to Windows: the credentials the client
//! delegated in CredSSP, held until the provider fetches them, and per connection the client's
//! data, the session the provider named and whether the connection still stands.
//!
//! - The credentials are held in [`DelegatedCredentials`], whose three strings are wiped when it
//!   is dropped and which has no `Debug` output. They are given out once: the provider's first
//!   fetch takes them out of the holder, and every later fetch gets "no credentials". If nobody
//!   fetches them within the bound ([`CREDENTIALS_BOUND`]), they are wiped and the connection is
//!   broken off.
//! - Connection numbers start at 1 and are never reused while the service runs.
//! - The connection the client is on is the one announced last, while it stands: the server
//!   serves one client at a time, and a client that logs on replaces the one before. The session
//!   the provider named last for it is the session the service serves.
//! - A connection the provider was told of and that ends (the client went, the credentials were
//!   not fetched) is reported to the provider as broken, in the answer to its next poll; the
//!   provider then closes it. One the provider was never told of is simply forgotten.
//! - Except a dropped link (plan 6 task 14): the client's connection whose link failed after its
//!   session started is kept for the grace period ([`GRACE_PERIOD`]), with its Windows session
//!   and its agents, and Windows is told nothing. The same account coming back with the cookie
//!   rejoins it; after the grace period, or when another account logs on, it is reported broken.
//! - The server's reconnect cookie is tied to the account it was issued to: a new one for each
//!   logon's session, cleared when the session ends, when the grace period ends and when another
//!   account logs on. Another account is refused while a client is connected.
//!
//! Nothing here logs a user name, a domain or a password; connections are named by number.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rmstsc_platform::session::Sid;
use tracing::info;
use zeroize::Zeroizing;

/// How long delegated credentials wait for the provider. The provider asks for them every 250 ms
/// for up to 15 s once it has taken the connection (gate 2); twice that leaves room for its
/// polling of new connections, every 350 ms.
pub const CREDENTIALS_BOUND: Duration = Duration::from_secs(30);

/// How long the Windows session of a client whose link dropped stays attached, with its agents,
/// for the client to come back with its reconnect cookie, counted from when the service noticed
/// the drop (plan 6, decision 5: proposed, not yet decided). Windows is told of the drop only
/// after it.
pub const GRACE_PERIOD: Duration = Duration::from_secs(60);

/// The user name, domain and password a client delegated in CredSSP, as the provider gets them.
/// Wiped when dropped; no `Debug` output names any of them.
pub struct DelegatedCredentials {
    username: Zeroizing<String>,
    domain: Zeroizing<String>,
    password: Zeroizing<String>,
}

impl DelegatedCredentials {
    pub fn new(username: &str, domain: &str, password: &str) -> Self {
        Self { username: Zeroizing::new(username.to_owned()), domain: Zeroizing::new(domain.to_owned()), password: Zeroizing::new(password.to_owned()) }
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    /// Empty when the client sent none.
    pub fn domain(&self) -> &str {
        &self.domain
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    /// The same password for the account as the OS names it (`name` in `domain`). The old name
    /// and domain are wiped.
    pub fn for_account(self, name: &str, domain: &str) -> Self {
        Self { username: Zeroizing::new(name.to_owned()), domain: Zeroizing::new(domain.to_owned()), password: self.password }
    }
}

impl std::fmt::Debug for DelegatedCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DelegatedCredentials(..)")
    }
}

/// What the client said about itself while connecting (its Info Packet and Core Data), which
/// TermService asks for before the logon goes on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientData {
    /// The Info Packet's flags (MS-RDPBCGR 2.2.1.11.1.1).
    pub flags: u32,
    pub performance_flags: u32,
    pub keyboard_layout: u32,
    pub keyboard_type: u32,
    pub keyboard_subtype: u32,
    pub keyboard_function_keys: u32,
    pub ime_file_name: String,
    pub desktop_width: u16,
    pub desktop_height: u16,
}

/// What the provider's poll for new connections gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderEvent {
    /// A logon to hand to TermService.
    Incoming { connection: u32 },
    /// A connection the provider knows of ended.
    Broken { connection: u32, reason: String },
}

/// The provider's fetch of a connection's credentials.
#[derive(Debug)]
pub enum Fetch {
    /// The credentials: they are no longer held here.
    Credentials(DelegatedCredentials),
    /// Given out before; never twice.
    AlreadyGiven,
    /// No such connection, or it ended.
    Gone,
}

/// The provider named a session for a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    /// Another session than the one named before for this connection.
    pub changed: bool,
    /// The connection is the one the client is on, so the session is the one to serve.
    pub current: bool,
    /// The client's data, for the display's size.
    pub client_data: Option<ClientData>,
}

/// A connection whose credentials nobody fetched within the bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Expired {
    pub connection: u32,
    /// It was the connection the client is on.
    pub current: bool,
}

/// What became of a logon CredSSP let in ([`Handoff::logon`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogonDecision {
    /// Handed to Windows as this connection. A live connection of the same account, or a dropped
    /// one of another account, was reported broken first.
    Announced(u32),
    /// The account whose link dropped, inside its grace period: decided when the client's session
    /// starts ([`Handoff::session_started`]): with a verified cookie it rejoins its connection,
    /// otherwise it is handed to Windows then.
    Waiting,
    /// Another account's client is connected: refused, Windows never hears of it.
    Refused,
}

/// [`Handoff::logon`]'s answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogonOutcome {
    pub decision: LogonDecision,
    /// The cookie belonged to another account and is to be cleared.
    pub clear_cookie: bool,
}

/// What a started session of the client is ([`Handoff::session_started`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Started {
    /// It came back with its cookie inside the grace period: it is on its dropped connection again,
    /// in the same Windows session; Windows was told nothing. The server gives it a new cookie.
    Rejoined(u32),
    /// The session of a logon handed to Windows: a new cookie for it, tied to its account.
    Logon(u32),
    /// Resumed with a cookie, but no logon of this connection was checked (the server skips the
    /// check for a verified cookie under plain HYBRID security), so its account is not known:
    /// to be ended, and the cookie cleared.
    Unchecked,
    /// Nothing known of it.
    Unknown,
}

/// What became of a connection whose client's connection ended ([`Handoff::connection_ended`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The link dropped: Windows is not told, the session stays attached for the grace period.
    Parked(u32),
    /// Broken off: Windows hears of it on its next poll. `clear_cookie`: it was the client's.
    Broken { connection: u32, clear_cookie: bool },
}

/// What the provider's close of a connection ended ([`Handoff::close`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Closed {
    /// It was the connection the client is on.
    pub current: bool,
    /// It was the connection of a client whose link dropped, in its grace period.
    pub parked: bool,
    /// The session the provider named for it last.
    pub session: Option<u32>,
    /// Someone was seen logged on in that session while the service served it.
    pub logged_on: bool,
}

impl Closed {
    /// The connection the service served (the client's, or a dropped one's in its grace period).
    pub fn served(&self) -> bool {
        self.current || self.parked
    }
}

/// What a provider that went away took with it ([`Handoff::provider_gone`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gone {
    /// The connections it knew of, now forgotten.
    pub connections: usize,
    /// The client's connection was among them.
    pub current: bool,
    /// The connection in its grace period was among them.
    pub parked: bool,
}

struct Connection {
    /// Taken out by the provider's first fetch.
    credentials: Option<DelegatedCredentials>,
    announced_at: Instant,
    /// The client's address, to know the connection when the server reports it ended.
    peer: Option<SocketAddr>,
    client_data: Option<ClientData>,
    session: Option<u32>,
    /// The provider was told of it (its poll took it).
    delivered: bool,
    broken: bool,
    /// The account that logged on.
    account: Sid,
    /// The client's session started (the server gave it a cookie).
    activated: bool,
    /// Someone was seen logged on in its session.
    logged_on: bool,
}

/// The connection of a client whose link dropped, kept for the grace period.
#[derive(Clone, Copy)]
struct Parked {
    connection: u32,
    since: Instant,
}

/// A logon of the account whose link dropped, waiting for its session to start: it rejoins with a
/// verified cookie, otherwise it is handed to Windows.
struct Waiting {
    peer: Option<SocketAddr>,
    credentials: DelegatedCredentials,
    account: Sid,
}

#[derive(Default)]
struct State {
    next: u32,
    connections: BTreeMap<u32, Connection>,
    incoming: VecDeque<u32>,
    broken: VecDeque<(u32, String)>,
    /// The connection the client is on.
    current: Option<u32>,
    /// The client data of a logon not announced yet (with plain HYBRID the client sends it
    /// before its credentials are checked).
    unclaimed: Option<ClientData>,
    /// The address of the client whose logon runs now.
    logging_on: Option<SocketAddr>,
    /// The connection whose link dropped, in its grace period.
    parked: Option<Parked>,
    /// A logon of its account that may rejoin it.
    waiting: Option<Waiting>,
    /// The account the server's cookie was issued to; `None` while no cookie is out.
    cookie_owner: Option<Sid>,
}

impl State {
    /// The connection the service serves: the client's, else the one in its grace period.
    fn served(&self) -> Option<u32> {
        self.current.or(self.parked.map(|p| p.connection))
    }
}

/// The logons handed to Windows; shared by the server (which announces them) and the control
/// pipe (where the provider takes them).
pub struct Handoff {
    state: Mutex<State>,
    changed: Condvar,
    bound: Duration,
    grace: Duration,
}

impl Handoff {
    /// Credentials nobody fetches are wiped after `bound`; a dropped link is waited for `grace`.
    pub fn new(bound: Duration, grace: Duration) -> Self {
        Self { state: Mutex::new(State { next: 1, ..State::default() }), changed: Condvar::new(), bound, grace }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// How long a dropped link is waited for.
    pub fn grace(&self) -> Duration {
        self.grace
    }

    /// A client is about to log on from `peer` (before its CredSSP exchange).
    pub fn before_logon(&self, peer: SocketAddr) {
        self.lock().logging_on = Some(peer);
    }

    /// CredSSP authenticated `credentials` of `account` (the SID the logon resolved to).
    ///
    /// - Another account than that of the client connected now is refused.
    /// - A cookie of another account is to be cleared.
    /// - The account whose link dropped, inside its grace period and holding the cookie, waits
    ///   for its session to start ([`LogonDecision::Waiting`]); any other account ends that grace
    ///   period (the dropped connection is reported broken).
    /// - Otherwise the logon is a new connection, announced to the provider. A live connection of
    ///   the same account (a client that came back before the server noticed its link dropped) is
    ///   reported broken first, so the provider hears of one connection ending and then of one
    ///   beginning.
    pub fn logon(&self, credentials: DelegatedCredentials, account: Sid) -> LogonOutcome {
        let mut state = self.lock();
        if let Some(live) = state.current.and_then(|id| state.connections.get(&id))
            && live.account != account
        {
            return LogonOutcome { decision: LogonDecision::Refused, clear_cookie: false };
        }
        let clear_cookie = state.cookie_owner.as_ref().is_some_and(|owner| *owner != account);
        if clear_cookie {
            state.cookie_owner = None;
        }
        if let Some(parked) = state.parked {
            let same = state.connections.get(&parked.connection).is_some_and(|c| c.account == account);
            if same && state.cookie_owner.as_ref() == Some(&account) {
                let peer = state.logging_on.take();
                state.waiting = Some(Waiting { peer, credentials, account });
                return LogonOutcome { decision: LogonDecision::Waiting, clear_cookie };
            }
            Self::break_off(&mut state, parked.connection, "another logon replaced it");
        }
        if let Some(live) = state.current {
            Self::break_off(&mut state, live, "a new logon of the same account replaced it");
        }
        let peer = state.logging_on.take();
        let id = Self::announce_in(&mut state, credentials, account, peer);
        drop(state);
        self.changed.notify_all();
        LogonOutcome { decision: LogonDecision::Announced(id), clear_cookie }
    }

    /// Announces a new connection; its number.
    fn announce_in(state: &mut State, credentials: DelegatedCredentials, account: Sid, peer: Option<SocketAddr>) -> u32 {
        let id = state.next;
        state.next = state.next.checked_add(1).unwrap_or(1);
        let client_data = state.unclaimed.take();
        state.connections.insert(
            id,
            Connection {
                credentials: Some(credentials),
                announced_at: Instant::now(),
                peer,
                client_data,
                session: None,
                delivered: false,
                broken: false,
                account,
                activated: false,
                logged_on: false,
            },
        );
        state.incoming.push_back(id);
        state.current = Some(id);
        info!(connection = id, "a logon passed CredSSP; it waits for Windows' Remote Desktop service");
        id
    }

    /// The client's session from `peer` started; `resumed`: with a cookie the server verified.
    /// See [`Started`].
    pub fn session_started(&self, peer: Option<SocketAddr>, resumed: bool) -> Started {
        let mut state = self.lock();
        let started = if let Some(waiting) = state.waiting.take_if(|w| w.peer == peer) {
            match state.parked {
                Some(parked) if resumed && state.connections.contains_key(&parked.connection) => {
                    // The credentials of this logon are not needed: dropped (wiped) here.
                    drop(waiting);
                    state.parked = None;
                    state.unclaimed = None;
                    let connection = parked.connection;
                    if let Some(entry) = state.connections.get_mut(&connection) {
                        entry.peer = peer;
                    }
                    state.current = Some(connection);
                    Started::Rejoined(connection)
                }
                parked => {
                    if let Some(parked) = parked {
                        Self::break_off(&mut state, parked.connection, "the client came back without its cookie");
                    }
                    let id = Self::announce_in(&mut state, waiting.credentials, waiting.account, peer);
                    Self::activate(&mut state, id);
                    Started::Logon(id)
                }
            }
        } else if let Some(id) = state.connections.iter().find(|(_, c)| c.peer.is_some() && c.peer == peer && !c.broken).map(|(id, _)| *id) {
            Self::activate(&mut state, id);
            Started::Logon(id)
        } else if resumed {
            state.cookie_owner = None;
            Started::Unchecked
        } else {
            Started::Unknown
        };
        drop(state);
        self.changed.notify_all();
        started
    }

    /// Connection `id`'s client got its session: the cookie the server gives it now is its account's.
    fn activate(state: &mut State, id: u32) {
        if let Some(connection) = state.connections.get_mut(&id) {
            connection.activated = true;
            state.cookie_owner = Some(connection.account.clone());
        }
    }

    /// Whether the client's connection is the one from `peer`, and its logon was handed to Windows
    /// (or it rejoined the session one was handed to): only such a connection carries anything
    /// beside RDP inside QUIC (plan 7).
    pub fn carries_the_client(&self, peer: Option<SocketAddr>) -> bool {
        let Some(peer) = peer else { return false };
        let state = self.lock();
        state.current.and_then(|id| state.connections.get(&id)).is_some_and(|c| c.peer == Some(peer) && c.activated && !c.broken)
    }

    /// The client sent its data: for the logon being made, or the connection announced last if it
    /// has none yet.
    pub fn set_client_data(&self, data: ClientData) {
        let mut state = self.lock();
        let current = state.current;
        match current.and_then(|id| state.connections.get_mut(&id)).filter(|c| !c.broken && c.client_data.is_none()) {
            Some(connection) => connection.client_data = Some(data),
            None => state.unclaimed = Some(data),
        }
    }

    /// The server's connection from `peer` ended; `dropped`: not by the client's own disconnect.
    ///
    /// The client's connection whose link dropped, after its session started and while it holds
    /// the cookie, is kept for the grace period: Windows is not told. Any other is broken off.
    pub fn connection_ended(&self, peer: SocketAddr, dropped: bool) -> Option<Ended> {
        self.connection_ended_since(peer, dropped, None)
    }

    /// As [`Handoff::connection_ended`]; a parked connection's grace period is counted from
    /// `silent_since` when given (the moment a client inside QUIC went silent: the connection ends
    /// only at its idle time, and the grace is part of that, not added to it), else from now.
    pub fn connection_ended_since(&self, peer: SocketAddr, dropped: bool, silent_since: Option<Instant>) -> Option<Ended> {
        let mut state = self.lock();
        if state.logging_on == Some(peer) {
            state.logging_on = None;
            state.unclaimed = None;
        }
        if state.waiting.as_ref().is_some_and(|w| w.peer == Some(peer)) {
            // A logon that was to rejoin, whose connection ended first: its credentials are wiped.
            state.waiting = None;
        }
        let id = state.connections.iter().find(|(_, c)| c.peer == Some(peer) && !c.broken).map(|(id, _)| *id)?;
        let is_current = state.current == Some(id);
        let entry = state.connections.get(&id)?;
        let keep = is_current && dropped && entry.activated && state.cookie_owner.as_ref() == Some(&entry.account);
        let ended = if keep {
            state.current = None;
            state.parked = Some(Parked { connection: id, since: silent_since.unwrap_or_else(Instant::now) });
            info!(connection = id, "the client's link dropped; its Windows session waits for it");
            Ended::Parked(id)
        } else {
            let clear_cookie = is_current && state.cookie_owner.is_some();
            if clear_cookie {
                state.cookie_owner = None;
            }
            Self::break_off(&mut state, id, "the client's connection ended");
            info!(connection = id, "the client's connection ended");
            Ended::Broken { connection: id, clear_cookie }
        };
        drop(state);
        self.changed.notify_all();
        Some(ended)
    }

    /// Ends the grace period of the dropped connection if it is over at `now`: it is broken off
    /// (Windows hears of it) and the cookie is to be cleared. Its number.
    pub fn expire_grace(&self, now: Instant) -> Option<u32> {
        let mut state = self.lock();
        let parked = state.parked.filter(|p| now.saturating_duration_since(p.since) >= self.grace)?;
        state.cookie_owner = None;
        state.waiting = None;
        Self::break_off(&mut state, parked.connection, "the client did not come back in time");
        drop(state);
        self.changed.notify_all();
        Some(parked.connection)
    }

    /// Breaks connection `id` off: its credentials are wiped; the provider hears of it if it was
    /// told of the connection, otherwise the connection is forgotten.
    fn break_off(state: &mut State, id: u32, reason: &str) {
        if state.current == Some(id) {
            state.current = None;
        }
        if state.parked.is_some_and(|p| p.connection == id) {
            state.parked = None;
        }
        let Some(connection) = state.connections.get_mut(&id) else { return };
        connection.credentials = None;
        connection.broken = true;
        if connection.delivered {
            state.broken.push_back((id, reason.to_owned()));
        } else {
            state.incoming.retain(|queued| *queued != id);
            state.connections.remove(&id);
        }
    }

    /// The provider's poll: a connection broken off, else a new one, waiting at most `timeout`.
    pub fn next_event(&self, timeout: Duration) -> Option<ProviderEvent> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if let Some((connection, reason)) = state.broken.pop_front() {
                return Some(ProviderEvent::Broken { connection, reason });
            }
            if let Some(connection) = state.incoming.pop_front() {
                if let Some(entry) = state.connections.get_mut(&connection) {
                    entry.delivered = true;
                }
                return Some(ProviderEvent::Incoming { connection });
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            state = self.changed.wait_timeout(state, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
    }

    /// Whether connection `id` stands.
    pub fn accept(&self, id: u32) -> bool {
        self.lock().connections.get(&id).is_some_and(|c| !c.broken)
    }

    /// The provider fetches connection `id`'s credentials.
    pub fn take_credentials(&self, id: u32) -> Fetch {
        let mut state = self.lock();
        match state.connections.get_mut(&id).filter(|c| !c.broken) {
            None => Fetch::Gone,
            Some(connection) => match connection.credentials.take() {
                Some(credentials) => Fetch::Credentials(credentials),
                None => Fetch::AlreadyGiven,
            },
        }
    }

    /// Connection `id`'s client data: `None` for no such connection, `Some(None)` while the client
    /// has not sent it.
    pub fn client_data(&self, id: u32) -> Option<Option<ClientData>> {
        self.lock().connections.get(&id).filter(|c| !c.broken).map(|c| c.client_data.clone())
    }

    /// The provider named session `session` for connection `id`. `None` for no such connection.
    pub fn bind(&self, id: u32, session: u32) -> Option<Binding> {
        let mut state = self.lock();
        let current = state.served() == Some(id);
        let connection = state.connections.get_mut(&id).filter(|c| !c.broken)?;
        let changed = connection.session != Some(session);
        if changed {
            connection.logged_on = false;
        }
        connection.session = Some(session);
        Some(Binding { changed, current, client_data: connection.client_data.clone() })
    }

    /// The session named for connection the client is on, with that connection's number, if one
    /// was named.
    pub fn current_binding(&self) -> Option<(u32, u32)> {
        let state = self.lock();
        let id = state.current?;
        Some((id, state.connections.get(&id)?.session?))
    }

    /// Someone is logged on in the served session (the service saw it).
    pub fn note_logged_on(&self) {
        let mut state = self.lock();
        if let Some(id) = state.served()
            && let Some(connection) = state.connections.get_mut(&id)
            && connection.session.is_some()
        {
            connection.logged_on = true;
        }
    }

    /// The provider closed connection `id`. `None` if it was not known.
    pub fn close(&self, id: u32) -> Option<Closed> {
        let mut state = self.lock();
        let current = state.current == Some(id);
        let parked = state.parked.is_some_and(|p| p.connection == id);
        let connection = state.connections.remove(&id)?;
        if current {
            state.current = None;
        }
        if parked {
            state.parked = None;
            state.waiting = None;
        }
        if current || parked {
            state.cookie_owner = None;
        }
        state.incoming.retain(|queued| *queued != id);
        state.broken.retain(|(queued, _)| *queued != id);
        drop(state);
        info!(connection = id, "Windows' Remote Desktop service closed the connection");
        Some(Closed { current, parked, session: connection.session, logged_on: connection.logged_on })
    }

    /// The provider went away (TermService stopped or restarted): every connection it was told of
    /// is forgotten, the client's and the dropped one's included; logons it has not taken yet
    /// wait for the next provider.
    pub fn provider_gone(&self) -> Gone {
        let mut state = self.lock();
        let known: Vec<u32> = state.connections.iter().filter(|(_, c)| c.delivered).map(|(id, _)| *id).collect();
        let mut gone = Gone { connections: known.len(), ..Gone::default() };
        for id in known {
            state.connections.remove(&id);
            if state.current == Some(id) {
                state.current = None;
                gone.current = true;
            }
            if state.parked.is_some_and(|p| p.connection == id) {
                state.parked = None;
                state.waiting = None;
                gone.parked = true;
            }
        }
        state.broken.clear();
        if gone.current || gone.parked {
            state.cookie_owner = None;
        }
        drop(state);
        self.changed.notify_all();
        gone
    }

    /// Wipes the credentials nobody fetched within the bound and breaks their connections off.
    pub fn expire(&self, now: Instant) -> Vec<Expired> {
        let mut state = self.lock();
        let late: Vec<u32> = state
            .connections
            .iter()
            .filter(|(_, c)| !c.broken && c.credentials.is_some() && now.saturating_duration_since(c.announced_at) >= self.bound)
            .map(|(id, _)| *id)
            .collect();
        let expired = late
            .into_iter()
            .map(|id| {
                let current = state.current == Some(id);
                if current {
                    state.cookie_owner = None;
                }
                Self::break_off(&mut state, id, "the credentials were not fetched in time");
                Expired { connection: id, current }
            })
            .collect::<Vec<_>>();
        drop(state);
        if !expired.is_empty() {
            self.changed.notify_all();
        }
        expired
    }

    /// The session the provider named for the connection the service serves: the client's, or,
    /// in its grace period, the one whose link dropped.
    pub fn served_session(&self) -> Option<u32> {
        let state = self.lock();
        state.served().and_then(|id| state.connections.get(&id)).and_then(|c| c.session)
    }

    /// How many connections hold credentials (for tests: the holder is empty once fetched).
    pub fn credentials_held(&self) -> usize {
        let state = self.lock();
        state.connections.values().filter(|c| c.credentials.is_some()).count() + usize::from(state.waiting.is_some())
    }
}
