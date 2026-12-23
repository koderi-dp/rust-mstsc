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
use rmstsc_platform::install::{FirewallRule, Protocol, RegistryKey, RegistryValue, RegistryWrite, ServiceSpec};
use rmstsc_platform::logon::AccountCheck;
use rmstsc_platform::session::{SessionUser, Sid};

use super::install::{self, FIREWALL_QUIC_RULE, FIREWALL_TCP_RULE, FIREWALL_UDP_RULE, InstallOptions, InstallTarget, UninstallOptions};
use super::*;
use crate::auth::{AccountChecker, AllowedAccount, validate_allowed_account};
use crate::link::memory::{self, Cut};
use crate::link::protocol::LinkError;
use crate::link::tests::{Clip, ClientEnd, FakeUserClipboard, FakeUserSound, RecordingSink, Session, ToClient, inputs, wait_until};
use crate::link::{CLIPBOARD_CAPABILITIES, UserAgentServer};
use crate::pattern::PatternScreen;
use crate::input::InputSink as _;

pub(crate) const WIDTH: u16 = 320;
pub(crate) const HEIGHT: u16 = 240;

pub(crate) fn sid(n: u8) -> Sid {
    Sid::from_bytes(vec![1, 2, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, n, 0, 0, 0]).unwrap()
}

pub(crate) fn alice() -> SessionUser {
    SessionUser { sid: sid(1), name: "MACHINE\\alice".into() }
}

pub(crate) fn bob() -> SessionUser {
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
    /// Whose user agent it is; `None` for a screen agent.
    user: Option<Sid>,
    cut: Cut,
    done: Arc<AtomicBool>,
    killed: Arc<AtomicBool>,
    served: Option<JoinHandle<Result<(), LinkError>>>,
}

/// Starts agents as threads: each serves the shared test pattern and puts input into the shared
/// sink.
pub(crate) struct FakeLauncher {
    pub(crate) screen: Arc<PatternScreen>,
    pub(crate) sink: Arc<Mutex<RecordingSink>>,
    agents: Mutex<Vec<FakeAgent>>,
    /// Makes each agent's loop instead of the test pattern's.
    make: Option<Box<dyn Fn() -> AgentServer + Send + Sync>>,
    /// The user agents: the real user agent loop over the fake user clipboard and sound.
    user_agents: Mutex<Vec<FakeAgent>>,
    user_clipboard: FakeUserClipboard,
    user_sound: FakeUserSound,
    /// When set, a user agent's end of its link (and its "has ended" flag) goes here instead of
    /// to a user agent loop: the test speaks for the agent.
    raw_user: Mutex<Option<RawUserAgents>>,
}

/// Where the user agents' ends of their links go when the test speaks for them.
type RawUserAgents = std::sync::mpsc::Sender<(Streams, Arc<AtomicBool>)>;

impl FakeLauncher {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            screen: Arc::new(PatternScreen::new(WIDTH, HEIGHT)),
            sink: Arc::default(),
            agents: Mutex::default(),
            make: None,
            user_agents: Mutex::default(),
            user_clipboard: FakeUserClipboard::default(),
            user_sound: FakeUserSound::default(),
            raw_user: Mutex::default(),
        })
    }

    /// Agents whose loops `make` makes.
    fn with_agents(make: impl Fn() -> AgentServer + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            screen: Arc::new(PatternScreen::new(WIDTH, HEIGHT)),
            sink: Arc::default(),
            agents: Mutex::default(),
            make: Some(Box::new(make)),
            user_agents: Mutex::default(),
            user_clipboard: FakeUserClipboard::default(),
            user_sound: FakeUserSound::default(),
            raw_user: Mutex::default(),
        })
    }

    /// The sessions and accounts user agents were started in and as, in order.
    pub(crate) fn user_starts(&self) -> Vec<(u32, Sid)> {
        self.user_agents.lock().unwrap().iter().map(|a| (a.session, a.user.clone().unwrap())).collect()
    }

    pub(crate) fn user_done(&self, n: usize) -> bool {
        self.user_agents.lock().unwrap()[n].done.load(Ordering::SeqCst)
    }

    fn user_killed(&self, n: usize) -> bool {
        self.user_agents.lock().unwrap()[n].killed.load(Ordering::SeqCst)
    }

    /// User agent `n`'s process dies (its pipe breaks).
    fn user_crash(&self, n: usize) {
        self.user_agents.lock().unwrap()[n].cut.cut();
    }

    /// The sessions agents were started in, in order.
    pub(crate) fn starts(&self) -> Vec<u32> {
        self.agents.lock().unwrap().iter().map(|a| a.session).collect()
    }

    pub(crate) fn done(&self, n: usize) -> bool {
        self.agents.lock().unwrap()[n].done.load(Ordering::SeqCst)
    }

    pub(crate) fn killed(&self, n: usize) -> bool {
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
        agents.push(FakeAgent { session, user: None, cut: cut.clone(), done: done.clone(), killed: killed.clone(), served: Some(served) });
        Ok(StartedAgent { streams: service, process: Box::new(FakeProcess { id, cut, done, killed }) })
    }

    fn start_user(&self, session: u32, user: &Sid) -> io::Result<StartedAgent> {
        let (service, agent, cut) = memory::duplex();
        let done = Arc::new(AtomicBool::new(false));
        let killed = Arc::new(AtomicBool::new(false));
        let raw = self.raw_user.lock().unwrap().clone();
        let served = match raw {
            Some(raw) => {
                raw.send((agent, done.clone())).unwrap();
                None
            }
            None => {
                let server = UserAgentServer::new(Arc::new(self.user_clipboard.clone()), Arc::new(self.user_sound.clone()));
                let done = done.clone();
                Some(std::thread::spawn(move || {
                    let result = server.serve(agent);
                    done.store(true, Ordering::SeqCst);
                    result
                }))
            }
        };
        let mut agents = self.user_agents.lock().unwrap();
        let id = 2000 + u32::try_from(agents.len()).unwrap();
        agents.push(FakeAgent { session, user: Some(user.clone()), cut: cut.clone(), done: done.clone(), killed: killed.clone(), served });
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

pub(crate) fn creds(user: &str) -> Credentials {
    Credentials { username: user.to_owned(), password: "right".to_owned(), domain: None }
}

pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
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
pub(crate) fn hold_still(session: &mut Session, screen: &PatternScreen) {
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
    use ironrdp_cliprdr::backend::ClipboardMessage;
    use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, FormatDataRequest};
    use rmstsc_platform::session::desktop::InputDesktop;
    use rmstsc_platform::sound::LoopbackEvent;
    use crate::SoundAccess as _;
    use crate::link::tests::{DesktopScreen, Desktops};
    const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
    const IMAGE: ClipboardFormatId = ClipboardFormatId::CF_DIB;
    let desktops = Desktops::new();
    let launcher = {
        let desktops = desktops.clone();
        FakeLauncher::with_agents(move || AgentServer::new(Arc::new(DesktopScreen(desktops.clone()))).following(desktops.clone()))
    };
    let sessions = FakeSessions::serving(2, Some(alice()));
    let service = SessionService::new(sessions, launcher.clone());
    service.set_session_ender(|| true);
    assert_eq!(service.desktop_in_front(), None, "no agent yet: nothing known");
    assert!(!service.user_agent_paused());

    service.accepted(&alice().sid);
    wait_until("the agent reports the user's desktop", Duration::from_secs(2), || service.desktop_in_front() == Some(InputDesktop::User));
    assert!(!service.user_agent_paused());

    // The client's connection: alice's user agent shares her clipboard and her sound.
    let clipboard = &launcher.user_clipboard;
    let client = ClientEnd::default();
    let (_share, mut backend) = client_share(&service, &client);
    wait_until("alice's user agent shares her clipboard", Duration::from_secs(5), || clipboard.told(0, &Clip::Ready));
    clipboard.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]));
    wait_until("alice's offer reaches the client", Duration::from_secs(5), || client.has(&ToClient::Offer(vec![TEXT.0])));
    let mut sound = service.user_agent().sound().open().unwrap();
    let audio_within = |sound: &mut Box<dyn crate::SoundSource>, within: Duration| {
        let end = Instant::now() + within;
        let mut packets = 0;
        while Instant::now() < end {
            if let Ok(LoopbackEvent::Audio(_)) = sound.next(Duration::from_millis(20)) {
                packets += 1;
            }
        }
        packets
    };
    assert!(audio_within(&mut sound, Duration::from_millis(200)) > 0, "her sound passes");

    // The capture, as the client's session drives it, notices the lock screen.
    let screen = service.screen();
    let mut source = screen.open().unwrap();
    desktops.switch_to(InputDesktop::Secure);
    let restarted = source.next_event(Duration::from_millis(50));
    assert!(matches!(restarted, Ok(crate::screen::SourceEvent::Restarted { .. })), "{restarted:?}");
    wait_until("paused while the secure desktop is in front", Duration::from_secs(2), || service.user_agent_paused());
    assert_eq!(service.desktop_in_front(), Some(InputDesktop::Secure));

    // Paused: the client loses alice's offer, gets no sound, and no clipboard either way.
    wait_until("alice's offer is withdrawn", Duration::from_secs(2), || client.has(&ToClient::Offer(Vec::new())));
    assert_eq!(audio_within(&mut sound, Duration::from_millis(300)), 0, "no sound while paused");
    let seen = client.got().len();
    clipboard.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(IMAGE)]));
    std::thread::sleep(Duration::from_millis(200)); // alice's copy crosses her agent's link first
    backend.on_remote_copy(&[ClipboardFormat::new(TEXT)]);
    backend.on_format_data_request(FormatDataRequest { format: TEXT });
    assert_eq!(client.got()[seen..].to_vec(), vec![ToClient::Data(None)], "the client's paste fails at once");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(client.got()[seen..].to_vec(), vec![ToClient::Data(None)], "alice's new offer is held back");
    assert!(!clipboard.told(0, &Clip::RemoteCopy(vec![TEXT.0])), "the client's offer does not reach alice");
    assert!(!clipboard.told(0, &Clip::DataRequest(TEXT.0)), "the client's paste does not reach alice");

    // A screen saver's desktop is not the secure one.
    desktops.switch_to(InputDesktop::Other("Screen-saver".into()));
    let _ = source.next_event(Duration::from_millis(50));
    wait_until("not paused for a screen saver", Duration::from_secs(2), || service.desktop_in_front() == Some(InputDesktop::Other("Screen-saver".into())));
    assert!(!service.user_agent_paused());
    // The pause ended: the newest copy (the client's) reaches alice.
    wait_until("the client's offer reaches alice", Duration::from_secs(2), || clipboard.told(0, &Clip::RemoteCopy(vec![TEXT.0])));
    assert!(audio_within(&mut sound, Duration::from_millis(300)) > 0, "her sound passes again");

    desktops.switch_to(InputDesktop::Secure);
    let _ = source.next_event(Duration::from_millis(50));
    wait_until("paused again", Duration::from_secs(2), || service.user_agent_paused());
    // Alice copies on the lock screen's other side (held back); her desktop comes back: her
    // offer is announced again.
    clipboard.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(IMAGE)]));
    std::thread::sleep(Duration::from_millis(200));
    assert!(!client.has(&ToClient::Offer(vec![IMAGE.0])), "held back while paused");
    desktops.switch_to(InputDesktop::User);
    let _ = source.next_event(Duration::from_millis(50));
    wait_until("resumed on the user's desktop", Duration::from_secs(2), || !service.user_agent_paused());
    assert_eq!(service.desktop_in_front(), Some(InputDesktop::User));
    wait_until("alice's offer is announced again", Duration::from_secs(2), || client.has(&ToClient::Offer(vec![IMAGE.0])));
    assert!(audio_within(&mut sound, Duration::from_millis(300)) > 0, "her sound passes again");

    // The agent ends: nothing is known until a new one reports.
    drop(sound);
    drop(source);
    service.stop(AGENT_GRACE);
    assert_eq!(service.desktop_in_front(), None);
    assert!(!service.user_agent_paused());
}

#[test]
fn without_a_desktop_report_nothing_is_paused() {
    use ironrdp_cliprdr::backend::ClipboardMessage;
    use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId};
    use rmstsc_platform::sound::LoopbackEvent;
    use crate::SoundAccess as _;
    const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
    // Agents that do not follow the input desktop (plan 5's, and the development switch's).
    let sessions = FakeSessions::serving(2, Some(alice()));
    let launcher = FakeLauncher::new();
    let service = SessionService::new(sessions, launcher.clone());
    service.set_session_ender(|| true);
    service.accepted(&alice().sid);
    let clipboard = &launcher.user_clipboard;
    let client = ClientEnd::default();
    let (_share, mut backend) = client_share(&service, &client);
    let screen = service.screen();
    let mut source = screen.open().unwrap();
    let _ = source.next_event(Duration::from_millis(50));
    wait_until("both agents are linked", Duration::from_secs(5), || service.agent_linked() && clipboard.told(0, &Clip::Ready));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(service.desktop_in_front(), None, "no report");
    assert!(!service.user_agent_paused());
    clipboard.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]));
    wait_until("alice's offer reaches the client", Duration::from_secs(5), || client.has(&ToClient::Offer(vec![TEXT.0])));
    backend.on_remote_copy(&[ClipboardFormat::new(TEXT)]);
    wait_until("the client's offer reaches alice", Duration::from_secs(5), || clipboard.told(0, &Clip::RemoteCopy(vec![TEXT.0])));
    let mut sound = service.user_agent().sound().open().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(sound.next(Duration::from_millis(20)), Ok(LoopbackEvent::Audio(_))) {
        assert!(Instant::now() < deadline, "her sound passes");
    }
    drop(sound);
    drop(source);
    service.stop(AGENT_GRACE);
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
    /// Binary files (the driver's certificate).
    bytes: BTreeMap<PathBuf, Vec<u8>>,
    /// A file whose writing is refused.
    refuse_write: Option<PathBuf>,
    /// Directories with the display driver's access list.
    display_dirs: BTreeSet<PathBuf>,
    /// The registry under `HKEY_LOCAL_MACHINE`: each key's full path and its values.
    registry: BTreeMap<String, BTreeMap<String, RegistryValue>>,
    /// A key whose creation is refused (nothing is left of it, as on Windows).
    refuse_key: Option<String>,
    /// Every value written, in order: the key's full path and the value's name (not part of the
    /// machine's state: [`FakeMachine::snapshot`] clears it).
    registry_writes: Vec<(String, String, RegistryValue)>,
    /// The driver store: published name to original name.
    drivers: BTreeMap<String, String>,
    /// Device instance ids.
    devices: BTreeSet<String>,
    /// pnputil refuses to add a package.
    refuse_driver: bool,
    /// pnputil refuses to remove a package (a session uses it).
    refuse_driver_removal: bool,
    /// The local machine's certificate stores: thumbprints by store.
    cert_stores: BTreeMap<String, BTreeSet<[u8; 20]>>,
    /// How often TermService was restarted (cleared by [`FakeMachine::snapshot`]).
    termservice_restarts: usize,
}

impl FakeMachine {
    /// The machine's state, without the logs of what was done to it.
    fn snapshot(&self) -> Self {
        Self { registry_writes: Vec::new(), termservice_restarts: 0, sas_writes: 0, ..self.clone() }
    }

    /// A tree of the flat registry from `path` down.
    fn tree(&self, path: &str) -> RegistryKey {
        let mut key = RegistryKey { values: self.registry[path].clone(), subkeys: BTreeMap::new() };
        let prefix = format!("{path}\\");
        for child in self.registry.keys() {
            if let Some(rest) = child.strip_prefix(&prefix)
                && !rest.contains('\\')
            {
                key.subkeys.insert(rest.to_owned(), self.tree(child));
            }
        }
        key
    }

    fn put_key(&mut self, path: &str, values: &[(&str, RegistryValue)]) {
        self.registry.insert(path.to_owned(), values.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect());
    }

    /// A Windows machine with Remote Desktop, the program and its files where install expects
    /// them, a driver store and certificate stores with something of Windows' own in each.
    fn windows() -> Self {
        let mut machine = Self::default();
        let dir = PathBuf::from(PROGRAM_DIR);
        machine.files.insert(dir.join("rmstsc-server.exe"));
        machine.files.insert(dir.join(install::PROVIDER_DLL));
        for file in install::DRIVER_FILES {
            machine.files.insert(dir.join(install::DRIVER_DIR).join(file));
        }
        machine.dirs.insert(PathBuf::from(r"C:\ProgramData"));
        let ws = WINSTATIONS;
        machine.put_key(ws, &[("Flags", RegistryValue::Dword(1)), ("DefaultSecurity", RegistryValue::Other { kind: 3, data: vec![1, 0, 20, 128] })]);
        machine.put_key(&format!(r"{ws}\Console"), &[("fEnableWinStation", RegistryValue::Dword(1))]);
        machine.put_key(
            &format!(r"{ws}\RDP-Tcp"),
            &[
                ("fEnableWinStation", RegistryValue::Dword(1)),
                ("LoadableProtocol_Object", RegistryValue::String("{5828227c-20cf-4408-b73f-73ab70b8849f}".into())),
                ("PdClass", RegistryValue::Dword(2)),
                ("PdClass1", RegistryValue::Dword(11)),
                ("PdDLL", RegistryValue::String("tdtcp".into())),
                ("PdFlag", RegistryValue::Dword(0x4e)),
                ("PdName", RegistryValue::String("tcp".into())),
                ("PortNumber", RegistryValue::Dword(3389)),
                ("Security", RegistryValue::Other { kind: 3, data: vec![1, 0, 4, 128, 20] }),
                ("WebSocketListenerPort", RegistryValue::Dword(3387)),
            ],
        );
        machine.put_key(&format!(r"{ws}\RDP-Tcp\TSMMRemotingAllowedApps"), &[]);
        machine.put_key(&format!(r"{ws}\RDP-Tcp\VideoRemotingWindowNames"), &[("chrome.exe", RegistryValue::Dword(1))]);
        machine.put_key(r"SOFTWARE\Classes\CLSID", &[]);
        machine.put_key(r"SOFTWARE\Classes\CLSID\{00000000-0000-0000-0000-000000000001}", &[("", RegistryValue::String("Other".into()))]);
        machine.drivers.insert("oem3.inf".into(), "prnms001.inf".into());
        machine.devices.insert(r"SWD\REMOTEDISPLAYENUM\RDPIDD_INDIRECTDISPLAY&SESSIONID_0001".into());
        for store in install::CERTIFICATE_STORES {
            machine.cert_stores.insert(store.to_owned(), BTreeSet::from([[7u8; 20]]));
        }
        machine
    }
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
        if self.refuse_write.as_deref() == Some(path) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused"));
        }
        self.files.insert(path.to_owned());
        self.contents.insert(path.to_owned(), contents.to_owned());
        Ok(())
    }

    fn read_bytes(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        Ok(self.bytes.get(path).cloned())
    }

    fn file_exists(&self, path: &Path) -> io::Result<bool> {
        Ok(self.files.contains(path))
    }

    fn dir_exists(&self, path: &Path) -> io::Result<bool> {
        Ok(self.dirs.contains(path))
    }

    fn create_display_dir(&mut self, path: &Path) -> io::Result<()> {
        self.dirs.insert(path.to_owned());
        self.display_dirs.insert(path.to_owned());
        Ok(())
    }

    fn remove_dir_tree(&mut self, path: &Path) -> io::Result<bool> {
        let found = self.dirs.remove(path);
        self.display_dirs.remove(path);
        self.private_dirs.remove(path);
        self.dirs.retain(|d| !d.starts_with(path));
        self.files.retain(|f| !f.starts_with(path));
        self.contents.retain(|f, _| !f.starts_with(path));
        Ok(found)
    }

    fn registry_key(&self, path: &str) -> io::Result<Option<RegistryKey>> {
        Ok(self.registry.contains_key(path).then(|| self.tree(path)))
    }

    fn create_registry_key(&mut self, path: &str, writes: &[RegistryWrite]) -> io::Result<()> {
        if self.registry.contains_key(path) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"));
        }
        if self.refuse_key.as_deref() == Some(path) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused"));
        }
        self.registry.insert(path.to_owned(), BTreeMap::new());
        let full = |subkey: &str| if subkey.is_empty() { path.to_owned() } else { format!("{path}\\{subkey}") };
        for write in writes {
            match write {
                RegistryWrite::Key { subkey } => {
                    self.registry.entry(full(subkey)).or_default();
                }
                RegistryWrite::Value { subkey, name, value } => {
                    self.registry.entry(full(subkey)).or_default().insert(name.clone(), value.clone());
                    self.registry_writes.push((full(subkey), name.clone(), value.clone()));
                }
            }
        }
        Ok(())
    }

    fn delete_registry_key(&mut self, path: &str) -> io::Result<bool> {
        let found = self.registry.remove(path).is_some();
        let prefix = format!("{path}\\");
        self.registry.retain(|k, _| !k.starts_with(&prefix));
        Ok(found)
    }

    fn driver_packages(&self, original_name: &str) -> io::Result<Vec<String>> {
        Ok(self.drivers.iter().filter(|(_, o)| o.eq_ignore_ascii_case(original_name)).map(|(p, _)| p.clone()).collect())
    }

    fn add_driver_package(&mut self, inf: &Path) -> io::Result<String> {
        if self.refuse_driver {
            return Err(io::Error::other("pnputil refused the driver package: the third-party INF does not contain digital signature information"));
        }
        let name = format!("oem{}.inf", 10 + self.drivers.len());
        self.drivers.insert(name.clone(), inf.file_name().unwrap().to_string_lossy().to_ascii_lowercase());
        Ok(name)
    }

    fn remove_devices(&mut self, prefix: &str) -> io::Result<Vec<String>> {
        let ours: Vec<String> = self.devices.iter().filter(|d| d.to_ascii_lowercase().starts_with(&prefix.to_ascii_lowercase())).cloned().collect();
        for device in &ours {
            self.devices.remove(device);
        }
        Ok(ours)
    }

    fn delete_driver_package(&mut self, published_name: &str) -> io::Result<()> {
        if self.refuse_driver_removal {
            return Err(io::Error::other("pnputil: one or more devices are presently installed using the specified INF"));
        }
        self.drivers.remove(published_name).map(drop).ok_or_else(|| io::Error::other("no such package"))
    }

    fn certificate_in_store(&self, store: &str, sha1: &[u8; 20]) -> io::Result<bool> {
        Ok(self.cert_stores.get(store).is_some_and(|s| s.contains(sha1)))
    }

    fn add_certificate(&mut self, store: &str, der: &[u8]) -> io::Result<()> {
        use sha1::Digest as _;
        let sha1: [u8; 20] = sha1::Sha1::digest(der).into();
        if !self.cert_stores.entry(store.to_owned()).or_default().insert(sha1) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "there already"));
        }
        Ok(())
    }

    fn remove_certificate(&mut self, store: &str, sha1: &[u8; 20]) -> io::Result<bool> {
        Ok(self.cert_stores.get_mut(store).is_some_and(|s| s.remove(sha1)))
    }

    fn restart_termservice(&mut self) -> io::Result<()> {
        self.termservice_restarts += 1;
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
        display_dir: PathBuf::from(r"C:\ProgramData\IronRDPDisplay"),
        restart_termservice: false,
        trust_driver_certificate: false,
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
    let uninstall = UninstallOptions { data_dir: data.clone(), firewall: false, remove_data: false, restart_termservice: false };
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
    let everything = UninstallOptions { data_dir: data.clone(), firewall: true, remove_data: true, restart_termservice: false };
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

/// Plan 7: with the own transport on, `install --firewall` adds the QUIC rule (UDP, the QUIC port,
/// for this program, Domain and Private networks like the other two) and `uninstall --firewall`
/// takes exactly it off again, with the others; without the own transport there is none.
#[test]
fn install_and_uninstall_write_and_remove_the_quic_rule() {
    let program = PathBuf::from(r"C:\Program Files\rmstsc\rmstsc-server.exe");
    let data = PathBuf::from(r"C:\ProgramData\rmstsc-server");
    let mut machine = FakeMachine::default();
    machine.rules.insert(
        "Other-In".into(),
        FirewallRule { name: "Other-In".into(), program: "other.exe".into(), protocol: Protocol::Udp, port: 4391, any_network: false },
    );
    machine.dirs.insert(PathBuf::from(r"C:\ProgramData"));
    let before = machine.clone();
    let options = InstallOptions {
        program: program.clone(),
        data_dir: data.clone(),
        service_args: vec!["--port".into(), "3391".into(), "--own-transport".into(), "--dev-console-session".into()],
        port: 3391,
        udp: true,
        firewall: true,
        any_network: false,
        allow_ctrl_alt_del: false,
        display_dir: PathBuf::from(r"C:\ProgramData\IronRDPDisplay"),
        restart_termservice: false,
        trust_driver_certificate: false,
    };
    let done = install::install(&mut machine, &options).unwrap();
    let quic = &machine.rules[FIREWALL_QUIC_RULE];
    assert_eq!((quic.protocol, quic.port, &quic.program, quic.any_network), (Protocol::Udp, 4391, &program, false), "the port plus 1000");
    assert_eq!(machine.rules.len(), before.rules.len() + 3);
    assert!(done.iter().any(|line| line.contains(FIREWALL_QUIC_RULE) && line.contains("4391")), "{done:?}");

    let uninstall = UninstallOptions { data_dir: data.clone(), firewall: true, remove_data: false, restart_termservice: false };
    let done = install::uninstall(&mut machine, &uninstall).unwrap();
    assert!(done.iter().any(|line| line.contains(FIREWALL_QUIC_RULE)), "{done:?}");
    assert_eq!(machine.rules, before.rules, "exactly the service's rules are gone; another program's rule on the same port stays");

    // A port of its own; and a refused QUIC rule takes the service and the rules before it off.
    let mut machine = before.clone();
    let with_port = InstallOptions {
        service_args: vec!["--port".into(), "3391".into(), "--own-transport".into(), "--quic-port".into(), "4500".into(), "--dev-console-session".into()],
        ..options.clone()
    };
    install::install(&mut machine, &with_port).unwrap();
    assert_eq!(machine.rules[FIREWALL_QUIC_RULE].port, 4500);
    let mut machine = before.clone();
    machine.refuse_rule = Some(FIREWALL_QUIC_RULE.into());
    assert!(install::install(&mut machine, &options).is_err());
    assert_eq!(machine.rules, before.rules, "no rule left behind");
    assert!(!machine.services.contains_key(SERVICE_NAME));

    // Without the own transport (the default), or with it turned off: no QUIC rule.
    for args in [vec!["--port", "3391", "--dev-console-session"], vec!["--port", "3391", "--own-transport", "--no-own-transport", "--dev-console-session"]] {
        let mut machine = before.clone();
        let off = InstallOptions { service_args: args.into_iter().map(Into::into).collect(), ..options.clone() };
        install::install(&mut machine, &off).unwrap();
        assert!(!machine.rules.contains_key(FIREWALL_QUIC_RULE));
        assert!(machine.rules.contains_key(FIREWALL_TCP_RULE) && machine.rules.contains_key(FIREWALL_UDP_RULE));
    }
}

fn sas_install_options(data: &Path, allow_ctrl_alt_del: bool) -> InstallOptions {
    InstallOptions {
        program: PathBuf::from(PROGRAM_DIR).join("rmstsc-server.exe"),
        data_dir: data.to_owned(),
        service_args: Vec::new(),
        port: 3391,
        udp: true,
        firewall: false,
        any_network: false,
        allow_ctrl_alt_del,
        display_dir: PathBuf::from(r"C:\ProgramData\IronRDPDisplay"),
        restart_termservice: false,
        trust_driver_certificate: false,
    }
}

#[test]
fn install_sets_the_ctrl_alt_del_policy_only_when_asked_and_uninstall_restores_it_exactly() {
    let data = PathBuf::from(r"C:\ProgramData\rmstsc-server");
    let record = data.join(install::SAS_POLICY_RECORD);
    let uninstall = UninstallOptions { data_dir: data.clone(), firewall: false, remove_data: false, restart_termservice: false };

    // Without the flag: the policy is neither written nor recorded, by install or uninstall.
    for before in [None, Some(0), Some(2)] {
        let mut machine = FakeMachine { sas_policy: before, ..FakeMachine::windows() };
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
        let mut machine = FakeMachine { sas_policy: before, ..FakeMachine::windows() };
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
    let mut machine = FakeMachine { sas_policy: Some(3), ..FakeMachine::windows() };
    install::install(&mut machine, &sas_install_options(&data, true)).unwrap();
    assert_eq!((machine.sas_policy, machine.sas_writes), (Some(3), 0));
    assert_eq!(machine.contents.get(&record).map(String::as_str), Some("value 3\n"));
    install::uninstall(&mut machine, &uninstall).unwrap();
    assert_eq!(machine.sas_policy, Some(3));

    // A record from an earlier install that was never uninstalled is kept: it holds the value
    // from before rmstsc touched the policy.
    let mut machine = FakeMachine { sas_policy: Some(1), ..FakeMachine::windows() };
    machine.write_file(&record, "absent\n").unwrap();
    install::install(&mut machine, &sas_install_options(&data, true)).unwrap();
    assert_eq!(machine.contents.get(&record).map(String::as_str), Some("absent\n"));
    install::uninstall(&mut machine, &uninstall).unwrap();
    assert_eq!(machine.sas_policy, None, "back to absent");

    // A policy that cannot be written: the install is undone, record and service included.
    let mut machine = FakeMachine { sas_policy: None, refuse_sas: true, ..FakeMachine::windows() };
    assert!(install::install(&mut machine, &sas_install_options(&data, true)).is_err());
    assert!(machine.services.is_empty(), "no service left behind");
    assert!(!machine.files.contains(&record), "no record left behind");
    assert_eq!(machine.sas_policy, None);

    // A record that is not one: uninstall refuses to guess and leaves the policy alone.
    let mut machine = FakeMachine { sas_policy: Some(1), ..FakeMachine::windows() };
    machine.write_file(&record, "something else").unwrap();
    assert!(install::uninstall(&mut machine, &uninstall).is_err());
    assert_eq!((machine.sas_policy, machine.sas_writes), (Some(1), 0));
}

/// Where the program and its files are on the fake Windows machine.
const PROGRAM_DIR: &str = r"C:\Program Files\rmstsc";
const WINSTATIONS: &str = r"SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations";
const DATA_DIR: &str = r"C:\ProgramData\rmstsc-server";

fn listener_key() -> String {
    format!(r"{WINSTATIONS}\{}", install::LISTENER_NAME)
}

fn clsid_key() -> String {
    format!(r"SOFTWARE\Classes\CLSID\{}", install::PROVIDER_CLSID)
}

/// Install for Windows sessions (the default), on port 3391.
fn sessions_options() -> InstallOptions {
    InstallOptions {
        program: PathBuf::from(PROGRAM_DIR).join("rmstsc-server.exe"),
        data_dir: PathBuf::from(DATA_DIR),
        service_args: vec!["--port".into(), "3391".into()],
        port: 3391,
        udp: true,
        firewall: false,
        any_network: false,
        allow_ctrl_alt_del: false,
        display_dir: PathBuf::from(r"C:\ProgramData\IronRDPDisplay"),
        restart_termservice: false,
        trust_driver_certificate: false,
    }
}

fn uninstall_everything() -> UninstallOptions {
    UninstallOptions { data_dir: PathBuf::from(DATA_DIR), firewall: true, remove_data: true, restart_termservice: false }
}

fn certificate_path() -> PathBuf {
    PathBuf::from(PROGRAM_DIR).join(install::DRIVER_DIR).join(install::DRIVER_CERTIFICATE)
}

/// A self-signed certificate with these extended key usages; its DER and PEM.
fn certificate(usages: Vec<rcgen::ExtendedKeyUsagePurpose>) -> (Vec<u8>, String) {
    let mut params = rcgen::CertificateParams::new(Vec::new()).unwrap();
    params.distinguished_name.push(rcgen::DnType::CommonName, "rmstsc driver test");
    params.extended_key_usages = usages;
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = params.self_signed(&key).unwrap();
    (certificate.der().to_vec(), certificate.pem())
}

fn code_signing_certificate() -> (Vec<u8>, String) {
    certificate(vec![rcgen::ExtendedKeyUsagePurpose::CodeSigning])
}

fn thumbprint(der: &[u8]) -> [u8; 20] {
    use sha1::Digest as _;
    sha1::Sha1::digest(der).into()
}

#[test]
fn install_refuses_the_built_in_listeners_and_their_ports() {
    for name in ["RDP-Tcp", "rdp-tcp", "Console", "CONSOLE", "", r"WinStations\RMSTSC-Tcp"] {
        assert!(install::check_listener_name(name).is_err(), "{name:?} refused");
    }
    install::check_listener_name(install::LISTENER_NAME).unwrap();

    let refused = |machine: &mut FakeMachine, options: &InstallOptions, says: &str| {
        let before = machine.snapshot();
        let error = format!("{:#}", install::install(machine, options).unwrap_err());
        assert!(error.contains(says), "{says:?} in {error}");
        assert_eq!(machine.snapshot(), before, "nothing changed: {error}");
    };
    // Windows' own port, and another listener's.
    refused(&mut FakeMachine::windows(), &InstallOptions { port: 3389, ..sessions_options() }, "3389");
    let mut machine = FakeMachine::windows();
    machine.put_key(&format!(r"{WINSTATIONS}\Other-Tcp"), &[("PortNumber", RegistryValue::Dword(3391))]);
    refused(&mut machine, &sessions_options(), "Other-Tcp");
    // Our listener or our class there already (made by something else, or left over).
    let mut machine = FakeMachine::windows();
    machine.put_key(&listener_key(), &[("PortNumber", RegistryValue::Dword(4000))]);
    refused(&mut machine, &InstallOptions { port: 4001, ..sessions_options() }, "exists already");
    let mut machine = FakeMachine::windows();
    machine.put_key(&clsid_key(), &[]);
    refused(&mut machine, &sessions_options(), "exists already");
    // The driver package in the store already: not ours to remove later.
    let mut machine = FakeMachine::windows();
    machine.drivers.insert("oem9.inf".into(), "ironrdpidd.inf".into());
    refused(&mut machine, &sessions_options(), "oem9.inf");
    // A missing file is named.
    for missing in [PathBuf::from(PROGRAM_DIR).join(install::PROVIDER_DLL), PathBuf::from(PROGRAM_DIR).join(install::DRIVER_DIR).join("IronRdpIdd.cat")] {
        let mut machine = FakeMachine::windows();
        machine.files.remove(&missing);
        refused(&mut machine, &sessions_options(), &missing.display().to_string());
    }
    // A record of an earlier install that uninstall did not finish.
    let mut machine = FakeMachine::windows();
    machine.dirs.insert(PathBuf::from(DATA_DIR));
    machine.write_file(&PathBuf::from(DATA_DIR).join(install::SESSIONS_RECORD), "left over").unwrap();
    refused(&mut machine, &sessions_options(), "earlier install");
}

#[test]
fn install_adds_the_windows_sessions_parts() {
    let mut machine = FakeMachine::windows();
    let done = install::install(&mut machine, &sessions_options()).unwrap();
    // The class points at the provider beside the program, where it stays.
    let dll = PathBuf::from(PROGRAM_DIR).join(install::PROVIDER_DLL).display().to_string();
    let class = machine.tree(&clsid_key());
    assert_eq!(class.value(""), Some(&RegistryValue::String("IronRDP WTS Protocol Manager".into())));
    let server = class.subkey("InprocServer32").unwrap();
    assert_eq!(server.value(""), Some(&RegistryValue::String(dll)));
    assert_eq!(server.value("ThreadingModel"), Some(&RegistryValue::String("Both".into())));
    // The listener: RDP-Tcp's values and subkeys, ours on top.
    let rdp = machine.tree(&format!(r"{WINSTATIONS}\RDP-Tcp"));
    let listener = machine.tree(&listener_key());
    for (name, value) in [
        ("LoadableProtocol_Object", RegistryValue::String(install::PROVIDER_CLSID.into())),
        ("PortNumber", RegistryValue::Dword(3391)),
        ("PdClass", RegistryValue::Dword(0)),
        ("PdDLL", RegistryValue::String(String::new())),
        ("PdName", RegistryValue::String(String::new())),
        ("PdFlag", RegistryValue::Dword(0)),
        ("fEnableWinStation", RegistryValue::Dword(1)),
    ] {
        assert_eq!(listener.value(name), Some(&value), "{name}");
    }
    for name in ["PdClass1", "Security", "WebSocketListenerPort"] {
        assert_eq!(listener.value(name), rdp.value(name), "{name} copied");
    }
    assert_eq!(listener.values.len(), rdp.values.len());
    assert_eq!(listener.subkeys, rdp.subkeys, "subkeys copied");
    assert_eq!(rdp.value("PortNumber"), Some(&RegistryValue::Dword(3389)), "Windows' own listener untouched");
    // The display directory, the driver package, and the record that names them.
    assert!(machine.display_dirs.contains(Path::new(r"C:\ProgramData\IronRDPDisplay")));
    assert_eq!(machine.driver_packages("ironrdpidd.inf").unwrap(), ["oem11.inf"]);
    let record = install::SessionsRecord::parse(&machine.contents[&PathBuf::from(DATA_DIR).join(install::SESSIONS_RECORD)]).unwrap();
    assert_eq!(record.listener.as_deref(), Some(install::LISTENER_NAME));
    assert_eq!(record.clsid.as_deref(), Some(install::PROVIDER_CLSID));
    assert_eq!(record.display_dir, Some((PathBuf::from(r"C:\ProgramData\IronRDPDisplay"), true)));
    assert_eq!(record.driver, Some(("ironrdpidd.inf".into(), Some("oem11.inf".into()))));
    assert_eq!(record.certificate, None, "no certificate without the flag");
    assert_eq!(install::SessionsRecord::parse(&record.to_text()).unwrap(), record, "the record reads back");
    // Not restarted unless asked.
    assert_eq!(machine.termservice_restarts, 0);
    assert!(done.iter().any(|l| l.contains("oem11.inf")), "{done:?}");

    let mut machine = FakeMachine::windows();
    let done = install::install(&mut machine, &InstallOptions { restart_termservice: true, ..sessions_options() }).unwrap();
    assert_eq!(machine.termservice_restarts, 1);
    assert!(done.last().unwrap().contains("restarted TermService"), "{done:?}");
}

#[test]
fn uninstall_restores_what_install_changed_and_touches_nothing_else() {
    let mut machine = FakeMachine::windows();
    let before = machine.snapshot();
    install::install(&mut machine, &InstallOptions { firewall: true, ..sessions_options() }).unwrap();
    // A session made a device on the driver, and the service its files.
    machine.devices.insert(r"SWD\REMOTEDISPLAYENUM\IRONRDPIDD&SESSIONID_0002".into());
    machine.files.insert(PathBuf::from(DATA_DIR).join("service.log"));
    let done = install::uninstall(&mut machine, &uninstall_everything()).unwrap();
    assert_eq!(machine.snapshot(), before, "the machine as it was: {done:?}");
    assert!(done.iter().any(|l| l.contains("keeps the provider loaded until it next restarts")), "{done:?}");
    assert_eq!(machine.termservice_restarts, 0, "not restarted unless asked");

    // A display directory that was there before stays.
    let mut machine = FakeMachine::windows();
    machine.dirs.insert(PathBuf::from(r"C:\ProgramData\IronRDPDisplay"));
    let before = machine.snapshot();
    install::install(&mut machine, &sessions_options()).unwrap();
    assert!(machine.display_dirs.is_empty(), "its access list is left alone");
    install::uninstall(&mut machine, &uninstall_everything()).unwrap();
    assert_eq!(machine.snapshot(), before);

    // A driver package a session still uses: reported, the rest removed, the record kept with the
    // driver; after TermService restarted, uninstall again finishes.
    let mut machine = FakeMachine::windows();
    let before = machine.snapshot();
    install::install(&mut machine, &sessions_options()).unwrap();
    machine.refuse_driver_removal = true;
    let done = install::uninstall(&mut machine, &uninstall_everything()).unwrap();
    assert!(done.iter().any(|l| l.starts_with("could NOT remove the display driver package")), "{done:?}");
    assert!(!machine.registry.contains_key(&listener_key()) && !machine.registry.contains_key(&clsid_key()), "the rest is gone");
    let record = install::SessionsRecord::parse(&machine.contents[&PathBuf::from(DATA_DIR).join(install::SESSIONS_RECORD)]).unwrap();
    assert_eq!(record, install::SessionsRecord { driver: Some(("ironrdpidd.inf".into(), Some("oem11.inf".into()))), ..Default::default() });
    machine.refuse_driver_removal = false;
    let done = install::uninstall(&mut machine, &UninstallOptions { restart_termservice: true, ..uninstall_everything() }).unwrap();
    assert_eq!(machine.termservice_restarts, 1);
    assert_eq!(machine.snapshot(), before, "{done:?}");

    // A listener that no longer loads our provider is not removed.
    let mut machine = FakeMachine::windows();
    install::install(&mut machine, &sessions_options()).unwrap();
    machine.registry.get_mut(&listener_key()).unwrap().insert("LoadableProtocol_Object".into(), RegistryValue::String("{other}".into()));
    let done = install::uninstall(&mut machine, &uninstall_everything()).unwrap();
    assert!(machine.registry.contains_key(&listener_key()), "{done:?}");
    assert!(done.iter().any(|l| l.contains("not ours")), "{done:?}");
}

#[test]
fn recover_removes_only_the_listener_registration() {
    let mut machine = FakeMachine::windows();
    install::install(&mut machine, &sessions_options()).unwrap();
    let installed = machine.snapshot();
    let done = install::recover(&mut machine, false).unwrap();
    let mut expected = installed.clone();
    expected.registry.retain(|key, _| !key.starts_with(&listener_key()));
    assert_eq!(machine.snapshot(), expected, "only the listener (with its subkeys) is gone");
    assert!(machine.registry.contains_key(&format!(r"{WINSTATIONS}\RDP-Tcp")));
    assert!(done.iter().any(|l| l.contains("TermService must be restarted")), "{done:?}");
    assert_eq!(machine.termservice_restarts, 0);

    // Again: nothing there; with the flag, TermService is restarted.
    let done = install::recover(&mut machine, true).unwrap();
    assert!(done[0].contains("already gone"), "{done:?}");
    assert_eq!(machine.termservice_restarts, 1);
    assert_eq!(machine.snapshot(), expected);

    // A listener of that name that does not load our provider is left alone; needs no service
    // and no record.
    let mut machine = FakeMachine::windows();
    machine.put_key(&listener_key(), &[("LoadableProtocol_Object", RegistryValue::String("{5828227c-20cf-4408-b73f-73ab70b8849f}".into()))]);
    let before = machine.snapshot();
    let done = install::recover(&mut machine, false).unwrap();
    assert_eq!(machine.snapshot(), before, "{done:?}");

    // The rest is still removed by uninstall afterwards.
    let mut machine = FakeMachine::windows();
    let before = machine.snapshot();
    install::install(&mut machine, &sessions_options()).unwrap();
    install::recover(&mut machine, false).unwrap();
    install::uninstall(&mut machine, &uninstall_everything()).unwrap();
    assert_eq!(machine.snapshot(), before);
}

#[test]
fn nothing_is_changed_when_the_backup_cannot_be_written() {
    let mut machine = FakeMachine::windows();
    machine.refuse_write = Some(PathBuf::from(DATA_DIR).join(install::SESSIONS_RECORD));
    let before = machine.snapshot();
    let error = format!("{:#}", install::install(&mut machine, &sessions_options()).unwrap_err());
    assert!(error.contains("nothing was changed"), "{error}");
    assert_eq!(machine.snapshot(), before, "not even the data directory");
}

#[test]
fn the_listeners_enabling_value_is_written_last() {
    let mut machine = FakeMachine::windows();
    install::install(&mut machine, &sessions_options()).unwrap();
    let listener = listener_key();
    let writes: Vec<&(String, String, RegistryValue)> = machine.registry_writes.iter().filter(|(key, ..)| key.starts_with(&listener)).collect();
    let enable = |w: &(String, String, RegistryValue)| w.0 == listener && w.1 == "fEnableWinStation";
    assert_eq!(writes.first().map(|w| (enable(w), &w.2)), Some((true, &RegistryValue::Dword(0))), "created disabled");
    assert_eq!(writes.last().map(|w| (enable(w), &w.2)), Some((true, &RegistryValue::Dword(1))), "enabled last");
    assert_eq!(writes.iter().filter(|w| enable(w)).count(), 2, "enabled once");
    // Our provider, port and Pd* values are in place before anything copied from RDP-Tcp.
    let position = |name: &str| writes.iter().position(|w| w.0 == listener && w.1 == name).unwrap();
    for ours in ["LoadableProtocol_Object", "PortNumber", "PdClass", "PdDLL", "PdName", "PdFlag"] {
        assert!(position(ours) < position("PdClass1") && position(ours) < position("Security"), "{ours}");
        assert_eq!(writes.iter().filter(|w| w.0 == listener && w.1 == ours).count(), 1, "{ours} written once, ours");
    }
    // The listener key is the last thing install writes.
    assert!(machine.registry_writes.last().is_some_and(enable));
}

#[test]
fn the_console_switch_installs_none_of_the_windows_sessions_parts() {
    let mut machine = FakeMachine::windows();
    machine.bytes.insert(certificate_path(), code_signing_certificate().0);
    let before = machine.snapshot();
    let console = InstallOptions { service_args: vec!["--port".into(), "3391".into(), "--dev-console-session".into()], ..sessions_options() };
    assert!(!install::serves_windows_sessions(&console) && install::serves_windows_sessions(&sessions_options()));
    install::install(&mut machine, &InstallOptions { restart_termservice: true, ..console.clone() }).unwrap();
    let after = machine.snapshot();
    assert_eq!((&after.registry, &after.drivers, &after.devices, &after.cert_stores), (&before.registry, &before.drivers, &before.devices, &before.cert_stores));
    assert!(after.display_dirs.is_empty() && !after.files.contains(&PathBuf::from(DATA_DIR).join(install::SESSIONS_RECORD)));
    assert_eq!(machine.termservice_restarts, 0, "nothing for TermService to load");
    // Trusting the certificate with nothing to trust it for: refused.
    let mut machine = FakeMachine::windows();
    let before = machine.snapshot();
    let error = format!("{:#}", install::install(&mut machine, &InstallOptions { trust_driver_certificate: true, ..console }).unwrap_err());
    assert!(error.contains("nothing to trust"), "{error}");
    assert_eq!(machine.snapshot(), before);
}

#[test]
fn a_step_that_fails_undoes_the_steps_before_it() {
    let data = PathBuf::from(DATA_DIR);
    let with_data_dir = |machine: &FakeMachine| {
        let mut expected = machine.snapshot();
        expected.dirs.insert(data.clone());
        expected.private_dirs.insert(data.clone());
        expected
    };
    // pnputil refuses the package: its words are reported, and the class, the directory, the
    // rules, the service and the record go again (the data directory stays).
    let mut machine = FakeMachine { refuse_driver: true, ..FakeMachine::windows() };
    let expected = with_data_dir(&machine);
    let error = format!("{:#}", install::install(&mut machine, &InstallOptions { firewall: true, ..sessions_options() }).unwrap_err());
    assert!(error.contains("digital signature"), "pnputil's output: {error}");
    for removed in ["the service rmstsc-server", "rmstsc-server-TCP-In", "IronRDPDisplay", "CLSID", install::SESSIONS_RECORD] {
        assert!(error.contains(removed), "{removed} in {error}");
    }
    assert_eq!(machine.snapshot(), expected);
    // The listener refused: the driver package goes again too.
    let mut machine = FakeMachine { refuse_key: Some(listener_key()), ..FakeMachine::windows() };
    let expected = with_data_dir(&machine);
    let error = format!("{:#}", install::install(&mut machine, &sessions_options()).unwrap_err());
    assert!(error.contains("the driver package oem11.inf"), "{error}");
    assert_eq!(machine.snapshot(), expected);
}

#[test]
fn trusting_the_driver_certificate_adds_it_to_both_stores_and_uninstall_removes_it() {
    let (der, pem) = code_signing_certificate();
    let sha1 = thumbprint(&der);
    for file in [der.clone(), pem.into_bytes()] {
        let mut machine = FakeMachine::windows();
        machine.bytes.insert(certificate_path(), file);
        let before = machine.snapshot();
        let done = install::install(&mut machine, &InstallOptions { trust_driver_certificate: true, ..sessions_options() }).unwrap();
        for store in install::CERTIFICATE_STORES {
            assert!(machine.cert_stores[store].contains(&sha1), "{store}");
        }
        assert!(done.iter().any(|l| l.contains("accepts any driver or program signed")), "{done:?}");
        let record = install::SessionsRecord::parse(&machine.contents[&PathBuf::from(DATA_DIR).join(install::SESSIONS_RECORD)]).unwrap();
        assert_eq!(record.certificate, Some((sha1, vec![("Root".into(), true), ("TrustedPublisher".into(), true)])));
        install::uninstall(&mut machine, &uninstall_everything()).unwrap();
        assert_eq!(machine.snapshot(), before, "removed from both stores");
    }
}

#[test]
fn a_store_that_had_the_certificate_keeps_it() {
    let (der, _) = code_signing_certificate();
    let sha1 = thumbprint(&der);
    let mut machine = FakeMachine::windows();
    machine.bytes.insert(certificate_path(), der);
    machine.cert_stores.get_mut("Root").unwrap().insert(sha1);
    let before = machine.snapshot();
    install::install(&mut machine, &InstallOptions { trust_driver_certificate: true, ..sessions_options() }).unwrap();
    let record = install::SessionsRecord::parse(&machine.contents[&PathBuf::from(DATA_DIR).join(install::SESSIONS_RECORD)]).unwrap();
    assert_eq!(record.certificate, Some((sha1, vec![("Root".into(), false), ("TrustedPublisher".into(), true)])));
    install::uninstall(&mut machine, &uninstall_everything()).unwrap();
    assert!(machine.cert_stores["Root"].contains(&sha1), "left where it was before");
    assert_eq!(machine.snapshot(), before);

    // While the driver package cannot be removed, the certificate stays trusted too.
    let mut machine = FakeMachine::windows();
    machine.bytes.insert(certificate_path(), code_signing_certificate().0);
    install::install(&mut machine, &InstallOptions { trust_driver_certificate: true, ..sessions_options() }).unwrap();
    machine.refuse_driver_removal = true;
    install::uninstall(&mut machine, &uninstall_everything()).unwrap();
    let record = install::SessionsRecord::parse(&machine.contents[&PathBuf::from(DATA_DIR).join(install::SESSIONS_RECORD)]).unwrap();
    assert!(record.driver.is_some() && record.certificate.is_some(), "{record:?}");
}

#[test]
fn a_certificate_not_limited_to_code_signing_or_missing_is_refused() {
    use rcgen::ExtendedKeyUsagePurpose::{Any, CodeSigning, ServerAuth};
    let strings = |oids: &[&str]| oids.iter().map(|o| (*o).to_owned()).collect::<Vec<_>>();
    install::check_code_signing_only(Some(&strings(&[install::CODE_SIGNING]))).unwrap();
    assert!(install::check_code_signing_only(None).is_err(), "no limit at all");
    assert!(install::check_code_signing_only(Some(&strings(&[install::CODE_SIGNING, install::SERVER_AUTHENTICATION]))).is_err());
    assert!(install::check_code_signing_only(Some(&strings(&["1.3.6.1.5.5.7.3.2"]))).is_err(), "client authentication only");

    for (usages, says) in [(vec![], "no extended key usage"), (vec![ServerAuth], "server authentication"), (vec![CodeSigning, ServerAuth], "server authentication"), (vec![CodeSigning, Any], "any key usage")] {
        let mut machine = FakeMachine::windows();
        machine.bytes.insert(certificate_path(), certificate(usages).0);
        let before = machine.snapshot();
        let error = format!("{:#}", install::install(&mut machine, &InstallOptions { trust_driver_certificate: true, ..sessions_options() }).unwrap_err());
        assert!(error.contains(says) && error.contains("could pose as any website"), "{error}");
        assert_eq!(machine.snapshot(), before, "nothing changed");
    }
    // Missing, or not a certificate.
    for file in [None, Some(b"not a certificate".to_vec())] {
        let mut machine = FakeMachine::windows();
        if let Some(file) = file {
            machine.bytes.insert(certificate_path(), file);
        }
        let before = machine.snapshot();
        let error = format!("{:#}", install::install(&mut machine, &InstallOptions { trust_driver_certificate: true, ..sessions_options() }).unwrap_err());
        assert!(error.contains(install::DRIVER_CERTIFICATE), "{error}");
        assert_eq!(machine.snapshot(), before, "nothing changed");
    }
}

#[test]
fn without_the_flag_no_certificate_is_touched() {
    let mut machine = FakeMachine::windows();
    machine.bytes.insert(certificate_path(), code_signing_certificate().0);
    let stores = machine.cert_stores.clone();
    install::install(&mut machine, &sessions_options()).unwrap();
    assert_eq!(machine.cert_stores, stores);
    install::uninstall(&mut machine, &uninstall_everything()).unwrap();
    assert_eq!(machine.cert_stores, stores);
}

#[test]
fn a_failure_after_the_certificate_was_added_removes_it_again() {
    let (der, _) = code_signing_certificate();
    let mut machine = FakeMachine { refuse_driver: true, ..FakeMachine::windows() };
    machine.bytes.insert(certificate_path(), der);
    let stores = machine.cert_stores.clone();
    let error = format!("{:#}", install::install(&mut machine, &InstallOptions { trust_driver_certificate: true, ..sessions_options() }).unwrap_err());
    assert!(error.contains("certificate from Root") && error.contains("certificate from TrustedPublisher"), "{error}");
    assert_eq!(machine.cert_stores, stores);
}

/// The service manager as the loop sees it: controls the test sends, and what was reported.
pub(crate) struct FakeHost {
    controls: Mutex<std::sync::mpsc::Receiver<Control>>,
    pub(crate) reports: Mutex<Vec<&'static str>>,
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

pub(crate) fn fake_host() -> (Arc<FakeHost>, std::sync::mpsc::Sender<Control>) {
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
        std::thread::spawn(move || run(&options, ServiceParts { serve: Serve::Nothing, launcher, attention: None }, &*host))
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
        std::thread::spawn(move || run(&options, ServiceParts { serve: Serve::SessionOf(sessions), launcher, attention: None }, &*host))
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

    /// The real `agent --user` subcommand, started by the real launcher as the user logged on at
    /// the console, over a pipe that admits SYSTEM and that user only: the pipe's ends check each
    /// other, a clipboard share starts and stops on it (nothing is read from or put on the
    /// user's clipboard: no session drives it), a sound capture opens and gives packets (or says
    /// why not), and the agent ends with the link's goodbye.
    #[test]
    #[ignore = "needs SYSTEM in session 0, a user at the console and rmstsc-server.exe beside the test binary: run by `just system-test` on nuck10"]
    fn the_user_agent_started_as_the_console_user_shares_the_clipboard_and_captures_the_sound() {
        use crate::{ClipboardAccess as _, SoundAccess as _};
        assert_eq!(current_session_id().expect("this session"), 0, "run as SYSTEM in session 0 (just system-test)");
        assert_eq!(Sid::current_user().expect("this account"), Sid::local_system(), "run as SYSTEM");
        let console = console_session_id().expect("asked").expect("a session at the console");
        let user = rmstsc_platform::session::session_info(console).expect("the console session").user.expect("a user logged on at the console");
        let dir = std::env::current_exe().expect("the test binary").parent().expect("a folder").to_path_buf();
        let program = dir.join("rmstsc-server.exe");
        assert!(program.is_file(), "{} is missing (just system-test copies it)", program.display());

        let launcher = PipeLauncher::new(&program, None);
        let started = launcher.start_user(console, &user.sid).expect("the user agent started as the console's user and linked");
        let mut process = started.process;
        println!("user agent {} started in session {console} as {} and linked", process.id(), user.name);
        let link = crate::link::UserAgentLink::new();
        link.attach(started.streams, user.sid.clone()).expect("the hello");
        let client = crate::link::tests::ClientEnd::default();
        let share = link.clipboard().share(Box::new(client.clone())).expect("a share");
        std::thread::sleep(Duration::from_millis(500));
        assert!(link.is_linked(), "the agent kept its link while sharing the clipboard");
        drop(share);
        match link.sound().open() {
            Ok(mut source) => {
                println!("the user agent captures the sound: {:?}", source.format());
                let (started, mut packets, mut nothing) = (Instant::now(), 0, 0);
                while started.elapsed() < Duration::from_secs(1) {
                    match source.next(Duration::from_millis(50)) {
                        Ok(rmstsc_platform::sound::LoopbackEvent::Audio(_)) => packets += 1,
                        Ok(_) => nothing += 1,
                        Err(e) => panic!("the capture ended: {e}"),
                    }
                }
                println!("in 1 s: {packets} packets, {nothing} waits without one (silence sends none)");
            }
            Err(e) => println!("SKIPPED (sound): the user agent cannot capture the sound: {e}"),
        }
        assert!(link.detach());
        assert!(process.wait(Duration::from_secs(10)), "the user agent ended after the goodbye");
        assert!(client.got().is_empty(), "nothing was offered to a client that never came up");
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
pub(crate) struct ServiceServer {
    pub(crate) addr: std::net::SocketAddr,
    pub(crate) sha256: [u8; 32],
    pub(crate) stats: Arc<crate::ServerStats>,
    /// The QUIC endpoint, when the own transport is on.
    pub(crate) quic: Option<std::net::SocketAddr>,
    /// The server's open connections, to reach one of them from a test.
    pub(crate) connections: Arc<crate::liveness::Connections>,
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
    let authentication = Authentication::SessionAccountForTests {
        accounts: vec![creds("alice"), creds("bob")],
        sids: vec![("alice".into(), sid(1)), ("bob".into(), sid(2))],
        allowed: service.clone(),
    };
    spawn_server_with(service, name, authentication)
}

/// As [`spawn_service_server`], with the logon checked by `authentication`.
pub(crate) fn spawn_server_with(service: &Arc<SessionService>, name: &str, authentication: Authentication) -> ServiceServer {
    spawn_server_configured(service, name, authentication, |_| {}, |_| {})
}

/// As [`spawn_server_with`], with the service's options changed by `options` (the own transport
/// on, QUIC on any port when `options.own_transport` is set) and then the server's configuration
/// by `config`.
pub(crate) fn spawn_server_configured(
    service: &Arc<SessionService>,
    name: &str,
    authentication: Authentication,
    options_tweak: impl FnOnce(&mut ServiceOptions),
    config_tweak: impl FnOnce(&mut ServerConfig),
) -> ServiceServer {
    let dir = std::env::temp_dir().join(format!("rmstsc-service-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut options = ServiceOptions::new(dir.clone());
    options.port = 0;
    options.addresses = vec![std::net::IpAddr::from([127, 0, 0, 1])];
    options.h264 = false;
    options.udp = false;
    options.quic_port = Some(0);
    options_tweak(&mut options);
    let mut config = service.server_config(&options);
    config.authentication = authentication;
    config_tweak(&mut config);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let service = service.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async move {
            let server = crate::Server::bind(config).await.unwrap();
            service.attach(&server);
            ready_tx.send((server.local_addrs()[0], server.certificate_sha256(), server.stats(), server.quic_addrs().first().copied(), server.session_ender().connections)).unwrap();
            tokio::select! {
                result = server.run() => result.unwrap(),
                _ = shutdown_rx => {}
            }
        });
    });
    let (addr, sha256, stats, quic, connections) = ready_rx.recv().unwrap();
    ServiceServer { addr, sha256, stats, quic, connections, dir, shutdown: Some(shutdown) }
}

/// Our client (the supervisor, which resumes with the cookie on its own after a drop), pinning
/// the server's certificate.
pub(crate) fn start_client(addr: std::net::SocketAddr, user: &str, pin: [u8; 32]) -> (tokio::sync::mpsc::Receiver<rmstsc_session::SessionEvent>, tokio_util::sync::CancellationToken) {
    start_client_with(addr, user, pin, None)
}

/// As [`start_client`], with a sound handler that takes the server's audio.
fn start_client_with(
    addr: std::net::SocketAddr,
    user: &str,
    pin: [u8; 32],
    sound: Option<rmstsc_session::SoundHandlerFactory>,
) -> (tokio::sync::mpsc::Receiver<rmstsc_session::SessionEvent>, tokio_util::sync::CancellationToken) {
    start_client_as(addr, user, "right", pin, sound)
}

/// As [`start_client_with`], with the password `password`.
pub(crate) fn start_client_as(
    addr: std::net::SocketAddr,
    user: &str,
    password: &str,
    pin: [u8; 32],
    sound: Option<rmstsc_session::SoundHandlerFactory>,
) -> (tokio::sync::mpsc::Receiver<rmstsc_session::SessionEvent>, tokio_util::sync::CancellationToken) {
    let target = rmstsc_session::Target {
        host: addr.ip().to_string(),
        port: addr.port(),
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
        h264: false,
        decode: rmstsc_session::H264Decode::Cpu,
        graphics: None,
        own_transport: None,
    };
    let engine = match sound {
        Some(handler) => rmstsc_session::IronRdpEngine::new_with_sound_handler(&target, handler).unwrap(),
        None => rmstsc_session::IronRdpEngine::new(&target).unwrap(),
    };
    let (tx, rx) = tokio::sync::mpsc::channel(256);
    let close = tokio_util::sync::CancellationToken::new();
    let controller = rmstsc_resilience::ReconnectController::new(rmstsc_resilience::Backoff::default(), rmstsc_resilience::Limits::default());
    tokio::spawn(rmstsc_session::Supervisor::new(engine, controller).run(tx, close.clone()));
    (rx, close)
}

pub(crate) async fn wait_for_event(rx: &mut tokio::sync::mpsc::Receiver<rmstsc_session::SessionEvent>, what: impl Fn(&rmstsc_session::SessionEvent) -> bool) {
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

// ---- The user agent (plan 6 task 8) ---------------------------------------------------------------

/// The client's connection, as the server's clipboard channel makes it: a share of the user
/// agent's clipboard, its backend brought up as the channel does.
pub(crate) fn client_share(service: &SessionService, client: &ClientEnd) -> (Box<dyn crate::ClipboardShare>, Box<dyn ironrdp_cliprdr::backend::CliprdrBackend>) {
    use crate::ClipboardAccess as _;
    let share = service.user_agent().clipboard().share(Box::new(client.clone())).unwrap();
    let mut backend = share.backend();
    backend.on_process_negotiated_capabilities(CLIPBOARD_CAPABILITIES);
    backend.on_ready();
    (share, backend)
}

/// Long enough for the service to have started a user agent if it were going to.
const SETTLE: Duration = Duration::from_millis(1500);

#[test]
fn no_user_agent_runs_before_a_logon_or_without_a_client() {
    use crate::SoundAccess as _;
    // The logon screen: nobody is logged on in the served session.
    let sessions = FakeSessions::serving(2, None);
    let launcher = FakeLauncher::new();
    let service = SessionService::new(sessions.clone(), launcher.clone());
    service.set_session_ender(|| true);

    // A client's connection at the logon screen: no user agent, so no clipboard and no sound.
    let client = ClientEnd::default();
    let (share, _backend) = client_share(&service, &client);
    service.check_sessions();
    std::thread::sleep(SETTLE);
    assert!(launcher.user_starts().is_empty(), "no user agent before a logon");
    assert!(service.user_agent().sound().open().is_err(), "no sound before a logon");
    drop(share);

    // Alice logs on at the console, but no client has logged on: none either.
    sessions.set(2, Some(alice()));
    service.check_sessions();
    std::thread::sleep(SETTLE);
    assert!(launcher.user_starts().is_empty(), "no user agent without a client");

    // The client logs on as alice and its connection's channel comes: a user agent as alice, in
    // her session.
    service.accepted(&alice().sid);
    std::thread::sleep(SETTLE);
    assert!(launcher.user_starts().is_empty(), "a logon alone, without the connection's channel, starts none");
    let (share, _backend) = client_share(&service, &client);
    wait_until("a user agent starts as alice in session 2", Duration::from_secs(5), || {
        launcher.user_starts() == vec![(2, alice().sid)] && service.user_agent_linked()
    });
    wait_until("the agent shares alice's clipboard", Duration::from_secs(5), || launcher.user_clipboard.told(0, &Clip::Ready));
    assert!(service.user_agent().sound().open().is_ok(), "her sound can be captured");

    // The client goes: the user agent ends with the link's goodbye (not by force).
    drop(share);
    wait_until("the user agent ends when the client goes", Duration::from_secs(5), || launcher.user_done(0) && !service.user_agent_linked());
    assert!(!launcher.user_killed(0));
    std::thread::sleep(SETTLE);
    assert_eq!(launcher.user_starts().len(), 1, "none while no client is connected");

    // The client comes back: a new one. Alice logs off: it ends, and none at the logon screen.
    let (share, _backend) = client_share(&service, &client);
    wait_until("a new user agent for the client's return", Duration::from_secs(5), || launcher.user_starts().len() == 2 && service.user_agent_linked());
    sessions.set(2, None);
    service.check_sessions();
    wait_until("the user agent ends at logoff", Duration::from_secs(5), || launcher.user_done(1) && !service.user_agent_linked());
    std::thread::sleep(SETTLE);
    assert_eq!(launcher.user_starts().len(), 2, "none at the logon screen");
    assert!(service.user_agent().sound().open().is_err());

    // The served session changes while alice stays logged on: the agent moves with it.
    sessions.set(2, Some(alice()));
    service.check_sessions();
    service.accepted(&alice().sid);
    wait_until("a user agent for alice again", Duration::from_secs(5), || launcher.user_starts().len() == 3 && service.user_agent_linked());
    sessions.set(4, Some(alice()));
    service.check_sessions();
    wait_until("the user agent moves to session 4", Duration::from_secs(5), || {
        launcher.user_starts().last() == Some(&(4, alice().sid)) && launcher.user_done(2) && service.user_agent_linked()
    });

    // The service stops: the user agent ends, and no other starts.
    service.stop(AGENT_GRACE);
    assert!(!service.user_agent_linked());
    let started = launcher.user_starts().len();
    wait_until("the last user agent ended", Duration::from_secs(5), || launcher.user_done(started - 1));
    std::thread::sleep(SETTLE);
    assert_eq!(launcher.user_starts().len(), started, "none after the stop");
    drop(share);
}

#[test]
fn nothing_of_one_users_clipboard_reaches_the_next_user() {
    use ironrdp_cliprdr::backend::ClipboardMessage;
    use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId};
    const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
    const IMAGE: ClipboardFormatId = ClipboardFormatId::CF_DIB;
    let request = |stream| FileContentsRequest { stream_id: stream, index: 0, flags: FileContentsFlags::RANGE, position: 0, requested_size: 64, data_id: Some(1) };

    let sessions = FakeSessions::serving(2, Some(alice()));
    let launcher = FakeLauncher::new();
    let service = SessionService::new(sessions.clone(), launcher.clone());
    service.set_session_ender(|| true);
    let clipboard = &launcher.user_clipboard;

    // One client connection for the whole test: its share stays while users log off and on.
    let client = ClientEnd::default();
    let (_share, mut backend) = client_share(&service, &client);
    service.accepted(&alice().sid);
    wait_until("alice's user agent shares her clipboard", Duration::from_secs(5), || clipboard.told(0, &Clip::Ready));

    // Alice copies text and files; the client offers an image, which alice pastes (the client's
    // answer is still to come); the client locks alice's files, asks for a file's contents and
    // for her text (alice's answers are still to come).
    clipboard.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]));
    wait_until("alice's offer reaches the client", Duration::from_secs(5), || client.has(&ToClient::Offer(vec![TEXT.0])));
    backend.on_remote_copy(&[ClipboardFormat::new(IMAGE)]);
    wait_until("the client's offer reaches alice", Duration::from_secs(5), || clipboard.told(0, &Clip::RemoteCopy(vec![IMAGE.0])));
    clipboard.send(0, ClipboardMessage::SendInitiatePaste(IMAGE));
    wait_until("alice's paste reaches the client", Duration::from_secs(5), || client.has(&ToClient::Paste(IMAGE.0)));
    let files = vec![FileDescriptor::new("alice-secret.txt").with_file_size(6)];
    clipboard.send(0, ClipboardMessage::SendInitiateFileCopy(files));
    wait_until("alice's files are offered to the client", Duration::from_secs(5), || client.has(&ToClient::OfferFiles(vec!["alice-secret.txt".into()])));
    backend.on_lock(LockDataId(1));
    backend.on_file_contents_request(request(4));
    backend.on_format_data_request(FormatDataRequest { format: TEXT });
    wait_until("the client's requests reach alice", Duration::from_secs(5), || {
        clipboard.told(0, &Clip::Lock(1)) && clipboard.told(0, &Clip::FileRequest { stream: 4, index: 0 }) && clipboard.told(0, &Clip::DataRequest(TEXT.0))
    });

    // Alice logs off (the logon screen comes).
    let seen = client.got().len();
    sessions.set(2, None);
    service.check_sessions();
    wait_until("alice's user agent ends at logoff", Duration::from_secs(5), || launcher.user_done(0) && !service.user_agent_linked());
    // What the client held of alice's is withdrawn, and its requests to her fail.
    let after: Vec<ToClient> = client.got()[seen..].to_vec();
    assert!(after.contains(&ToClient::Offer(Vec::new())), "alice's offer is withdrawn: {after:?}");
    assert!(after.contains(&ToClient::Data(None)), "the client's paste of her text fails: {after:?}");
    assert!(after.contains(&ToClient::FileResponse { stream: 4, data: None }), "the pending file transfer fails: {after:?}");
    // Her clipboard answering late (from her agent's process, still running) reaches nobody.
    clipboard.send(0, ClipboardMessage::SendFormatData(FormatDataResponse::new_data(b"alice's text".to_vec())));
    clipboard.send(0, ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_data_response(4, b"secret".to_vec())));
    clipboard.send(0, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(IMAGE)]));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(client.got().len(), seen + after.len(), "nothing more of alice's reaches the client: {:?}", client.got());

    // Bob logs on, and his client logs on (the same connection's share).
    sessions.set(2, Some(bob()));
    service.check_sessions();
    service.accepted(&bob().sid);
    wait_until("bob's user agent shares his clipboard", Duration::from_secs(5), || {
        launcher.user_starts() == vec![(2, alice().sid), (2, bob().sid)] && clipboard.started() == 2 && clipboard.told(1, &Clip::Ready)
    });
    // His share starts with an empty offer: the channel's state, not the client's offer to alice.
    // The client's late answer to alice's paste, its unlock of her files and its requests about
    // her offer do not reach bob; those requests fail.
    let seen = client.got().len();
    backend.on_format_data_response(FormatDataResponse::new_data(b"the client's image for alice".to_vec()));
    backend.on_unlock(LockDataId(1));
    backend.on_file_contents_request(request(6));
    backend.on_format_data_request(FormatDataRequest { format: TEXT });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(clipboard.calls(1), vec![Clip::Capabilities(CLIPBOARD_CAPABILITIES.bits()), Clip::Ready], "bob's share heard nothing from alice's time");
    let after: Vec<ToClient> = client.got()[seen..].to_vec();
    assert_eq!(after, vec![ToClient::FileResponse { stream: 6, data: None }, ToClient::Data(None)], "requests about alice's offer fail");

    // Bob's own clipboard works both ways.
    clipboard.send(1, ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat::new(TEXT)]));
    wait_until("bob's offer reaches the client", Duration::from_secs(5), || client.got()[seen..].contains(&ToClient::Offer(vec![TEXT.0])));
    backend.on_format_data_request(FormatDataRequest { format: TEXT });
    wait_until("the client's paste reaches bob", Duration::from_secs(5), || clipboard.told(1, &Clip::DataRequest(TEXT.0)));
    clipboard.send(1, ClipboardMessage::SendFormatData(FormatDataResponse::new_data(b"bob's text".to_vec())));
    wait_until("bob's text reaches the client", Duration::from_secs(5), || client.has(&ToClient::Data(Some(b"bob's text".to_vec()))));
    backend.on_remote_copy(&[ClipboardFormat::new(IMAGE)]);
    wait_until("the client's new offer reaches bob", Duration::from_secs(5), || clipboard.told(1, &Clip::RemoteCopy(vec![IMAGE.0])));
    service.stop(AGENT_GRACE);
}

/// Our client's audio: records the waves (nothing is played).
#[derive(Debug)]
struct Hear {
    formats: Vec<ironrdp_rdpsnd::pdu::AudioFormat>,
    waves: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl ironrdp_rdpsnd::client::RdpsndClientHandler for Hear {
    fn get_flags(&self) -> ironrdp_rdpsnd::pdu::AudioFormatFlags {
        ironrdp_rdpsnd::pdu::AudioFormatFlags::ALIVE
    }
    fn get_formats(&self) -> &[ironrdp_rdpsnd::pdu::AudioFormat] {
        &self.formats
    }
    fn wave(&mut self, _format: &ironrdp_rdpsnd::pdu::AudioFormat, _ts: u32, data: std::borrow::Cow<'_, [u8]>) {
        self.waves.lock().unwrap().push(data.into_owned());
    }
    fn set_volume(&mut self, _volume: ironrdp_rdpsnd::pdu::VolumePdu) {}
    fn set_pitch(&mut self, _pitch: ironrdp_rdpsnd::pdu::PitchPdu) {}
    fn close(&mut self) {}
}

#[tokio::test]
async fn sound_reaches_the_client_through_the_user_agent_and_stops_at_logoff() {
    use rmstsc_session::SessionEvent;
    tokio::time::timeout(Duration::from_secs(90), async {
        let sessions = FakeSessions::serving(2, Some(alice()));
        let launcher = FakeLauncher::new();
        let service = SessionService::new(sessions.clone(), launcher.clone());
        let server = spawn_service_server(&service, "sound");
        let waves: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
        let handler: rmstsc_session::SoundHandlerFactory = {
            let waves = waves.clone();
            let pcm = ironrdp_rdpsnd::pdu::AudioFormat {
                format: ironrdp_rdpsnd::pdu::WaveFormat::PCM,
                n_channels: 2,
                n_samples_per_sec: 48_000,
                n_avg_bytes_per_sec: 48_000 * 4,
                n_block_align: 4,
                bits_per_sample: 16,
                data: None,
            };
            Arc::new(move || Box::new(Hear { formats: vec![pcm.clone()], waves: waves.clone() }))
        };
        let heard_ms = || waves.lock().unwrap().iter().map(Vec::len).sum::<usize>() / (48 * 4);
        let (mut rx, close) = start_client_with(server.addr, "alice", server.sha256, Some(handler));
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Connected)).await;
        tokio::spawn(async move { while rx.recv().await.is_some() {} });

        // What alice's session plays reaches the client, captured by her user agent.
        let deadline = Instant::now() + Duration::from_secs(20);
        while heard_ms() < 300 {
            assert!(Instant::now() < deadline, "no sound reached the client");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(launcher.user_starts(), vec![(2, alice().sid)]);
        let samples: Vec<i16> = waves.lock().unwrap().iter().flat_map(|w| w.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect::<Vec<_>>()).collect();
        assert!(samples.iter().all(|s| *s == 8192), "the user's sound, converted to 16-bit PCM");
        assert_eq!(launcher.user_sound.live.load(Ordering::SeqCst), 1, "one capture runs in the user agent");

        // Alice logs off: the capture stops in her user agent, which ends, and nothing more is
        // heard.
        sessions.set(2, None);
        let checked = service.clone();
        tokio::task::spawn_blocking(move || checked.check_sessions()).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(launcher.user_done(0) && launcher.user_sound.live.load(Ordering::SeqCst) == 0) {
            assert!(Instant::now() < deadline, "the capture did not stop at logoff");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let heard = heard_ms();
        let opened = launcher.user_sound.opened.load(Ordering::SeqCst);
        tokio::time::sleep(SETTLE).await;
        assert_eq!(heard_ms(), heard, "nothing is heard after the logoff");
        assert_eq!(launcher.user_sound.opened.load(Ordering::SeqCst), opened, "no capture at the logon screen");
        assert_eq!(launcher.user_starts().len(), 1, "no user agent at the logon screen");
        close.cancel();
        tokio::task::spawn_blocking(move || service.stop(AGENT_GRACE)).await.unwrap();
    })
    .await
    .expect("test timed out");
}

#[test]
fn malformed_messages_from_the_user_agent_end_its_link_and_nothing_else() {
    use crate::link::protocol::{self, ClipNotice, HEADER, Message, Request, SoundNotice, VERSION, kind};
    let sessions = FakeSessions::serving(2, Some(alice()));
    let launcher = FakeLauncher::new();
    let (raw_tx, raw_rx) = std::sync::mpsc::channel();
    *launcher.raw_user.lock().unwrap() = Some(raw_tx);
    let service = SessionService::new(sessions, launcher.clone());
    service.accepted(&alice().sid);
    let mut session = Session::start(service.screen());
    session.wait("5 frames", true, |s| s.frames() >= 5);
    let client = ClientEnd::default();
    let (_share, _backend) = client_share(&service, &client);

    let header = |len: usize, kind: u8| {
        let mut bytes = Vec::from(u32::try_from(len).unwrap().to_le_bytes());
        bytes.push(kind);
        bytes
    };
    let mut truncated = header(3, kind::CLIP_DATA);
    truncated.extend_from_slice(b"abc");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("truncated", truncated),
        ("oversized", header(protocol::limit(kind::CLIP_PASTE).unwrap() + 1, kind::CLIP_PASTE)),
        ("of an unknown kind", header(0, 77)),
        ("for a share never started", protocol::encode(&Message::ClipToService { share: 99, notice: ClipNotice::InitiatePaste(13) })),
        ("for a capture never opened", protocol::encode(&Message::Sound { stream: 42, notice: SoundNotice::DeviceChanged })),
        ("a request to the service", protocol::encode(&Message::Request { id: 1, request: Request::SoundClose { stream: 1 } })),
        ("a second hello", protocol::encode(&Message::Hello { version: VERSION })),
    ];
    assert!(cases[0].1.len() > HEADER);
    for (n, (case, bytes)) in cases.into_iter().enumerate() {
        // The service starts a user agent; the test speaks for it.
        let (agent, ended) = raw_rx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("{case}: no user agent was started"));
        let Streams { mut reader, mut writer } = agent;
        assert!(matches!(protocol::read_message(&mut *reader), Ok(Message::Hello { version: VERSION })), "{case}: the service's hello");
        protocol::write_message(&mut *writer, &Message::Hello { version: VERSION }).unwrap();
        wait_until(&format!("{case}: the user agent is linked"), Duration::from_secs(5), || service.user_agent_linked());
        let frames = session.frames();

        // The agent's process sends the message and ends.
        ended.store(true, Ordering::SeqCst);
        writer.write_all(&bytes).unwrap();
        wait_until(&format!("{case}: the user agent's link ends"), Duration::from_secs(5), || !service.user_agent_linked());
        assert_eq!(launcher.user_starts().len(), n + 1, "{case}");

        // Nothing else: the client's session and its screen agent go on, its share stays.
        session.wait(&format!("{case}: frames still flow"), true, |s| s.frames() >= frames + 3);
        assert!(session.is_running(), "{case}: the client keeps its session");
        assert_eq!(launcher.starts(), vec![2], "{case}: the screen agent was not replaced");
        assert!(service.agent_linked(), "{case}: the screen agent's link stays");
        assert_eq!(service.user_agent().clients(), 1, "{case}: the client's share stays");
        drop((reader, writer));
    }
    // A new user agent is started for the next one, as after a crash.
    let (agent, _) = raw_rx.recv_timeout(Duration::from_secs(10)).expect("a user agent after the last bad one");
    drop(agent);
    drop(session);
    service.stop(AGENT_GRACE);
}

#[test]
fn a_user_agent_that_dies_is_started_again_and_the_screen_agent_is_unaffected() {
    let sessions = FakeSessions::serving(2, Some(alice()));
    let launcher = FakeLauncher::new();
    let service = SessionService::new(sessions, launcher.clone());
    service.accepted(&alice().sid);
    let mut session = Session::start(service.screen());
    session.wait("5 frames", true, |s| s.frames() >= 5);
    let client = ClientEnd::default();
    let (_share, _backend) = client_share(&service, &client);
    wait_until("a user agent", Duration::from_secs(5), || service.user_agent_linked() && launcher.user_clipboard.told(0, &Clip::Ready));

    launcher.user_crash(0);
    wait_until("a new user agent, its share told the channel's state", Duration::from_secs(5), || {
        launcher.user_starts().len() == 2 && service.user_agent_linked() && launcher.user_clipboard.told(1, &Clip::Ready)
    });
    assert!(!launcher.user_killed(0), "the dead agent was not ended by the service");
    let frames = session.frames();
    session.wait("frames still flow", true, |s| s.frames() >= frames + 3);
    assert_eq!(launcher.starts(), vec![2], "the screen agent was not replaced");
    assert!(session.is_running());
    drop(session);
    service.stop(AGENT_GRACE);
}

#[test]
fn the_user_agents_pipe_admits_system_and_its_user_and_the_service_checks_the_agents_end() {
    assert_eq!(user_agent_pipe_clients(&alice().sid), vec![Sid::local_system(), alice().sid], "SYSTEM and the user, no one else");
    let args: Vec<String> = PipeLauncher::user_agent_args("rmstsc-user-agent-1").iter().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(args[..4], ["agent", "--user", "--pipe", "rmstsc-user-agent-1"]);
    assert_eq!(args[4..], ["--service-pid".to_owned(), std::process::id().to_string()]);
    assert!(!args.iter().any(|a| a == "--log-dir"), "the service's log directory is not the user's to write");
    // The client of the pipe must be the process started, in its session.
    assert!(check_agent_end(10, 2, 10, 2).is_ok());
    assert_eq!(check_agent_end(10, 2, 11, 2).unwrap_err().kind(), io::ErrorKind::PermissionDenied, "another process");
    assert_eq!(check_agent_end(10, 2, 10, 3).unwrap_err().kind(), io::ErrorKind::PermissionDenied, "another session");
}
