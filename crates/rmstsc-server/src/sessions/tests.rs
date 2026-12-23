//! Windows sessions against a stand-in for TermService and its provider: a client of the control
//! pipe's protocol over in-memory pipes that plays TermService's part in the order gate 2
//! recorded on the test machine (the poll for new connections every 350 ms; the connection taken;
//! the credentials fetched, every 250 ms until they are there; the client's data asked for until
//! it is there; a temporary session named before the user's existing one, each from several
//! callbacks; the display driver loaded; channels asked for and refused). Agents are threads
//! (the service tests' fake launcher); the account lookup and the sessions' users are fakes. They
//! run on every OS.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ironrdp_server::{CredentialDecision, CredentialOrigin, CredentialValidator as _, Credentials};
use ironrdp_wtsprotocol_ipc::display::DisplaySize;
use ironrdp_wtsprotocol_ipc::{DEFAULT_MAX_FRAME_SIZE, ProviderCommand, RemoteAppSettings, ServiceEvent};
use rmstsc_platform::session::{SessionUser, Sid};

use super::*;
use rmstsc_platform::inject::Input;
use rmstsc_resilience::{ServerEndReason, StopReason};
use rmstsc_session::SessionEvent;

use crate::auth::HandoffValidator;
use crate::input::InputSink as _;
use crate::link::tests::inputs;
use crate::service::tests::creds;
use crate::{Authentication, EndReason, ServerStats};
use crate::link::memory;
use crate::link::tests::{Session, wait_until};
use crate::service::tests::{FakeLauncher, HEIGHT, WIDTH, alice, block_on, hold_still, sid, spawn_server_with, start_client_as, wait_for_event};
use crate::service::{AGENT_GRACE, SessionService};

/// The process the fake service manager names as TermService's.
const TERMSERVICE_PID: u32 = 4242;
/// The listener as gate 2 registered it, by our name.
const LISTENER: &str = "RMSTSC-Tcp";

/// TermService's process as the test sets it.
struct FakeTermService(Mutex<Option<u32>>);

impl TermServiceProcess for FakeTermService {
    fn process_id(&self) -> io::Result<Option<u32>> {
        Ok(*self.0.lock().unwrap())
    }
}

/// The machine `MACHINE` with local accounts: alice and bob (the service tests' SIDs 1 and 2),
/// and the accounts a test adds.
struct FakeAccounts(Mutex<Vec<(String, Sid)>>);

impl FakeAccounts {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(vec![("alice".into(), sid(1)), ("bob".into(), sid(2))])))
    }
}

impl AccountResolver for FakeAccounts {
    fn resolve(&self, username: &str, domain: Option<&str>) -> io::Result<ResolvedAccount> {
        if !matches!(domain, None | Some("" | ".")) && !domain.is_some_and(|d| d.eq_ignore_ascii_case("MACHINE")) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "the account is not known"));
        }
        let accounts = self.0.lock().unwrap();
        let (name, sid) = accounts.iter().find(|(name, _)| name.eq_ignore_ascii_case(username)).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the account is not known"))?;
        Ok(ResolvedAccount { name: name.clone(), domain: "MACHINE".into(), sid: sid.clone() })
    }
}

/// Who is logged on in which session, as the test sets it; nobody by default.
#[derive(Default)]
struct FakeUsers(Mutex<HashMap<u32, SessionUser>>);

impl SessionUsers for FakeUsers {
    fn user(&self, session: u32) -> io::Result<Option<SessionUser>> {
        Ok(self.0.lock().unwrap().get(&session).cloned())
    }
}

/// A fresh directory for the display driver's size files.
fn display_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rmstsc-display-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Windows sessions with the fakes, credentials bound to `bound`.
struct Fixture {
    sessions: Arc<WindowsSessions>,
    termservice: Arc<FakeTermService>,
    accounts: Arc<FakeAccounts>,
    users: Arc<FakeUsers>,
    launcher: Arc<FakeLauncher>,
    service: Arc<SessionService>,
    dir: PathBuf,
    name: String,
}

impl Fixture {
    fn new(name: &str, bound: Duration) -> Self {
        Self::with_grace(name, bound, GRACE_PERIOD)
    }

    /// With the grace period for a dropped link set to `grace`.
    fn with_grace(name: &str, bound: Duration, grace: Duration) -> Self {
        let termservice = Arc::new(FakeTermService(Mutex::new(Some(TERMSERVICE_PID))));
        let accounts = FakeAccounts::new();
        let users = Arc::new(FakeUsers::default());
        let dir = display_dir(name);
        let sessions = WindowsSessions::new(WindowsSessionsConfig {
            termservice: termservice.clone(),
            accounts: accounts.clone(),
            users: users.clone(),
            display_dir: Some(dir.clone()),
            port: Some(3391),
            credentials_bound: bound,
            grace,
        });
        let launcher = FakeLauncher::new();
        let service = SessionService::for_windows_sessions(sessions.clone(), launcher.clone());
        Self { sessions, termservice, accounts, users, launcher, service, dir, name: name.to_owned() }
    }

    fn stand_in(&self) -> Arc<StandIn> {
        self.stand_in_as(TERMSERVICE_PID)
    }

    /// The provider in TermService's process `pid` (after a restart).
    fn stand_in_as(&self, pid: u32) -> Arc<StandIn> {
        Arc::new(StandIn { sessions: self.sessions.clone(), threads: format!("stand-in-{}", self.name), pid })
    }

    /// A logon as the server's validator hands it over, after CredSSP accepted it.
    fn logon(&self, user: &str, domain: Option<&str>, password: &str) -> CredentialDecision {
        let validator = HandoffValidator { handoff: self.sessions.clone() };
        let credentials = Credentials { username: user.to_owned(), password: password.to_owned(), domain: domain.map(str::to_owned) };
        block_on(validator.validate_received(&credentials, CredentialOrigin::CredSspDelegated)).unwrap()
    }

    /// The server with this fixture's sessions; CredSSP checks the test's accounts itself.
    fn server(&self, name: &str, accounts: Vec<Credentials>) -> crate::service::tests::ServiceServer {
        spawn_server_with(&self.service, name, Authentication::WindowsSessionsForTests { accounts, handoff: self.sessions.clone() })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.service.stop(AGENT_GRACE);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// TermService's provider, as far as the control pipe sees it: each command on a connection of
/// its own, written first, then the answer read.
struct StandIn {
    sessions: Arc<WindowsSessions>,
    /// The name of the threads the service serves its commands on (as the log shows them).
    threads: String,
    /// TermService's process.
    pid: u32,
}

impl StandIn {
    /// Sends `command` from TermService's process.
    fn ask(&self, command: &ProviderCommand) -> ServiceEvent {
        self.ask_from(Ok(self.pid), command)
    }

    /// Sends `command` from the process `caller`.
    fn ask_from(&self, caller: io::Result<u32>, command: &ProviderCommand) -> ServiceEvent {
        let frame = ironrdp_wtsprotocol_ipc::encode_control_message(command).unwrap();
        self.ask_raw(caller, &frame)
    }

    /// Sends one frame holding `payload`; the answer.
    fn ask_raw(&self, caller: io::Result<u32>, payload: &[u8]) -> ServiceEvent {
        let (ours, theirs, _cut) = memory::duplex();
        let sessions = self.sessions.clone();
        let served = std::thread::Builder::new().name(self.threads.clone()).spawn(move || sessions.serve_control(theirs, caller)).unwrap();
        let crate::link::Streams { mut reader, mut writer } = ours;
        ironrdp_wtsprotocol_ipc::write_frame(&mut writer, payload).unwrap();
        let answer = ironrdp_wtsprotocol_ipc::read_control_message::<ServiceEvent>(&mut reader, DEFAULT_MAX_FRAME_SIZE).unwrap();
        served.join().unwrap();
        answer
    }

    /// One poll for new connections, as the provider's listener thread makes it.
    fn poll(&self) -> ServiceEvent {
        self.ask(&ProviderCommand::WaitForIncoming { listener_name: LISTENER.into(), timeout_ms: 250, port: Some(3391) })
    }

    /// Polls until a connection comes; its number.
    fn take_incoming(&self) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.poll() {
                ServiceEvent::IncomingConnection { listener_name, connection_id, .. } => {
                    assert_eq!(listener_name, LISTENER, "the answer names the listener that asked");
                    return connection_id;
                }
                ServiceEvent::NoIncoming => assert!(Instant::now() < deadline, "no connection within 10 s"),
                other => panic!("unexpected answer to a poll: {other:?}"),
            }
        }
    }

    /// The provider's credential gate: accept, then the credentials, every 250 ms until there.
    fn credentials(&self, connection: u32) -> (String, String, String) {
        assert_eq!(self.ask(&ProviderCommand::AcceptConnection { connection_id: connection }), ServiceEvent::ConnectionReady { connection_id: connection });
        for _ in 0..60 {
            match self.ask(&ProviderCommand::GetConnectionCredentials { connection_id: connection }) {
                ServiceEvent::ConnectionCredentials { connection_id, username, domain, password } => {
                    assert_eq!(connection_id, connection);
                    return (username, domain, password);
                }
                ServiceEvent::NoCredentials { .. } => std::thread::sleep(Duration::from_millis(250)),
                other => panic!("unexpected answer to the credentials: {other:?}"),
            }
        }
        panic!("no credentials within 15 s");
    }

    /// TermService's `GetClientData`: the client's data, asked for until it is there.
    fn client_data(&self, connection: u32) -> (RemoteAppSettings, usize) {
        self.try_client_data(connection).unwrap_or_else(|other| panic!("unexpected answer to the client's data: {other:?}"))
    }

    /// As [`StandIn::client_data`]; the answer that ended it otherwise (the connection went, as
    /// when the client leaves during the logon: the provider then gives the logon up).
    fn try_client_data(&self, connection: u32) -> Result<(RemoteAppSettings, usize), ServiceEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut asked = 0;
        loop {
            asked += 1;
            match self.ask(&ProviderCommand::GetRemoteAppSettings { connection_id: connection }) {
                ServiceEvent::RemoteAppSettings { connection_id, settings: Some(settings) } => {
                    assert_eq!(connection_id, connection);
                    return Ok((settings, asked));
                }
                ServiceEvent::RemoteAppSettings { settings: None, .. } => {
                    assert!(Instant::now() < deadline, "no client data within 10 s");
                    std::thread::sleep(Duration::from_millis(100));
                }
                other => return Err(other),
            }
        }
    }

    /// The provider names `session` for `connection`, from one of its callbacks.
    fn bind(&self, connection: u32, session: u32) {
        assert_eq!(self.ask(&ProviderCommand::SetCaptureSessionId { connection_id: connection, session_id: session }), ServiceEvent::Ack);
    }
}

/// What the stand-in's TermService saw.
#[derive(Default)]
struct Played {
    polls: usize,
    incoming: Vec<u32>,
    credentials: Vec<(u32, String, String, String)>,
    client_data: Vec<(u32, RemoteAppSettings, usize)>,
    broken: Vec<u32>,
    refused_channels: Vec<String>,
    bound: Vec<(u32, u32)>,
    /// What the polls brought, in order: "incoming 1", "broken 1".
    order: Vec<String>,
}

/// Which sessions TermService makes: `temporary` first (a logon that rejoins a disconnected
/// session gets a temporary one first), then `session`.
#[derive(Clone, Copy)]
struct Script {
    temporary: Option<u32>,
    session: u32,
}

/// TermService with the provider loaded, running on threads of its own until dropped.
struct PlayedTermService {
    stop: Arc<AtomicBool>,
    /// Stopped without a word (the process ended): no `StopListen`.
    silent: Arc<AtomicBool>,
    played: Arc<Mutex<Played>>,
    thread: Option<JoinHandle<()>>,
}

impl PlayedTermService {
    fn start(stand_in: Arc<StandIn>, script: Script) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let silent = Arc::new(AtomicBool::new(false));
        let played = Arc::new(Mutex::new(Played::default()));
        let thread = {
            let (stop, silent, played) = (stop.clone(), silent.clone(), played.clone());
            std::thread::spawn(move || {
                let started = stand_in.ask(&ProviderCommand::StartListen { listener_name: LISTENER.into(), port: Some(3391) });
                assert_eq!(started, ServiceEvent::ListenerStarted { listener_name: LISTENER.into() });
                let mut logons = Vec::new();
                while !stop.load(Ordering::SeqCst) {
                    let answer = stand_in.poll();
                    played.lock().unwrap().polls += 1;
                    match answer {
                        ServiceEvent::IncomingConnection { connection_id, .. } => {
                            played.lock().unwrap().incoming.push(connection_id);
                            played.lock().unwrap().order.push(format!("incoming {connection_id}"));
                            let (stand_in, played) = (stand_in.clone(), played.clone());
                            logons.push(std::thread::spawn(move || logon(&stand_in, &played, connection_id, script)));
                        }
                        ServiceEvent::ConnectionBroken { connection_id, .. } => {
                            played.lock().unwrap().broken.push(connection_id);
                            played.lock().unwrap().order.push(format!("broken {connection_id}"));
                            assert_eq!(stand_in.ask(&ProviderCommand::CloseConnection { connection_id }), ServiceEvent::Ack);
                        }
                        ServiceEvent::NoIncoming => std::thread::sleep(Duration::from_millis(100)),
                        other => panic!("unexpected answer to a poll: {other:?}"),
                    }
                }
                if !silent.load(Ordering::SeqCst) {
                    let _ = stand_in.ask(&ProviderCommand::StopListen { listener_name: LISTENER.into() });
                }
                for logon in logons {
                    logon.join().unwrap();
                }
            })
        };
        Self { stop, silent, played, thread: Some(thread) }
    }

    /// TermService's process ends: no more polls, no `StopListen`.
    fn vanish(self) {
        self.silent.store(true, Ordering::SeqCst);
        drop(self);
    }

    fn played(&self) -> std::sync::MutexGuard<'_, Played> {
        self.played.lock().unwrap()
    }
}

impl Drop for PlayedTermService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }
}

/// One logon as the provider and TermService make it, after the poll took the connection. Given
/// up, as the provider does, once the service says the connection is gone (the client left).
fn logon(stand_in: &StandIn, played: &Mutex<Played>, connection: u32, script: Script) {
    let (username, domain, password) = stand_in.credentials(connection);
    played.lock().unwrap().credentials.push((connection, username, domain, password));
    let Ok((settings, asked)) = stand_in.try_client_data(connection) else { return };
    played.lock().unwrap().client_data.push((connection, settings, asked));
    let bind = |session| match stand_in.ask(&ProviderCommand::SetCaptureSessionId { connection_id: connection, session_id: session }) {
        ServiceEvent::Ack => {
            played.lock().unwrap().bound.push((connection, session));
            true
        }
        ServiceEvent::Error { .. } => false,
        other => panic!("unexpected answer to a session binding: {other:?}"),
    };
    // NotifySessionId, then ConnectNotify; the display driver loads.
    if let Some(temporary) = script.temporary {
        if !(bind(temporary) && bind(temporary)) {
            return;
        }
        assert_eq!(stand_in.ask(&ProviderCommand::NotifyIddDriverLoaded { session_id: temporary }), ServiceEvent::Ack);
    }
    // NotifySessionId again with the user's session; IsUserAllowedToLogon; LogonNotify.
    if !(bind(script.session) && bind(script.session)) {
        return;
    }
    assert_eq!(stand_in.ask(&ProviderCommand::NotifyIddDriverLoaded { session_id: script.session }), ServiceEvent::Ack);
    for (endpoint, static_channel) in [("RDPDR", true), ("RDCamera_Device_Enumerator", false)] {
        let answer = stand_in.ask(&ProviderCommand::OpenVirtualChannel { connection_id: connection, session_id: script.session, endpoint_name: endpoint.into(), static_channel });
        assert!(matches!(answer, ServiceEvent::Error { .. }), "channels are refused: {answer:?}");
        played.lock().unwrap().refused_channels.push(endpoint.into());
    }
    if !bind(script.session) {
        return;
    }
    // The RemoteApp properties TermService asks for afterwards.
    for _ in 0..3 {
        let answer = stand_in.ask(&ProviderCommand::GetRemoteAppSettings { connection_id: connection });
        assert!(matches!(answer, ServiceEvent::RemoteAppSettings { settings: Some(_), .. } | ServiceEvent::Error { .. }), "{answer:?}");
    }
}

/// Everything the process logs from the first call on, at the levels the service writes
/// (information and above; this crate's debug lines too, which the service does not write).
fn captured_log() -> &'static Mutex<Vec<u8>> {
    static LOG: OnceLock<Mutex<Vec<u8>>> = OnceLock::new();
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    let log = LOG.get_or_init(Mutex::default);
    let installed = *INSTALLED.get_or_init(|| {
        use tracing_subscriber::filter::{LevelFilter, Targets};
        use tracing_subscriber::prelude::*;
        struct Writer;
        impl io::Write for Writer {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                captured_log().lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let layer = tracing_subscriber::fmt::layer().with_ansi(false).with_thread_names(true).with_writer(|| Writer);
        let filter = Targets::new().with_default(LevelFilter::INFO).with_target("rmstsc_server", LevelFilter::DEBUG);
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer).with(filter)).is_ok()
    });
    assert!(installed, "another subscriber is installed: the log cannot be captured");
    log
}

fn log_text() -> String {
    String::from_utf8_lossy(&captured_log().lock().unwrap()).into_owned()
}

async fn limit<F: std::future::Future>(f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(90), f).await.expect("test timed out")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_logon_is_handed_to_the_provider_once_and_the_password_is_gone_after() {
    let start = captured_log().lock().unwrap().len();
    let (user, password) = ("zed-handoff-user", "pw-handoff-7341-secret");
    limit(async {
        let fixture = Fixture::new("handoff", CREDENTIALS_BOUND);
        fixture.accounts.0.lock().unwrap().push((user.into(), sid(7)));
        let account = Credentials { username: user.into(), password: password.into(), domain: None };
        let server = fixture.server("handoff", vec![account]);
        let stand_in = fixture.stand_in();
        let termservice = PlayedTermService::start(stand_in.clone(), Script { temporary: None, session: 2 });
        let (mut rx, close) = start_client_as(server.addr, user, password, server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, rmstsc_session::SessionEvent::Connected)).await;
        let played = termservice.played.clone();
        tokio::task::spawn_blocking(move || wait_until("the provider fetched the credentials", Duration::from_secs(20), || !played.lock().unwrap().credentials.is_empty()))
            .await
            .unwrap();
        {
            let played = termservice.played();
            assert_eq!(played.incoming, [1], "announced once");
            assert_eq!(played.credentials.len(), 1, "fetched once");
            let (connection, name, domain, given) = &played.credentials[0];
            assert_eq!((*connection, name.as_str(), domain.as_str(), given.as_str()), (1, user, "MACHINE", password));
        }
        assert_eq!(fixture.sessions.handoff().credentials_held(), 0, "the holder is empty after the fetch");
        let again = tokio::task::spawn_blocking(move || stand_in.ask(&ProviderCommand::GetConnectionCredentials { connection_id: 1 })).await.unwrap();
        assert_eq!(again, ServiceEvent::NoCredentials { connection_id: 1 }, "never twice");
        close.cancel();
        drop(termservice);
    })
    .await;
    let log = String::from_utf8_lossy(&captured_log().lock().unwrap()[start..]).into_owned();
    assert!(log.contains("handed the delegated credentials"), "the run was logged: {log}");
    assert!(!log.contains(password), "the password is in the log: {log}");
    assert!(!log.contains(user), "the user name is in the log: {log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_session_the_provider_names_gets_the_agent_and_the_client_gets_its_picture() {
    limit(async {
        let fixture = Fixture::new("picture", CREDENTIALS_BOUND);
        let server = fixture.server("picture", vec![crate::service::tests::creds("alice")]);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let (mut rx, close) = start_client_as(server.addr, "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, rmstsc_session::SessionEvent::Connected)).await;
        // Nobody is logged on in session 2 yet (Windows' logon screen): the agent runs there all
        // the same, and the client gets its picture.
        wait_for_event(&mut rx, |e| matches!(e, rmstsc_session::SessionEvent::FrameReady)).await;
        assert_eq!(fixture.launcher.starts(), [2], "one screen agent, in the session the provider named");
        {
            let played = termservice.played();
            assert_eq!(played.bound, [(1, 2), (1, 2), (1, 2)]);
            assert_eq!(played.refused_channels, ["RDPDR", "RDCamera_Device_Enumerator"]);
            let (_, settings, _) = &played.client_data[0];
            assert_eq!((settings.desktop_width, settings.desktop_height), (WIDTH, HEIGHT), "the size the client asked for");
        }
        close.cancel();
        drop(termservice);
    })
    .await;
}

#[test]
fn when_the_session_changes_the_agent_moves_and_a_key_frame_follows() {
    let fixture = Fixture::new("moves", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    let connection = stand_in.take_incoming();
    stand_in.credentials(connection);
    fixture.sessions.client_data(ClientData { desktop_width: WIDTH, desktop_height: HEIGHT, ..ClientData::default() });
    stand_in.client_data(connection);

    // No session named yet: no agent.
    let mut session = Session::start(fixture.service.screen());
    std::thread::sleep(Duration::from_millis(300));
    assert!(fixture.launcher.starts().is_empty(), "no agent before a session is named");

    // A temporary session first, named twice: one agent there.
    stand_in.bind(connection, 6);
    stand_in.bind(connection, 6);
    session.wait("frames from an agent in session 6", true, |s| s.frames() >= 5);
    assert_eq!(fixture.launcher.starts(), [6]);
    hold_still(&mut session, &fixture.launcher.screen);

    // Then the user's existing session: the agent moves there with a key frame, the client keeps
    // its session.
    let keys = session.key_frames();
    stand_in.bind(connection, 4);
    session.wait("a key frame from an agent in session 4", true, |s| fixture.launcher.starts() == [6, 4] && s.key_frames() > keys);
    assert!(fixture.launcher.done(0), "the agent in the temporary session ended");
    assert!(session.is_running(), "the client keeps its session");

    // Named again from the other callbacks: nothing moves.
    stand_in.bind(connection, 4);
    stand_in.bind(connection, 4);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(fixture.launcher.starts(), [6, 4]);

    // The user agent's seat: none at the logon screen; once alice, the client's account, is
    // logged on in the served session, her user agent runs there.
    let client = crate::link::tests::ClientEnd::default();
    let (_share, _backend) = crate::service::tests::client_share(&fixture.service, &client);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(fixture.launcher.user_starts().is_empty(), "no user agent at the logon screen");
    fixture.users.0.lock().unwrap().insert(4, alice());
    fixture.service.check_sessions();
    wait_until("alice's user agent in session 4", Duration::from_secs(5), || fixture.launcher.user_starts() == [(4, alice().sid)]);
    drop(session);
}

#[test]
fn the_display_size_is_published_for_the_session_once_it_is_named() {
    let fixture = Fixture::new("size", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    // With plain HYBRID the client's data comes before its credentials are checked.
    fixture.sessions.client_data(ClientData { desktop_width: 1601, desktop_height: 900, ..ClientData::default() });
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    let connection = stand_in.take_incoming();
    stand_in.credentials(connection);
    stand_in.client_data(connection);
    assert_eq!(std::fs::read_dir(&fixture.dir).unwrap().count(), 0, "nothing before a session is named");

    stand_in.bind(connection, 3);
    assert_eq!(DisplaySize::read(&fixture.dir, 3).unwrap(), DisplaySize::new(1600, 900).unwrap(), "an even width");
    stand_in.bind(connection, 5);
    assert_eq!(DisplaySize::read(&fixture.dir, 5).unwrap(), DisplaySize::new(1600, 900).unwrap(), "and for the next session named");
    let names: Vec<String> = std::fs::read_dir(&fixture.dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert!(names.iter().all(|n| n.ends_with(".bin")), "no temporary file left: {names:?}");

    // A size the driver does not take is not written.
    let other = Fixture::new("size-small", CREDENTIALS_BOUND);
    let other_stand_in = other.stand_in();
    other.sessions.client_data(ClientData { desktop_width: 100, desktop_height: 100, ..ClientData::default() });
    assert_eq!(other.logon("alice", None, "right"), CredentialDecision::Accept);
    let connection = other_stand_in.take_incoming();
    other_stand_in.bind(connection, 3);
    assert!(DisplaySize::read(&other.dir, 3).is_err());
}

#[test]
fn the_clients_data_is_answered_only_after_the_client_sent_it() {
    let fixture = Fixture::new("data", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    // HYBRID_EX: the credentials are checked before the client sends its data.
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    let connection = stand_in.take_incoming();
    for _ in 0..3 {
        assert_eq!(stand_in.ask(&ProviderCommand::GetRemoteAppSettings { connection_id: connection }), ServiceEvent::RemoteAppSettings { connection_id: connection, settings: None });
    }
    let sent = ClientData {
        flags: 0x0004_0000,
        performance_flags: 0x80,
        keyboard_layout: 0x041A,
        keyboard_type: 4,
        keyboard_subtype: 0,
        keyboard_function_keys: 12,
        ime_file_name: String::new(),
        desktop_width: 1280,
        desktop_height: 720,
    };
    fixture.sessions.client_data(sent);
    let (settings, _) = stand_in.client_data(connection);
    assert!(!settings.enabled, "RemoteApp is not offered");
    assert_eq!(
        (settings.client_info_flags, settings.performance_flags, settings.keyboard_layout, settings.keyboard_type, settings.keyboard_function_key),
        (0x0004_0000, 0x80, 0x041A, 4, 12)
    );
    assert_eq!((settings.desktop_width, settings.desktop_height), (1280, 720));
    // An unknown connection is an error, not "not yet".
    assert!(matches!(stand_in.ask(&ProviderCommand::GetRemoteAppSettings { connection_id: 99 }), ServiceEvent::Error { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_password_never_reaches_the_provider_and_is_not_retried() {
    limit(async {
        let fixture = Fixture::new("wrong", CREDENTIALS_BOUND);
        let server = fixture.server("wrong", vec![crate::service::tests::creds("alice")]);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let proxy = rmstsc_chaos::ChaosProxy::start(server.addr).await.unwrap();
        let (mut rx, _close) = start_client_as(proxy.addr(), "alice", "wrong", server.sha256, None);
        let event = wait_for_event_returning(&mut rx, |e| matches!(e, rmstsc_session::SessionEvent::Stopped(_) | rmstsc_session::SessionEvent::Connected)).await;
        assert!(matches!(event, rmstsc_session::SessionEvent::Stopped(rmstsc_resilience::StopReason::AuthFailed)), "got {event:?}");
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(proxy.connections_accepted(), 1, "the wrong password was not tried again");
        assert_eq!(crate::ServerStats::get(&server.stats.logons_failed), 1, "counted in the throttle's statistics");
        assert!(termservice.played().incoming.is_empty(), "the provider never heard of it");
        assert!(termservice.played().polls >= 2, "the provider polled meanwhile");
        assert_eq!(fixture.sessions.handoff().credentials_held(), 0);

        // The right password goes through, once, with the domain filled in.
        let (mut rx, close) = start_client_as(server.addr, "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, rmstsc_session::SessionEvent::Connected)).await;
        let played = termservice.played.clone();
        tokio::task::spawn_blocking(move || wait_until("the credentials were fetched", Duration::from_secs(20), || !played.lock().unwrap().credentials.is_empty())).await.unwrap();
        {
            let played = termservice.played();
            assert_eq!(played.incoming.len(), 1);
            let (_, name, domain, password) = &played.credentials[0];
            assert_eq!((name.as_str(), domain.as_str(), password.as_str()), ("alice", "MACHINE", "right"));
        }
        close.cancel();
        drop(termservice);
    })
    .await;
}

async fn wait_for_event_returning(rx: &mut tokio::sync::mpsc::Receiver<rmstsc_session::SessionEvent>, what: impl Fn(&rmstsc_session::SessionEvent) -> bool) -> rmstsc_session::SessionEvent {
    while let Some(event) = rx.recv().await {
        if what(&event) {
            return event;
        }
    }
    panic!("the client's events ended");
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_nobody_fetches_are_wiped_and_the_connection_closed() {
    limit(async {
        let fixture = Arc::new(Fixture::new("unfetched", Duration::from_secs(1)));
        let server = fixture.server("unfetched", vec![crate::service::tests::creds("alice")]);
        let (mut rx, close) = start_client_as(server.addr, "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, rmstsc_session::SessionEvent::Connected)).await;
        assert_eq!(fixture.sessions.handoff().credentials_held(), 1, "held for the provider");

        // The provider takes the connection but never fetches its credentials.
        let stand_in = fixture.stand_in();
        let connection = tokio::task::spawn_blocking({
            let stand_in = stand_in.clone();
            move || stand_in.take_incoming()
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let expiring = fixture.clone();
        tokio::task::spawn_blocking(move || expiring.sessions.expire_unfetched()).await.unwrap();
        assert_eq!(fixture.sessions.handoff().credentials_held(), 0, "wiped");
        let event = wait_for_event_returning(&mut rx, |e| matches!(e, rmstsc_session::SessionEvent::Reconnecting { .. } | rmstsc_session::SessionEvent::Stopped(_))).await;
        assert!(matches!(event, rmstsc_session::SessionEvent::Reconnecting { .. } | rmstsc_session::SessionEvent::Stopped(_)), "the client's connection was closed: {event:?}");
        close.cancel();

        // The provider hears of it on its next poll, and its fetch finds the connection gone.
        let answers = tokio::task::spawn_blocking(move || {
            let broken = stand_in.poll();
            let fetched = stand_in.ask(&ProviderCommand::GetConnectionCredentials { connection_id: connection });
            (broken, fetched)
        })
        .await
        .unwrap();
        assert!(matches!(answers.0, ServiceEvent::ConnectionBroken { connection_id, .. } if connection_id == connection), "{:?}", answers.0);
        assert!(matches!(answers.1, ServiceEvent::ConnectionBroken { .. }), "{:?}", answers.1);
    })
    .await;
}

#[test]
fn a_caller_that_is_not_termservice_gets_nothing() {
    let fixture = Fixture::new("caller", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    let poll = ProviderCommand::WaitForIncoming { listener_name: LISTENER.into(), timeout_ms: 250, port: None };
    let fetch = ProviderCommand::GetConnectionCredentials { connection_id: 1 };

    // Another process running as NetworkService, a caller the pipe cannot name, and any caller
    // while TermService does not run: refused, and nothing is taken.
    for caller in [Ok(TERMSERVICE_PID + 1), Err(io::Error::other("no process id"))] {
        assert!(matches!(stand_in.ask_from(caller, &poll), ServiceEvent::Error { .. }));
    }
    assert!(matches!(stand_in.ask_from(Ok(TERMSERVICE_PID + 1), &fetch), ServiceEvent::Error { .. }));
    *fixture.termservice.0.lock().unwrap() = None;
    assert!(matches!(stand_in.ask(&poll), ServiceEvent::Error { .. }), "TermService does not run");
    assert_eq!(fixture.sessions.handoff().credentials_held(), 1, "the credentials are still held");

    // TermService (restarted, under another process id) gets the connection and its credentials.
    *fixture.termservice.0.lock().unwrap() = Some(TERMSERVICE_PID + 7);
    let answer = stand_in.ask_from(Ok(TERMSERVICE_PID + 7), &poll);
    assert!(matches!(answer, ServiceEvent::IncomingConnection { connection_id: 1, .. }), "{answer:?}");
    assert!(matches!(stand_in.ask_from(Ok(TERMSERVICE_PID + 7), &fetch), ServiceEvent::ConnectionCredentials { .. }));
    // The old process id no longer counts.
    assert!(matches!(stand_in.ask_from(Ok(TERMSERVICE_PID), &poll), ServiceEvent::Error { .. }));
}

#[test]
fn a_provider_of_another_protocol_version_is_refused() {
    let fixture = Fixture::new("version", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    let newer = br#"{"protocol_version":2,"type":"wait_for_incoming","listener_name":"RMSTSC-Tcp","timeout_ms":250}"#;
    let unversioned = br#"{"type":"wait_for_incoming","listener_name":"RMSTSC-Tcp","timeout_ms":250}"#;
    for payload in [&newer[..], &unversioned[..]] {
        match stand_in.ask_raw(Ok(TERMSERVICE_PID), payload) {
            ServiceEvent::Error { message } => assert!(message.contains("version"), "the answer says why: {message}"),
            other => panic!("not refused: {other:?}"),
        }
    }
    assert!(matches!(stand_in.ask_raw(Ok(TERMSERVICE_PID), b"not json"), ServiceEvent::Error { .. }));
    // Nothing was taken: a provider of this version gets the connection.
    assert_eq!(stand_in.take_incoming(), 1);
}

#[test]
fn a_logon_with_an_empty_domain_reaches_the_provider_with_the_resolved_one() {
    let fixture = Fixture::new("domain", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    for (n, (user, domain)) in [("alice", None), ("ALICE", Some(".")), ("alice", Some("")), ("bob", Some("machine"))].into_iter().enumerate() {
        // Each from its own client, which leaves before the next logs on.
        let client = peer(50000 + u16::try_from(n).unwrap());
        fixture.sessions.before_logon(client);
        assert_eq!(fixture.logon(user, domain, "right"), CredentialDecision::Accept);
        let connection = stand_in.take_incoming();
        assert_eq!(connection, u32::try_from(n).unwrap() + 1, "numbered from 1");
        let (name, domain_given, _) = stand_in.credentials(connection);
        assert_eq!(domain_given, "MACHINE", "logon {n}: the domain the lookup resolved");
        assert_eq!(name, if user.eq_ignore_ascii_case("alice") { "alice" } else { "bob" }, "the account's own spelling");
        fixture.sessions.connection_ended(client, false);
        assert!(matches!(stand_in.poll(), ServiceEvent::ConnectionBroken { connection_id, .. } if connection_id == connection));
        assert_eq!(stand_in.ask(&ProviderCommand::CloseConnection { connection_id: connection }), ServiceEvent::Ack);
    }
    // An account the lookup does not know is refused: nothing reaches the provider.
    assert_eq!(fixture.logon("mallory", None, "right"), CredentialDecision::Reject);
    assert_eq!(fixture.logon("alice", Some("ELSEWHERE"), "right"), CredentialDecision::Reject);
    assert_eq!(stand_in.poll(), ServiceEvent::NoIncoming);
    assert_eq!(fixture.sessions.handoff().credentials_held(), 0);
}

#[test]
fn the_providers_polling_is_answered_without_a_log_line_per_call() {
    let fixture = Fixture::new("polling", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    let _ = captured_log();
    let start = log_text().len();
    for _ in 0..20 {
        assert_eq!(stand_in.poll(), ServiceEvent::NoIncoming);
    }
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    let connection = stand_in.take_incoming();
    for _ in 0..25 {
        let _ = stand_in.ask(&ProviderCommand::GetRemoteAppSettings { connection_id: connection });
    }
    for _ in 0..10 {
        let _ = stand_in.ask(&ProviderCommand::AcceptConnection { connection_id: connection });
        assert_eq!(stand_in.ask(&ProviderCommand::StartListen { listener_name: LISTENER.into(), port: Some(3391) }), ServiceEvent::ListenerStarted { listener_name: LISTENER.into() });
    }
    let log = log_text()[start..].to_owned();
    // The lines the 55 commands logged, on the threads that served them (other tests log too).
    let ours: Vec<&str> = log.lines().filter(|l| l.contains("stand-in-polling")).collect();
    assert!(ours.len() <= 3, "a line per poll: {ours:#?}");
    assert!(ours.iter().any(|l| l.contains("took the logon")), "what changed is logged: {ours:#?}");
}

// --- The session's lifecycle (plan 6 task 14) ---

/// Runs `f` off the test's runtime (it blocks).
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

/// How the client's connection ended: `Stopped` (the client does not try again) or `Reconnecting`.
async fn connection_end(rx: &mut tokio::sync::mpsc::Receiver<SessionEvent>) -> SessionEvent {
    wait_for_event_returning(rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Reconnecting { .. })).await
}

/// Whether the client's events so far say its connection ended.
fn ended_so_far(rx: &mut tokio::sync::mpsc::Receiver<SessionEvent>) -> Option<SessionEvent> {
    while let Ok(event) = rx.try_recv() {
        if matches!(event, SessionEvent::Stopped(_) | SessionEvent::Reconnecting { .. }) {
            return Some(event);
        }
    }
    None
}

/// Whether every agent (screen and user) the launcher started has ended.
fn no_agent_runs(launcher: &FakeLauncher) -> bool {
    (0..launcher.starts().len()).all(|n| launcher.done(n)) && (0..launcher.user_starts().len()).all(|n| launcher.user_done(n))
}

/// A key held down through the service, as the server passes the client's input on, once the
/// agent has it.
fn hold_a_key(fixture: &Fixture) -> Input {
    let key = Input::Key { scancode: 0x1D, extended: false, down: true };
    fixture.service.input().lock().unwrap().send(key).unwrap();
    wait_until("the key reaches the agent", Duration::from_secs(5), || inputs(&fixture.launcher.sink).contains(&key));
    key
}

/// The client's address, as the server's hooks name it.
fn peer(port: u16) -> std::net::SocketAddr {
    std::net::SocketAddr::from(([10, 0, 0, 9], port))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_link_rejoins_its_session_with_the_cookie_inside_the_grace_period() {
    limit(async {
        let fixture = Arc::new(Fixture::with_grace("rejoin", CREDENTIALS_BOUND, Duration::from_secs(30)));
        fixture.users.0.lock().unwrap().insert(2, alice());
        let server = fixture.server("rejoin", vec![creds("alice")]);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let proxy = rmstsc_chaos::ChaosProxy::start(server.addr).await.unwrap();
        let (mut rx, close) = start_client_as(proxy.addr(), "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let running = fixture.clone();
        let key = blocking(move || {
            wait_until("the screen agent and alice's user agent in session 2", Duration::from_secs(10), || {
                running.launcher.starts() == [2] && running.launcher.user_starts() == [(2, alice().sid)]
            });
            hold_a_key(&running)
        })
        .await;
        // Time for the server to hand the client its cookie.
        tokio::time::sleep(Duration::from_secs(1)).await;

        proxy.kill_connections();
        // The client comes back by itself with its cookie, inside the grace period.
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Reconnecting { .. })).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(ServerStats::get(&server.stats.sessions_resumed_with_cookie), 1, "resumed with the cookie");
        let released = Input::Key { scancode: 0x1D, extended: false, down: false };
        let sent = inputs(&fixture.launcher.sink);
        assert!(sent.iter().position(|i| *i == released) > sent.iter().position(|i| *i == key), "the held key was let go: {sent:?}");
        assert!(!fixture.launcher.sink.lock().unwrap().holds_any());
        {
            let played = termservice.played();
            assert_eq!(played.order, ["incoming 1"], "Windows was told nothing: no broken connection, no new logon");
            assert_eq!(played.credentials.len(), 1);
        }
        assert_eq!(fixture.launcher.starts(), [2], "the same screen agent");
        assert!(!fixture.launcher.done(0));
        assert_eq!(fixture.launcher.user_starts(), [(2, alice().sid)], "the same user agent");
        assert!(!fixture.launcher.user_done(0));
        assert_eq!(fixture.sessions.handoff().served_session(), Some(2));
        close.cancel();
        drop(termservice);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_closed_after_it_rejoined_leaves_on_purpose() {
    limit(async {
        // A grace period far longer than the wait below: a leave taken for a dropped link would
        // keep the session attached through it.
        let fixture = Arc::new(Fixture::with_grace("rejoin-leave", CREDENTIALS_BOUND, Duration::from_secs(60)));
        fixture.users.0.lock().unwrap().insert(2, alice());
        let server = fixture.server("rejoin-leave", vec![creds("alice")]);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let proxy = rmstsc_chaos::ChaosProxy::start(server.addr).await.unwrap();
        let (mut rx, close) = start_client_as(proxy.addr(), "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let running = fixture.clone();
        blocking(move || {
            wait_until("the screen agent and alice's user agent in session 2", Duration::from_secs(10), || {
                running.launcher.starts() == [2] && running.launcher.user_starts() == [(2, alice().sid)]
            });
        })
        .await;
        // Time for the server to hand the client its cookie.
        tokio::time::sleep(Duration::from_secs(1)).await;

        // The link drops and the client rejoins with its cookie.
        proxy.kill_connections();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Reconnecting { .. })).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(ServerStats::get(&server.stats.sessions_resumed_with_cookie), 1, "resumed with the cookie");
        assert!(termservice.played().broken.is_empty(), "the drop was not reported to Windows");

        // The user closes the client: a leave on purpose, not another dropped link.
        close.cancel();
        let end = wait_for_event_returning(&mut rx, |e| matches!(e, SessionEvent::Stopped(_))).await;
        assert!(matches!(end, SessionEvent::Stopped(StopReason::UserClosed)), "{end:?}");
        let played = termservice.played.clone();
        blocking(move || wait_until("Windows is told at once", Duration::from_secs(5), || played.lock().unwrap().broken == [1])).await;
        let ended = fixture.clone();
        blocking(move || wait_until("both agents ended with the client", Duration::from_secs(5), || ended.launcher.done(0) && ended.launcher.user_done(0))).await;
        drop(termservice);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn after_the_grace_period_the_provider_is_told_and_the_cookie_is_refused() {
    limit(async {
        let grace = Duration::from_secs(2);
        let fixture = Arc::new(Fixture::with_grace("after-grace", CREDENTIALS_BOUND, grace));
        let server = fixture.server("after-grace", vec![creds("alice")]);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let proxy = rmstsc_chaos::ChaosProxy::start(server.addr).await.unwrap();
        let (mut rx, close) = start_client_as(proxy.addr(), "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        tokio::time::sleep(Duration::from_secs(1)).await;

        // The link drops and the client cannot get through for longer than the grace period.
        proxy.set_refuse(true);
        proxy.kill_connections();
        let dropped = Instant::now();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Reconnecting { .. })).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let ticking = fixture.clone();
        blocking(move || ticking.sessions.tick()).await;
        assert!(termservice.played().broken.is_empty(), "inside the grace period Windows is told nothing");
        assert!(!fixture.launcher.done(0), "the agent waits with the session");

        tokio::time::sleep((dropped + grace + Duration::from_millis(300)).saturating_duration_since(Instant::now())).await;
        let ticking = fixture.clone();
        blocking(move || ticking.sessions.tick()).await;
        let (played, ended) = (termservice.played.clone(), fixture.clone());
        blocking(move || {
            wait_until("Windows is told the connection broke", Duration::from_secs(5), || played.lock().unwrap().broken == [1]);
            wait_until("the screen agent ended", Duration::from_secs(5), || ended.launcher.done(0));
        })
        .await;

        // The client gets through again: its cookie is refused and it logs on with its password.
        proxy.set_refuse(false);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(ServerStats::get(&server.stats.sessions_resumed_with_cookie), 0, "the cookie was refused");
        let played = termservice.played.clone();
        blocking(move || wait_until("the new logon's credentials were fetched", Duration::from_secs(20), || played.lock().unwrap().credentials.len() == 2)).await;
        assert_eq!(termservice.played().order, ["incoming 1", "broken 1", "incoming 2"]);
        assert_eq!(fixture.sessions.cookie_log_for_tests(), ["renewed", "cleared", "renewed"], "a new cookie for each logon");
        close.cancel();
        drop(termservice);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_account_coming_back_early_replaces_its_connection() {
    limit(async {
        let fixture = Fixture::new("early", CREDENTIALS_BOUND);
        let server = fixture.server("early", vec![creds("alice")]);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let (mut first, close_first) = start_client_as(server.addr, "alice", "right", server.sha256, None);
        wait_for_event(&mut first, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut first, |e| matches!(e, SessionEvent::FrameReady)).await;

        // The same account logs on again while the server still holds the first connection (as a
        // client does that came back before the server noticed its link had dropped).
        let (mut second, close_second) = start_client_as(server.addr, "alice", "right", server.sha256, None);
        wait_for_event(&mut second, |e| matches!(e, SessionEvent::Connected)).await;
        let end = connection_end(&mut first).await;
        assert!(matches!(end, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::Replaced))), "the replaced client is told and does not come back: {end:?}");
        wait_for_event(&mut second, |e| matches!(e, SessionEvent::FrameReady)).await;
        let played = termservice.played.clone();
        blocking(move || wait_until("the second logon's credentials were fetched", Duration::from_secs(20), || played.lock().unwrap().credentials.len() == 2)).await;
        assert_eq!(termservice.played().order, ["incoming 1", "broken 1", "incoming 2"], "one connection ends, then one begins");
        close_first.cancel();
        close_second.cancel();
        drop(termservice);
    })
    .await;
}

#[test]
fn one_accounts_cookie_does_not_join_another_accounts_session() {
    let fixture = Fixture::new("cookie-account", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    let (alices, bobs, unchecked) = (peer(50001), peer(50002), peer(50003));
    fixture.sessions.before_logon(alices);
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    let one = stand_in.take_incoming();
    stand_in.credentials(one);
    stand_in.bind(one, 2);
    assert!(fixture.sessions.session_started(Some(alices), false));

    // Alice's link drops: her session waits for her, Windows is told nothing.
    fixture.sessions.connection_ended(alices, true);
    assert_eq!(stand_in.poll(), ServiceEvent::NoIncoming, "Windows is not told inside the grace period");
    assert_eq!(fixture.sessions.handoff().served_session(), Some(2));

    // Bob authenticates, and comes with alice's cookie, which the server verifies: his is a logon
    // of his own. Alice's connection is reported broken first, her cookie is cleared.
    fixture.sessions.before_logon(bobs);
    assert_eq!(fixture.logon("bob", None, "right"), CredentialDecision::Accept);
    assert!(matches!(stand_in.poll(), ServiceEvent::ConnectionBroken { connection_id: 1, .. }));
    assert_eq!(stand_in.ask(&ProviderCommand::CloseConnection { connection_id: 1 }), ServiceEvent::Ack);
    assert!(fixture.sessions.session_started(Some(bobs), true));
    let two = stand_in.take_incoming();
    assert_eq!(two, 2);
    assert_eq!(fixture.sessions.handoff().served_session(), None, "bob is not in alice's session");
    let (name, _, _) = stand_in.credentials(two);
    assert_eq!(name, "bob");
    assert_eq!(fixture.sessions.cookie_log_for_tests(), ["renewed", "cleared", "renewed"]);

    // A session resumed with a cookie whose logon nobody checked (plain HYBRID skips the check for
    // a verified cookie) is not let in, and the cookie goes.
    fixture.sessions.before_logon(unchecked);
    assert!(!fixture.sessions.session_started(Some(unchecked), true));
    assert_eq!(fixture.sessions.cookie_log_for_tests(), ["renewed", "cleared", "renewed", "cleared"]);
    assert_eq!(stand_in.poll(), ServiceEvent::NoIncoming);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_account_cannot_take_over_a_live_connection_and_the_same_account_can() {
    limit(async {
        let fixture = Fixture::new("takeover", CREDENTIALS_BOUND);
        let server = fixture.server("takeover", vec![creds("alice"), creds("bob")]);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let (mut alice_rx, close_alice) = start_client_as(server.addr, "alice", "right", server.sha256, None);
        wait_for_event(&mut alice_rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut alice_rx, |e| matches!(e, SessionEvent::FrameReady)).await;

        // Bob, with a right password, while alice's client is connected: refused before Windows
        // hears of him, and alice keeps her connection.
        let (mut bob_rx, _close_bob) = start_client_as(server.addr, "bob", "right", server.sha256, None);
        let bob = wait_for_event_returning(&mut bob_rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
        assert!(matches!(bob, SessionEvent::Stopped(StopReason::AuthFailed | StopReason::ConnectRejected)), "bob is refused: {bob:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        {
            let played = termservice.played();
            assert_eq!(played.incoming, [1], "Windows never heard of bob");
            assert!(played.credentials.iter().all(|(_, name, _, _)| name == "alice"));
        }
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 1, "alice's session was not replaced");
        assert!(ended_so_far(&mut alice_rx).is_none(), "alice's client keeps its connection");

        // Alice again: she takes her connection over.
        let (mut again, close_again) = start_client_as(server.addr, "alice", "right", server.sha256, None);
        wait_for_event(&mut again, |e| matches!(e, SessionEvent::Connected)).await;
        let end = connection_end(&mut alice_rx).await;
        assert!(matches!(end, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::Replaced))), "{end:?}");
        let played = termservice.played.clone();
        blocking(move || wait_until("the new logon reached Windows", Duration::from_secs(20), || played.lock().unwrap().incoming == [1, 2])).await;
        close_alice.cancel();
        close_again.cancel();
        drop(termservice);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_logon_windows_refuses_ends_the_connection_and_is_not_retried() {
    limit(async {
        let fixture = Arc::new(Fixture::new("refused", CREDENTIALS_BOUND));
        let server = fixture.server("refused", vec![creds("alice")]);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let proxy = rmstsc_chaos::ChaosProxy::start(server.addr).await.unwrap();
        let (mut rx, close) = start_client_as(proxy.addr(), "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        let played = termservice.played.clone();
        blocking(move || wait_until("Windows named the session (its logon screen)", Duration::from_secs(20), || played.lock().unwrap().bound.contains(&(1, 2)))).await;

        // Windows refuses the logon CredSSP let in (no right to log on remotely, a disabled
        // account, logon hours): it closes the connection without anyone having logged on.
        let stand_in = fixture.stand_in();
        let closed = blocking(move || stand_in.ask(&ProviderCommand::CloseConnection { connection_id: 1 })).await;
        assert_eq!(closed, ServiceEvent::Ack);
        let end = connection_end(&mut rx).await;
        assert!(matches!(end, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::LogonRefused))), "the client is told and does not try again: {end:?}");
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(proxy.connections_accepted(), 1, "not tried again");
        assert_eq!(fixture.sessions.ended_for_tests(), [EndReason::LogonRefused]);
        let launcher = fixture.clone();
        blocking(move || wait_until("no agent runs", Duration::from_secs(5), || no_agent_runs(&launcher.launcher))).await;
        close.cancel();
        drop(termservice);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_logoff_ends_the_connection_with_a_reason_the_client_does_not_retry() {
    limit(async {
        let fixture = Arc::new(Fixture::new("logoff", CREDENTIALS_BOUND));
        fixture.users.0.lock().unwrap().insert(2, alice());
        let server = fixture.server("logoff", vec![creds("alice")]);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let proxy = rmstsc_chaos::ChaosProxy::start(server.addr).await.unwrap();
        let (mut rx, close) = start_client_as(proxy.addr(), "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let running = fixture.clone();
        blocking(move || {
            running.service.check_sessions();
            wait_until("alice's user agent runs", Duration::from_secs(10), || running.launcher.user_starts() == [(2, alice().sid)]);
        })
        .await;

        // Alice logs off inside the session: Windows ends it and closes the connection.
        fixture.users.0.lock().unwrap().remove(&2);
        let stand_in = fixture.stand_in();
        let closed = blocking(move || stand_in.ask(&ProviderCommand::CloseConnection { connection_id: 1 })).await;
        assert_eq!(closed, ServiceEvent::Ack);
        let end = connection_end(&mut rx).await;
        assert!(matches!(end, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::LoggedOff))), "logged off, not a dropped link: {end:?}");
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(proxy.connections_accepted(), 1, "no reconnect attempt");
        assert_eq!(fixture.sessions.ended_for_tests(), [EndReason::LoggedOff]);
        let ended = fixture.clone();
        blocking(move || wait_until("both agents ended", Duration::from_secs(5), || ended.launcher.done(0) && ended.launcher.user_done(0))).await;
        close.cancel();
        drop(termservice);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_service_serves_logons_again_after_the_provider_returns() {
    limit(async {
        let fixture = Arc::new(Fixture::new("provider-back", CREDENTIALS_BOUND));
        let server = fixture.server("provider-back", vec![creds("alice")]);
        let first = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let (mut rx, close) = start_client_as(server.addr, "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;

        // TermService's process ends without a word (a crash, a restart): the service notices on
        // its next look, and the client's connection ends with a reason.
        blocking(move || first.vanish()).await;
        *fixture.termservice.0.lock().unwrap() = None;
        let ticking = fixture.clone();
        blocking(move || ticking.sessions.tick()).await;
        let end = connection_end(&mut rx).await;
        assert!(matches!(end, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::Disconnected))), "{end:?}");
        assert_eq!(fixture.sessions.ended_for_tests(), [EndReason::WindowsGone]);
        let ended = fixture.clone();
        blocking(move || wait_until("the screen agent ended", Duration::from_secs(5), || ended.launcher.done(0))).await;
        close.cancel();

        // TermService is back, in another process: the next logon goes to it.
        *fixture.termservice.0.lock().unwrap() = Some(TERMSERVICE_PID + 1);
        let second = PlayedTermService::start(fixture.stand_in_as(TERMSERVICE_PID + 1), Script { temporary: None, session: 3 });
        let (mut rx, close) = start_client_as(server.addr, "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let played = second.played.clone();
        blocking(move || wait_until("the new provider fetched the credentials", Duration::from_secs(20), || played.lock().unwrap().credentials.len() == 1)).await;
        assert_eq!(second.played().incoming, [2], "a new number: the old connection is not handed out again");
        assert_eq!(fixture.launcher.starts(), [2, 3]);

        // Its listener stops (TermService stops): the connection ends with a reason again.
        blocking(move || drop(second)).await;
        let end = connection_end(&mut rx).await;
        assert!(matches!(end, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::Disconnected))), "{end:?}");
        assert_eq!(fixture.sessions.ended_for_tests(), [EndReason::WindowsGone, EndReason::WindowsGone]);
        close.cancel();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_agent_outlives_its_session() {
    limit(async {
        // The default grace period: nothing here waits for it.
        let fixture = Arc::new(Fixture::new("outlives", CREDENTIALS_BOUND));
        fixture.users.0.lock().unwrap().insert(2, alice());
        let server = fixture.server("outlives", vec![creds("alice")]);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let proxy = rmstsc_chaos::ChaosProxy::start(server.addr).await.unwrap();
        let both_run = |n: usize| {
            let running = fixture.clone();
            move || {
                wait_until("the screen agent and the user agent run", Duration::from_secs(10), || {
                    running.launcher.starts().len() == n + 1 && running.launcher.user_starts().len() == n + 1
                });
            }
        };
        let both_end = |n: usize, what: &'static str| {
            let ended = fixture.clone();
            move || wait_until(what, Duration::from_secs(5), || ended.launcher.done(n) && ended.launcher.user_done(n))
        };

        // The client leaves on purpose: Windows is told at once, both agents end.
        let (mut rx, close) = start_client_as(proxy.addr(), "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        blocking(both_run(0)).await;
        close.cancel();
        let played = termservice.played.clone();
        blocking(move || wait_until("Windows is told at once", Duration::from_secs(5), || played.lock().unwrap().broken == [1])).await;
        blocking(both_end(0, "both agents ended with the client")).await;

        // The link drops: both agents stay through the grace period and end with it.
        let (mut rx, close) = start_client_as(proxy.addr(), "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        blocking(both_run(1)).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        proxy.set_refuse(true);
        proxy.kill_connections();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Reconnecting { .. })).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!fixture.launcher.done(1) && !fixture.launcher.user_done(1), "the agents wait with the session");
        let expiring = fixture.clone();
        blocking(move || expiring.sessions.expire_grace(Instant::now() + GRACE_PERIOD)).await;
        blocking(both_end(1, "both agents ended with the grace period")).await;
        close.cancel();
        proxy.set_refuse(false);

        // A logoff while the link is down: both agents end with the session.
        let (mut rx, close) = start_client_as(proxy.addr(), "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        blocking(both_run(2)).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        proxy.set_refuse(true);
        proxy.kill_connections();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Reconnecting { .. })).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!fixture.launcher.done(2) && !fixture.launcher.user_done(2), "the agents wait with the session");
        fixture.users.0.lock().unwrap().remove(&2);
        let stand_in = fixture.stand_in();
        let closed = blocking(move || stand_in.ask(&ProviderCommand::CloseConnection { connection_id: 3 })).await;
        assert_eq!(closed, ServiceEvent::Ack);
        blocking(both_end(2, "both agents ended with the logoff")).await;
        close.cancel();
        drop(termservice);
    })
    .await;
}

/// The lines the hand check on the test machine showed as warnings or errors during the normal
/// wait for Windows' session, and at the end of a session the client left.
fn trouble_in(log: &str) -> Vec<String> {
    let lines = ["display's size", "keep the display on", "refused injected input", "H.264 encoder", "cannot capture the screen yet"];
    log.lines().filter(|l| (l.contains(" WARN ") || l.contains(" ERROR ")) && lines.iter().any(|what| l.contains(what))).map(str::to_owned).collect()
}

/// Waiting for Windows to name the client's session (no agent yet), and the end of an H.264 session
/// whose agent ended because only the client left, are not logged as trouble.
#[tokio::test(flavor = "multi_thread")]
async fn waiting_for_the_session_and_its_end_are_not_logged_as_trouble() {
    let start = captured_log().lock().unwrap().len();
    limit(async {
        let fixture = Fixture::new("quiet", CREDENTIALS_BOUND);
        let server = fixture.server("quiet", vec![creds("alice")]);
        let (mut rx, close) = start_client_as(server.addr, "alice", "right", server.sha256, None);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        // Windows has not taken the logon yet: no session, no agent.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        close.cancel();
        drop(termservice);
    })
    .await;

    // H.264 encoded by the agent; Windows closes the connection (the client left) and the agent
    // ends while the capture goes on.
    blocking(h264_session_whose_agent_ends).await;

    let log = String::from_utf8_lossy(&captured_log().lock().unwrap()[start..]).into_owned();
    let trouble = trouble_in(&log);
    assert!(trouble.is_empty(), "logged as trouble: {trouble:#?}");
}

fn h264_session_whose_agent_ends() {
    let fixture = Fixture::new("quiet-h264", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    let connection = stand_in.take_incoming();
    stand_in.credentials(connection);
    fixture.sessions.client_data(ClientData { desktop_width: WIDTH, desktop_height: HEIGHT, ..ClientData::default() });
    stand_in.bind(connection, 2);
    let mut session = Session::start(fixture.service.screen());
    session.wait("frames from the agent", true, |s| s.frames() >= 5);
    assert_eq!(stand_in.ask(&ProviderCommand::CloseConnection { connection_id: connection }), ServiceEvent::Ack);
    wait_until("the agent ended", Duration::from_secs(5), || fixture.launcher.done(0));
    session.wait("the capture goes on without an agent", true, |_| true);
    std::thread::sleep(Duration::from_millis(1500));
    drop(session);
}

/// The real named pipe and the real "who is calling": this test's process is not TermService's
/// (whether TermService runs here or not), so its command is refused and nothing is taken.
#[cfg(windows)]
#[test]
fn over_the_real_pipe_a_process_that_is_not_termservice_is_refused() {
    let fixture = Fixture::new("real-pipe", CREDENTIALS_BOUND);
    let sessions = WindowsSessions::new(WindowsSessionsConfig { display_dir: None, ..WindowsSessionsConfig::platform(Some(3391)) });
    let _service = SessionService::for_windows_sessions(sessions.clone(), fixture.launcher.clone());
    assert_eq!(
        LogonHandoff::delegated(&*sessions, DelegatedCredentials::new("rmstsc-no-such-user", "", "x")).err().map(|e| e.kind()),
        Some(io::ErrorKind::NotFound),
        "the real lookup refuses an account it does not know"
    );
    let name = format!("rmstsc-test-control-{}", std::process::id());
    let pipe: Arc<dyn ControlPipe> = Arc::new(PlatformControlPipe::named(&name).unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let served = serve_control_pipe(sessions.clone(), pipe, stop.clone()).unwrap();
    let mut client = rmstsc_platform::pipe::PipeClientEnd::connect(&name, Duration::from_secs(10)).unwrap();
    let poll = ProviderCommand::WaitForIncoming { listener_name: LISTENER.into(), timeout_ms: 250, port: None };
    ironrdp_wtsprotocol_ipc::write_control_message(&mut client, &poll).unwrap();
    let answer: ServiceEvent = ironrdp_wtsprotocol_ipc::read_control_message(&mut client, DEFAULT_MAX_FRAME_SIZE).unwrap();
    match answer {
        ServiceEvent::Error { message } => assert!(message.contains("Remote Desktop service"), "{message}"),
        other => panic!("not refused: {other:?}"),
    }
    stop.store(true, Ordering::SeqCst);
    served.join().unwrap();
}

/// The control pipe as in-memory pipes: the test hands the service each connection.
#[cfg(windows)]
struct MemoryPipe(Mutex<std::sync::mpsc::Receiver<(crate::link::Streams, io::Result<u32>)>>);

#[cfg(windows)]
impl ControlPipe for MemoryPipe {
    fn accept(&self, timeout: Duration) -> io::Result<Option<(crate::link::Streams, io::Result<u32>)>> {
        match self.0.lock().unwrap().recv_timeout(timeout) {
            Ok(connection) => Ok(Some(connection)),
            Err(_) => Ok(None),
        }
    }
}

/// The service's loop in Windows sessions (on Windows, where the OS's CredSSP provider this mode
/// requires exists): it serves the control pipe on its own threads while it runs, answers
/// TermService and refuses another process, and ends the pipe's thread with its stop.
#[cfg(windows)]
#[test]
fn the_service_loop_serves_the_control_pipe_in_windows_sessions_and_stops() {
    use crate::service::{Control, Serve, ServiceOptions, ServiceParts, WindowsSessionsParts, run};
    let (host, controls) = crate::service::tests::fake_host();
    let dir = std::env::temp_dir().join(format!("rmstsc-service-windows-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut options = ServiceOptions::new(dir.clone());
    options.port = 0;
    options.addresses = vec![std::net::IpAddr::from([127, 0, 0, 1])];
    let (connect, connections) = std::sync::mpsc::channel();
    let config = WindowsSessionsConfig {
        termservice: Arc::new(FakeTermService(Mutex::new(Some(TERMSERVICE_PID)))),
        accounts: FakeAccounts::new(),
        users: Arc::new(FakeUsers::default()),
        display_dir: None,
        port: None,
        credentials_bound: CREDENTIALS_BOUND,
        grace: GRACE_PERIOD,
    };
    let parts = ServiceParts {
        serve: Serve::WindowsSessions(WindowsSessionsParts { config, pipe: Arc::new(MemoryPipe(Mutex::new(connections))) }),
        launcher: FakeLauncher::new(),
        attention: None,
    };
    let running = {
        let host = host.clone();
        std::thread::spawn(move || run(&options, parts, &*host))
    };
    wait_until("running is reported", Duration::from_secs(20), || host.reports.lock().unwrap().contains(&"running"));
    let ask = |caller: io::Result<u32>, command: &ProviderCommand| {
        let (ours, theirs, _cut) = memory::duplex();
        connect.send((theirs, caller)).unwrap();
        let crate::link::Streams { mut reader, mut writer } = ours;
        ironrdp_wtsprotocol_ipc::write_control_message(&mut writer, command).unwrap();
        ironrdp_wtsprotocol_ipc::read_control_message::<ServiceEvent>(&mut reader, DEFAULT_MAX_FRAME_SIZE).unwrap()
    };
    let listen = ProviderCommand::StartListen { listener_name: LISTENER.into(), port: Some(3391) };
    assert_eq!(ask(Ok(TERMSERVICE_PID), &listen), ServiceEvent::ListenerStarted { listener_name: LISTENER.into() });
    let poll = ProviderCommand::WaitForIncoming { listener_name: LISTENER.into(), timeout_ms: 250, port: None };
    assert_eq!(ask(Ok(TERMSERVICE_PID), &poll), ServiceEvent::NoIncoming);
    assert!(matches!(ask(Ok(TERMSERVICE_PID + 1), &poll), ServiceEvent::Error { .. }), "another process is refused");
    controls.send(Control::Stop).unwrap();
    running.join().unwrap().unwrap();
    assert_eq!(*host.reports.lock().unwrap(), ["running", "stopping"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Plan 7: a client inside QUIC that went silent keeps its connection until the idle time (75 s);
/// its Windows session's grace period counts from the moment it went silent, so the stall and the
/// grace take 75 s in all, not 75 s plus 60 s.
#[test]
fn the_grace_period_is_counted_from_the_stall() {
    let fixture = Fixture::new("stall-grace", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    let alices = peer(50011);
    fixture.sessions.before_logon(alices);
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    let one = stand_in.take_incoming();
    stand_in.credentials(one);
    stand_in.bind(one, 2);
    assert!(fixture.sessions.session_started(Some(alices), false));

    // Silent for the whole idle time when the connection ends: parked, Windows not told yet.
    let silent_since = Instant::now().checked_sub(crate::quic::IDLE_TIMEOUT).unwrap();
    fixture.sessions.connection_ended_after_silence(alices, true, Some(silent_since));
    assert_eq!(stand_in.poll(), ServiceEvent::NoIncoming, "parked, Windows told nothing yet");
    assert_eq!(fixture.sessions.handoff().served_session(), Some(2));
    // The grace period ran from the stall: it is over already.
    fixture.sessions.expire_grace(silent_since + GRACE_PERIOD);
    assert!(matches!(stand_in.poll(), ServiceEvent::ConnectionBroken { connection_id: 1, .. }), "Windows is told 75 s after the stall began");
}

// --- Plan 7: the same rules for a client inside QUIC ---

/// The client's pause, and the server's stall, after 1 s without a packet: the tests wait few
/// real seconds.
fn quick_pause() -> rmstsc_session::PauseTiming {
    rmstsc_session::PauseTiming { poll: Duration::from_millis(100), after: Duration::from_secs(1), ..rmstsc_session::PauseTiming::default() }
}

/// The server's limits with a stall after 1 s and the idle time `idle`.
fn quick_limits(idle: Duration) -> crate::QuicLimits {
    crate::QuicLimits { stall: Duration::from_secs(1), stall_poll: Duration::from_millis(100), idle, ..crate::QuicLimits::default() }
}

impl Fixture {
    /// The server with this fixture's sessions and the own transport on (QUIC on any port, held to
    /// `limits`); CredSSP checks the test's accounts itself.
    fn quic_server(&self, name: &str, accounts: Vec<Credentials>, limits: crate::QuicLimits) -> crate::service::tests::ServiceServer {
        self.quic_server_with(name, accounts, limits, |_| {})
    }

    /// As [`Fixture::quic_server`], with the service's options changed by `tweak`.
    fn quic_server_with(
        &self,
        name: &str,
        accounts: Vec<Credentials>,
        limits: crate::QuicLimits,
        tweak: impl FnOnce(&mut crate::service::ServiceOptions),
    ) -> crate::service::tests::ServiceServer {
        crate::service::tests::spawn_server_configured(
            &self.service,
            name,
            Authentication::WindowsSessionsForTests { accounts, handoff: self.sessions.clone() },
            |options| {
                options.own_transport = true;
                tweak(options);
            },
            move |config| {
                if let Some(own) = config.own_transport.as_mut() {
                    own.limits = limits;
                }
            },
        )
    }
}

/// Our client with the own transport: the supervisor (which reconnects by itself after a lost
/// transport), the engine trying QUIC on `quic`'s port first.
struct QuicClient {
    rx: tokio::sync::mpsc::Receiver<SessionEvent>,
    close: tokio_util::sync::CancellationToken,
    own: rmstsc_session::OwnTransportState,
    display_reset: rmstsc_session::DisplayReset,
}

/// Our client to `tcp` (RDP's port), with QUIC on `quic`'s port of the same address, pinning
/// `pin`; with `graphics` it decodes H.264 into that sink and offers frames on streams.
fn quic_client(
    tcp: std::net::SocketAddr,
    quic: std::net::SocketAddr,
    user: &str,
    password: &str,
    pin: [u8; 32],
    timing: rmstsc_session::PauseTiming,
    graphics: Option<rmstsc_session::GraphicsSinkFactory>,
) -> QuicClient {
    assert_eq!(tcp.ip(), quic.ip(), "the client asks QUIC at RDP's address");
    let target = rmstsc_session::Target {
        host: tcp.ip().to_string(),
        port: tcp.port(),
        username: user.to_owned(),
        domain: None,
        password: rmstsc_session::Secret::new(password.to_owned()),
        width: WIDTH,
        height: HEIGHT,
        accept_invalid_certificate: false,
        allow_tls_only: false,
        pinned_cert_sha256: Some(pin),
        ask_about_certificate: false,
        silence_timeout: None,
        scale_factor: None,
        sound: false,
        clipboard: None,
        udp: None,
        h264: graphics.is_some(),
        decode: rmstsc_session::H264Decode::Cpu,
        graphics,
        own_transport: Some(rmstsc_session::QuicOffer { port: quic.port() }),
    };
    let engine = rmstsc_session::IronRdpEngine::new(&target).unwrap().with_pause_timing(timing);
    let own = engine.own_transport().expect("the own transport was asked for");
    let (tx, rx) = tokio::sync::mpsc::channel(1024);
    let close = tokio_util::sync::CancellationToken::new();
    let controller = rmstsc_resilience::ReconnectController::new(rmstsc_resilience::Backoff::default(), rmstsc_resilience::Limits::default());
    let supervisor = rmstsc_session::Supervisor::new(engine, controller);
    let display_reset = supervisor.display_reset();
    tokio::spawn(supervisor.run(tx, close.clone()));
    QuicClient { rx, close, own, display_reset }
}

/// The UDP relay to `quic`, following the client to a new socket as a NAT does (a paused client
/// takes a new socket every second).
async fn quic_relay(quic: std::net::SocketAddr) -> rmstsc_chaos::UdpChaos {
    let relay = rmstsc_chaos::UdpChaos::start(quic).await.unwrap();
    relay.set_follow_client_moves(true);
    relay
}

#[tokio::test(flavor = "multi_thread")]
async fn a_logon_over_quic_is_handed_to_windows_once() {
    let start = captured_log().lock().unwrap().len();
    let (user, password) = ("zed-quic-user", "pw-quic-5813-secret");
    limit(async {
        let fixture = Fixture::new("quic-handoff", CREDENTIALS_BOUND);
        fixture.accounts.0.lock().unwrap().push((user.into(), sid(8)));
        let account = Credentials { username: user.into(), password: password.into(), domain: None };
        let server = fixture.quic_server("quic-handoff", vec![account], crate::QuicLimits::default());
        let stand_in = fixture.stand_in();
        let termservice = PlayedTermService::start(stand_in.clone(), Script { temporary: None, session: 2 });
        let mut c = quic_client(server.addr, server.quic.unwrap(), user, password, server.sha256, rmstsc_session::PauseTiming::default(), None);
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(c.own.current(), Some(rmstsc_session::ChosenTransport::Quic), "the session runs inside QUIC");
        let played = termservice.played.clone();
        blocking(move || wait_until("the provider fetched the credentials", Duration::from_secs(20), || !played.lock().unwrap().credentials.is_empty())).await;
        {
            let played = termservice.played();
            assert_eq!(played.incoming, [1], "announced once");
            assert_eq!(played.credentials.len(), 1, "fetched once");
            let (connection, name, domain, given) = &played.credentials[0];
            assert_eq!((*connection, name.as_str(), domain.as_str(), given.as_str()), (1, user, "MACHINE", password));
        }
        assert_eq!(fixture.sessions.handoff().credentials_held(), 0, "the holder is empty after the fetch");
        let again = blocking(move || stand_in.ask(&ProviderCommand::GetConnectionCredentials { connection_id: 1 })).await;
        assert_eq!(again, ServiceEvent::NoCredentials { connection_id: 1 }, "never twice");
        assert_eq!(fixture.launcher.starts(), [2], "the screen agent runs in the session Windows named");
        let stats = &server.stats;
        assert_eq!(
            (ServerStats::get(&stats.quic_handshakes), ServerStats::get(&stats.sessions_started), ServerStats::get(&stats.logons_failed)),
            (1, 1, 0),
            "one QUIC connection, one logon"
        );
        c.close.cancel();
        drop(termservice);
    })
    .await;
    let log = String::from_utf8_lossy(&captured_log().lock().unwrap()[start..]).into_owned();
    assert!(!log.contains(password), "the password is in the log: {log}");
    assert!(!log.contains(user), "the user name is in the log: {log}");
}

/// The protocol beside RDP (the hellos, input and frame streams) starts on a QUIC connection only
/// once its logon was handed to Windows, or rejoined the session it was handed to: the connection
/// is let go of the limits before the logon (`Phase::LoggedOn`) only then.
#[test]
fn media_is_allowed_only_after_the_handoff() {
    use crate::liveness::{Connections, KillSwitch};
    use crate::quic::{LinkState, Phase};
    use ironrdp_server::ConnectionHandler as _;

    let fixture = Fixture::new("quic-media", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    let stats = Arc::new(ServerStats::default());
    let connections = Arc::new(Connections::default());
    let mut hooks = crate::hooks::Hooks {
        resume: None,
        throttle: Arc::new(Mutex::new(crate::throttle::LogonThrottle::new(crate::ThrottlePolicy::default()))),
        stats: stats.clone(),
        injector: None,
        connections: connections.clone(),
        handoff: Some(fixture.sessions.clone()),
    };
    // A QUIC connection handed to IronRDP, waiting for its logon.
    let quic = |tag: u64, peer: std::net::SocketAddr| {
        let link = Arc::new(LinkState::new(tag));
        connections.quic_opened(&link);
        let kill = Arc::new(KillSwitch::new(stats.clone()));
        connections.opened_tagged(peer, tag, &kill);
        link.handed();
        (link, kill)
    };
    let session_starts = |hooks: &mut crate::hooks::Hooks, tag: u64, peer: std::net::SocketAddr, resumed: bool| {
        let mut info = ironrdp_server::ConnectionInfo::new(0x409, ironrdp_pdu::gcc::KeyboardType::IBM_ENHANCED, String::new());
        info.peer_addr = Some(peer);
        info.tag = tag;
        info.auto_reconnect = resumed;
        hooks.on_connection_info(&info);
    };

    // A session that starts on a connection whose logon nobody handed to Windows (none was
    // checked for it): it gets nothing beside RDP.
    let (unknown, _unknown_kill) = quic(2, peer(50021));
    session_starts(&mut hooks, 2, peer(50021), false);
    assert_ne!(unknown.phase(), Phase::LoggedOn, "media without a logon handed to Windows");
    assert_eq!(stand_in.poll(), ServiceEvent::NoIncoming, "Windows heard of nothing");

    // Alice's logon: CredSSP lets it in, it is handed to Windows, then her session starts.
    let (alices, _alices_kill) = quic(3, peer(50022));
    assert!(hooks.logon_refusal(peer(50022)).is_none());
    assert_eq!(alices.phase(), Phase::Handed);
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    assert_eq!(alices.phase(), Phase::Handed, "nothing beside RDP before the session starts");
    session_starts(&mut hooks, 3, peer(50022), false);
    assert_eq!(alices.phase(), Phase::LoggedOn, "media once the logon was handed to Windows");
    assert_eq!(stand_in.take_incoming(), 1);

    // A session resumed with a cookie on a connection whose logon was not checked: ended, and
    // nothing beside RDP.
    let (unchecked, unchecked_kill) = quic(4, peer(50023));
    assert!(hooks.logon_refusal(peer(50023)).is_none());
    session_starts(&mut hooks, 4, peer(50023), true);
    assert_ne!(unchecked.phase(), Phase::LoggedOn);
    assert_eq!(unchecked_kill.ended(), Some(crate::liveness::Ended::ByService));
}

/// A logon replaced by a second logon of the same account before its own session started: when
/// that session starts after all, it is ended, not served beside the one that replaced it.
#[test]
fn a_replaced_logon_whose_session_starts_late_is_ended() {
    use crate::liveness::{Connections, Ended, KillSwitch};
    use ironrdp_server::ConnectionHandler as _;

    let fixture = Fixture::new("replaced-late", CREDENTIALS_BOUND);
    let stand_in = fixture.stand_in();
    let stats = Arc::new(ServerStats::default());
    let connections = Arc::new(Connections::default());
    let mut hooks = crate::hooks::Hooks {
        resume: None,
        throttle: Arc::new(Mutex::new(crate::throttle::LogonThrottle::new(crate::ThrottlePolicy::default()))),
        stats: stats.clone(),
        injector: None,
        connections: connections.clone(),
        handoff: Some(fixture.sessions.clone()),
    };
    let session_starts = |hooks: &mut crate::hooks::Hooks, peer: std::net::SocketAddr| {
        let mut info = ironrdp_server::ConnectionInfo::new(0x409, ironrdp_pdu::gcc::KeyboardType::IBM_ENHANCED, String::new());
        info.peer_addr = Some(peer);
        hooks.on_connection_info(&info);
    };

    // Alice logs on twice over TCP; the second logon replaces the first before its session starts.
    let first_kill = Arc::new(KillSwitch::new(stats.clone()));
    connections.opened(peer(50031), &first_kill);
    assert!(hooks.logon_refusal(peer(50031)).is_none());
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    let second_kill = Arc::new(KillSwitch::new(stats.clone()));
    connections.opened(peer(50032), &second_kill);
    assert!(hooks.logon_refusal(peer(50032)).is_none());
    assert_eq!(fixture.logon("alice", None, "right"), CredentialDecision::Accept);
    session_starts(&mut hooks, peer(50032));
    assert_eq!(second_kill.ended(), None, "the second logon's session goes on");

    // The first one's session starts late: it is ended, and the second one is left alone.
    session_starts(&mut hooks, peer(50031));
    assert_eq!(first_kill.ended(), Some(Ended::ByService), "the replaced logon's session is ended");
    assert_eq!(second_kill.ended(), None, "the session that replaced it goes on");
    drop(stand_in);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_logon_of_the_same_account_over_quic_replaces_the_first() {
    limit(async {
        let fixture = Fixture::new("quic-takeover", CREDENTIALS_BOUND);
        let server = fixture.quic_server("quic-takeover", vec![creds("alice"), creds("bob")], crate::QuicLimits::default());
        let quic = server.quic.unwrap();
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let mut first = quic_client(server.addr, quic, "alice", "right", server.sha256, rmstsc_session::PauseTiming::default(), None);
        wait_for_event(&mut first.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut first.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(first.own.current(), Some(rmstsc_session::ChosenTransport::Quic));

        // Bob, with a right password, while alice's client is connected: refused before Windows
        // hears of him, and alice keeps her connection.
        let mut bob = quic_client(server.addr, quic, "bob", "right", server.sha256, rmstsc_session::PauseTiming::default(), None);
        let refused = wait_for_event_returning(&mut bob.rx, |e| matches!(e, SessionEvent::Stopped(_) | SessionEvent::Connected)).await;
        assert!(matches!(refused, SessionEvent::Stopped(StopReason::AuthFailed | StopReason::ConnectRejected)), "bob is refused: {refused:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(termservice.played().incoming, [1], "Windows never heard of bob");
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 1, "alice's session was not replaced");
        assert!(ended_so_far(&mut first.rx).is_none(), "alice's client keeps its connection");

        // The same account logs on again while the server holds the first connection: it replaces
        // it, and Windows hears of one connection ending, then of one beginning.
        let mut second = quic_client(server.addr, quic, "alice", "right", server.sha256, rmstsc_session::PauseTiming::default(), None);
        wait_for_event(&mut second.rx, |e| matches!(e, SessionEvent::Connected)).await;
        let end = connection_end(&mut first.rx).await;
        assert!(matches!(end, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::Replaced))), "the replaced client is told and does not come back: {end:?}");
        wait_for_event(&mut second.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(second.own.current(), Some(rmstsc_session::ChosenTransport::Quic));
        let played = termservice.played.clone();
        blocking(move || wait_until("the second logon's credentials were fetched", Duration::from_secs(20), || played.lock().unwrap().credentials.len() == 2)).await;
        assert_eq!(termservice.played().order, ["incoming 1", "broken 1", "incoming 2"], "one connection ends, then one begins");
        assert!(termservice.played().credentials.iter().all(|(_, name, _, _)| name == "alice"));
        first.close.cancel();
        bob.close.cancel();
        second.close.cancel();
        drop(termservice);
    })
    .await;
}

/// alice's client inside QUIC at `server`, showing its picture, and her connection on the server.
async fn alice_inside_quic(server: &crate::service::tests::ServiceServer) -> (QuicClient, Arc<crate::quic::LinkState>) {
    let mut c = quic_client(server.addr, server.quic.unwrap(), "alice", "right", server.sha256, rmstsc_session::PauseTiming::default(), None);
    wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
    wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
    assert_eq!(c.own.current(), Some(rmstsc_session::ChosenTransport::Quic));
    let link = server.connections.quic_link(server.connections.latest_quic_tag()).unwrap();
    (c, link)
}

/// alice logs on inside QUIC a second time while her first client is connected, with the first
/// connection's writes held from before the second logon if `hold`, so RDP's reason cannot go out
/// and IronRDP drops the connection when its 750 ms are over. The first client is told it was
/// replaced and does not come back; the second gets its picture.
async fn a_second_logon_replaces_the_first(server: &crate::service::tests::ServiceServer, hold: bool) {
    let (mut first, link) = alice_inside_quic(server).await;
    if hold {
        link.fault.hold_writes();
    }
    let (mut second, _) = alice_inside_quic(server).await;
    let end = connection_end(&mut first.rx).await;
    assert!(matches!(end, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::Replaced))), "the replaced client is told and does not come back: {end:?}");
    assert_eq!(link.fault.closed_with().map(crate::quic::CloseCode::code), Some(7), "closed as replaced");
    wait_for_event(&mut second.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(first.own.counts().handshakes_started, 1, "the replaced client did not try again");
    assert_eq!(ServerStats::get(&server.stats.sessions_started), 2);
    assert!(ended_so_far(&mut second.rx).is_none(), "the second client keeps its session");
    first.close.cancel();
    second.close.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_replaced_over_quic_is_told_so_when_its_rdp_reason_cannot_go_out() {
    limit(async {
        let fixture = Fixture::new("quic-takeover-held", CREDENTIALS_BOUND);
        let server = fixture.quic_server("quic-takeover-held", vec![creds("alice")], crate::QuicLimits::default());
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        a_second_logon_replaces_the_first(&server, true).await;
        drop(termservice);
    })
    .await;
}

/// A server without Windows sessions (plan 5's way, the test pattern), alice's account the one
/// `allowed` names. `fixture`'s service only runs the server here; it serves no session.
fn plain_quic_server(fixture: &Fixture, name: &str, allowed: Arc<dyn crate::AllowedAccount>) -> crate::service::tests::ServiceServer {
    crate::service::tests::spawn_server_configured(
        &fixture.service,
        name,
        Authentication::SessionAccountForTests { accounts: vec![creds("alice")], sids: vec![("alice".into(), sid(1))], allowed },
        |options| options.own_transport = true,
        |config| {
            config.display = crate::DisplaySource::TestPattern { width: WIDTH, height: HEIGHT };
            config.attention = None;
        },
    )
}

/// Lets alice in, and can hold the writes of the connection whose logon it has just let in, at
/// that moment: her credentials are accepted, and the server's word of it cannot go out.
#[derive(Default)]
struct AllowAlice {
    hold_next: Mutex<Option<Arc<crate::liveness::Connections>>>,
    held: Mutex<Option<Arc<crate::quic::LinkState>>>,
}

impl crate::AllowedAccount for AllowAlice {
    fn allowed(&self) -> Option<Sid> {
        Some(sid(1))
    }

    fn accepted(&self, _account: &Sid) {
        if let Some(connections) = self.hold_next.lock().unwrap().take() {
            let link = connections.quic_link(connections.latest_quic_tag()).unwrap();
            link.fault.hold_writes();
            *self.held.lock().unwrap() = Some(link);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_windows_sessions_a_replaced_client_is_told_so_too() {
    limit(async {
        for hold in [true, false] {
            let name = format!("quic-plain-takeover-{hold}");
            let fixture = Fixture::new(&name, CREDENTIALS_BOUND);
            let server = plain_quic_server(&fixture, &name, Arc::new(AllowAlice::default()));
            a_second_logon_replaces_the_first(&server, hold).await;
        }
    })
    .await;
}

/// A second logon whose credentials are accepted but which never completes replaces nobody, and
/// leaves nothing behind: when the first connection is lost later, its client reconnects.
#[tokio::test(flavor = "multi_thread")]
async fn a_logon_accepted_but_not_completed_does_not_make_a_later_loss_final() {
    limit(async {
        let allowed = Arc::new(AllowAlice::default());
        let fixture = Fixture::new("quic-unfinished-candidate", CREDENTIALS_BOUND);
        let server = plain_quic_server(&fixture, "quic-unfinished-candidate", allowed.clone());
        let (mut first, link) = alice_inside_quic(&server).await;

        *allowed.hold_next.lock().unwrap() = Some(server.connections.clone());
        let second = quic_client(server.addr, server.quic.unwrap(), "alice", "right", server.sha256, rmstsc_session::PauseTiming::default(), None);
        let accepted = allowed.clone();
        blocking(move || wait_until("the second logon's credentials are accepted", Duration::from_secs(20), || accepted.held.lock().unwrap().is_some())).await;
        let candidate = allowed.held.lock().unwrap().clone().unwrap();
        assert_ne!(candidate.tag(), link.tag());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 1, "the first session goes on");
        second.close.cancel();
        candidate.fault.lose();
        let stats = server.stats.clone();
        blocking(move || wait_until("the second logon failed", Duration::from_secs(20), || ServerStats::get(&stats.logons_failed) == 1)).await;
        assert_eq!(link.fault.closed_with(), None, "the first connection was not touched");
        assert!(ended_so_far(&mut first.rx).is_none(), "the first client keeps its session");

        // The server loses the first connection's stream; the QUIC connection still carries its
        // close code to the client.
        link.fault.lose();
        let end = connection_end(&mut first.rx).await;
        assert!(matches!(end, SessionEvent::Reconnecting { .. }), "an ordinary loss is reconnected: {end:?}");
        assert_eq!(link.fault.closed_with().map(crate::quic::CloseCode::code), Some(0));
        wait_for_event(&mut first.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut first.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        first.close.cancel();
    })
    .await;
}

/// A client whose link went without the server noticing comes back and replaces its own old
/// connection: the server closes that one as replaced, and the client's new connection goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_replaces_its_own_dead_connection_goes_on() {
    limit(async {
        let fixture = Fixture::new("quic-own-takeover", CREDENTIALS_BOUND);
        let server = plain_quic_server(&fixture, "quic-own-takeover", Arc::new(AllowAlice::default()));
        let (mut c, link) = alice_inside_quic(&server).await;
        link.fault.hold_all();
        // The client's engine breaks its connection and resumes with the cookie, as after a drop. A
        // request while the supervisor is not listening is not remembered.
        loop {
            c.display_reset.request();
            if tokio::time::timeout(Duration::from_millis(500), wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::Reconnecting { .. }))).await.is_ok() {
                break;
            }
        }
        let back = wait_for_event_returning(&mut c.rx, |e| matches!(e, SessionEvent::Connected | SessionEvent::Stopped(_))).await;
        assert!(matches!(back, SessionEvent::Connected), "the client is back: {back:?}");
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(link.fault.closed_with().map(crate::quic::CloseCode::code), Some(7), "the old connection was replaced");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(ended_so_far(&mut c.rx).is_none(), "the old connection's close does not end the new one");
        assert_eq!(ServerStats::get(&server.stats.sessions_started), 2);
        assert_eq!(c.own.current(), Some(rmstsc_session::ChosenTransport::Quic));
        c.close.cancel();
    })
    .await;
}

/// A client inside QUIC (through a relay that can silence it; RDP's TCP port through a proxy that
/// can refuse) logged on as alice, with her screen and user agents running in session 2.
async fn quic_session_in_windows(fixture: &Arc<Fixture>, name: &str, idle: Duration) -> (crate::service::tests::ServiceServer, PlayedTermService, rmstsc_chaos::UdpChaos, rmstsc_chaos::ChaosProxy, QuicClient) {
    fixture.users.0.lock().unwrap().insert(2, alice());
    let server = fixture.quic_server(name, vec![creds("alice")], quick_limits(idle));
    let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
    let relay = quic_relay(server.quic.unwrap()).await;
    let proxy = rmstsc_chaos::ChaosProxy::start(server.addr).await.unwrap();
    let mut c = quic_client(proxy.addr(), relay.addr(), "alice", "right", server.sha256, quick_pause(), None);
    wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
    wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
    assert_eq!(c.own.current(), Some(rmstsc_session::ChosenTransport::Quic));
    let running = fixture.clone();
    blocking(move || {
        running.service.check_sessions();
        wait_until("the screen agent and alice's user agent in session 2", Duration::from_secs(10), || {
            running.launcher.starts() == [2] && running.launcher.user_starts() == [(2, alice().sid)]
        });
    })
    .await;
    // Time for the server to hand the client its cookie.
    tokio::time::sleep(Duration::from_secs(1)).await;
    (server, termservice, relay, proxy, c)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_inside_the_limit_tells_windows_nothing() {
    limit(async {
        // The grace period is shorter than the pause: while the connection stands, it does not run.
        let idle = Duration::from_secs(8);
        let fixture = Arc::new(Fixture::with_grace("quic-pause", CREDENTIALS_BOUND, Duration::from_secs(4)));
        let (server, termservice, relay, proxy, mut c) = quic_session_in_windows(&fixture, "quic-pause", idle).await;

        relay.set_silence(true);
        proxy.set_refuse(true);
        let cut = Instant::now();
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::Paused)).await;
        let stalled = server.stats.clone();
        blocking(move || wait_until("the server sees its client stall", Duration::from_secs(5), || ServerStats::get(&stalled.quic_stalls) == 1)).await;
        tokio::time::sleep((cut + Duration::from_secs(5)).saturating_duration_since(Instant::now())).await;
        let ticking = fixture.clone();
        blocking(move || ticking.sessions.tick()).await;
        assert!(termservice.played().broken.is_empty(), "inside the limit Windows is told nothing");
        assert!(!fixture.launcher.done(0) && !fixture.launcher.user_done(0), "the agents stay with the session");

        relay.set_silence(false);
        proxy.set_refuse(false);
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::Resumed)).await;
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let ticking = fixture.clone();
        blocking(move || ticking.sessions.tick()).await;
        let stats = &server.stats;
        assert_eq!(
            (ServerStats::get(&stats.sessions_started), ServerStats::get(&stats.sessions_resumed_with_cookie), ServerStats::get(&stats.connections_ended)),
            (1, 0, 0),
            "one logon, no reconnect, the connection kept"
        );
        assert_eq!(proxy.connections_accepted(), 0, "no TCP connection");
        {
            let played = termservice.played();
            assert_eq!(played.order, ["incoming 1"], "Windows was told nothing: no broken connection, no new logon");
            assert_eq!(played.credentials.len(), 1);
        }
        assert_eq!(fixture.launcher.starts(), [2], "the same screen agent");
        assert!(!fixture.launcher.done(0));
        assert_eq!(fixture.launcher.user_starts(), [(2, alice().sid)], "the same user agent");
        assert!(!fixture.launcher.user_done(0));
        assert_eq!(fixture.sessions.handoff().served_session(), Some(2));
        assert_eq!(fixture.sessions.cookie_log_for_tests(), ["renewed"], "the cookie stays");
        c.close.cancel();
        drop(termservice);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_past_the_limit_tells_windows_the_connection_broke() {
    limit(async {
        // The plan's times scaled down: idle 6 s for 75 s, the grace 4 s for 60 s, counted from the
        // stall, so it is over when the connection ends.
        let idle = Duration::from_secs(6);
        let fixture = Arc::new(Fixture::with_grace("quic-pause-past", CREDENTIALS_BOUND, Duration::from_secs(4)));
        let (server, termservice, relay, proxy, mut c) = quic_session_in_windows(&fixture, "quic-pause-past", idle).await;

        relay.set_silence(true);
        proxy.set_refuse(true);
        let cut = Instant::now();
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::Paused)).await;
        tokio::time::sleep((cut + Duration::from_millis(4500)).saturating_duration_since(Instant::now())).await;
        let ticking = fixture.clone();
        blocking(move || ticking.sessions.tick()).await;
        assert!(termservice.played().broken.is_empty(), "while the connection stands Windows is told nothing");

        // The idle time ends the connection; the grace counted from the stall is over by then:
        // Windows is told the connection broke, the cookie goes, the agents end.
        let ended = server.stats.clone();
        blocking(move || wait_until("the server ends the connection at the idle time", Duration::from_secs(10), || ServerStats::get(&ended.connections_ended) == 1)).await;
        assert!(cut.elapsed() + Duration::from_millis(500) >= idle, "ended after {:?} of silence", cut.elapsed());
        let (played, agents) = (termservice.played.clone(), fixture.clone());
        blocking(move || {
            // The service looks every second; the server reports the end a moment after it counts it.
            // At once, not after a grace counted from the end (4 s).
            wait_until("Windows is told the connection broke", Duration::from_secs(2), || {
                agents.sessions.tick();
                played.lock().unwrap().broken == [1]
            });
            wait_until("both agents ended", Duration::from_secs(5), || agents.launcher.done(0) && agents.launcher.user_done(0));
        })
        .await;

        // The client gets through again: its cookie is refused, it logs on with its password, and
        // Windows joins the new logon to the same session.
        relay.set_silence(false);
        proxy.set_refuse(false);
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        let played = termservice.played.clone();
        blocking(move || wait_until("the new logon's credentials were fetched", Duration::from_secs(20), || played.lock().unwrap().credentials.len() == 2)).await;
        assert_eq!(termservice.played().order, ["incoming 1", "broken 1", "incoming 2"]);
        assert_eq!(ServerStats::get(&server.stats.sessions_resumed_with_cookie), 0, "the cookie was refused");
        assert_eq!(ServerStats::get(&server.stats.logons_failed), 0);
        assert_eq!(fixture.sessions.cookie_log_for_tests(), ["renewed", "cleared", "renewed"], "a new cookie for each logon");
        let agents = fixture.clone();
        blocking(move || wait_until("a screen agent in the same session", Duration::from_secs(10), || agents.launcher.starts() == [2, 2])).await;
        assert_eq!(fixture.sessions.handoff().served_session(), Some(2));
        c.close.cancel();
        drop(termservice);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_logoff_ends_the_quic_connection_with_logged_off() {
    let start = captured_log().lock().unwrap().len();
    limit(async {
        let fixture = Arc::new(Fixture::new("quic-logoff", CREDENTIALS_BOUND));
        fixture.users.0.lock().unwrap().insert(2, alice());
        let server = fixture.quic_server("quic-logoff", vec![creds("alice")], crate::QuicLimits::default());
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let proxy = rmstsc_chaos::ChaosProxy::start(server.addr).await.unwrap();
        let mut c = quic_client(proxy.addr(), server.quic.unwrap(), "alice", "right", server.sha256, rmstsc_session::PauseTiming::default(), None);
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(c.own.current(), Some(rmstsc_session::ChosenTransport::Quic));
        let running = fixture.clone();
        blocking(move || {
            running.service.check_sessions();
            wait_until("alice's user agent runs", Duration::from_secs(10), || running.launcher.user_starts() == [(2, alice().sid)]);
        })
        .await;

        // Alice logs off inside the session: Windows ends it and closes the connection.
        fixture.users.0.lock().unwrap().remove(&2);
        let stand_in = fixture.stand_in();
        let closed = blocking(move || stand_in.ask(&ProviderCommand::CloseConnection { connection_id: 1 })).await;
        assert_eq!(closed, ServiceEvent::Ack);
        let end = connection_end(&mut c.rx).await;
        assert!(matches!(end, SessionEvent::Stopped(StopReason::ServerClosed(ServerEndReason::LoggedOff))), "logged off, not a dropped link: {end:?}");
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(ServerStats::get(&server.stats.quic_handshakes), 1, "no reconnect attempt inside QUIC");
        assert_eq!(proxy.connections_accepted(), 0, "nor over TCP");
        assert_eq!(fixture.sessions.ended_for_tests(), [EndReason::LoggedOff]);
        let ended = fixture.clone();
        blocking(move || wait_until("both agents ended", Duration::from_secs(5), || ended.launcher.done(0) && ended.launcher.user_done(0))).await;
        c.close.cancel();
        drop(termservice);
    })
    .await;
    // The QUIC connection was closed with the code for a logoff (for a client whose last RDP
    // messages were lost); only this test logs a QUIC connection ended for a logoff.
    let code = crate::quic::CloseCode::LoggedOff.code();
    let log = String::from_utf8_lossy(&captured_log().lock().unwrap()[start..]).into_owned();
    let closes: Vec<&str> = log.lines().filter(|l| l.contains("ending its QUIC connection")).collect();
    assert!(closes.iter().any(|l| l.contains(&format!("code={code}"))), "no QUIC connection closed as logged off: {closes:#?}");
}

/// The screen agent's frames go on streams of their own when the client inside QUIC takes them
/// (Windows only: elsewhere our client has no H.264 decoder).
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn the_screen_agents_frames_go_on_streams_over_quic() {
    limit(async {
        let fixture = Fixture::new("quic-frames", CREDENTIALS_BOUND);
        let server = fixture.quic_server_with("quic-frames", vec![creds("alice")], crate::QuicLimits::default(), |options| options.h264 = true);
        let termservice = PlayedTermService::start(fixture.stand_in(), Script { temporary: None, session: 2 });
        let mut c = quic_client(server.addr, server.quic.unwrap(), "alice", "right", server.sha256, rmstsc_session::PauseTiming::default(), Some(rmstsc::sink::counting_sinks()));
        wait_for_event(&mut c.rx, |e| matches!(e, SessionEvent::Connected)).await;
        assert_eq!(c.own.current(), Some(rmstsc_session::ChosenTransport::Quic));
        let stats = server.stats.clone();
        let QuicClient { mut rx, close, .. } = c;
        let drained = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        blocking(move || wait_until("the agent's frames on streams", Duration::from_secs(20), || ServerStats::get(&stats.h264_stream_frames) >= 5)).await;
        assert_eq!(fixture.launcher.starts(), [2], "the frames are the screen agent's in session 2");
        let stats = server.stats.clone();
        blocking(move || wait_until("frames shown from streams", Duration::from_secs(10), || ServerStats::get(&stats.stream_frames_shown) >= 5)).await;
        close.cancel();
        drained.abort();
        drop(termservice);
    })
    .await;
}
