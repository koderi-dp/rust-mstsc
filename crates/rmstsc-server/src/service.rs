//! The server as a service (plan 6 task 5): it runs in session 0 as SYSTEM, keeps the RDP
//! connection itself, and reaches the screen and the input of the session it serves through a
//! screen agent it starts in that session (see `link`). Started by the service manager as
//! `rmstsc-server service`; registered with `rmstsc-server install` ([`install`]).
//!
//! What it serves ([`Serve`]):
//!
//! - By default, **real Windows sessions** (plan 6 task 11, see `crate::sessions`): each logon
//!   CredSSP lets in is handed to Windows' Remote Desktop service through IronRDP's protocol
//!   provider, over the control pipe this service serves, and the session served is the one
//!   Windows names for the client. The screen agent runs there from before the logon completes;
//!   Windows decides who logs on. The session's lifecycle (task 14: a dropped link's grace period,
//!   the reconnect cookie per logon and account, takeovers, logoff, a refused logon, a provider
//!   that goes away) is `crate::sessions`'.
//! - With the hidden development switch (`--dev-console-session`): [`ConsoleSession`], the
//!   session attached to the console, and only the account logged on there may log on
//!   ([`crate::Authentication::SessionAccount`], plan 5's rule applied to that session's user
//!   instead of the account the server runs as).
//! - [`Serve::Nothing`]: the service runs and serves nothing.
//!
//! The rules below are those of the development switch; where Windows sessions differ, it says so.
//!
//! The rules while it serves ([`SessionService`]):
//!
//! - A screen agent is started (through an [`AgentLauncher`]) when a client logs on, or when the
//!   capture needs one and none works, in the session served at that moment, and only while that
//!   session's account is the one the client logged on as. It stays while that session and its
//!   account stay (also between connections of the same client); it is replaced when either
//!   changes, and when it exits. In Windows sessions: once Windows names the client's session,
//!   whoever is logged on there (at first nobody: the logon screen), and replaced when Windows
//!   names another.
//! - A client keeps its connection while the agent is replaced: the capture loop links to the new
//!   agent, which starts with the whole picture and a key frame.
//! - When the account logged on in the served session is no longer the one the client logged on
//!   as (a logoff, another user), the client's session is ended at once and held keys released;
//!   the next logon is checked against the new account. Not in Windows sessions, where Windows
//!   decides; there the client's session ends when Windows closes its connection, or when Windows
//!   did not fetch the logon in time.
//! - A stop request releases held keys, ends the agents (a goodbye on the link, then, after a
//!   grace period, by force) and the server, within the time the service manager allows.
//! - The screen agent follows the desktop that takes the input (the lock screen, UAC, Ctrl+Alt+Del's
//!   screen are on the secure desktop) and reports it. While it reports the secure desktop, the
//!   user agent's clipboard and sound are paused ([`SessionService::user_agent_paused`]; what
//!   that means: `link::user_service`). The pause follows the reports only: it lasts until an
//!   agent reports another desktop, and an agent that does not follow the input desktop (the
//!   development switch's) never pauses anything.
//! - Ctrl+Alt+Del or Ctrl+Alt+End from the client asks Windows for the secure attention sequence
//!   from the service itself, if the machine's policy allows services (see `crate::attention`).
//! - The clipboard and the sound go through a **user agent** (plan 6 task 8), started through the
//!   [`AgentLauncher`] as the user logged on in the served session ([`UserAgents`]). It runs only
//!   while that user is the client's account and a client is connected (the server builds a
//!   clipboard share for each connection that authenticated and drops it when the connection
//!   ends, which is how the service learns of a client: `link::UserAgentLink::clients`). It ends
//!   at logoff, when the client goes, and when the served session changes; one that dies is
//!   started again about a second later, without touching the client's session or the screen
//!   agent. At the logon screen there is no user agent, so no clipboard and no sound.
//!
//! Everything OS-specific (the service manager, sessions, starting a process in a session, pipes)
//! is behind interfaces implemented in `rmstsc-platform`; this module names no OS types.

pub mod install;
pub mod log;
#[cfg(test)]
pub(crate) mod tests;

use std::ffi::OsString;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use rmstsc_platform::pipe::{Instances, PipeClientEnd, PipeListener};
use rmstsc_platform::session::launch::{Launch, Launched, RunAs};
use rmstsc_platform::session::desktop::InputDesktop;
use rmstsc_platform::session::{SessionUser, Sid};
use tracing::{debug, info, warn};

use crate::attention::{AttentionSequence, SecureAttention};
use crate::auth::AllowedAccount;
use crate::input::SharedInput;
use crate::link::{Agent, AgentConnector, AgentServer, Streams, UserAgentLink};
use crate::screen::ScreenAccess;
use crate::{AddressPolicy, AttentionHandle, Authentication, DisplaySource, InjectedClipboard, InjectedInput, InjectedScreen, InjectedSound, ServerConfig};

/// The service's name in the service manager (`sc query rmstsc-server`).
pub const SERVICE_NAME: &str = "rmstsc-server";
/// What the Services console shows.
pub const SERVICE_DISPLAY_NAME: &str = "rmstsc Remote Desktop server";
pub const SERVICE_DESCRIPTION: &str = "Serves a Windows session over RDP (rmstsc-server, plan 6). Windows' own Remote Desktop on port 3389 is not changed.";
/// The service's port during development; plan 5's standalone server keeps 3390.
pub const SERVICE_PORT: u16 = 3391;
/// How often the service looks at the sessions by itself, besides the service manager's notices.
pub const SESSION_POLL: Duration = Duration::from_secs(1);
/// How long an agent gets to end by itself after its link's goodbye, before it is ended.
pub const AGENT_GRACE: Duration = Duration::from_secs(3);
/// How long a started agent may take to connect to its pipe.
pub const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// A user agent that could not be started, or died, is tried again at most this often.
pub const USER_AGENT_RETRY: Duration = Duration::from_secs(1);
/// How often the user agent's keeper looks at its link by itself, besides being told of changes.
const USER_AGENT_POLL: Duration = Duration::from_millis(250);
/// The longest the service says a stop takes: the agents' grace, the server's end, and a margin.
pub const STOP_WAIT: Duration = Duration::from_secs(15);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The service's data directory: `rmstsc-server` in the system-wide program data directory
/// (`%ProgramData%` on Windows), readable by the system and administrators only (made so by
/// [`install`]). `None` where the platform has none.
pub fn service_data_dir() -> Option<PathBuf> {
    rmstsc_platform::install::program_data_dir().map(|d| d.join("rmstsc-server"))
}

/// A session the service serves, as its source reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServedSession {
    pub id: u32,
    /// Who is logged on there; `None` while nobody is (the logon screen).
    pub user: Option<SessionUser>,
}

/// Which session the service serves.
pub trait SessionSource: Send + Sync + 'static {
    /// The session to serve now; `None` when there is none.
    fn served(&self) -> io::Result<Option<ServedSession>>;
}

/// The development switch's source: the session attached to the console.
pub struct ConsoleSession;

impl SessionSource for ConsoleSession {
    fn served(&self) -> io::Result<Option<ServedSession>> {
        let Some(id) = rmstsc_platform::session::console_session_id()? else { return Ok(None) };
        let info = rmstsc_platform::session::session_info(id)?;
        Ok(Some(ServedSession { id, user: info.user }))
    }
}

/// A started agent's process, as the service holds it.
pub trait AgentProcess: Send + 'static {
    fn id(&self) -> u32;
    /// Waits at most `timeout` for it to end; whether it has.
    fn wait(&mut self, timeout: Duration) -> bool;
    /// Ends it now.
    fn kill(&mut self);
}

/// An agent that was started and has connected (and been checked).
pub struct StartedAgent {
    pub streams: Streams,
    pub process: Box<dyn AgentProcess>,
}

/// Starts screen agents.
pub trait AgentLauncher: Send + Sync + 'static {
    /// Starts a screen agent in session `session` and returns its link once it connected and was
    /// found to be the process started, in that session.
    fn start(&self, session: u32) -> io::Result<StartedAgent>;

    /// Starts a user agent in session `session`, as `user` (the user logged on there), and
    /// returns its link once it connected and was found to be the process started, in that
    /// session. By default there is none.
    fn start_user(&self, session: u32, user: &Sid) -> io::Result<StartedAgent> {
        let _ = (session, user);
        Err(io::Error::new(io::ErrorKind::Unsupported, "this launcher starts no user agents"))
    }
}

/// The real launcher: this program's hidden `agent` subcommand, started as SYSTEM in the session
/// (`rmstsc_platform::session::launch`), linked over a named pipe that only SYSTEM may open
/// (`rmstsc_platform::pipe`). The pipe is made first, with "first instance" set, so a pipe someone
/// else made under the name is refused; the agent checks that the pipe's server is the process
/// that started it (its id is on the agent's command line); the service checks that the client is
/// the process it started, in the session it started it in.
///
/// The user agent (`agent --user`) is started the same way, but as the user logged on in the
/// session (that user's token, an environment built for it, on the user's desktop), over a pipe
/// that admits SYSTEM and that user only. It is given no log directory (the service's is not the
/// user's to write); it logs into the user's own data directory.
pub struct PipeLauncher {
    program: PathBuf,
    log_dir: Option<PathBuf>,
    next: AtomicU32,
    connect_timeout: Duration,
}

impl PipeLauncher {
    /// Starts `program` (this executable) as the agent; the agents log into `log_dir`.
    pub fn new(program: impl Into<PathBuf>, log_dir: Option<PathBuf>) -> Self {
        Self { program: program.into(), log_dir, next: AtomicU32::new(0), connect_timeout: AGENT_CONNECT_TIMEOUT }
    }

    /// The user agent's command line after the program: `agent --user --pipe <name>
    /// --service-pid <pid>`.
    fn user_agent_args(pipe: &str) -> Vec<OsString> {
        ["agent", "--user", "--pipe", pipe, "--service-pid", &std::process::id().to_string()].map(OsString::from).to_vec()
    }

    /// Makes a single-instance pipe that admits `clients`, starts `run_as` in `session` with the
    /// command line `args` gives for the pipe's name, and returns the link once the process
    /// started connected to it and was checked: its process id and session.
    fn start_linked(&self, session: u32, run_as: RunAs, clients: &[Sid], prefix: &str, args: impl FnOnce(&str) -> Vec<OsString>) -> io::Result<StartedAgent> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let random = getrandom::u32().map_err(|e| io::Error::other(format!("no random numbers for the pipe's name: {e}")))?;
        let name = format!("{prefix}-{}-{n}-{random:08x}", std::process::id());
        let mut listener = PipeListener::create(&name, clients, Instances::Single)?;
        let launched = Launch::new(&self.program, session, run_as).args(args(&name)).start()?;
        let started = Instant::now();
        let end = loop {
            match listener.accept_timeout(Duration::from_millis(250)) {
                Ok(end) => break end,
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    if let Some(code) = launched.try_wait()? {
                        return Err(io::Error::other(format!("the agent ended before it connected (exit code {code})")));
                    }
                    if started.elapsed() >= self.connect_timeout {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "the agent did not connect in time"));
                    }
                }
                Err(e) => return Err(e),
            }
        };
        let (client, client_session) = (end.client_process_id()?, end.client_session_id()?);
        check_agent_end(launched.id(), session, client, client_session)?;
        let reader = end.try_clone()?;
        let id = launched.id();
        Ok(StartedAgent { streams: Streams::new(reader, end), process: Box::new(LaunchedAgent { id, process: Some(launched) }) })
    }

    /// The agent's command line after the program: `agent --pipe <name> --service-pid <pid>`
    /// [`--log-dir <dir>`].
    fn agent_args(&self, pipe: &str) -> Vec<OsString> {
        let mut args: Vec<OsString> =
            ["agent", "--pipe", pipe, "--service-pid", &std::process::id().to_string()].map(OsString::from).to_vec();
        if let Some(dir) = &self.log_dir {
            args.push("--log-dir".into());
            args.push(dir.as_os_str().to_owned());
        }
        args
    }
}

/// The service's check of an agent's pipe: the client must be the process started (`started`),
/// in the session it was started in.
fn check_agent_end(started: u32, session: u32, client: u32, client_session: u32) -> io::Result<()> {
    if client != started || client_session != session {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the agent's pipe was opened by process {client} in session {client_session}, not by the agent started"),
        ));
    }
    Ok(())
}

impl AgentLauncher for PipeLauncher {
    fn start(&self, session: u32) -> io::Result<StartedAgent> {
        self.start_linked(session, RunAs::System, &[Sid::local_system()], "rmstsc-agent", |pipe| self.agent_args(pipe))
    }

    /// As the session's user, over a pipe that admits SYSTEM and that user only.
    fn start_user(&self, session: u32, user: &Sid) -> io::Result<StartedAgent> {
        self.start_linked(session, RunAs::SessionUser, &user_agent_pipe_clients(user), "rmstsc-user-agent", Self::user_agent_args)
    }
}

/// Who may open a user agent's pipe: SYSTEM and the user it runs as.
fn user_agent_pipe_clients(user: &Sid) -> Vec<Sid> {
    vec![Sid::local_system(), user.clone()]
}

/// A process started through `rmstsc_platform::session::launch`; `Launched` ends it when dropped
/// while it runs.
struct LaunchedAgent {
    id: u32,
    process: Option<Launched>,
}

impl AgentProcess for LaunchedAgent {
    fn id(&self) -> u32 {
        self.id
    }

    fn wait(&mut self, timeout: Duration) -> bool {
        self.process.as_ref().is_none_or(|p| !matches!(p.wait_timeout(timeout), Ok(None)))
    }

    fn kill(&mut self) {
        self.process = None;
    }
}

/// The agent that runs, and where.
struct Running {
    session: u32,
    /// The account logged on in the session when it started; `None` in a Windows session, where
    /// the agent runs from before the logon.
    account: Option<Sid>,
    process: Box<dyn AgentProcess>,
}

/// Ends `process`: it was told to end (its link's goodbye) or is gone; after `grace`, by force.
fn end_agent_process(process: Box<dyn AgentProcess>, grace: Duration) {
    end_process("screen agent", process, grace);
}

/// Ends the `what` agent's `process`: it was told to end or is gone; after `grace`, by force.
fn end_process(what: &str, mut process: Box<dyn AgentProcess>, grace: Duration) {
    let id = process.id();
    if process.wait(grace) {
        info!(agent = id, "the {what} ended");
    } else {
        warn!(agent = id, "the {what} did not end within {grace:?}; ending it");
        process.kill();
    }
}

/// Where a user agent runs: the served session and the user logged on there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UserSeat {
    session: u32,
    user: Sid,
}

/// The user agent that runs, and where.
struct RunningUser {
    seat: UserSeat,
    process: Box<dyn AgentProcess>,
}

#[derive(Default)]
struct UserAgentState {
    /// Where a user agent may run: the served session while its user is the client's account.
    seat: Option<UserSeat>,
    running: Option<RunningUser>,
    stopping: bool,
    last_attempt: Option<Instant>,
    /// The last reason no user agent could be started, so it is logged once.
    failing: Option<String>,
}

/// Wakes the user agent's keeper.
#[derive(Default)]
struct Wake {
    woken: Mutex<bool>,
    signal: Condvar,
}

impl Wake {
    fn wake(&self) {
        *lock(&self.woken) = true;
        self.signal.notify_all();
    }

    /// Waits until woken, at most `timeout`.
    fn wait(&self, timeout: Duration) {
        let woken = lock(&self.woken);
        let (mut woken, _) = self.signal.wait_timeout_while(woken, timeout, |woken| !*woken).unwrap_or_else(std::sync::PoisonError::into_inner);
        *woken = false;
    }
}

/// The user agent of the served session: started, replaced and ended by a thread of its own (the
/// keeper), so that neither the RDP server's thread nor the service's loop waits for a process to
/// start. The keeper is woken when the seat changes or a client comes or goes, and looks at the
/// link every [`USER_AGENT_POLL`] for an agent that died.
struct UserAgents {
    launcher: Arc<dyn AgentLauncher>,
    link: UserAgentLink,
    state: Mutex<UserAgentState>,
    wake: Arc<Wake>,
    /// Kept without a client: a dropped link's grace period (Windows sessions).
    held: AtomicBool,
}

impl UserAgents {
    fn new(launcher: Arc<dyn AgentLauncher>, link: UserAgentLink) -> Arc<Self> {
        let agents = Arc::new(Self { launcher, link, state: Mutex::default(), wake: Arc::default(), held: AtomicBool::new(false) });
        {
            let wake = agents.wake.clone();
            agents.link.on_clients(move || wake.wake());
        }
        let (weak, wake) = (Arc::downgrade(&agents), agents.wake.clone());
        let spawned = std::thread::Builder::new().name("rmstsc-user-agents".into()).spawn(move || {
            loop {
                let Some(agents) = weak.upgrade() else { return };
                if !agents.step() {
                    return;
                }
                drop(agents);
                wake.wait(USER_AGENT_POLL);
            }
        });
        if let Err(error) = spawned {
            warn!(%error, "cannot start the user agent's keeper: no clipboard and no sound");
        }
        agents
    }

    /// Where a user agent may run now.
    fn set_seat(&self, seat: Option<UserSeat>) {
        let changed = {
            let mut state = lock(&self.state);
            let changed = state.seat != seat;
            state.seat = seat;
            changed
        };
        if changed {
            self.wake.wake();
        }
    }

    /// Whether the user agent is kept while no client is connected.
    fn set_held(&self, held: bool) {
        if self.held.swap(held, Ordering::SeqCst) != held {
            self.wake.wake();
        }
    }

    /// One look: ends a user agent that is not wanted any more (or whose link broke), starts one
    /// that is wanted. `false` once the service stops.
    fn step(&self) -> bool {
        let (wanted, stale) = {
            let mut state = lock(&self.state);
            if state.stopping {
                return false;
            }
            let wanted = if self.link.clients() > 0 || self.held.load(Ordering::SeqCst) { state.seat.clone() } else { None };
            let stale = state.running.as_ref().is_some_and(|r| Some(&r.seat) != wanted.as_ref() || !self.link.is_linked());
            (wanted, if stale { state.running.take() } else { None })
        };
        if let Some(running) = stale {
            if self.link.is_linked() {
                info!(session = running.seat.session, "the user agent is not wanted any more (a logoff, the client gone, or another session): ending it");
            } else {
                info!(session = running.seat.session, "the user agent's link ended");
            }
            self.link.detach();
            end_process("user agent", running.process, AGENT_GRACE);
        }
        let Some(seat) = wanted else { return true };
        {
            let mut state = lock(&self.state);
            let now = Instant::now();
            if state.running.is_some() || state.last_attempt.is_some_and(|at| now.saturating_duration_since(at) < USER_AGENT_RETRY) {
                return true;
            }
            state.last_attempt = Some(now);
        }
        let started = self.launcher.start_user(seat.session, &seat.user).and_then(|started| {
            let StartedAgent { streams, mut process } = started;
            match self.link.attach(streams, seat.user.clone()) {
                Ok(()) => Ok(process),
                Err(error) => {
                    process.kill();
                    Err(io::Error::other(format!("the user agent's link did not come up: {error}")))
                }
            }
        });
        let mut state = lock(&self.state);
        match started {
            Ok(mut process) => {
                if state.stopping || state.seat.as_ref() != Some(&seat) {
                    drop(state);
                    self.link.detach();
                    process.kill();
                    self.wake.wake();
                    return true;
                }
                info!(session = seat.session, agent = process.id(), "started a user agent (the clipboard and the sound)");
                state.failing = None;
                state.running = Some(RunningUser { seat, process });
            }
            Err(error) => {
                let why = error.to_string();
                if state.failing.as_ref() != Some(&why) {
                    warn!(session = seat.session, %error, "no user agent (no clipboard and no sound); trying again every second");
                    state.failing = Some(why);
                }
            }
        }
        true
    }

    /// The service stops: no user agent is started any more; the running one is told to end and,
    /// after `grace`, ended.
    fn stop(&self, grace: Duration) {
        let running = {
            let mut state = lock(&self.state);
            state.stopping = true;
            state.running.take()
        };
        self.wake.wake();
        self.link.detach();
        if let Some(running) = running {
            end_process("user agent", running.process, grace);
        }
    }
}

/// Where the user agent may run: the served session, while its user is the client's account.
fn user_seat(served: Option<&ServedSession>, client: Option<&Sid>) -> Option<UserSeat> {
    let served = served?;
    let user = served.user.as_ref()?;
    (Some(&user.sid) == client).then(|| UserSeat { session: served.id, user: user.sid.clone() })
}

/// The agents of the served session; the link's connector.
struct Agents {
    sessions: Arc<dyn SessionSource>,
    launcher: Arc<dyn AgentLauncher>,
    running: Mutex<Option<Running>>,
    /// The account the current client logged on as. An agent is started only while there is
    /// one, and only in a session of that account.
    client: Mutex<Option<Sid>>,
    stopping: AtomicBool,
    /// Real Windows sessions: the agent runs in the session Windows made for the client's logon,
    /// from before the logon completes (its logon screen), whoever is logged on there.
    windows: bool,
}

impl Agents {
    /// A link to a new agent in the session served now (one that ran is ended first), for the
    /// client's account only (in a Windows session: for a client that logged on).
    fn connect(&self) -> io::Result<Streams> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(io::Error::other("the service is stopping"));
        }
        let client = lock(&self.client).clone().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no client has logged on"))?;
        let served = self.sessions.served()?.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no session to serve"))?;
        let account = if self.windows {
            None
        } else {
            let user = served.user.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "nobody is logged on in the session to serve"))?;
            if user.sid != client {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the served session's account is not the client's"));
            }
            Some(user.sid)
        };
        let previous = lock(&self.running).take();
        if let Some(previous) = previous {
            end_agent_process(previous.process, AGENT_GRACE);
        }
        let started = self.launcher.start(served.id)?;
        let mut running = lock(&self.running);
        if self.stopping.load(Ordering::SeqCst) {
            let mut process = started.process;
            process.kill();
            return Err(io::Error::other("the service is stopping"));
        }
        info!(session = served.id, agent = started.process.id(), "started a screen agent");
        *running = Some(Running { session: served.id, account, process: started.process });
        Ok(started.streams)
    }

    /// Takes the running agent's process out, to end it.
    fn take(&self) -> Option<Running> {
        lock(&self.running).take()
    }
}

/// The connector the link uses.
struct AgentsConnector(Arc<Agents>);

impl AgentConnector for AgentsConnector {
    fn connect(&self) -> io::Result<Streams> {
        self.0.connect()
    }
}

/// The service's sessions and agents, as the server's core uses them: the screen and input that
/// go through the agent, the account that may log on, and what happens when sessions change or
/// the service stops.
pub struct SessionService {
    sessions: Arc<dyn SessionSource>,
    agents: Arc<Agents>,
    agent: Agent,
    input: SharedInput,
    /// The served session and account last seen, to log changes once.
    seen: Mutex<Option<(u32, Option<Sid>)>>,
    /// Ends the current client's session (the server's [`crate::SessionEnder`]).
    ender: Mutex<Option<Box<dyn Fn() -> bool + Send + Sync>>>,
    /// Ends it telling the client why (the server's [`crate::SessionEnder::end_current_with`]).
    ender_with: Mutex<Option<ReasonEnder>>,
    /// Clears and renews the server's reconnect cookie (the server's [`crate::CookieControl`]).
    cookies: Mutex<Option<CookieSwitch>>,
    /// The cookie was cleared and no logon has been let in since.
    cookie_cleared: AtomicBool,
    /// What asks for Ctrl+Alt+Del; `None`: the client's Ctrl+Alt+Del and Ctrl+Alt+End are keys.
    attention: Mutex<Option<Arc<SecureAttention>>>,
    /// The user agent's link: the clipboard and sound of the user logged on.
    user_agent: UserAgentLink,
    /// Starts and ends the user agent.
    user_agents: Arc<UserAgents>,
    /// Real Windows sessions through IronRDP's provider (plan 6 stage 2); `None` under the
    /// development switch's rule.
    windows: Option<Arc<crate::sessions::WindowsSessions>>,
    /// What was done to the cookie, for tests.
    #[cfg(test)]
    cookie_log: Mutex<Vec<&'static str>>,
}

/// Ends the current client's session telling it why; whether there was one.
type ReasonEnder = Box<dyn Fn(crate::EndReason) -> bool + Send + Sync>;

/// Clears and renews the server's reconnect cookie.
struct CookieSwitch {
    clear: Box<dyn Fn() + Send + Sync>,
    renew: Box<dyn Fn() + Send + Sync>,
}

impl SessionService {
    /// The development switch's rule: `sessions` names the session served, and only the account
    /// logged on there may log on.
    pub fn new(sessions: Arc<dyn SessionSource>, launcher: Arc<dyn AgentLauncher>) -> Arc<Self> {
        Self::with(sessions, launcher, None)
    }

    /// Real Windows sessions: every logon is handed to Windows through IronRDP's provider, and the
    /// session served is the one Windows made for the client (see `crate::sessions`).
    pub fn for_windows_sessions(sessions: Arc<crate::sessions::WindowsSessions>, launcher: Arc<dyn AgentLauncher>) -> Arc<Self> {
        let service = Self::with(sessions.clone(), launcher, Some(sessions.clone()));
        sessions.attach(&service);
        service
    }

    fn with(sessions: Arc<dyn SessionSource>, launcher: Arc<dyn AgentLauncher>, windows: Option<Arc<crate::sessions::WindowsSessions>>) -> Arc<Self> {
        let agents = Arc::new(Agents {
            sessions: sessions.clone(),
            launcher,
            running: Mutex::new(None),
            client: Mutex::new(None),
            stopping: AtomicBool::new(false),
            windows: windows.is_some(),
        });
        let agent = Agent::unlinked(AgentsConnector(agents.clone()));
        let input: SharedInput = Arc::new(Mutex::new(agent.input()));
        let user_agent = UserAgentLink::new();
        {
            let user_agent = user_agent.clone();
            agent.on_desktop(move |desktop| user_agent.set_paused(*desktop == InputDesktop::Secure));
        }
        let user_agents = UserAgents::new(agents.launcher.clone(), user_agent.clone());
        Arc::new(Self {
            sessions,
            agents,
            agent,
            input,
            seen: Mutex::new(None),
            ender: Mutex::new(None),
            ender_with: Mutex::new(None),
            cookies: Mutex::new(None),
            cookie_cleared: AtomicBool::new(false),
            attention: Mutex::new(None),
            user_agent,
            user_agents,
            windows,
            #[cfg(test)]
            cookie_log: Mutex::new(Vec::new()),
        })
    }

    /// The served session's screen, through its agent.
    pub fn screen(&self) -> Arc<dyn ScreenAccess> {
        Arc::new(self.agent.screen())
    }

    /// The served session's input, through its agent.
    pub fn input(&self) -> SharedInput {
        self.input.clone()
    }

    /// Whether a working link to an agent exists.
    pub fn agent_linked(&self) -> bool {
        self.agent.is_linked()
    }

    /// The user agent's link: the clipboard and the sound of the user logged on in the served
    /// session, as the server uses them.
    pub fn user_agent(&self) -> UserAgentLink {
        self.user_agent.clone()
    }

    /// Whether a working link to a user agent exists.
    pub fn user_agent_linked(&self) -> bool {
        self.user_agent.is_linked()
    }

    /// The desktop that takes the input in the served session, as its screen agent last reported
    /// it; `None` without an agent or before it reported.
    pub fn desktop_in_front(&self) -> Option<InputDesktop> {
        self.agent.desktop_in_front()
    }

    /// Whether the user agent's clipboard and sound are paused: since a screen agent reported
    /// the secure desktop (the logon or lock screen, a UAC prompt, Ctrl+Alt+Del's screen), until
    /// one reports another desktop.
    pub fn user_agent_paused(&self) -> bool {
        self.user_agent.is_paused()
    }

    /// Ctrl+Alt+Del and Ctrl+Alt+End from the client ask `sequence` for the secure attention
    /// sequence (in the server configured afterwards with [`SessionService::server_config`]).
    pub fn set_attention(&self, sequence: Arc<dyn AttentionSequence>) {
        *lock(&self.attention) = Some(Arc::new(SecureAttention::new(sequence)));
    }

    /// How the server checks logons: the OS checks the password, and only the account logged on
    /// in the served session is let in; in Windows sessions, every logon CredSSP lets in is
    /// handed to Windows, which decides.
    pub fn authentication(self: &Arc<Self>) -> Authentication {
        match &self.windows {
            Some(windows) => Authentication::WindowsSessions(windows.clone()),
            None => Authentication::SessionAccount(self.clone()),
        }
    }

    /// The Windows sessions this service serves, if it serves them.
    pub fn windows_sessions(&self) -> Option<&Arc<crate::sessions::WindowsSessions>> {
        self.windows.as_ref()
    }

    /// Hooks this service up to the server it feeds: what ends the client's session when the
    /// served account changes (in Windows sessions: when Windows closes the connection, with the
    /// reason), and the reconnect cookie (in Windows sessions, the sessions' own).
    pub fn attach(&self, server: &crate::Server) {
        let ender = server.session_ender();
        let ender_with = server.session_ender();
        self.set_session_ender(move || ender.end_current());
        *lock(&self.ender_with) = Some(Box::new(move |reason| ender_with.end_current_with(reason)));
        let (clear, renew) = (server.cookie_control(), server.cookie_control());
        match &self.windows {
            Some(windows) => windows.set_cookie_control(move || clear.clear(), move || renew.renew()),
            None => self.set_cookie_control(move || clear.clear(), move || renew.renew()),
        }
    }

    /// Ends the current client's session: held keys released, its connection closed.
    pub(crate) fn end_client(&self) {
        crate::input::release_all(Some(&self.input));
        if let Some(end) = lock(&self.ender).as_ref() {
            end();
        }
    }

    /// As [`SessionService::end_client`], telling the client why.
    pub(crate) fn end_client_with(&self, reason: crate::EndReason) {
        crate::input::release_all(Some(&self.input));
        let ender_with = lock(&self.ender_with);
        match ender_with.as_ref() {
            Some(end) => {
                end(reason);
            }
            None => {
                drop(ender_with);
                if let Some(end) = lock(&self.ender).as_ref() {
                    end();
                }
            }
        }
    }

    /// In Windows sessions: the user agent is kept while no client is connected (a dropped link's
    /// grace period), or no longer.
    pub(crate) fn hold_user_agent(&self, held: bool) {
        self.user_agents.set_held(held);
    }

    /// In Windows sessions: a logon as `account` was handed to Windows. The account is
    /// remembered (the user agent runs once it is logged on in the served session); the screen
    /// agent starts once Windows names the session.
    pub(crate) fn accepted_in_windows(&self, account: &Sid) {
        *lock(&self.agents.client) = Some(account.clone());
        match self.sessions.served() {
            Ok(served) => self.user_agents.set_seat(user_seat(served.as_ref(), Some(account))),
            Err(error) => debug!(%error, "cannot read the served session"),
        }
    }

    /// What clears the server's reconnect cookie when the served account changes, and renews it
    /// for the next logon let in after that.
    pub fn set_cookie_control(&self, clear: impl Fn() + Send + Sync + 'static, renew: impl Fn() + Send + Sync + 'static) {
        *lock(&self.cookies) = Some(CookieSwitch { clear: Box::new(clear), renew: Box::new(renew) });
    }

    fn clear_cookie(&self) {
        self.cookie_cleared.store(true, Ordering::SeqCst);
        if let Some(cookies) = lock(&self.cookies).as_ref() {
            (cookies.clear)();
        }
        #[cfg(test)]
        lock(&self.cookie_log).push("cleared");
    }

    fn renew_cookie_if_cleared(&self) {
        if self.cookie_cleared.swap(false, Ordering::SeqCst) {
            if let Some(cookies) = lock(&self.cookies).as_ref() {
                (cookies.renew)();
            }
            #[cfg(test)]
            lock(&self.cookie_log).push("renewed");
        }
    }

    #[cfg(test)]
    pub(crate) fn cookie_log_for_tests(&self) -> MutexGuard<'_, Vec<&'static str>> {
        lock(&self.cookie_log)
    }

    /// What ends the current client's session when the served account changes.
    pub fn set_session_ender(&self, ender: impl Fn() -> bool + Send + Sync + 'static) {
        *lock(&self.ender) = Some(Box::new(ender));
    }

    /// The server's configuration for this service: `options`' addresses and graphics, the
    /// agent's screen and input, the user agent's clipboard and sound, the served session's
    /// account.
    pub fn server_config(self: &Arc<Self>, options: &ServiceOptions) -> ServerConfig {
        let mut config = ServerConfig::new(options.port, options.data_dir.clone());
        if !options.addresses.is_empty() {
            config.listen = options.addresses.iter().map(|ip| SocketAddr::new(*ip, options.port)).collect();
        }
        if options.allow_any_address {
            config.address_policy = AddressPolicy::Any;
        }
        config.authentication = self.authentication();
        config.display = DisplaySource::Injected(InjectedScreen(self.screen()));
        config.injected_input = Some(InjectedInput(self.input()));
        config.h264 = options.h264;
        config.encoder = options.encoder;
        config.udp = options.udp;
        if options.own_transport {
            match crate::quic::port(options.port, options.quic_port) {
                Ok(port) => config.own_transport = Some(crate::OwnTransport::beside(&config.listen, port)),
                Err(error) => warn!(error = format_args!("{error:#}"), "QUIC is not taken"),
            }
        }
        config.clipboard = true;
        config.injected_clipboard = Some(InjectedClipboard(Arc::new(self.user_agent.clipboard())));
        config.sound = true;
        config.injected_sound = Some(InjectedSound(Arc::new(self.user_agent.sound())));
        config.attention = lock(&self.attention).clone().map(AttentionHandle);
        config
    }

    /// Looks at the served session: ends the client's session if its account no longer owns it,
    /// and replaces the agent if the session or its account changed. Called on every session
    /// change the service manager reports and every [`SESSION_POLL`].
    pub fn check_sessions(&self) {
        let served = match self.sessions.served() {
            Ok(served) => served,
            Err(error) => {
                debug!(%error, "cannot read the served session");
                return;
            }
        };
        let now = served.as_ref().map(|s| (s.id, s.user.as_ref().map(|u| u.sid.clone())));
        if self.windows.is_some() {
            self.check_windows_session(served.as_ref(), now);
            return;
        }
        {
            let mut seen = lock(&self.seen);
            if *seen != now {
                match &served {
                    Some(ServedSession { id, user: Some(user) }) => info!(session = id, account = %user.name, "serving this session; only its account may log on"),
                    Some(ServedSession { id, user: None }) => info!(session = id, "nobody is logged on in the served session; no logon is let in"),
                    None => info!("there is no session to serve"),
                }
                *seen = now.clone();
            }
        }
        let account = now.as_ref().and_then(|(_, account)| account.clone());
        let changed_account = {
            let mut logged_on = lock(&self.agents.client);
            match logged_on.as_ref() {
                Some(theirs) if account.as_ref() != Some(theirs) => {
                    *logged_on = None;
                    true
                }
                _ => false,
            }
        };
        if changed_account {
            self.user_agents.set_seat(None);
            info!("the account logged on in the served session is not the client's any more: ending the client's session");
            // The cookie first, so the ended client cannot come back with it.
            self.clear_cookie();
            crate::input::release_all(Some(&self.input));
            if let Some(end) = lock(&self.ender).as_ref() {
                end();
            }
            self.end_agent();
            return;
        }
        let client = lock(&self.agents.client).clone();
        self.user_agents.set_seat(user_seat(served.as_ref(), client.as_ref()));
        let stale = lock(&self.agents.running).as_ref().is_some_and(|running| {
            Some((running.session, running.account.clone())) != now
        });
        if stale {
            info!("the served session changed: replacing the screen agent");
            self.end_agent();
        }
    }

    /// [`SessionService::check_sessions`] in Windows sessions: Windows decides who logs on, so a
    /// change of the session's user ends nothing; the agent follows the session's number, and the
    /// user agent runs while the session's user is the client's account.
    fn check_windows_session(&self, served: Option<&ServedSession>, now: Option<(u32, Option<Sid>)>) {
        {
            let mut seen = lock(&self.seen);
            if *seen != now {
                match served {
                    // No name: the log names no user in Windows sessions (Windows checked the logon).
                    Some(ServedSession { id, user: Some(_) }) => info!(session = id, "serving the client's Windows session (a user is logged on)"),
                    Some(ServedSession { id, user: None }) => info!(session = id, "serving the client's Windows session (nobody logged on yet)"),
                    None => info!("no Windows session to serve"),
                }
                *seen = now;
            }
        }
        if served.is_some_and(|s| s.user.is_some())
            && let Some(windows) = &self.windows
        {
            windows.note_logged_on();
        }
        let client = lock(&self.agents.client).clone();
        self.user_agents.set_seat(user_seat(served, client.as_ref()));
        let stale = lock(&self.agents.running).as_ref().is_some_and(|running| Some(running.session) != served.map(|s| s.id));
        if stale {
            match served {
                Some(_) => info!("Windows named another session for the client: moving the screen agent there"),
                None => info!("no Windows session is served any more: ending the screen agent"),
            }
            self.end_agent();
        }
    }

    /// Ends the running agent: a goodbye on its link, then by force after [`AGENT_GRACE`].
    fn end_agent(&self) {
        let running = self.agents.take();
        self.agent.disconnect();
        if let Some(running) = running {
            end_agent_process(running.process, AGENT_GRACE);
        }
    }

    /// The service stops: held keys are released, no agent is started any more, the running one
    /// is told to end and, after `grace`, ended.
    pub fn stop(&self, grace: Duration) {
        self.agents.stopping.store(true, Ordering::SeqCst);
        self.user_agents.stop(grace);
        crate::input::release_all(Some(&self.input));
        let running = self.agents.take();
        self.agent.disconnect();
        if let Some(running) = running {
            end_agent_process(running.process, grace);
        }
    }
}

impl AllowedAccount for SessionService {
    fn allowed(&self) -> Option<Sid> {
        match self.sessions.served() {
            Ok(Some(ServedSession { user: Some(user), .. })) => Some(user.sid),
            Ok(_) => None,
            Err(error) => {
                warn!(%error, "cannot read the served session; the logon is refused");
                None
            }
        }
    }

    /// Only while the account the client logged on as still owns the served session.
    fn may_resume(&self) -> bool {
        let client = lock(&self.agents.client).clone();
        client.is_some() && self.allowed() == client
    }

    /// The client's account is remembered, and an agent is linked now so the display's size is
    /// known when the session asks for it.
    fn accepted(&self, account: &Sid) {
        *lock(&self.agents.client) = Some(account.clone());
        match self.sessions.served() {
            Ok(served) => self.user_agents.set_seat(user_seat(served.as_ref(), Some(account))),
            Err(error) => debug!(%error, "cannot read the served session"),
        }
        self.renew_cookie_if_cleared();
        if let Err(error) = self.agent.link_now() {
            warn!(%error, "no screen agent yet; the client gets the picture once one runs");
        }
    }
}

/// What the service is started with (the `service` subcommand's options).
#[derive(Clone, Debug)]
pub struct ServiceOptions {
    pub port: u16,
    /// Addresses to listen on; empty: all IPv4 and all IPv6 addresses.
    pub addresses: Vec<IpAddr>,
    pub allow_any_address: bool,
    pub data_dir: PathBuf,
    pub h264: bool,
    pub encoder: crate::h264::EncoderPreference,
    pub udp: bool,
    /// Take RDP inside QUIC too (the own transport, plan 7), on `quic_port` or the port plus 1000.
    pub own_transport: bool,
    pub quic_port: Option<u16>,
    /// The hidden development switch: serve the console's session to its own account.
    pub console_session: bool,
}

impl ServiceOptions {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            port: SERVICE_PORT,
            addresses: Vec::new(),
            allow_any_address: false,
            data_dir,
            h264: true,
            encoder: crate::h264::EncoderPreference::Auto,
            udp: true,
            own_transport: false,
            quic_port: None,
            console_session: false,
        }
    }
}

/// What the service manager asks, as the service's loop sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Stop,
    /// Sessions changed; look at them again.
    SessionChanged,
}

/// The service manager, as the service's loop sees it (the platform's dispatcher in the service;
/// a fake in tests).
pub trait ServiceHost {
    /// The next control, waiting at most `timeout`. `Some(Control::Stop)` also when the host is
    /// gone.
    fn next_control(&self, timeout: Duration) -> Option<Control>;
    fn report_running(&self);
    fn report_stopping(&self, wait_hint: Duration);
}

/// What the service serves.
pub enum Serve {
    /// Nothing: it runs and waits for its stop.
    Nothing,
    /// The session `SessionSource` names, to the account logged on there only (the development
    /// switch's rule, with [`ConsoleSession`]).
    SessionOf(Arc<dyn SessionSource>),
    /// Real Windows sessions through IronRDP's provider (the default): the control pipe the
    /// provider asks on, and the interfaces the sessions use.
    WindowsSessions(WindowsSessionsParts),
}

/// What real Windows sessions are made of.
pub struct WindowsSessionsParts {
    pub config: crate::sessions::WindowsSessionsConfig,
    /// The control pipe; made by the caller, so a pipe name someone else holds fails the start.
    pub pipe: Arc<dyn crate::sessions::ControlPipe>,
}

/// What the service is made of: what it serves and how it starts agents.
pub struct ServiceParts {
    pub serve: Serve,
    pub launcher: Arc<dyn AgentLauncher>,
    /// What asks for Ctrl+Alt+Del (`crate::attention::PlatformAttention`); `None`: not at all.
    pub attention: Option<Arc<dyn AttentionSequence>>,
}

/// The certificate in the service's data directory: made on the first start and kept.
pub struct ServiceCertificate {
    pub sha256: [u8; 32],
    pub created: bool,
    pub path: PathBuf,
}

/// Makes the certificate in `dir` unless one is kept there.
pub fn ensure_certificate(dir: &Path) -> anyhow::Result<ServiceCertificate> {
    let identity = crate::certificate::load_or_create(dir)?;
    Ok(ServiceCertificate { sha256: identity.sha256, created: identity.created, path: identity.cert_path })
}

/// The fingerprint of the certificate kept in `dir`; `None` when the service has not made one.
pub fn fingerprint(dir: &Path) -> anyhow::Result<Option<[u8; 32]>> {
    crate::certificate::existing_sha256(dir)
}

/// The service: runs until `host` asks it to stop. Serving nothing, it reports running, logs
/// that it serves nothing, and waits for the stop. Otherwise it makes or reads the certificate
/// (its fingerprint goes to the log), starts the server on a thread of its own, and looks at the
/// sessions on each notice and every [`SESSION_POLL`]. In Windows sessions it also serves the
/// control pipe on threads of its own, wipes credentials the provider did not fetch in time, ends
/// a dropped link's grace period when it is over and notices a provider that went away.
/// An error (the server could not start, or stopped by itself) ends the service with that error,
/// which the service manager counts as a failure.
pub fn run(options: &ServiceOptions, parts: ServiceParts, host: &dyn ServiceHost) -> anyhow::Result<()> {
    let (sessions, windows) = match parts.serve {
        Serve::Nothing => {
            info!("no session source is configured: the service serves nothing");
            host.report_running();
            while host.next_control(Duration::from_secs(60)) != Some(Control::Stop) {}
            host.report_stopping(Duration::from_secs(1));
            info!("stopped");
            return Ok(());
        }
        Serve::SessionOf(sessions) => (Some(sessions), None),
        Serve::WindowsSessions(windows) => (None, Some(windows)),
    };
    std::fs::create_dir_all(&options.data_dir).with_context(|| format!("cannot create {}", options.data_dir.display()))?;
    let certificate = ensure_certificate(&options.data_dir)?;
    let fingerprint = crate::format_sha256(&certificate.sha256);
    let made = if certificate.created { "made now" } else { "kept from an earlier start" };
    info!(path = %certificate.path.display(), sha256 = %fingerprint, "the certificate ({made}); clients compare this fingerprint");

    let stop_pipe = Arc::new(AtomicBool::new(false));
    let (service, control) = match (sessions, windows) {
        (Some(sessions), _) => {
            if options.console_session {
                info!("development switch on: serving the session attached to the console, to its own account only");
            }
            (SessionService::new(sessions, parts.launcher), None)
        }
        (None, Some(windows)) => {
            info!("serving Windows sessions: each logon is handed to Windows' Remote Desktop service through IronRDP's provider");
            let sessions = crate::sessions::WindowsSessions::new(windows.config);
            let service = SessionService::for_windows_sessions(sessions.clone(), parts.launcher);
            let control = crate::sessions::serve_control_pipe(sessions, windows.pipe, stop_pipe.clone()).context("cannot serve the control pipe")?;
            (service, Some(control))
        }
        (None, None) => unreachable!("one of the two is set above"),
    };
    if let Some(attention) = parts.attention {
        service.set_attention(attention);
    }
    let config = service.server_config(options);
    let (ready_tx, ready_rx) = mpsc::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let service_for_server = service.clone();
    let rdp = std::thread::Builder::new()
        .name("rmstsc-rdp".into())
        .spawn(move || -> anyhow::Result<()> {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            let result = runtime.block_on(async move {
                let server = match crate::Server::bind(config).await {
                    Ok(server) => server,
                    Err(error) => {
                        let _ = ready_tx.send(None);
                        return Err(error);
                    }
                };
                service_for_server.attach(&server);
                let _ = ready_tx.send(Some((server.local_addrs().to_vec(), server.udp_port())));
                tokio::select! {
                    result = server.run() => result,
                    _ = stop_rx => Ok(()),
                }
            });
            // A logon check that still starts an agent is not waited for past the stop's time.
            runtime.shutdown_timeout(AGENT_GRACE);
            result
        })
        .context("cannot start the server's thread")?;
    let Ok(Some((addresses, udp))) = ready_rx.recv() else {
        stop_pipe.store(true, Ordering::SeqCst);
        service.stop(Duration::ZERO);
        let error = match rdp.join() {
            Ok(Err(error)) => error,
            _ => anyhow::anyhow!("the server ended while starting"),
        };
        return Err(error.context("the server could not start"));
    };
    info!(?addresses, udp_port = ?udp, "listening");
    host.report_running();
    service.check_sessions();

    let mut failed = None;
    loop {
        match host.next_control(SESSION_POLL) {
            Some(Control::Stop) => break,
            Some(Control::SessionChanged) | None => service.check_sessions(),
        }
        if let Some(windows) = service.windows_sessions() {
            windows.tick();
        }
        if rdp.is_finished() {
            failed = Some(anyhow::anyhow!("the server stopped by itself"));
            break;
        }
    }
    host.report_stopping(STOP_WAIT);
    info!("stopping: releasing held keys and ending the screen agent");
    stop_pipe.store(true, Ordering::SeqCst);
    service.stop(AGENT_GRACE);
    let _ = stop_tx.send(());
    let joined = rdp.join();
    if let Some(control) = control {
        let _ = control.join();
    }
    info!("stopped");
    match (failed, joined) {
        (Some(error), Ok(Err(server))) => Err(error.context(format!("{server:#}"))),
        (Some(error), _) => Err(error),
        (None, Ok(result)) => result,
        (None, Err(_)) => Err(anyhow::anyhow!("the server's thread panicked")),
    }
}

/// The hidden `agent --user` subcommand: the user agent, run as the user logged on in the served
/// session. Connects to the service's pipe `pipe`, checks that its server is the process
/// `service_pid`, and serves the link from this user's clipboard (plan 5's machine clipboard) and
/// what this session plays (loopback capture) until the service says goodbye (`Ok`) or the link
/// ends.
pub fn run_user_agent(pipe: &str, service_pid: u32) -> anyhow::Result<()> {
    let client = PipeClientEnd::connect(pipe, Duration::from_secs(10)).with_context(|| format!("cannot open the service's pipe {pipe}"))?;
    let server = client.server_process_id().context("cannot tell the pipe's server")?;
    anyhow::ensure!(server == service_pid, "the pipe's server is process {server}, not the service {service_pid} that started this agent");
    info!(service = service_pid, "the user agent is linked to the service");
    let reader = client.try_clone()?;
    crate::link::UserAgentServer::new(Arc::new(crate::clipboard::MachineClipboard), Arc::new(crate::sound::RealSound))
        .serve(Streams::new(reader, client))
        .map_err(|e| anyhow::anyhow!("the user agent's link ended: {e}"))?;
    info!("the service ended the user agent's link");
    Ok(())
}

/// The hidden `agent` subcommand: connects to the service's pipe `pipe`, checks that its server is
/// the process `service_pid` (the service that started this agent), and serves the link from this
/// session's screen, the encoder `h264::open_encoder` picks, and this session's input, until the
/// service says goodbye (`Ok`) or the link ends. It follows the desktop that takes the input
/// (which it may, running as SYSTEM), with GDI copies of the secure desktop where Desktop
/// Duplication is refused there.
pub fn run_agent(pipe: &str, service_pid: u32) -> anyhow::Result<()> {
    let client = PipeClientEnd::connect(pipe, Duration::from_secs(10)).with_context(|| format!("cannot open the service's pipe {pipe}"))?;
    let server = client.server_process_id().context("cannot tell the pipe's server")?;
    anyhow::ensure!(server == service_pid, "the pipe's server is process {server}, not the service {service_pid} that started this agent");
    info!(service = service_pid, "linked to the service");
    let reader = client.try_clone()?;
    let screen = Arc::new(crate::screen::RealScreen { nudge: true });
    let map = screen.primary_output().map_or_else(|_| rmstsc_platform::inject::ScreenMap::single(1024, 768), |o| rmstsc_platform::inject::ScreenMap::from_output(&o));
    let input = crate::input::platform_input_mapped(map).context("cannot inject input")?;
    AgentServer::new(screen)
        .with_input(input)
        .following(Arc::new(crate::link::agent_side::PlatformDesktops))
        .with_secure_fallback(Box::new(|| Ok(Box::new(crate::screen_copy::CopySource::open()?) as Box<dyn crate::screen::ScreenSource>)))
        .serve(Streams::new(reader, client)).map_err(|e| anyhow::anyhow!("the agent link ended: {e}"))?;
    info!("the service ended the link");
    Ok(())
}
