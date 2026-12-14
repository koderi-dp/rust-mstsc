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
pub use handoff::{CREDENTIALS_BOUND, ClientData, DelegatedCredentials, Handoff};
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
    /// The server's connection from `peer` ended.
    fn connection_ended(&self, peer: SocketAddr) {
        let _ = peer;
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
        }
    }
}

/// The service's Windows sessions: the logons it hands to TermService through the provider, and
/// the session it serves (the one the provider named last for the client's connection).
pub struct WindowsSessions {
    handoff: Arc<Handoff>,
    control: ControlServer,
    accounts: Arc<dyn AccountResolver>,
    users: Arc<dyn SessionUsers>,
    service: Mutex<Weak<SessionService>>,
}

/// The control server's events, back to the sessions that own it.
struct Events(Weak<WindowsSessions>);

impl control::ControlEvents for Events {
    fn session_bound(&self, connection: u32, session: u32, current: bool) {
        if let Some(sessions) = self.0.upgrade() {
            sessions.session_bound(connection, session, current);
        }
    }

    fn connection_closed(&self, connection: u32, current: bool) {
        if let Some(sessions) = self.0.upgrade() {
            sessions.connection_closed(connection, current);
        }
    }
}

impl WindowsSessions {
    pub fn new(config: WindowsSessionsConfig) -> Arc<Self> {
        let handoff = Arc::new(Handoff::new(config.credentials_bound));
        Arc::new_cyclic(|weak| Self {
            handoff: handoff.clone(),
            control: ControlServer::new(handoff, config.termservice, Arc::new(Events(weak.clone())), config.display_dir, config.port),
            accounts: config.accounts,
            users: config.users,
            service: Mutex::new(Weak::new()),
        })
    }

    /// The logons and their state.
    pub fn handoff(&self) -> &Handoff {
        &self.handoff
    }

    /// The service these sessions feed (set by `SessionService::for_windows_sessions`).
    pub(crate) fn attach(&self, service: &Arc<SessionService>) {
        *self.service.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(service);
    }

    fn service(&self) -> Option<Arc<SessionService>> {
        self.service.lock().unwrap_or_else(std::sync::PoisonError::into_inner).upgrade()
    }

    /// Serves one connection of the control pipe; `caller` is the process that opened it.
    pub fn serve_control(&self, streams: Streams, caller: io::Result<u32>) {
        if let Err(error) = self.control.serve(streams, caller) {
            debug!(%error, "a control pipe connection ended without an answer");
        }
    }

    /// Wipes the credentials nobody fetched within the bound and closes their connections; the
    /// service's loop calls it every second.
    pub fn expire_unfetched(&self) {
        let expired = self.handoff.expire(Instant::now());
        for gone in &expired {
            warn!(connection = gone.connection, "Windows' Remote Desktop service did not fetch the logon in time: the credentials were wiped and the connection is closed");
        }
        if expired.iter().any(|gone| gone.current)
            && let Some(service) = self.service()
        {
            service.end_client();
            service.check_sessions();
        }
    }

    fn session_bound(&self, _connection: u32, _session: u32, current: bool) {
        if current && let Some(service) = self.service() {
            service.check_sessions();
        }
    }

    fn connection_closed(&self, _connection: u32, current: bool) {
        if current && let Some(service) = self.service() {
            info!("Windows closed the client's connection: ending the client's session");
            service.end_client();
            service.check_sessions();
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
    /// account, the machine's name) and the account's own spelling, then announces the logon.
    fn delegated(&self, credentials: DelegatedCredentials) -> io::Result<()> {
        let domain = Some(credentials.domain()).filter(|d| !d.is_empty());
        let resolved = self.accounts.resolve(credentials.username(), domain)?;
        if resolved.domain.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the account's domain is not known"));
        }
        let credentials = credentials.for_account(&resolved.name, &resolved.domain);
        self.handoff.announce(credentials);
        if let Some(service) = self.service() {
            service.accepted_in_windows(&resolved.sid);
        }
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

    fn connection_ended(&self, peer: SocketAddr) {
        if self.handoff.connection_ended(peer).is_some()
            && let Some(service) = self.service()
        {
            service.check_sessions();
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
