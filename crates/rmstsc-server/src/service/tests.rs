//! The service with fakes: a session source set by the test, a launcher whose agents are threads
//! on in-memory pipes (the real agent loop over the test pattern), a fake account check, and a
//! fake machine for install and uninstall. They run on every OS.
#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ironrdp_server::{CredentialDecision, CredentialOrigin, Credentials};
use rmstsc_platform::inject::Input;
use rmstsc_platform::install::{FirewallRule, Protocol, ServiceSpec};
use rmstsc_platform::logon::AccountCheck;
use rmstsc_platform::session::{SessionUser, Sid};

use super::install::{self, FIREWALL_TCP_RULE, FIREWALL_UDP_RULE, InstallOptions, InstallTarget, UninstallOptions};
use super::*;
use crate::auth::{AccountChecker, AllowedAccount, validate_allowed_account};
use crate::link::memory::{self, Cut};
use crate::link::protocol::LinkError;
use crate::link::tests::{RecordingSink, Session, inputs, wait_until};
use crate::pattern::PatternScreen;
use crate::input::InputSink as _;

const WIDTH: u16 = 320;
const HEIGHT: u16 = 240;

fn sid(n: u8) -> Sid {
    Sid::from_bytes(vec![1, 2, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, n, 0, 0, 0]).unwrap()
}

fn alice() -> SessionUser {
    SessionUser { sid: sid(1), name: "MACHINE\\alice".into() }
}

fn bob() -> SessionUser {
    SessionUser { sid: sid(2), name: "MACHINE\\bob".into() }
}

/// The session the test says is served.
#[derive(Default)]
struct FakeSessions(Mutex<Option<ServedSession>>);

impl FakeSessions {
    fn serving(id: u32, user: Option<SessionUser>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Some(ServedSession { id, user }))))
    }

    fn set(&self, id: u32, user: Option<SessionUser>) {
        *self.0.lock().unwrap() = Some(ServedSession { id, user });
    }
}

impl SessionSource for FakeSessions {
    fn served(&self) -> io::Result<Option<ServedSession>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

/// One agent the fake launcher started: the real agent loop on a thread.
struct FakeAgent {
    session: u32,
    cut: Cut,
    done: Arc<AtomicBool>,
    killed: Arc<AtomicBool>,
    served: Option<JoinHandle<Result<(), LinkError>>>,
}

/// Starts agents as threads: each serves the shared test pattern and puts input into the shared
/// sink.
struct FakeLauncher {
    screen: Arc<PatternScreen>,
    sink: Arc<Mutex<RecordingSink>>,
    agents: Mutex<Vec<FakeAgent>>,
    /// Makes each agent's loop instead of the test pattern's.
    make: Option<Box<dyn Fn() -> AgentServer + Send + Sync>>,
}

impl FakeLauncher {
    fn new() -> Arc<Self> {
        Arc::new(Self { screen: Arc::new(PatternScreen::new(WIDTH, HEIGHT)), sink: Arc::default(), agents: Mutex::default(), make: None })
    }

    /// Agents whose loops `make` makes.
    fn with_agents(make: impl Fn() -> AgentServer + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            screen: Arc::new(PatternScreen::new(WIDTH, HEIGHT)),
            sink: Arc::default(),
            agents: Mutex::default(),
            make: Some(Box::new(make)),
        })
    }

    /// The sessions agents were started in, in order.
    fn starts(&self) -> Vec<u32> {
        self.agents.lock().unwrap().iter().map(|a| a.session).collect()
    }

    fn done(&self, n: usize) -> bool {
        self.agents.lock().unwrap()[n].done.load(Ordering::SeqCst)
    }

    fn killed(&self, n: usize) -> bool {
        self.agents.lock().unwrap()[n].killed.load(Ordering::SeqCst)
    }

    /// How agent `n`'s loop ended.
    fn served(&self, n: usize) -> Result<(), LinkError> {
        let handle = self.agents.lock().unwrap()[n].served.take().unwrap();
        handle.join().unwrap()
    }

    /// Agent `n`'s process dies (its pipe breaks).
    fn crash(&self, n: usize) {
        self.agents.lock().unwrap()[n].cut.cut();
    }
}

struct FakeProcess {
    id: u32,
    cut: Cut,
    done: Arc<AtomicBool>,
    killed: Arc<AtomicBool>,
}

impl AgentProcess for FakeProcess {
    fn id(&self) -> u32 {
        self.id
    }

    fn wait(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !self.done.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn kill(&mut self) {
        self.killed.store(true, Ordering::SeqCst);
        self.cut.cut();
    }
}

impl AgentLauncher for FakeLauncher {
    fn start(&self, session: u32) -> io::Result<StartedAgent> {
        let (service, agent, cut) = memory::duplex();
        let done = Arc::new(AtomicBool::new(false));
        let killed = Arc::new(AtomicBool::new(false));
        let server = match &self.make {
            Some(make) => make(),
            None => AgentServer::new(self.screen.clone()).with_input(self.sink.clone()),
        };
        let served = {
            let done = done.clone();
            std::thread::spawn(move || {
                let result = server.serve(agent);
                done.store(true, Ordering::SeqCst);
                result
            })
        };
        let mut agents = self.agents.lock().unwrap();
        let id = 1000 + u32::try_from(agents.len()).unwrap();
        agents.push(FakeAgent { session, cut: cut.clone(), done: done.clone(), killed: killed.clone(), served: Some(served) });
        Ok(StartedAgent { streams: service, process: Box::new(FakeProcess { id, cut, done, killed }) })
    }
}

/// Knows alice and bob, both with the password "right".
#[derive(Clone, Default)]
struct FakeChecker {
    calls: Arc<AtomicUsize>,
}

impl AccountChecker for FakeChecker {
    fn check_against(&self, username: &str, _domain: Option<&str>, password: &str, expected: &Sid) -> io::Result<AccountCheck> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let account = match username {
            "alice" => sid(1),
            "bob" => sid(2),
            _ => return Ok(AccountCheck::Refused { code: 0x52E }),
        };
        if password != "right" {
            return Ok(AccountCheck::Refused { code: 0x52E });
        }
        Ok(if account == *expected { AccountCheck::CurrentUser } else { AccountCheck::OtherAccount })
    }
}

fn creds(user: &str) -> Credentials {
    Credentials { username: user.to_owned(), password: "right".to_owned(), domain: None }
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
}

/// A logon as the server's validator checks it.
fn logon(service: &Arc<SessionService>, checker: &FakeChecker, user: &str) -> CredentialDecision {
    logon_from(service, checker, user, CredentialOrigin::CredSspDelegated)
}

fn logon_from(service: &Arc<SessionService>, checker: &FakeChecker, user: &str, origin: CredentialOrigin) -> CredentialDecision {
    let allowed: Arc<dyn AllowedAccount> = service.clone();
    block_on(validate_allowed_account(&allowed, checker, &creds(user), origin)).unwrap()
}

/// Waits until the picture has been still long enough for the sharp pass to be done, so that no
/// change of quality step makes a key frame afterwards.
fn hold_still(session: &mut Session, screen: &PatternScreen) {
    screen.motion().store(false, Ordering::SeqCst);
    let mut last = (session.frames(), Instant::now());
    session.wait("the still picture is sent (the sharp pass done)", true, |s| {
        if s.frames() != last.0 {
            last = (s.frames(), Instant::now());
        }
        last.1.elapsed() > Duration::from_millis(500)
    });
}

#[test]
fn the_development_switch_serves_the_console_session_for_its_own_account_only() {
    let sessions = FakeSessions::serving(2, Some(alice()));
    let launcher = FakeLauncher::new();
    let service = SessionService::new(sessions.clone(), launcher.clone());
    let ended = Arc::new(AtomicUsize::new(0));
    {
        let ended = ended.clone();
        service.set_session_ender(move || ended.fetch_add(1, Ordering::SeqCst) == 0);
    }
    assert!(matches!(service.authentication(), Authentication::SessionAccount(_)));
    let checker = FakeChecker::default();

    // Another account is refused, and no agent is started for it.
    assert_eq!(logon(&service, &checker, "bob"), CredentialDecision::Reject);
    assert!(launcher.starts().is_empty());
    // Credentials that did not come through CredSSP are refused without asking the system.
    let calls = checker.calls.load(Ordering::SeqCst);
    assert_eq!(logon_from(&service, &checker, "alice", CredentialOrigin::ClientInfo), CredentialDecision::Reject);
    assert_eq!(checker.calls.load(Ordering::SeqCst), calls);

    // The console session's own account is let in; an agent starts in that session at once.
    assert_eq!(logon(&service, &checker, "alice"), CredentialDecision::Accept);
    assert_eq!(launcher.starts(), vec![2]);
    assert!(service.agent_linked());
    let screen = service.screen();
    let output = screen.primary_output().unwrap();
    assert_eq!((output.width, output.height), (u32::from(WIDTH), u32::from(HEIGHT)), "the display's size is known before the session asks");

    // The client's session: frames come from the agent in session 2.
    let mut session = Session::start(screen);
    session.wait("5 frames", true, |s| s.frames() >= 5);
    hold_still(&mut session, &launcher.screen);

    // The console's session changes, the account stays: a new agent in the new session, a key
    // frame, and the client keeps its session.
    let keys = session.key_frames();
    sessions.set(3, Some(alice()));
    service.check_sessions();
    session.wait("a key frame from an agent in session 3", true, |s| launcher.starts() == vec![2, 3] && s.key_frames() > keys);
    assert!(launcher.done(0) && !launcher.killed(0), "the first agent ended by itself after the goodbye");
    assert!(matches!(launcher.served(0), Ok(())), "the first agent's loop ended with the service's goodbye");
    assert!(session.is_running(), "the client keeps its session");
    assert_eq!(ended.load(Ordering::SeqCst), 0, "no session was ended for it");

    // Another account logs on at the console: the client's session is ended and its agent too;
    // the old account is refused from now on, the new one let in.
    sessions.set(3, Some(bob()));
    service.check_sessions();
    assert_eq!(ended.load(Ordering::SeqCst), 1, "the client's session was ended");
    wait_until("the second agent ends", Duration::from_secs(5), || launcher.done(1));
    // The ended session's capture finds no agent for another account than its client's.
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(launcher.starts(), vec![2, 3], "no agent for bob before bob logs on");
    drop(session);
    assert_eq!(logon(&service, &checker, "alice"), CredentialDecision::Reject);
    assert_eq!(logon(&service, &checker, "bob"), CredentialDecision::Accept);
    assert_eq!(launcher.starts(), vec![2, 3, 3], "a new agent for the new account");

    // Nobody logged on: every logon is refused, without asking the system.
    sessions.set(3, None);
    service.check_sessions();
    assert_eq!(ended.load(Ordering::SeqCst), 2);
    let calls = checker.calls.load(Ordering::SeqCst);
    assert_eq!(logon(&service, &checker, "bob"), CredentialDecision::Reject);
    assert_eq!(checker.calls.load(Ordering::SeqCst), calls, "nobody to compare with: the system is not asked");
    service.stop(AGENT_GRACE);
}

#[test]
fn a_stop_request_releases_held_keys_and_ends_the_agents() {
    let sessions = FakeSessions::serving(2, Some(alice()));
    let launcher = FakeLauncher::new();
    let service = SessionService::new(sessions, launcher.clone());
    service.accepted(&alice().sid);
    assert_eq!(launcher.starts(), vec![2]);

    let key = Input::Key { scancode: 0x1D, extended: false, down: true };
    let input = service.input();
    input.lock().unwrap().send(key).unwrap();
    wait_until("the key reaches the agent", Duration::from_secs(2), || inputs(&launcher.sink) == vec![key]);

    let started = Instant::now();
    service.stop(AGENT_GRACE);
    assert!(started.elapsed() < AGENT_GRACE, "the agent ended by itself, without waiting out the grace: {:?}", started.elapsed());
    let released = Input::Key { scancode: 0x1D, extended: false, down: false };
    assert_eq!(inputs(&launcher.sink), vec![key, released], "the held key was let go, once");
    assert!(!launcher.sink.lock().unwrap().holds_any());
    assert!(launcher.done(0) && !launcher.killed(0));
    assert!(matches!(launcher.served(0), Ok(())), "the agent's loop ended with the service's goodbye");
    assert!(!input.lock().unwrap().holds_any());

    // Stopped: no agent is started any more.
    std::thread::sleep(Duration::from_millis(1100));
    assert!(service.screen().open().is_err());
    service.accepted(&alice().sid);
    assert_eq!(launcher.starts(), vec![2], "no new agent after the stop");
}

#[test]
fn an_agent_that_does_not_end_after_its_goodbye_is_ended() {
    let done = Arc::new(AtomicBool::new(false));
    let killed = Arc::new(AtomicBool::new(false));
    let (_service, _agent, cut) = memory::duplex();
    let process = Box::new(FakeProcess { id: 1, cut, done, killed: killed.clone() });
    let started = Instant::now();
    end_agent_process(process, Duration::from_millis(200));
    assert!(killed.load(Ordering::SeqCst));
    assert!(started.elapsed() >= Duration::from_millis(200));
}

#[test]
fn an_agent_that_exits_is_started_again_and_the_client_keeps_its_session() {
    let sessions = FakeSessions::serving(2, Some(alice()));
    let launcher = FakeLauncher::new();
    let service = SessionService::new(sessions, launcher.clone());
    service.accepted(&alice().sid);
    let mut session = Session::start(service.screen());
    session.wait("5 frames", true, |s| s.frames() >= 5);
    hold_still(&mut session, &launcher.screen);
    let keys = session.key_frames();

    launcher.crash(0);
    session.wait("a key frame from a new agent", true, |s| launcher.starts() == vec![2, 2] && s.key_frames() > keys);
    assert!(!launcher.killed(0), "the dead agent was not ended by the service");
    assert!(launcher.served(0).is_err(), "the first agent's link broke");
    assert!(session.is_running(), "the client keeps its session");
    launcher.screen.motion().store(true, Ordering::SeqCst);
    let frames = session.frames();
    session.wait("frames flow from the new agent", true, |s| s.frames() >= frames + 5);
    drop(session);
    service.stop(AGENT_GRACE);
    assert!(launcher.done(1));
}

#[test]
fn the_user_agent_is_paused_while_the_secure_desktop_is_in_front() {
    use rmstsc_platform::session::desktop::InputDesktop;
    use crate::link::tests::{DesktopScreen, Desktops};
    let desktops = Desktops::new();
    let launcher = {
        let desktops = desktops.clone();
        FakeLauncher::with_agents(move || AgentServer::new(Arc::new(DesktopScreen(desktops.clone()))).following(desktops.clone()))
    };
    let sessions = FakeSessions::serving(2, Some(alice()));
    let service = SessionService::new(sessions, launcher.clone());
    assert_eq!(service.desktop_in_front(), None, "no agent yet: nothing known");
    assert!(!service.user_agent_paused());

    service.accepted(&alice().sid);
    wait_until("the agent reports the user's desktop", Duration::from_secs(2), || service.desktop_in_front() == Some(InputDesktop::User));
    assert!(!service.user_agent_paused());

    // The capture, as the client's session drives it, notices the lock screen.
    let screen = service.screen();
    let mut source = screen.open().unwrap();
    desktops.switch_to(InputDesktop::Secure);
    let restarted = source.next_event(Duration::from_millis(50));
    assert!(matches!(restarted, Ok(crate::screen::SourceEvent::Restarted { .. })), "{restarted:?}");
    wait_until("paused while the secure desktop is in front", Duration::from_secs(2), || service.user_agent_paused());
    assert_eq!(service.desktop_in_front(), Some(InputDesktop::Secure));

    // A screen saver's desktop is not the secure one.
    desktops.switch_to(InputDesktop::Other("Screen-saver".into()));
    let _ = source.next_event(Duration::from_millis(50));
    wait_until("not paused for a screen saver", Duration::from_secs(2), || service.desktop_in_front() == Some(InputDesktop::Other("Screen-saver".into())));
    assert!(!service.user_agent_paused());

    desktops.switch_to(InputDesktop::Secure);
    let _ = source.next_event(Duration::from_millis(50));
    wait_until("paused again", Duration::from_secs(2), || service.user_agent_paused());
    desktops.switch_to(InputDesktop::User);
    let _ = source.next_event(Duration::from_millis(50));
    wait_until("resumed on the user's desktop", Duration::from_secs(2), || !service.user_agent_paused());
    assert_eq!(service.desktop_in_front(), Some(InputDesktop::User));

    // The agent ends: nothing is known until a new one reports.
    drop(source);
    service.stop(AGENT_GRACE);
    assert_eq!(service.desktop_in_front(), None);
    assert!(!service.user_agent_paused());
}

#[test]
fn the_service_gives_its_server_the_attention_sequence_only_when_it_has_one() {
    struct Never;
    impl crate::attention::AttentionSequence for Never {
        fn policy(&self) -> io::Result<Option<u32>> {
            Ok(None)
        }
        fn send(&self) -> io::Result<()> {
            Ok(())
        }
    }
    let service = SessionService::new(FakeSessions::serving(2, Some(alice())), FakeLauncher::new());
    let options = ServiceOptions::new(std::env::temp_dir());
    assert!(service.server_config(&options).attention.is_none());
    service.set_attention(Arc::new(Never));
    assert!(service.server_config(&options).attention.is_some());
    service.stop(AGENT_GRACE);
}

#[test]
fn the_certificate_is_made_once_in_the_data_directory_and_kept() {
    let dir = std::env::temp_dir().join(format!("rmstsc-service-cert-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(fingerprint(&dir).unwrap(), None, "no certificate before the first start");
    let first = ensure_certificate(&dir).unwrap();
    assert!(first.created);
    assert_eq!(first.path, dir.join("server-cert.pem"));
    assert!(dir.join("server-cert.pem").is_file() && dir.join("server-key.pem").is_file());
    let second = ensure_certificate(&dir).unwrap();
    assert!(!second.created, "kept on the next start");
    assert_eq!(second.sha256, first.sha256);
    assert_eq!(fingerprint(&dir).unwrap(), Some(first.sha256), "`fingerprint` reads the kept certificate");
    for file in crate::certificate::FILES {
        assert!(install::DATA_FILES.contains(&file), "uninstall --remove-data knows {file}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A machine as install and uninstall see it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FakeMachine {
    services: BTreeMap<String, ServiceSpec>,
    dirs: BTreeSet<PathBuf>,
    private_dirs: BTreeSet<PathBuf>,
    files: BTreeSet<PathBuf>,
    rules: BTreeMap<String, FirewallRule>,
    /// A rule the firewall refuses.
    refuse_rule: Option<String>,
    /// The secure attention sequence policy's value.
    sas_policy: Option<u32>,
    /// How often the policy was written.
    sas_writes: usize,
    /// Writing the policy is refused.
    refuse_sas: bool,
    /// What the text files written hold.
    contents: BTreeMap<PathBuf, String>,
}

impl InstallTarget for FakeMachine {
    fn service_exists(&self, name: &str) -> io::Result<bool> {
        Ok(self.services.contains_key(name))
    }

    fn create_service(&mut self, spec: &ServiceSpec) -> io::Result<()> {
        if self.services.contains_key(&spec.name) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"));
        }
        self.services.insert(spec.name.clone(), spec.clone());
        Ok(())
    }

    fn delete_service(&mut self, name: &str) -> io::Result<bool> {
        Ok(self.services.remove(name).is_some())
    }

    fn create_private_dir(&mut self, path: &Path) -> io::Result<()> {
        self.dirs.insert(path.to_owned());
        self.private_dirs.insert(path.to_owned());
        Ok(())
    }

    fn remove_file(&mut self, path: &Path) -> io::Result<bool> {
        self.contents.remove(path);
        Ok(self.files.remove(path))
    }

    fn remove_empty_dir(&mut self, path: &Path) -> io::Result<bool> {
        if !self.dirs.contains(path) || self.files.iter().any(|f| f.starts_with(path)) {
            return Ok(false);
        }
        self.dirs.remove(path);
        self.private_dirs.remove(path);
        Ok(true)
    }

    fn add_firewall_rule(&mut self, rule: &FirewallRule) -> io::Result<()> {
        if self.refuse_rule.as_deref() == Some(rule.name.as_str()) {
            return Err(io::Error::other("refused"));
        }
        self.rules.insert(rule.name.clone(), rule.clone());
        Ok(())
    }

    fn remove_firewall_rule(&mut self, name: &str) -> io::Result<bool> {
        Ok(self.rules.remove(name).is_some())
    }

    fn sas_policy(&self) -> io::Result<Option<u32>> {
        Ok(self.sas_policy)
    }

    fn set_sas_policy(&mut self, value: Option<u32>) -> io::Result<()> {
        if self.refuse_sas {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused"));
        }
        self.sas_writes += 1;
        self.sas_policy = value;
        Ok(())
    }

    fn read_file(&self, path: &Path) -> io::Result<Option<String>> {
        Ok(self.contents.get(path).cloned())
    }

    fn write_file(&mut self, path: &Path, contents: &str) -> io::Result<()> {
        self.files.insert(path.to_owned());
        self.contents.insert(path.to_owned(), contents.to_owned());
        Ok(())
    }
}

#[test]
fn install_and_uninstall_write_and_remove_exactly_their_own_entries() {
    let program = PathBuf::from(r"C:\Program Files\rmstsc\rmstsc-server.exe");
    let data = PathBuf::from(r"C:\ProgramData\rmstsc-server");
    let mut machine = FakeMachine::default();
    machine.services.insert(
        "Other".into(),
        ServiceSpec { name: "Other".into(), display_name: "Other".into(), description: String::new(), program: "other.exe".into(), args: Vec::new() },
    );
    machine.rules.insert(
        "Other-In".into(),
        FirewallRule { name: "Other-In".into(), program: "other.exe".into(), protocol: Protocol::Tcp, port: 3391, any_network: false },
    );
    machine.dirs.insert(PathBuf::from(r"C:\ProgramData"));
    let before = machine.clone();
    let options = InstallOptions {
        program: program.clone(),
        data_dir: data.clone(),
        service_args: vec!["--port".into(), "3391".into(), "--dev-console-session".into()],
        port: 3391,
        udp: true,
        firewall: false,
        any_network: false,
        allow_ctrl_alt_del: false,
    };

    // Without --firewall: the data directory and the service, nothing else.
    install::install(&mut machine, &options).unwrap();
    let spec = &machine.services[SERVICE_NAME];
    assert_eq!(spec.program, program);
    assert_eq!(spec.display_name, SERVICE_DISPLAY_NAME);
    let args: Vec<String> = spec.args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(args, ["service", "--port", "3391", "--dev-console-session"], "the service subcommand with the options given");
    assert!(machine.private_dirs.contains(&data));
    assert_eq!(machine.rules, before.rules, "no firewall rule without --firewall");
    let mut expected = before.clone();
    expected.services.insert(SERVICE_NAME.into(), spec.clone());
    expected.dirs.insert(data.clone());
    expected.private_dirs.insert(data.clone());
    assert_eq!(machine, expected, "exactly the directory and the service");

    // Twice: refused, nothing changed.
    let installed = machine.clone();
    assert!(install::install(&mut machine, &options).is_err());
    assert_eq!(machine, installed);

    // Uninstall: the service goes; the data directory (and the certificate in it) stays.
    machine.files.insert(data.join("server-cert.pem"));
    let uninstall = UninstallOptions { data_dir: data.clone(), firewall: false, remove_data: false };
    install::uninstall(&mut machine, &uninstall).unwrap();
    let mut kept = expected.clone();
    kept.services.remove(SERVICE_NAME);
    kept.files.insert(data.join("server-cert.pem"));
    assert_eq!(machine, kept);

    // With --firewall: the two rules, for this program and port; uninstall --firewall
    // --remove-data takes off the service, the two rules and the service's own files, and keeps
    // a file the service did not make (and so the directory).
    let with_firewall = InstallOptions { firewall: true, ..options.clone() };
    install::install(&mut machine, &with_firewall).unwrap();
    let tcp = &machine.rules[FIREWALL_TCP_RULE];
    assert_eq!((tcp.protocol, tcp.port, &tcp.program, tcp.any_network), (Protocol::Tcp, 3391, &program, false));
    assert_eq!(machine.rules[FIREWALL_UDP_RULE].protocol, Protocol::Udp);
    assert_eq!(machine.rules.len(), before.rules.len() + 2);
    for file in ["server-key.pem", "service.log", "service.log.1", "agent.log"] {
        machine.files.insert(data.join(file));
    }
    machine.files.insert(data.join("notes.txt"));
    let everything = UninstallOptions { data_dir: data.clone(), firewall: true, remove_data: true };
    install::uninstall(&mut machine, &everything).unwrap();
    let mut left = before.clone();
    left.dirs.insert(data.clone());
    left.private_dirs.insert(data.clone());
    left.files.insert(data.join("notes.txt"));
    assert_eq!(machine, left, "only what is not the service's is left");
    machine.files.remove(&data.join("notes.txt"));
    install::uninstall(&mut machine, &everything).unwrap();
    assert_eq!(machine, before, "nothing of the service is left");

    // A refused rule: the service and the rule added before it are taken off again.
    machine.refuse_rule = Some(FIREWALL_UDP_RULE.into());
    assert!(install::install(&mut machine, &with_firewall).is_err());
    let mut after = before.clone();
    after.refuse_rule = Some(FIREWALL_UDP_RULE.into());
    after.dirs.insert(data.clone());
    after.private_dirs.insert(data.clone());
    assert_eq!(machine, after, "no service and no rule left behind; the directory stays");

    // Without UDP, only the TCP rule.
    let mut machine = before.clone();
    install::install(&mut machine, &InstallOptions { udp: false, ..with_firewall }).unwrap();
    assert!(machine.rules.contains_key(FIREWALL_TCP_RULE) && !machine.rules.contains_key(FIREWALL_UDP_RULE));
}

fn sas_install_options(data: &Path, allow_ctrl_alt_del: bool) -> InstallOptions {
    InstallOptions {
        program: PathBuf::from(r"C:\Program Files\rmstsc\rmstsc-server.exe"),
        data_dir: data.to_owned(),
        service_args: Vec::new(),
        port: 3391,
        udp: true,
        firewall: false,
        any_network: false,
        allow_ctrl_alt_del,
    }
}

#[test]
fn install_sets_the_ctrl_alt_del_policy_only_when_asked_and_uninstall_restores_it_exactly() {
    let data = PathBuf::from(r"C:\ProgramData\rmstsc-server");
    let record = data.join(install::SAS_POLICY_RECORD);
    let uninstall = UninstallOptions { data_dir: data.clone(), firewall: false, remove_data: false };

    // Without the flag: the policy is neither written nor recorded, by install or uninstall.
    for before in [None, Some(0), Some(2)] {
        let mut machine = FakeMachine { sas_policy: before, ..FakeMachine::default() };
        install::install(&mut machine, &sas_install_options(&data, false)).unwrap();
        assert_eq!((machine.sas_policy, machine.sas_writes), (before, 0), "untouched without --allow-ctrl-alt-del");
        assert!(!machine.files.contains(&record), "nothing recorded");
        install::uninstall(&mut machine, &uninstall).unwrap();
        assert_eq!((machine.sas_policy, machine.sas_writes), (before, 0), "uninstall leaves it alone too");
    }

    // With the flag: the previous value is recorded first, then services are allowed (keeping
    // ease of access programs where they were allowed); uninstall puts back exactly the value,
    // or no value, and removes the record.
    for (before, set, recorded) in [(None, 1, "absent\n"), (Some(0), 1, "value 0\n"), (Some(2), 3, "value 2\n")] {
        let mut machine = FakeMachine { sas_policy: before, ..FakeMachine::default() };
        let done = install::install(&mut machine, &sas_install_options(&data, true)).unwrap();
        assert_eq!(machine.sas_policy, Some(set), "{before:?}: services allowed");
        assert_eq!(machine.contents.get(&record).map(String::as_str), Some(recorded), "{before:?}: the previous value is recorded");
        assert!(done.iter().any(|l| l.contains("SoftwareSASGeneration")), "{done:?}");
        install::uninstall(&mut machine, &uninstall).unwrap();
        assert_eq!(machine.sas_policy, before, "{before:?}: restored exactly");
        assert_eq!(machine.sas_writes, 2, "one write each way");
        assert!(!machine.files.contains(&record) && machine.contents.is_empty(), "the record is removed");
    }

    // Already allowing services: recorded, not written; uninstall writes the same value back.
    let mut machine = FakeMachine { sas_policy: Some(3), ..FakeMachine::default() };
    install::install(&mut machine, &sas_install_options(&data, true)).unwrap();
    assert_eq!((machine.sas_policy, machine.sas_writes), (Some(3), 0));
    assert_eq!(machine.contents.get(&record).map(String::as_str), Some("value 3\n"));
    install::uninstall(&mut machine, &uninstall).unwrap();
    assert_eq!(machine.sas_policy, Some(3));

    // A record from an earlier install that was never uninstalled is kept: it holds the value
    // from before rmstsc touched the policy.
    let mut machine = FakeMachine { sas_policy: Some(1), ..FakeMachine::default() };
    machine.write_file(&record, "absent\n").unwrap();
    install::install(&mut machine, &sas_install_options(&data, true)).unwrap();
    assert_eq!(machine.contents.get(&record).map(String::as_str), Some("absent\n"));
    install::uninstall(&mut machine, &uninstall).unwrap();
    assert_eq!(machine.sas_policy, None, "back to absent");

    // A policy that cannot be written: the install is undone, record and service included.
    let mut machine = FakeMachine { sas_policy: None, refuse_sas: true, ..FakeMachine::default() };
    assert!(install::install(&mut machine, &sas_install_options(&data, true)).is_err());
    assert!(machine.services.is_empty(), "no service left behind");
    assert!(!machine.files.contains(&record), "no record left behind");
    assert_eq!(machine.sas_policy, None);

    // A record that is not one: uninstall refuses to guess and leaves the policy alone.
    let mut machine = FakeMachine { sas_policy: Some(1), ..FakeMachine::default() };
    machine.write_file(&record, "something else").unwrap();
    assert!(install::uninstall(&mut machine, &uninstall).is_err());
    assert_eq!((machine.sas_policy, machine.sas_writes), (Some(1), 0));
}

/// The service manager as the loop sees it: controls the test sends, and what was reported.
struct FakeHost {
    controls: Mutex<std::sync::mpsc::Receiver<Control>>,
    reports: Mutex<Vec<&'static str>>,
}

impl ServiceHost for FakeHost {
    fn next_control(&self, timeout: Duration) -> Option<Control> {
        self.controls.lock().unwrap().recv_timeout(timeout).ok()
    }

    fn report_running(&self) {
        self.reports.lock().unwrap().push("running");
    }

    fn report_stopping(&self, _wait_hint: Duration) {
        self.reports.lock().unwrap().push("stopping");
    }
}

fn fake_host() -> (Arc<FakeHost>, std::sync::mpsc::Sender<Control>) {
    let (tx, rx) = std::sync::mpsc::channel();
    (Arc::new(FakeHost { controls: Mutex::new(rx), reports: Mutex::default() }), tx)
}

#[test]
fn without_a_session_source_the_service_serves_nothing_and_stops_when_asked() {
    let (host, controls) = fake_host();
    let launcher = FakeLauncher::new();
    let dir = std::env::temp_dir().join(format!("rmstsc-service-none-{}", std::process::id()));
    let options = ServiceOptions::new(dir.clone());
    let running = {
        let (host, launcher) = (host.clone(), launcher.clone());
        std::thread::spawn(move || run(&options, ServiceParts { sessions: None, launcher, attention: None }, &*host))
    };
    wait_until("running is reported", Duration::from_secs(5), || host.reports.lock().unwrap().contains(&"running"));
    controls.send(Control::Stop).unwrap();
    running.join().unwrap().unwrap();
    assert_eq!(*host.reports.lock().unwrap(), ["running", "stopping"]);
    assert!(launcher.starts().is_empty(), "no agent");
    assert!(!dir.exists(), "nothing made: no certificate, no listener");
}

/// The whole loop on Windows (where the OS's password check exists, which the server requires
/// for this kind of logon): the certificate made in the data directory, the server listening,
/// session changes followed, and a stop that ends the agent and the server.
#[cfg(windows)]
#[test]
fn the_service_loop_starts_the_server_follows_sessions_and_stops() {
    let (host, controls) = fake_host();
    let sessions = FakeSessions::serving(2, Some(alice()));
    let launcher = FakeLauncher::new();
    let dir = std::env::temp_dir().join(format!("rmstsc-service-loop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut options = ServiceOptions::new(dir.clone());
    options.port = 0;
    options.addresses = vec![std::net::IpAddr::from([127, 0, 0, 1])];
    let running = {
        let (host, launcher, sessions) = (host.clone(), launcher.clone(), sessions.clone());
        std::thread::spawn(move || run(&options, ServiceParts { sessions: Some(sessions), launcher, attention: None }, &*host))
    };
    wait_until("running is reported", Duration::from_secs(20), || host.reports.lock().unwrap().contains(&"running"));
    assert!(fingerprint(&dir).unwrap().is_some(), "the certificate was made in the data directory");
    // No client has logged on: the server's start tried the screen, but no agent was started.
    sessions.set(4, Some(alice()));
    controls.send(Control::SessionChanged).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(launcher.starts().is_empty(), "no agent without a client");
    controls.send(Control::Stop).unwrap();
    running.join().unwrap().unwrap();
    assert_eq!(*host.reports.lock().unwrap(), ["running", "stopping"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Tests that need SYSTEM in session 0 and a user logged on at the console: `just system-test`
/// runs them on `nuck10` through a scheduled task, with `rmstsc-server.exe` copied beside the
/// test binary. Ignored under `just test`.
#[cfg(windows)]
mod system_tests {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use rmstsc_platform::capture::CaptureError;
    use rmstsc_platform::session::{Sid, console_session_id, current_session_id};

    use super::super::{AgentLauncher, PipeLauncher};
    use crate::h264::EncoderPreference;
    use crate::link::Agent;
    use crate::refine::Quality;
    use crate::screen::{ScreenAccess as _, SourceEvent};

    /// The agent's log, printed with the result.
    fn print_agent_log(dir: &std::path::Path) {
        match std::fs::read_to_string(dir.join("agent.log")) {
            Ok(log) => println!("the agent's log:\n{log}"),
            Err(e) => println!("no agent log ({e})"),
        }
    }

    /// The real `agent` subcommand, started by the real launcher as SYSTEM in the console session
    /// and linked over the real pipe: the pipe's ends check each other, the agent captures the
    /// screen and its encoder gives one key frame, and the agent ends with the link's goodbye.
    /// SKIPPED when Windows refuses capture (the display asleep, a secure desktop in front).
    #[test]
    #[ignore = "needs SYSTEM in session 0, a user at the console and rmstsc-server.exe beside the test binary: run by `just system-test` on nuck10"]
    fn the_agent_started_as_system_in_the_console_session_sends_an_encoded_frame() {
        assert_eq!(current_session_id().expect("this session"), 0, "run as SYSTEM in session 0 (just system-test)");
        assert_eq!(Sid::current_user().expect("this account"), Sid::local_system(), "run as SYSTEM");
        let console = console_session_id().expect("asked").expect("a session at the console");
        let dir = std::env::current_exe().expect("the test binary").parent().expect("a folder").to_path_buf();
        let program = dir.join("rmstsc-server.exe");
        assert!(program.is_file(), "{} is missing (just system-test copies it)", program.display());
        let _ = std::fs::remove_file(dir.join("agent.log"));

        let launcher = PipeLauncher::new(&program, Some(dir.clone()));
        let started = match launcher.start(console) {
            Ok(started) => started,
            Err(e) => {
                print_agent_log(&dir);
                panic!("the agent did not start and link: {e}");
            }
        };
        let mut process = started.process;
        println!("agent {} started in session {console} and linked", process.id());
        let streams = Mutex::new(Some(started.streams));
        let agent = Agent::connect(move || streams.lock().unwrap().take().ok_or_else(|| std::io::Error::other("one agent only")))
            .expect("the hello and the display's description");
        let screen = agent.screen();
        let mut source = match screen.open() {
            Ok(source) => source,
            Err(CaptureError::Refused(refusal)) => {
                println!("SKIPPED: Windows refused to duplicate the screen: {refusal}");
                return;
            }
            Err(e) => {
                print_agent_log(&dir);
                panic!("capture did not open on the agent: {e}");
            }
        };
        let output = source.output();
        println!("the agent captures {} at {}x{}", output.name, output.width, output.height);
        let started = Instant::now();
        while !source.has_image() {
            assert!(started.elapsed() < Duration::from_secs(10), "no picture within 10 s");
            match source.next_event(Duration::from_millis(200)) {
                Ok(SourceEvent::Unavailable(CaptureError::Refused(refusal))) => {
                    println!("SKIPPED: Windows refused to duplicate the screen: {refusal}");
                    return;
                }
                Ok(_) => {}
                Err(e) => panic!("capture failed on the agent: {e}"),
            }
        }
        let mut encoder =
            source.source_encoder(output.width, output.height, EncoderPreference::Auto).expect("the agent's encoder").expect("opened on the agent");
        let description = encoder.describe();
        let frame = encoder.encode(Quality::Motion, Duration::ZERO).expect("one frame");
        println!(
            "encoder {} (hardware {}, GPU input {}): {} bytes, key frame {}",
            description.name,
            description.hardware,
            description.gpu_input,
            frame.data.len(),
            frame.key
        );
        assert!(!frame.data.is_empty() && frame.key, "the first frame is a key frame");
        drop(encoder);
        drop(source);
        drop(screen);
        drop(agent);
        assert!(process.wait(Duration::from_secs(10)), "the agent ended after the goodbye");
        print_agent_log(&dir);
    }

    /// Observes only (nothing locks the workstation, raises a prompt or sends Ctrl+Alt+Del): the
    /// real agent, as SYSTEM in the console session, reports the desktop that takes the input
    /// and says whether its capture opens there and how (its log names Desktop Duplication or
    /// GDI copies). Run it once with the user's desktop in front and once with the lock screen in
    /// front (locked by hand beforehand) to see the secure desktop's path.
    #[test]
    #[ignore = "needs SYSTEM in session 0, a user at the console and rmstsc-server.exe beside the test binary: run by `just system-test` on nuck10"]
    fn the_agent_reports_the_desktop_in_front_and_whether_capture_opens_there() {
        assert_eq!(current_session_id().expect("this session"), 0, "run as SYSTEM in session 0 (just system-test)");
        let console = console_session_id().expect("asked").expect("a session at the console");
        let dir = std::env::current_exe().expect("the test binary").parent().expect("a folder").to_path_buf();
        let program = dir.join("rmstsc-server.exe");
        assert!(program.is_file(), "{} is missing (just system-test copies it)", program.display());
        let _ = std::fs::remove_file(dir.join("agent.log"));
        let launcher = PipeLauncher::new(&program, Some(dir.clone()));
        let started = launcher.start(console).expect("the agent started and linked");
        let mut process = started.process;
        let streams = Mutex::new(Some(started.streams));
        let agent = Agent::connect(move || streams.lock().unwrap().take().ok_or_else(|| std::io::Error::other("one agent only")))
            .expect("the hello and the display's description");
        let deadline = Instant::now() + Duration::from_secs(5);
        while agent.desktop_in_front().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let desktop = agent.desktop_in_front();
        println!("the desktop that takes the input in session {console}: {desktop:?}");
        let screen = agent.screen();
        match screen.open() {
            Ok(mut source) => {
                let output = source.output();
                println!("the capture opened: {} at {}x{}", output.name, output.width, output.height);
                let started = Instant::now();
                let (mut frames, mut other) = (0, Vec::new());
                while started.elapsed() < Duration::from_secs(3) {
                    match source.next_event(Duration::from_millis(200)) {
                        Ok(SourceEvent::Frame(_)) => frames += 1,
                        Ok(SourceEvent::NoChange) => {}
                        Ok(event) => other.push(format!("{event:?}")),
                        Err(e) => other.push(format!("error: {e}")),
                    }
                }
                println!("in 3 s: {frames} frames, has a picture {}, other events {other:?}", source.has_image());
            }
            Err(e) => println!("the capture did not open: {e}"),
        }
        drop(screen);
        drop(agent);
        assert!(process.wait(Duration::from_secs(10)), "the agent ended after the goodbye");
        print_agent_log(&dir);
        assert!(desktop.is_some(), "the agent reported no desktop");
    }
}

/// The service's server on 127.0.0.1 with the test's accounts (CredSSP checks "right" for alice
/// and bob itself, the service decides which of them is let in), the bitmap path, no UDP.
struct ServiceServer {
    addr: std::net::SocketAddr,
    sha256: [u8; 32],
    stats: Arc<crate::ServerStats>,
    dir: PathBuf,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for ServiceServer {
    fn drop(&mut self) {
        drop(self.shutdown.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn spawn_service_server(service: &Arc<SessionService>, name: &str) -> ServiceServer {
    let dir = std::env::temp_dir().join(format!("rmstsc-service-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut options = ServiceOptions::new(dir.clone());
    options.port = 0;
    options.addresses = vec![std::net::IpAddr::from([127, 0, 0, 1])];
    options.h264 = false;
    options.udp = false;
    let mut config = service.server_config(&options);
    config.authentication = Authentication::SessionAccountForTests {
        accounts: vec![creds("alice"), creds("bob")],
        sids: vec![("alice".into(), sid(1)), ("bob".into(), sid(2))],
        allowed: service.clone(),
    };
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let service = service.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async move {
            let server = crate::Server::bind(config).await.unwrap();
            service.attach(&server);
            ready_tx.send((server.local_addrs()[0], server.certificate_sha256(), server.stats())).unwrap();
            tokio::select! {
                result = server.run() => result.unwrap(),
                _ = shutdown_rx => {}
            }
        });
    });
    let (addr, sha256, stats) = ready_rx.recv().unwrap();
    ServiceServer { addr, sha256, stats, dir, shutdown: Some(shutdown) }
}

/// Our client (the supervisor, which resumes with the cookie on its own after a drop), pinning
/// the server's certificate.
fn start_client(addr: std::net::SocketAddr, user: &str, pin: [u8; 32]) -> (tokio::sync::mpsc::Receiver<rmstsc_session::SessionEvent>, tokio_util::sync::CancellationToken) {
    let target = rmstsc_session::Target {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: user.to_owned(),
        domain: None,
        password: rmstsc_session::Secret::new("right".to_owned()),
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
        h264: false,
        decode: rmstsc_session::H264Decode::Cpu,
        graphics: None,
    };
    let engine = rmstsc_session::IronRdpEngine::new(&target).unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(256);
    let close = tokio_util::sync::CancellationToken::new();
    let controller = rmstsc_resilience::ReconnectController::new(rmstsc_resilience::Backoff::default(), rmstsc_resilience::Limits::default());
    tokio::spawn(rmstsc_session::Supervisor::new(engine, controller).run(tx, close.clone()));
    (rx, close)
}

async fn wait_for_event(rx: &mut tokio::sync::mpsc::Receiver<rmstsc_session::SessionEvent>, what: impl Fn(&rmstsc_session::SessionEvent) -> bool) {
    while let Some(event) = rx.recv().await {
        if what(&event) {
            return;
        }
    }
    panic!("the client's events ended");
}

#[tokio::test]
async fn a_cookie_from_before_an_account_change_does_not_let_its_client_back_in() {
    use rmstsc_session::SessionEvent;
    tokio::time::timeout(Duration::from_secs(90), async {
        let sessions = FakeSessions::serving(2, Some(alice()));
        let launcher = FakeLauncher::new();
        let service = SessionService::new(sessions.clone(), launcher.clone());
        let server = spawn_service_server(&service, "cookie");
        let proxy = rmstsc_chaos::ChaosProxy::start(server.addr).await.unwrap();
        let (mut rx, close) = start_client(proxy.addr(), "alice", server.sha256);
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::FrameReady)).await;
        assert_eq!(launcher.starts(), vec![2]);
        // Time for the server to deliver the cookie.
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Bob logs on at the console: alice's session is ended; her client comes back with the
        // cookie it holds (and, the cookie refused, with her password).
        sessions.set(2, Some(bob()));
        let checked = service.clone();
        tokio::task::spawn_blocking(move || checked.check_sessions()).await.unwrap();
        proxy.kill_connections();
        let back = tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(event) = rx.recv().await {
                match event {
                    SessionEvent::Connected => return true,
                    SessionEvent::Stopped(_) => return false,
                    _ => {}
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(!back, "alice's client got a session again after bob logged on");
        assert_eq!(crate::ServerStats::get(&server.stats.sessions_resumed_with_cookie), 0, "no session resumed with the old cookie");
        assert_eq!(crate::ServerStats::get(&server.stats.sessions_started), 1);
        assert!(crate::ServerStats::get(&server.stats.logons_failed) >= 1, "the logon check refused her");
        assert_eq!(launcher.starts(), vec![2], "no agent for anyone");
        assert_eq!(*server_cookies(&service), ["cleared"], "the cookie was cleared when the account changed");
        close.cancel();
        tokio::task::spawn_blocking(move || service.stop(AGENT_GRACE)).await.unwrap();
    })
    .await
    .expect("test timed out");
}

/// What the service did to the server's reconnect cookie, as the fake cookie control saw it.
fn server_cookies(service: &SessionService) -> std::sync::MutexGuard<'_, Vec<&'static str>> {
    service.cookie_log_for_tests()
}

/// The path our client cannot take (it asks for HYBRID_EX, under which the logon check runs even
/// with a cookie): a client that resumes with a cookie under plain HYBRID skips the logon check.
/// The service must have cleared the cookie when the account changed, and must end such a
/// session if it starts anyway.
#[test]
fn after_an_account_change_the_cookie_is_cleared_and_a_resumed_session_is_not_kept() {
    let sessions = FakeSessions::serving(2, Some(alice()));
    let launcher = FakeLauncher::new();
    let service = SessionService::new(sessions.clone(), launcher.clone());
    let log = Arc::new(Mutex::new(Vec::new()));
    {
        let (cleared, renewed) = (log.clone(), log.clone());
        service.set_cookie_control(move || cleared.lock().unwrap().push("cleared"), move || renewed.lock().unwrap().push("renewed"));
    }
    service.set_session_ender(|| true);
    assert!(!service.may_resume(), "nobody has logged on: no session may be resumed");
    service.accepted(&alice().sid);
    assert!(service.may_resume(), "alice may come back while she owns the session");
    assert!(log.lock().unwrap().is_empty(), "nothing to renew before a clear");

    sessions.set(2, Some(bob()));
    service.check_sessions();
    assert_eq!(*log.lock().unwrap(), ["cleared"], "the cookie went with the account change");
    assert!(!service.may_resume(), "alice's session, resumed with a cookie, is not kept");

    // Bob logs on: his client gets a new cookie; alice's stays dead.
    service.accepted(&bob().sid);
    assert_eq!(*log.lock().unwrap(), ["cleared", "renewed"]);
    assert!(service.may_resume());
    // The same account in another session: no clear, the client keeps its cookie.
    sessions.set(3, Some(bob()));
    service.check_sessions();
    assert_eq!(*log.lock().unwrap(), ["cleared", "renewed"]);
    service.stop(AGENT_GRACE);
}
