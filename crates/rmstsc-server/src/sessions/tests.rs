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
use crate::Authentication;
use crate::auth::HandoffValidator;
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
        });
        let launcher = FakeLauncher::new();
        let service = SessionService::for_windows_sessions(sessions.clone(), launcher.clone());
        Self { sessions, termservice, accounts, users, launcher, service, dir, name: name.to_owned() }
    }

    fn stand_in(&self) -> Arc<StandIn> {
        Arc::new(StandIn { sessions: self.sessions.clone(), threads: format!("stand-in-{}", self.name) })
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
}

impl StandIn {
    /// Sends `command` from TermService's process.
    fn ask(&self, command: &ProviderCommand) -> ServiceEvent {
        self.ask_from(Ok(TERMSERVICE_PID), command)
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
    played: Arc<Mutex<Played>>,
    thread: Option<JoinHandle<()>>,
}

impl PlayedTermService {
    fn start(stand_in: Arc<StandIn>, script: Script) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let played = Arc::new(Mutex::new(Played::default()));
        let thread = {
            let (stop, played) = (stop.clone(), played.clone());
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
                            let (stand_in, played) = (stand_in.clone(), played.clone());
                            logons.push(std::thread::spawn(move || logon(&stand_in, &played, connection_id, script)));
                        }
                        ServiceEvent::ConnectionBroken { connection_id, .. } => {
                            played.lock().unwrap().broken.push(connection_id);
                            assert_eq!(stand_in.ask(&ProviderCommand::CloseConnection { connection_id }), ServiceEvent::Ack);
                        }
                        ServiceEvent::NoIncoming => std::thread::sleep(Duration::from_millis(100)),
                        other => panic!("unexpected answer to a poll: {other:?}"),
                    }
                }
                let _ = stand_in.ask(&ProviderCommand::StopListen { listener_name: LISTENER.into() });
                for logon in logons {
                    logon.join().unwrap();
                }
            })
        };
        Self { stop, played, thread: Some(thread) }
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
        assert_eq!(fixture.logon(user, domain, "right"), CredentialDecision::Accept);
        let connection = stand_in.take_incoming();
        assert_eq!(connection, u32::try_from(n).unwrap() + 1, "numbered from 1");
        let (name, domain_given, _) = stand_in.credentials(connection);
        assert_eq!(domain_given, "MACHINE", "logon {n}: the domain the lookup resolved");
        assert_eq!(name, if user.eq_ignore_ascii_case("alice") { "alice" } else { "bob" }, "the account's own spelling");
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
