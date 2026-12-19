//! Real Windows sessions (plan 6, stage 2): the service's side of IronRDP's TermService protocol
//! provider, in place of upstream's "companion". A logon through the service's listener becomes a
//! Windows session that Windows' Remote Desktop service (TermService) creates or rejoins.
//!
//! How a logon goes (the order gate 2 recorded on the test machine):
//!
//! 1. The client connects to the service and passes TLS and CredSSP, where Windows (Negotiate)
//!    checks its password. A wrong password ends there: it never reaches the provider, counts in
//!    the throttle, and is not retried.
//! 2. The server's validator hands the delegated credentials to [`WindowsSessions`] (as
//!    [`LogonHandoff`]). The account is looked up so the domain is filled in (the one the OS
//!    resolves, or the machine's name for a local account; Windows' logon refuses an empty one),
//!    and the logon is announced: [`handoff::Handoff`] holds the credentials, wiped on drop.
//! 3. The provider, polling the control pipe, takes the connection, fetches the credentials once
//!    (the holder is empty after that) and, when TermService asks, the client's data (flags,
//!    keyboard, desktop size), answered only once the client has sent it.
//! 4. TermService creates a session, or a temporary one and then the user's disconnected one, and
//!    the provider names it, several times and from several callbacks. The latest named wins: the
//!    display's size is written for it, and the service serves it: the screen agent starts there
//!    before the logon completes (so the client sees Windows' logon screen and its prompts), and
//!    moves, with a key frame, when the number changes. The user agent runs once the session's
//!    user is the client's account.
//! 5. Credentials nobody fetches within the bound are wiped and the client's connection closed;
//!    when the client's connection ends, the provider hears of it on its next poll; when the
//!    provider closes the client's connection, the client's session ends.
//!
//! The session's lifecycle (plan 6 task 14; the decisions are [`Handoff`]'s, the reactions
//! [`WindowsSessions`]'):
//!
//! - **The client leaves on purpose** (its disconnect, or its socket closed in order): Windows is
//!   told the connection broke at once; it disconnects the session and keeps it.
//! - **The link drops** (the OS gave up on it, a reset, the stall watch): for the grace period
//!   ([`GRACE_PERIOD`], from when the server noticed; inside QUIC from when the client went
//!   silent, so a stall and its grace take 75 s in all) Windows is told nothing and the session's
//!   screen and user agents stay. The same account coming back with its reconnect cookie rejoins
//!   the same connection, session and agents; held keys were let go at the drop and the new
//!   connection's capture starts with the whole picture. After the grace period Windows is told
//!   the connection broke, the cookie is cleared, the agents end, and the client's next logon (with
//!   its password) is a new one.
//! - **The cookie** is the server's (`ironrdp-server`, sent only when vouched for): a new one for
//!   each logon's session, tied to its account here; cleared when the grace period ends, when the
//!   session ends, and when another account logs on. A cookie that verifies on a connection whose
//!   logon was not checked (plain HYBRID skips the check for it) ends that connection.
//! - **Takeover**: while a client is connected only its own account is let in (another is refused
//!   in CredSSP's validator, before Windows hears of it); the same account replaces the
//!   connection: Windows hears of the old one ending, then of the new one.
//! - **Windows closes the client's connection**: the client is told why (`crate::EndReason`):
//!   logged off, disconnected by Windows, or a logon Windows refused; none of them is retried.
//! - **Inside QUIC** (plan 7): every rule here holds for a connection of the own transport as for a
//!   TCP one. What it carries beside RDP (its input and frame streams) starts only once its logon
//!   was handed to Windows, or it rejoined its session ([`LogonHandoff::handed_over`]). A pause
//!   (the client silent) tells Windows nothing; at the idle time the connection ends as a dropped
//!   link, whose grace counts from the start of the silence (75 s in all), and Windows is then told
//!   it broke. Windows' reasons close the QUIC connection with their close codes.
//! - **TermService stops or restarts** (its process is gone or another; its listener stopped):
//!   the connections it knew of are gone, the client's ends with a reason, and the next logon goes
//!   to the provider that asks next.
//!
//! [`control`] serves the pipe's commands over any byte stream; the pipe itself (its access list:
//! SYSTEM and NetworkService, remote clients refused) and "who is calling" (TermService's process,
//! as the service manager names it) are `rmstsc-platform`'s. Everything here names no OS type:
//! the account lookup ([`AccountResolver`]), the session's user ([`SessionUsers`]), TermService's
//! process ([`control::TermServiceProcess`]) and the pipe ([`ControlPipe`]) are interfaces.

pub mod control;
pub mod handoff;
#[cfg(test)]
mod tests;

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use rmstsc_platform::pipe::{Instances, PipeListener};
use rmstsc_platform::session::{SessionUser, Sid};
use tracing::{debug, info, warn};

pub use control::{ControlServer, TERMSERVICE, TermServiceProcess};
pub use handoff::{CREDENTIALS_BOUND, ClientData, DelegatedCredentials, GRACE_PERIOD, Handoff};
pub use rmstsc_platform::logon::ResolvedAccount;

use crate::link::Streams;
use crate::service::{ServedSession, SessionService, SessionSource};

/// How many commands of the control pipe are served at once; a connection beyond that is closed
/// unanswered (the provider tries again).
pub const MOST_COMMANDS_AT_ONCE: usize = 32;

/// Finds the account a logon names (the platform's lookup in the service, a fake in tests).
pub trait AccountResolver: Send + Sync + 'static {
    /// See `rmstsc_platform::logon::resolve_account`.
    fn resolve(&self, username: &str, domain: Option<&str>) -> io::Result<ResolvedAccount>;
}

/// The OS's lookup.
pub struct PlatformAccounts;

impl AccountResolver for PlatformAccounts {
    fn resolve(&self, username: &str, domain: Option<&str>) -> io::Result<ResolvedAccount> {
        rmstsc_platform::logon::resolve_account(username, domain)
    }
}

/// Who is logged on in a session (the platform's in the service, a fake in tests).
pub trait SessionUsers: Send + Sync + 'static {
    /// `None` while nobody is (the logon screen).
    fn user(&self, session: u32) -> io::Result<Option<SessionUser>>;
}

/// The OS's sessions.
pub struct PlatformSessionUsers;

impl SessionUsers for PlatformSessionUsers {
    fn user(&self, session: u32) -> io::Result<Option<SessionUser>> {
        Ok(rmstsc_platform::session::session_info(session)?.user)
    }
}

/// TermService's process as the OS's service manager names it.
pub struct PlatformTermService;

impl TermServiceProcess for PlatformTermService {
    fn process_id(&self) -> io::Result<Option<u32>> {
        rmstsc_platform::service::service_process_id(TERMSERVICE)
    }
}

/// What the server's core tells the service about logons, for real Windows sessions (see
/// [`crate::Authentication::WindowsSessions`]).
pub trait LogonHandoff: Send + Sync + 'static {
    /// CredSSP authenticated these delegated credentials: hand the logon to Windows. A blocking
    /// call; an error refuses the logon (its message names no user).
    fn delegated(&self, credentials: DelegatedCredentials) -> io::Result<()>;
    /// A client from `peer` is about to log on (before its CredSSP exchange).
    fn before_logon(&self, peer: SocketAddr) {
        let _ = peer;
    }
    /// The client of the logon being made sent its data.
    fn client_data(&self, data: ClientData) {
        let _ = data;
    }
    /// The client's session from `peer` started (its logon, or its cookie, was checked);
    /// `resumed`: it came back with a reconnect cookie the server verified. `false` ends it.
    fn session_started(&self, peer: Option<SocketAddr>, resumed: bool) -> bool {
        let _ = (peer, resumed);
        true
    }
    /// Whether the session that started on the connection from `peer` is the one whose logon was
    /// handed to Windows (or rejoined its session): only then does a QUIC connection carry media
    /// beside RDP (its input and frame streams). Asked after [`LogonHandoff::session_started`].
    fn handed_over(&self, peer: Option<SocketAddr>) -> bool {
        let _ = peer;
        true
    }
    /// The server's connection from `peer` ended; `dropped`: not by the client's own disconnect
    /// (the link failed, or the server ended it).
    fn connection_ended(&self, peer: SocketAddr, dropped: bool) {
        let _ = (peer, dropped);
    }
    /// As [`LogonHandoff::connection_ended`], for a client that had been silent since
    /// `silent_since` (a stall inside QUIC): a grace period is counted from then, not from now.
    fn connection_ended_after_silence(&self, peer: SocketAddr, dropped: bool, silent_since: Option<Instant>) {
        let _ = silent_since;
        self.connection_ended(peer, dropped);
    }
}

/// What [`WindowsSessions`] is made with.
pub struct WindowsSessionsConfig {
    pub termservice: Arc<dyn TermServiceProcess>,
    pub accounts: Arc<dyn AccountResolver>,
    pub users: Arc<dyn SessionUsers>,
    /// Where the display driver reads each session's size; `None`: not written.
    pub display_dir: Option<PathBuf>,
    /// The port the service listens on.
    pub port: Option<u16>,
    /// How long delegated credentials wait for the provider ([`CREDENTIALS_BOUND`]).
    pub credentials_bound: Duration,
    /// How long a client whose link dropped may come back with its cookie ([`GRACE_PERIOD`]).
    pub grace: Duration,
}

impl WindowsSessionsConfig {
    /// The OS's interfaces, the display driver's directory, credentials bound to
    /// [`CREDENTIALS_BOUND`].
    pub fn platform(port: Option<u16>) -> Self {
        Self {
            termservice: Arc::new(PlatformTermService),
            accounts: Arc::new(PlatformAccounts),
            users: Arc::new(PlatformSessionUsers),
            display_dir: Some(PathBuf::from(ironrdp_wtsprotocol_ipc::display::DISPLAY_REQUEST_DIRECTORY)),
            port,
            credentials_bound: CREDENTIALS_BOUND,
            grace: GRACE_PERIOD,
        }
    }
}

/// The service's Windows sessions: the logons it hands to TermService through the provider, and
/// the session it serves (the one the provider named last for the client's connection, or for the
/// connection whose link dropped, during its grace period).
pub struct WindowsSessions {
    handoff: Arc<Handoff>,
    control: ControlServer,
    accounts: Arc<dyn AccountResolver>,
    users: Arc<dyn SessionUsers>,
    service: Mutex<Weak<SessionService>>,
    /// Clears and renews the server's reconnect cookie.
    cookies: Mutex<Option<CookieSwitch>>,
    /// What was done to the cookie, for tests.
    #[cfg(test)]
    cookie_log: Mutex<Vec<&'static str>>,
    /// The reasons the client's connections were ended with, for tests.
    #[cfg(test)]
    ended: Mutex<Vec<crate::EndReason>>,
}

/// Clears and renews the server's reconnect cookie.
struct CookieSwitch {
    clear: Box<dyn Fn() + Send + Sync>,
    renew: Box<dyn Fn() + Send + Sync>,
}

/// The control server's events, back to the sessions that own it.
struct Events(Weak<WindowsSessions>);

impl control::ControlEvents for Events {
    fn session_bound(&self, connection: u32, session: u32, current: bool) {
        if let Some(sessions) = self.0.upgrade() {
            sessions.session_bound(connection, session, current);
        }
    }

    fn connection_closed(&self, connection: u32, closed: handoff::Closed) {
        if let Some(sessions) = self.0.upgrade() {
            sessions.connection_closed(connection, closed);
        }
    }

    fn provider_stopped(&self) {
        if let Some(sessions) = self.0.upgrade() {
            sessions.provider_gone("Windows' Remote Desktop service stopped our listener");
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl WindowsSessions {
    pub fn new(config: WindowsSessionsConfig) -> Arc<Self> {
        let handoff = Arc::new(Handoff::new(config.credentials_bound, config.grace));
        Arc::new_cyclic(|weak| Self {
            handoff: handoff.clone(),
            control: ControlServer::new(handoff, config.termservice, Arc::new(Events(weak.clone())), config.display_dir, config.port),
            accounts: config.accounts,
            users: config.users,
            service: Mutex::new(Weak::new()),
            cookies: Mutex::new(None),
            #[cfg(test)]
            cookie_log: Mutex::new(Vec::new()),
            #[cfg(test)]
            ended: Mutex::new(Vec::new()),
        })
    }

    /// The logons and their state.
    pub fn handoff(&self) -> &Handoff {
        &self.handoff
    }

    /// The service these sessions feed (set by `SessionService::for_windows_sessions`).
    pub(crate) fn attach(&self, service: &Arc<SessionService>) {
        *lock(&self.service) = Arc::downgrade(service);
    }

    fn service(&self) -> Option<Arc<SessionService>> {
        lock(&self.service).upgrade()
    }

    /// Serves one connection of the control pipe; `caller` is the process that opened it.
    pub fn serve_control(&self, streams: Streams, caller: io::Result<u32>) {
        if let Err(error) = self.control.serve(streams, caller) {
            debug!(%error, "a control pipe connection ended without an answer");
        }
    }

    /// What the service's loop does every second: wipes credentials nobody fetched, ends the grace
    /// period of a dropped link that is over, and notices a provider that went away.
    pub fn tick(&self) {
        self.expire_unfetched();
        self.expire_grace(Instant::now());
        self.check_provider();
    }

    /// Wipes the credentials nobody fetched within the bound and closes their connections.
    pub fn expire_unfetched(&self) {
        let expired = self.handoff.expire(Instant::now());
        for gone in &expired {
            warn!(connection = gone.connection, "Windows' Remote Desktop service did not fetch the logon in time: the credentials were wiped and the connection is closed");
        }
        if expired.iter().any(|gone| gone.current) {
            self.clear_cookie();
            if let Some(service) = self.service() {
                service.end_client();
                service.check_sessions();
            }
        }
    }

    /// Ends the grace period of a client whose link dropped, if it is over at `now`: Windows is
    /// told the connection broke (it disconnects the session and keeps it), the cookie is cleared
    /// and the session's agents end. The client then logs on with its password, as a new logon.
    pub fn expire_grace(&self, now: Instant) {
        if let Some(connection) = self.handoff.expire_grace(now) {
            info!(connection, grace = ?self.handoff.grace(), "the client did not come back within the grace period: Windows is told the connection broke");
            self.clear_cookie();
            self.sync();
        }
    }

    /// Notices that Windows' Remote Desktop service stopped or restarted since it last talked to
    /// the control pipe (its process is gone or another).
    pub fn check_provider(&self) {
        if self.control.provider_changed() {
            self.provider_gone("Windows' Remote Desktop service is gone or was restarted");
        }
    }

    /// The provider went away: the connections it knew of are gone with it; the client's ends with
    /// a reason; the service serves the next logon once a provider asks again.
    fn provider_gone(&self, why: &str) {
        let gone = self.handoff.provider_gone();
        if gone.connections == 0 {
            info!("{why}");
            return;
        }
        warn!(connections = gone.connections, "{why}: the connections it knew of are gone");
        if gone.current {
            self.end_client_with(crate::EndReason::WindowsGone);
        }
        if gone.current || gone.parked {
            self.clear_cookie();
        }
        self.sync();
    }

    /// What clears and renews the server's reconnect cookie (`crate::CookieControl`).
    pub fn set_cookie_control(&self, clear: impl Fn() + Send + Sync + 'static, renew: impl Fn() + Send + Sync + 'static) {
        *lock(&self.cookies) = Some(CookieSwitch { clear: Box::new(clear), renew: Box::new(renew) });
    }

    fn clear_cookie(&self) {
        if let Some(cookies) = lock(&self.cookies).as_ref() {
            (cookies.clear)();
        }
        #[cfg(test)]
        lock(&self.cookie_log).push("cleared");
    }

    fn renew_cookie(&self) {
        if let Some(cookies) = lock(&self.cookies).as_ref() {
            (cookies.renew)();
        }
        #[cfg(test)]
        lock(&self.cookie_log).push("renewed");
    }

    /// What was done to the cookie, for tests.
    #[cfg(test)]
    pub(crate) fn cookie_log_for_tests(&self) -> Vec<&'static str> {
        lock(&self.cookie_log).clone()
    }

    /// The reasons the client's connections were ended with, for tests.
    #[cfg(test)]
    pub(crate) fn ended_for_tests(&self) -> Vec<crate::EndReason> {
        lock(&self.ended).clone()
    }

    /// Ends the client's connection, telling it why.
    fn end_client_with(&self, reason: crate::EndReason) {
        #[cfg(test)]
        lock(&self.ended).push(reason);
        if let Some(service) = self.service() {
            service.end_client_with(reason);
        }
    }

    /// The service follows the handoff's state: the served session's agents. The user agent is
    /// kept while a session is served, not only while a client is connected, so a dropped link's
    /// grace period keeps it (the client's clipboard share ends before the server reports the
    /// drop); without a served session it has no seat anyway.
    fn sync(&self) {
        if let Some(service) = self.service() {
            service.hold_user_agent(self.handoff.served_session().is_some());
            service.check_sessions();
        }
    }

    /// Someone is logged on in the served session (the service looked).
    pub(crate) fn note_logged_on(&self) {
        self.handoff.note_logged_on();
    }

    fn session_bound(&self, _connection: u32, _session: u32, current: bool) {
        if current {
            self.sync();
        }
    }

    /// The provider closed a connection. If it was the client's, the client is told why: logged
    /// off (someone was logged on in the session and nobody is now), disconnected by Windows
    /// (the session's user is still logged on) or refused (nobody ever logged on there: Windows
    /// refused the logon CredSSP had let in, or it did not complete). If it was the connection in
    /// its grace period, its agents end.
    fn connection_closed(&self, connection: u32, closed: handoff::Closed) {
        if closed.current {
            let still_logged_on = closed.session.is_some_and(|session| self.users.user(session).ok().flatten().is_some());
            let reason = if still_logged_on {
                crate::EndReason::DisconnectedByWindows
            } else if closed.logged_on {
                crate::EndReason::LoggedOff
            } else {
                crate::EndReason::LogonRefused
            };
            info!(connection, ?reason, "Windows closed the client's connection: ending it with that reason");
            self.end_client_with(reason);
        } else if closed.parked {
            info!(connection, "Windows closed the connection whose link dropped (its session ended): its agents end");
        }
        if closed.served() {
            self.clear_cookie();
            self.sync();
        }
    }
}

impl SessionSource for WindowsSessions {
    fn served(&self) -> io::Result<Option<ServedSession>> {
        let Some(id) = self.handoff.served_session() else { return Ok(None) };
        Ok(Some(ServedSession { id, user: self.users.user(id)? }))
    }
}

impl LogonHandoff for WindowsSessions {
    /// Looks the account up, so the credentials carry the domain the OS resolved (for a local
    /// account, the machine's name) and the account's own spelling, then decides (see
    /// [`Handoff::logon`]): refused while another account's client is connected; waiting, for the
    /// account whose link dropped, to see whether it brings its cookie; otherwise announced.
    fn delegated(&self, credentials: DelegatedCredentials) -> io::Result<()> {
        let domain = Some(credentials.domain()).filter(|d| !d.is_empty());
        let resolved = self.accounts.resolve(credentials.username(), domain)?;
        if resolved.domain.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the account's domain is not known"));
        }
        let credentials = credentials.for_account(&resolved.name, &resolved.domain);
        let outcome = self.handoff.logon(credentials, resolved.sid.clone());
        if outcome.clear_cookie {
            self.clear_cookie();
        }
        match outcome.decision {
            handoff::LogonDecision::Refused => {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "another account's client is connected"));
            }
            handoff::LogonDecision::Waiting => {
                info!("the account whose link dropped logs on again: it rejoins its session if it brings its reconnect cookie");
            }
            handoff::LogonDecision::Announced(_) => {}
        }
        if let Some(service) = self.service() {
            service.accepted_in_windows(&resolved.sid);
        }
        self.sync();
        Ok(())
    }

    fn before_logon(&self, peer: SocketAddr) {
        self.handoff.before_logon(peer);
    }

    fn client_data(&self, data: ClientData) {
        self.handoff.set_client_data(data.clone());
        // Data that comes after Windows named the session still sizes its display.
        if let Some((connection, session)) = self.handoff.current_binding() {
            self.control.publish_size(&data, connection, session);
        }
    }

    /// A rejoined client gets a new cookie from the server itself (one that came back with a
    /// verified cookie); a logon's session gets a new one here, tied to its account.
    fn session_started(&self, peer: Option<SocketAddr>, resumed: bool) -> bool {
        match self.handoff.session_started(peer, resumed) {
            handoff::Started::Rejoined(connection) => {
                info!(connection, "the client came back with its reconnect cookie within the grace period: it rejoins its Windows session; Windows was told nothing");
                self.sync();
                true
            }
            handoff::Started::Logon(_) => {
                self.renew_cookie();
                self.sync();
                true
            }
            handoff::Started::Unchecked => {
                warn!("a session resumed with the reconnect cookie, but no logon was checked for it: it is ended and the cookie cleared");
                self.clear_cookie();
                false
            }
            handoff::Started::Unknown => {
                // No logon handed to Windows is known for it, e.g. one that a second logon of the
                // same account replaced before its session started: not served beside the other.
                warn!(?peer, "a session started that no logon handed to Windows is known for: it is ended");
                false
            }
        }
    }

    fn handed_over(&self, peer: Option<SocketAddr>) -> bool {
        self.handoff.carries_the_client(peer)
    }

    fn connection_ended(&self, peer: SocketAddr, dropped: bool) {
        self.connection_ended_after_silence(peer, dropped, None);
    }

    fn connection_ended_after_silence(&self, peer: SocketAddr, dropped: bool, silent_since: Option<Instant>) {
        match self.handoff.connection_ended_since(peer, dropped, silent_since) {
            Some(handoff::Ended::Parked(connection)) => {
                info!(connection, grace = ?self.handoff.grace(), "the client's link dropped: its Windows session and agents wait for it; Windows is not told");
                self.sync();
            }
            Some(handoff::Ended::Broken { clear_cookie, .. }) => {
                if clear_cookie {
                    self.clear_cookie();
                }
                self.sync();
            }
            None => {}
        }
    }
}

/// The control pipe, as the service takes its connections (the platform's named pipe in the
/// service, in-memory pipes in tests).
pub trait ControlPipe: Send + Sync + 'static {
    /// The next connection, waiting at most `timeout`; `Ok(None)` when none came. With it, the
    /// process that opened it (as the pipe says).
    fn accept(&self, timeout: Duration) -> io::Result<Option<(Streams, io::Result<u32>)>>;
}

/// The named pipe `\\.\pipe\IronRdpWtsControl`, where IronRDP's provider looks for it: many
/// connections at once, open to SYSTEM and NetworkService (TermService's account) besides the
/// service itself, clients on other machines refused, refused if someone else made the name
/// first. The service runs as SYSTEM, so the pipe's owner is the administrators group, which the
/// provider accepts.
pub struct PlatformControlPipe(Mutex<PipeListener>);

impl PlatformControlPipe {
    pub fn create() -> io::Result<Self> {
        Self::named(ironrdp_wtsprotocol_ipc::DEFAULT_CONTROL_PIPE_NAME)
    }

    /// The same pipe under another name (tests).
    pub fn named(name: &str) -> io::Result<Self> {
        Ok(Self(Mutex::new(PipeListener::create(name, &control_pipe_clients(), Instances::Many)?)))
    }
}

/// Who may open the control pipe besides its creator.
pub fn control_pipe_clients() -> Vec<Sid> {
    vec![Sid::local_system(), Sid::network_service()]
}

impl ControlPipe for PlatformControlPipe {
    fn accept(&self, timeout: Duration) -> io::Result<Option<(Streams, io::Result<u32>)>> {
        let mut listener = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match listener.accept_timeout(timeout) {
            Ok(end) => {
                let caller = end.client_process_id();
                let reader = end.try_clone()?;
                Ok(Some((Streams::new(reader, end), caller)))
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Serves `pipe` for `sessions` on a thread of its own, each command on a thread of its own,
/// until `stop` is set.
pub fn serve_control_pipe(sessions: Arc<WindowsSessions>, pipe: Arc<dyn ControlPipe>, stop: Arc<AtomicBool>) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("rmstsc-control-pipe".into()).spawn(move || {
        let busy = Arc::new(AtomicUsize::new(0));
        let mut failing = false;
        while !stop.load(Ordering::SeqCst) {
            match pipe.accept(Duration::from_millis(250)) {
                Ok(Some((streams, caller))) => {
                    failing = false;
                    if busy.fetch_add(1, Ordering::SeqCst) >= MOST_COMMANDS_AT_ONCE {
                        busy.fetch_sub(1, Ordering::SeqCst);
                        continue;
                    }
                    let sessions = sessions.clone();
                    let done = busy.clone();
                    let spawned = std::thread::Builder::new().name("rmstsc-control-command".into()).spawn(move || {
                        sessions.serve_control(streams, caller);
                        done.fetch_sub(1, Ordering::SeqCst);
                    });
                    if spawned.is_err() {
                        busy.fetch_sub(1, Ordering::SeqCst);
                        warn!("cannot start a thread for a control command");
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    if !failing {
                        warn!(%error, "the control pipe failed; trying again");
                        failing = true;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    })
}
