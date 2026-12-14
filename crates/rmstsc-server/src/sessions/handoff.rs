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
//!
//! Nothing here logs a user name, a domain or a password; connections are named by number.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tracing::info;
use zeroize::Zeroizing;

/// How long delegated credentials wait for the provider. The provider asks for them every 250 ms
/// for up to 15 s once it has taken the connection (gate 2); twice that leaves room for its
/// polling of new connections, every 350 ms.
pub const CREDENTIALS_BOUND: Duration = Duration::from_secs(30);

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
}

/// The logons handed to Windows; shared by the server (which announces them) and the control
/// pipe (where the provider takes them).
pub struct Handoff {
    state: Mutex<State>,
    changed: Condvar,
    bound: Duration,
}

impl Handoff {
    /// Credentials nobody fetches are wiped after `bound`.
    pub fn new(bound: Duration) -> Self {
        Self { state: Mutex::new(State { next: 1, ..State::default() }), changed: Condvar::new(), bound }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A client is about to log on from `peer` (before its CredSSP exchange).
    pub fn before_logon(&self, peer: SocketAddr) {
        self.lock().logging_on = Some(peer);
    }

    /// CredSSP authenticated `credentials`: a new connection, to be announced to the provider.
    /// Its number.
    pub fn announce(&self, credentials: DelegatedCredentials) -> u32 {
        let mut state = self.lock();
        let id = state.next;
        state.next = state.next.checked_add(1).unwrap_or(1);
        let client_data = state.unclaimed.take();
        let peer = state.logging_on.take();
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
            },
        );
        state.incoming.push_back(id);
        state.current = Some(id);
        drop(state);
        self.changed.notify_all();
        info!(connection = id, "a logon passed CredSSP; it waits for Windows' Remote Desktop service");
        id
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

    /// The server's connection from `peer` ended: the connection it carried is broken off. Its
    /// number, if there was one.
    pub fn connection_ended(&self, peer: SocketAddr) -> Option<u32> {
        let mut state = self.lock();
        if state.logging_on == Some(peer) {
            state.logging_on = None;
            state.unclaimed = None;
        }
        let id = state.connections.iter().find(|(_, c)| c.peer == Some(peer) && !c.broken).map(|(id, _)| *id)?;
        Self::break_off(&mut state, id, "the client's connection ended");
        drop(state);
        self.changed.notify_all();
        info!(connection = id, "the client's connection ended");
        Some(id)
    }

    /// Breaks connection `id` off: its credentials are wiped; the provider hears of it if it was
    /// told of the connection, otherwise the connection is forgotten.
    fn break_off(state: &mut State, id: u32, reason: &str) {
        if state.current == Some(id) {
            state.current = None;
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
        let current = state.current == Some(id);
        let connection = state.connections.get_mut(&id).filter(|c| !c.broken)?;
        let changed = connection.session != Some(session);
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

    /// The provider closed connection `id`. Whether it was the client's, `None` if it was not known.
    pub fn close(&self, id: u32) -> Option<bool> {
        let mut state = self.lock();
        let current = state.current == Some(id);
        state.connections.remove(&id)?;
        if current {
            state.current = None;
        }
        state.incoming.retain(|queued| *queued != id);
        state.broken.retain(|(queued, _)| *queued != id);
        drop(state);
        info!(connection = id, "Windows' Remote Desktop service closed the connection");
        Some(current)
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

    /// The session the provider named for the connection the client is on.
    pub fn served_session(&self) -> Option<u32> {
        let state = self.lock();
        state.current.and_then(|id| state.connections.get(&id)).and_then(|c| c.session)
    }

    /// How many connections hold credentials (for tests: the holder is empty once fetched).
    pub fn credentials_held(&self) -> usize {
        self.lock().connections.values().filter(|c| c.credentials.is_some()).count()
    }
}
