//! A standalone RDP server built on `ironrdp-server` (plan 5): TLS with CredSSP, a kept
//! self-signed certificate, the logon rule, the address filter, slowed-down failed logons and the
//! reconnect cookie (task 1); the primary screen sent as bitmap updates, the pointer as pointer
//! updates, and the client's input injected (task 2); H.264 over the client's graphics pipeline,
//! encoded on the CPU, with a sharp pass once areas stop changing (task 3); the clipboard both ways
//! and what the machine plays, while a client is connected (task 5); the UDP side channel for the
//! graphics, the RDP heartbeat, and noticing a client that is gone or stuck (task 6, see
//! `liveness`). A moving test pattern can stand in for the screen.
//!
//! [`Server`] is not `Send` (IronRDP's server is not): run it on a current-thread runtime.
//!
//! The core names no OS: the screen ([`ScreenAccess`]), the input ([`InputSink`]), the clipboard
//! ([`ClipboardAccess`]), the sound ([`SoundAccess`]) and the account check (`auth::SessionLogon`)
//! are interfaces, implemented through `rmstsc-platform`, which holds
//! every OS-specific part (Windows only so far).

pub mod address;
pub mod attention;
pub mod audio;
mod carrier;
mod auth;
mod certificate;
pub mod clipboard;
pub mod gfx;
pub mod h264;
mod hooks;
pub mod input;
pub mod link;
mod listen;
pub(crate) mod outage;
pub mod liveness;
pub mod pattern;
pub mod pointer;
pub mod probe;
pub mod quic;
pub mod rate;
pub mod refine;
pub mod screen;
pub mod screen_copy;
pub mod service;
pub mod sessions;
pub mod sound;
mod stats;
pub mod throttle;

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use ironrdp_server::{ConnectionPolicy, RdpServer, ServerAutoReconnect};
use tracing::{info, warn};

pub use address::AddressPolicy;
pub use auth::{AllowedAccount, Authentication};
pub use clipboard::{ClipboardAccess, ClipboardShare, MachineClipboard};
pub use certificate::{default_data_dir, format_sha256};
pub use ironrdp_server::Credentials;
pub use input::InputSink;
pub use rmstsc_platform::capture::{
    CaptureError, CursorState, CursorVisibility, FrameInfo, OutputInfo, PointerPosition, PointerShape, PointerShapeKind, Rect, Refusal, primary_output as primary_display,
};
pub use rmstsc_platform::inject::{Button, Held, Input, ScreenMap};
pub use rmstsc_platform::power::DisplayState;
pub use rmstsc_platform::sound::{LoopbackEvent, LoopbackFormat, Packet as SoundPacket, SampleType, SoundError};
pub use screen::{ScreenAccess, ScreenSource, SourceEvent};
pub use sound::{SoundAccess, SoundSource};
pub use quic::QuicLimits;
pub use stats::ServerStats;
pub use throttle::ThrottlePolicy;

/// The port the server listens on by default: 3389 belongs to Windows' own Remote Desktop service.
pub const DEFAULT_PORT: u16 = 3390;

/// What the server shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplaySource {
    /// The primary display of the session the server runs in.
    Screen,
    /// A moving test pattern of this size; input is counted, never injected.
    TestPattern { width: u16, height: u16 },
    /// A screen given by the caller (tests: a fake that is unavailable for a while); input is
    /// counted, never injected.
    Injected(InjectedScreen),
}

/// A caller's [`ScreenAccess`] for [`DisplaySource::Injected`].
#[derive(Clone)]
pub struct InjectedScreen(pub Arc<dyn ScreenAccess>);

impl std::fmt::Debug for InjectedScreen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InjectedScreen(..)")
    }
}

impl PartialEq for InjectedScreen {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(&self.0), Arc::as_ptr(&other.0))
    }
}

impl Eq for InjectedScreen {}

/// A caller's [`InputSink`] that takes the client's input in place of this machine's (tests: a
/// fake that records it), whatever the display.
#[derive(Clone)]
pub struct InjectedInput(pub Arc<Mutex<dyn InputSink>>);

impl std::fmt::Debug for InjectedInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InjectedInput(..)")
    }
}

/// A caller's [`ClipboardAccess`] used in place of this machine's clipboard (tests: a fake),
/// whatever the display.
#[derive(Clone)]
pub struct InjectedClipboard(pub Arc<dyn ClipboardAccess>);

impl std::fmt::Debug for InjectedClipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InjectedClipboard(..)")
    }
}

/// A caller's [`SoundAccess`] used in place of this machine's sound (tests: a fake), whatever the
/// display.
#[derive(Clone)]
pub struct InjectedSound(pub Arc<dyn SoundAccess>);

impl std::fmt::Debug for InjectedSound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InjectedSound(..)")
    }
}

/// The own transport (plan 7): RDP inside QUIC connections, on UDP beside the TCP listeners.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnTransport {
    /// The UDP addresses QUIC is taken on. An IPv6 address takes IPv6 clients only.
    pub listen: Vec<SocketAddr>,
    /// What a connection may do before its logon.
    pub limits: QuicLimits,
}

impl OwnTransport {
    /// QUIC on `listen`, with the plan's limits.
    pub fn new(listen: Vec<SocketAddr>) -> Self {
        Self { listen, limits: QuicLimits::default() }
    }

    /// QUIC on `port` at each of `tcp`'s addresses.
    pub fn beside(tcp: &[SocketAddr], port: u16) -> Self {
        Self::new(tcp.iter().map(|addr| SocketAddr::new(addr.ip(), port)).collect())
    }
}

/// The service's Ctrl+Alt+Del (see `attention`), for [`ServerConfig::attention`].
#[derive(Clone)]
pub struct AttentionHandle(pub Arc<attention::SecureAttention>);

impl std::fmt::Debug for AttentionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AttentionHandle(..)")
    }
}

/// Everything the server is started with.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Addresses to listen on. An IPv6 address takes IPv6 clients only, so IPv4 needs its own.
    pub listen: Vec<SocketAddr>,
    /// Which client addresses may connect.
    pub address_policy: AddressPolicy,
    /// Where the certificate is kept.
    pub data_dir: PathBuf,
    pub authentication: Authentication,
    /// The screen, or the test pattern.
    pub display: DisplaySource,
    /// With [`DisplaySource::Screen`]: put the client's keys and mouse into this machine's input.
    /// Off, input is only counted (for tests).
    pub inject_input: bool,
    /// Put the client's input here instead (tests); `inject_input` then does not matter for input.
    pub injected_input: Option<InjectedInput>,
    /// How repeated failed logons from one address are slowed down.
    pub throttle: ThrottlePolicy,
    /// Offer the graphics pipeline and send the screen as H.264 to clients that take it. Off,
    /// every client gets bitmap updates (and the test pattern sends them itself, as in task 1).
    pub h264: bool,
    /// Which H.264 encoder: the GPU's where there is one (the default), or OpenH264 on the CPU.
    pub encoder: h264::EncoderPreference,
    /// Share the clipboard with the client, both ways. Like input, this machine's clipboard is
    /// shared only with [`DisplaySource::Screen`] and `inject_input` on (a server that only counts
    /// input, as in tests, does not touch it); `injected_clipboard` is used whatever the display.
    pub clipboard: bool,
    /// Use this clipboard instead (tests).
    pub injected_clipboard: Option<InjectedClipboard>,
    /// Send what this machine plays to a client that asks for audio. This machine's sound is
    /// captured under the same rule as the clipboard; `injected_sound` whatever the display.
    pub sound: bool,
    /// Use this sound instead (tests).
    pub injected_sound: Option<InjectedSound>,
    /// Offer the UDP side channel (MS-RDPEMT over MS-RDPEUDP) to clients that ask for it, on the
    /// listening port; the graphics then go over UDP. A client without UDP, or whose UDP does not
    /// get through, stays on TCP.
    pub udp: bool,
    /// Ctrl+Alt+Del and Ctrl+Alt+End from the client ask for the secure attention sequence here
    /// instead of reaching the machine as keys (the service, plan 6 task 7). `None` (plan 5's
    /// server): every key goes to the machine.
    pub attention: Option<AttentionHandle>,
    /// The own transport, QUIC (plan 7); `None`, the default while it is measured (decision 5):
    /// TCP only, no UDP port opened for it.
    pub own_transport: Option<OwnTransport>,
}

impl ServerConfig {
    /// Both wildcard addresses (IPv4 and IPv6) on `port`, private networks only, the OS's accounts
    /// restricted to the session's user, the screen with input injected.
    pub fn new(port: u16, data_dir: PathBuf) -> Self {
        Self {
            listen: vec![
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
                SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
            ],
            address_policy: AddressPolicy::PrivateNetworks,
            data_dir,
            authentication: Authentication::SessionUser,
            display: DisplaySource::Screen,
            inject_input: true,
            injected_input: None,
            throttle: ThrottlePolicy::default(),
            h264: true,
            encoder: h264::EncoderPreference::Auto,
            clipboard: true,
            injected_clipboard: None,
            sound: true,
            injected_sound: None,
            udp: true,
            attention: None,
            own_transport: None,
        }
    }
}

/// The display the configuration chose (the builder takes one concrete type).
enum DisplayKind {
    Screen(screen::ScreenDisplay),
    Pattern(pattern::PatternDisplay),
}

/// The chosen display, whose sessions also probe the round trip (see `probe`).
struct AnyDisplay {
    kind: DisplayKind,
    /// The server's event sender, set once the server is built.
    events: gfx::EventSlot,
    stats: Arc<ServerStats>,
}

#[async_trait::async_trait]
impl ironrdp_server::RdpServerDisplay for AnyDisplay {
    async fn size(&mut self) -> ironrdp_server::DesktopSize {
        match &mut self.kind {
            DisplayKind::Screen(d) => d.size().await,
            DisplayKind::Pattern(d) => d.size().await,
        }
    }

    async fn updates(
        &mut self,
        ctx: ironrdp_server::DisplayContext,
    ) -> ironrdp_server::ServerResult<Box<dyn ironrdp_server::RdpServerDisplayUpdates>> {
        let updates = match &mut self.kind {
            DisplayKind::Screen(d) => d.start_updates(ctx).await?,
            DisplayKind::Pattern(d) => d.start_updates(ctx),
        };
        Ok(Box::new(probe::ProbingUpdates::new(updates, self.events.clone(), self.stats.clone())))
    }

    fn request_redraw(&mut self, area: ironrdp_pdu::geometry::InclusiveRectangle) {
        match &mut self.kind {
            DisplayKind::Screen(d) => d.request_redraw(area),
            DisplayKind::Pattern(d) => d.request_redraw(area),
        }
    }

    async fn offers_display_control(&mut self) -> bool {
        match &mut self.kind {
            DisplayKind::Screen(d) => d.offers_display_control().await,
            DisplayKind::Pattern(d) => d.offers_display_control().await,
        }
    }
}

/// Why the service ends a client's connection on purpose, told to the client (MS-RDPBCGR
/// 2.2.5.1.1, Set Error Info) so it can say so. Every one of them is final for our client
/// (`rmstsc-session` classifies them as the server's deliberate end, which it does not retry), as
/// for mstsc.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// The user logged off inside the session (`ERRINFO_LOGOFF_BY_USER`).
    LoggedOff,
    /// Windows refused the logon after CredSSP had let it in, or it never completed (no right to
    /// log on remotely, logon hours, a disabled account, "sign in anyway?" answered no):
    /// `ERRINFO_SERVER_DENIED_CONNECTION`.
    LogonRefused,
    /// Windows disconnected the session while its user stayed logged on (an administrator, or the
    /// account taken to the console): `ERRINFO_RPC_INITIATED_DISCONNECT`.
    DisconnectedByWindows,
    /// Windows' Remote Desktop service stopped or restarted, or its protocol provider went away:
    /// the connection it knew of is gone (`ERRINFO_RPC_INITIATED_DISCONNECT`).
    WindowsGone,
}

impl EndReason {
    /// The code the client is sent.
    pub fn error_info(self) -> ironrdp_server::ErrorInfo {
        use ironrdp_pdu::rdp::server_error_info::ProtocolIndependentCode as Code;
        ironrdp_server::ErrorInfo::ProtocolIndependentCode(match self {
            Self::LoggedOff => Code::LogoffByUser,
            Self::LogonRefused => Code::ServerDeniedConnection,
            Self::DisconnectedByWindows | Self::WindowsGone => Code::RpcInitiatedDisconnect,
        })
    }
}

/// Ends the session of the client currently connected: its connection's reads and writes fail
/// at once and the server goes back to waiting for clients. For the service, whose served
/// session's account changed (see `service`). Usable from any thread.
#[derive(Clone)]
pub struct SessionEnder {
    connections: Arc<liveness::Connections>,
    disconnect: ironrdp_server::ErrorInfoDisconnectHandle,
}

impl SessionEnder {
    /// Ends the current session, if there is one; whether there was.
    pub fn end_current(&self) -> bool {
        match self.connections.current() {
            Some(kill) => {
                kill.kill(liveness::Ended::ByService);
                true
            }
            None => false,
        }
    }

    /// Ends the current session telling its client why (`reason`): the server sends the reason
    /// and closes the connection; if it has not within [`REASON_WAIT`] (its writes stuck, or the
    /// session not started yet), the connection is cut as by [`SessionEnder::end_current`]. Whether
    /// there was a session.
    pub fn end_current_with(&self, reason: EndReason) -> bool {
        // A QUIC connection repeats the reason in its close code.
        if let Some(kill) = self.connections.current() {
            kill.told(reason);
        }
        if self.disconnect.disconnect(reason.error_info()).is_err() {
            warn!("the server is gone; the client cannot be told why its session ends");
        }
        let Some(kill) = self.connections.current() else { return false };
        let kill = Arc::downgrade(&kill);
        let spawned = std::thread::Builder::new().name("rmstsc-end-session".into()).spawn(move || {
            std::thread::sleep(REASON_WAIT);
            if let Some(kill) = kill.upgrade() {
                kill.kill(liveness::Ended::ByService);
            }
        });
        if spawned.is_err() {
            warn!("cannot wait for the session to end with its reason; it is cut now");
            return self.end_current();
        }
        true
    }
}

/// How long a session ended with a reason may take to send it and close.
pub const REASON_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The server's reconnect cookie, from outside the server, for the service, whose allowed account
/// changes: a cookie issued to one account's client must not let it back in once another account
/// owns the session (`ironrdp-server` skips the logon check for a verified cookie under plain
/// HYBRID security). Usable from any thread; takes effect once the server reads its events.
#[derive(Clone)]
pub struct CookieControl {
    handle: ironrdp_server::AutoReconnectCookieHandle,
    logon_id: u32,
}

impl CookieControl {
    /// Invalidates every cookie the server holds (the current one and the one before it) and
    /// issues none until [`CookieControl::renew`].
    pub fn clear(&self) {
        if self.handle.set(None).is_err() {
            warn!("the server is gone; its reconnect cookie cannot be cleared");
        }
    }

    /// A new cookie with fresh random bits, which replaces any the server holds; the current
    /// client gets it. For a logon the service has just let in.
    pub fn renew(&self) {
        let mut random_bits = [0u8; 16];
        if let Err(error) = getrandom::fill(&mut random_bits) {
            warn!(%error, "no random numbers for a new reconnect cookie; none is issued");
            return;
        }
        let cookie = ServerAutoReconnect { logon_id: self.logon_id, random_bits };
        if self.handle.set(Some(cookie)).is_err() {
            warn!("the server is gone; no new reconnect cookie");
        }
    }
}

/// A bound server, ready to run.
pub struct Server {
    ender: SessionEnder,
    cookies: CookieControl,
    rdp: RdpServer,
    source: listen::Listeners,
    local_addrs: Vec<SocketAddr>,
    certificate_sha256: [u8; 32],
    certificate_created: bool,
    certificate_path: PathBuf,
    stats: Arc<ServerStats>,
    screen_unavailable: Option<CaptureError>,
    shares_clipboard: bool,
    shares_sound: bool,
    udp_port: Option<u16>,
    quic_addrs: Vec<SocketAddr>,
}

impl Server {
    /// Reads or makes the certificate, binds the listeners and builds the server. With the default
    /// wildcard pair, an IPv6 listener that cannot be bound (no IPv6 on the machine) is skipped
    /// with a warning; any other bind failure is an error.
    pub async fn bind(config: ServerConfig) -> anyhow::Result<Self> {
        if matches!(config.authentication, Authentication::SessionUser | Authentication::SessionAccount(_) | Authentication::WindowsSessions(_))
            && !rmstsc_platform::logon::is_supported()
        {
            anyhow::bail!("checking the session user's password is not supported on this operating system; this server cannot run here");
        }
        anyhow::ensure!(!config.listen.is_empty(), "no address to listen on");

        // Fail at once, with the reason, if the screen cannot be captured here and that cannot
        // pass by itself. A reason that can pass (the display asleep, the lock screen) does not
        // stop the start: each session tries again. The probe's capture is dropped at once.
        let screen: Option<Arc<dyn ScreenAccess>> = match &config.display {
            DisplaySource::Screen => Some(Arc::new(screen::RealScreen { nudge: config.inject_input })),
            DisplaySource::Injected(injected) => Some(injected.0.clone()),
            // With H.264 the pattern goes the screen's way, through the capture thread.
            DisplaySource::TestPattern { width, height } if config.h264 => {
                Some(Arc::new(pattern::PatternScreen::new(*width, *height)))
            }
            DisplaySource::TestPattern { .. } => None,
        };
        let screen_unavailable = match &screen {
            Some(access) => screen::startup_decision(access.open().map(drop))
                .map_err(|e| anyhow::Error::new(e).context("cannot capture the screen"))?,
            None => None,
        };

        let identity = certificate::load_or_create(&config.data_dir)?;
        let quic_tls = identity.quic.clone();

        let mut listeners = Vec::new();
        let mut local_addrs = Vec::new();
        let several = config.listen.len() > 1;
        for addr in &config.listen {
            match listen::bind(*addr) {
                Ok(listener) => {
                    local_addrs.push(listener.local_addr().context("listener address")?);
                    listeners.push(listener);
                }
                Err(error) if several && addr.is_ipv6() && addr.ip().is_unspecified() => {
                    warn!(%addr, error = format_args!("{error:#}"), "not listening on IPv6");
                }
                Err(error) => return Err(error),
            }
        }
        anyhow::ensure!(!listeners.is_empty(), "no listener could be bound");

        let stats = Arc::new(ServerStats::default());
        let connections = Arc::new(liveness::Connections::default());
        let throttle = Arc::new(Mutex::new(throttle::LogonThrottle::new(config.throttle)));

        let mut random_bits = [0u8; 16];
        getrandom::fill(&mut random_bits).map_err(|e| anyhow::anyhow!("no random numbers for the reconnect cookie: {e}"))?;
        let logon_id = getrandom::u32().map_err(|e| anyhow::anyhow!("no random numbers for the reconnect cookie: {e}"))?;

        let validator: Arc<dyn ironrdp_server::CredentialValidator> = match &config.authentication {
            Authentication::SessionUser => Arc::new(auth::SessionUserValidator),
            Authentication::SessionAccount(allowed) => {
                Arc::new(auth::AllowedAccountValidator { allowed: allowed.clone(), checker: auth::PlatformAccountCheck })
            }
            Authentication::SessionAccountForTests { sids, allowed, .. } => {
                Arc::new(auth::AllowedAccountValidator { allowed: allowed.clone(), checker: auth::NamedAccounts(Arc::new(sids.clone())) })
            }
            Authentication::FixedForTests { allowed_user, .. } => {
                Arc::new(auth::FixedValidator { allowed_user: allowed_user.clone() })
            }
            Authentication::WindowsSessions(handoff) | Authentication::WindowsSessionsForTests { handoff, .. } => {
                Arc::new(auth::HandoffValidator { handoff: handoff.clone() })
            }
        };
        let handoff = match &config.authentication {
            Authentication::WindowsSessions(handoff) | Authentication::WindowsSessionsForTests { handoff, .. } => Some(handoff.clone()),
            _ => None,
        };

        let echo = Arc::new(Mutex::new(input::PointerEcho::default()));
        let injector: Option<input::SharedInput> = match (&config.injected_input, &config.display, &screen) {
            (Some(injected), _, _) => Some(injected.0.clone()),
            (None, DisplaySource::Screen, Some(access)) if config.inject_input => {
                let output = access.primary_output().context("cannot find the display")?;
                Some(input::platform_input(&output).context("cannot inject input")?)
            }
            (None, DisplaySource::Screen | DisplaySource::TestPattern { .. } | DisplaySource::Injected(_), _) => None,
        };
        // A client that stalls inside QUIC holds nothing from then on: a key held when its link
        // went must not repeat in the session until the connection ends (plan 7).
        if let Some(injector) = injector.clone() {
            connections.set_on_stall(Arc::new(move || input::release_all(Some(&injector))));
        }
        // One input handler for RDP's input and the own transport's input stream (plan 7).
        let input_handler: input::SharedHandler = Arc::new(Mutex::new(input::InputHandler {
            stats: stats.clone(),
            injector: injector.clone(),
            echo: echo.clone(),
            failing: false,
            attention: config.attention.as_ref().map(|a| input::AttentionFilter::new(a.0.clone())),
        }));
        connections.set_input_handler(input_handler.clone());
        let gfx_events: Option<gfx::EventSlot> = config.h264.then(Default::default);
        let mut gfx_factory: Option<Box<dyn ironrdp_server::GfxServerFactory>> = None;
        let kind = match (screen, &config.display) {
            (Some(access), _) => {
                let shared = Arc::new(screen::ScreenShared {
                    access,
                    redraw: std::sync::atomic::AtomicBool::new(false),
                    echo: echo.clone(),
                    injector: injector.clone(),
                    last_size: Mutex::new(ironrdp_server::DesktopSize { width: 1024, height: 768 }),
                    gfx_events: gfx_events.clone(),
                    encoder: config.encoder,
                    stats: stats.clone(),
                    connections: connections.clone(),
                });
                if let Some(events) = gfx_events {
                    let sizes = shared.clone();
                    gfx_factory = Some(Box::new(gfx::GfxFactory {
                        events,
                        stats: stats.clone(),
                        desktop: Arc::new(move || {
                            sizes.last_size.lock().map(|s| (u32::from(s.width), u32::from(s.height))).unwrap_or((0, 0))
                        }),
                    }));
                }
                DisplayKind::Screen(screen::ScreenDisplay::new(shared))
            }
            (None, DisplaySource::TestPattern { width, height }) => DisplayKind::Pattern(pattern::PatternDisplay::new(*width, *height)),
            (None, DisplaySource::Screen | DisplaySource::Injected(_)) => anyhow::bail!("no screen for the display"),
        };
        let probe_events: gfx::EventSlot = Arc::default();
        let display = AnyDisplay { kind, events: probe_events.clone(), stats: stats.clone() };

        // The clipboard and the sound: the caller's, or this machine's where the server acts on it
        // and the platform supports them.
        let own_machine = matches!(config.display, DisplaySource::Screen) && config.inject_input;
        let clipboard_access: Option<Arc<dyn ClipboardAccess>> = match (&config.injected_clipboard, config.clipboard) {
            (_, false) => None,
            (Some(injected), true) => Some(injected.0.clone()),
            (None, true) if own_machine && rmstsc_platform::server_clipboard_supported() => Some(Arc::new(clipboard::MachineClipboard)),
            (None, true) => None,
        };
        let sound_access: Option<Arc<dyn SoundAccess>> = match (&config.injected_sound, config.sound) {
            (_, false) => None,
            (Some(injected), true) => Some(injected.0.clone()),
            (None, true) if own_machine && rmstsc_platform::sound::is_supported() => Some(Arc::new(sound::RealSound)),
            (None, true) => None,
        };
        let shares_clipboard = clipboard_access.is_some();
        let shares_sound = sound_access.is_some();
        let cliprdr_factory: Option<Box<dyn ironrdp_server::CliprdrServerFactory>> = clipboard_access.map(|access| {
            Box::new(clipboard::ClipboardFactory { access, events: Arc::default(), stats: stats.clone() }) as Box<dyn ironrdp_server::CliprdrServerFactory>
        });
        let sound_factory: Option<Box<dyn ironrdp_server::SoundServerFactory>> = sound_access
            .map(|access| Box::new(sound::factory(access, stats.clone())) as Box<dyn ironrdp_server::SoundServerFactory>);

        // The UDP side channel on the listening port (UDP and TCP ports are separate spaces). Each
        // connection binds its own socket to the address its client reached over TCP.
        let udp_port = config.udp.then(|| local_addrs[0].port());
        let builder = RdpServer::builder()
            .with_addr(local_addrs[0])
            .with_hybrid(identity.acceptor, identity.public_key)
            .with_input_handler(input::SharedInputHandler(input_handler))
            .with_display_handler(display)
            // Built for each authenticated connection; see `clipboard` and `sound`.
            .with_cliprdr_factory(cliprdr_factory)
            .with_sound_factory(sound_factory)
            // The graphics pipeline, offered only with H.264 on; see `gfx`.
            .with_gfx_factory(gfx_factory)
            .with_connection_handler(Some(Box::new(hooks::Hooks {
                resume: match &config.authentication {
                    Authentication::SessionAccount(allowed) | Authentication::SessionAccountForTests { allowed, .. } => Some(allowed.clone()),
                    Authentication::SessionUser | Authentication::FixedForTests { .. } => None,
                    Authentication::WindowsSessions(_) | Authentication::WindowsSessionsForTests { .. } => None,
                },
                handoff: handoff.clone(),
                throttle: throttle.clone(),
                stats: stats.clone(),
                injector,
                connections: connections.clone(),
            })))
            // One session at a time. A client that authenticates while a session is live replaces
            // it: since only the allowed user can authenticate, that is the same user coming back
            // (typically reconnecting after a dropped link that the old session has not noticed
            // yet). `Queue` would leave that client hanging until the dead session times out.
            .with_connection_policy(ConnectionPolicy::Preempt)
            .with_credential_validator(Some(validator))
            .with_auto_reconnect_cookie(Some(ServerAutoReconnect { logon_id, random_bits }));
        let builder = match udp_port {
            Some(port) => builder.with_udp_transport(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port))),
            None => builder,
        };
        // In Windows sessions the session's display is made at the size the client asks for
        // (Windows gets it with the client's data, the display driver from its size file), so the
        // connection starts at that size too; the display changes it if it turns out otherwise.
        let builder = match &handoff {
            Some(_) => builder.with_honor_client_desktop_size(Some(ironrdp_server::DesktopSize { width: 3840, height: 2400 })),
            None => builder,
        };
        let mut rdp = builder.build();
        // In Windows sessions a cookie goes only to a session the service vouches for (a new one
        // for each logon's session, tied to its account: see `sessions`), and to a client that
        // came back with a verified cookie.
        if handoff.is_some() {
            rdp.set_auto_reconnect_on_request(true);
        }
        // Round trip and bandwidth measurements, which rate control reads (see `rate`); each
        // session's display updates ask for the round-trip probes (see `probe`).
        rdp.enable_autodetect();
        if let Ok(mut slot) = probe_events.lock() {
            *slot = Some(rdp.event_sender().clone());
        }
        // Every 5 s of silence the client gets a heartbeat (if it asks for them), so it notices a
        // dead server; the server learns nothing from them (see `liveness`).
        rdp.enable_heartbeat(ironrdp_server::heartbeat::HeartbeatConfig::default());

        match &config.authentication {
            Authentication::SessionUser | Authentication::SessionAccount(_) | Authentication::WindowsSessions(_) => {
                // The OS checks the password inside CredSSP (Windows: Negotiate); checked above
                // that there is a provider.
                if let Some(backend) = rmstsc_platform::logon::credssp_backend() {
                    rdp.set_credentials(None);
                    rdp.set_credssp_backend(backend);
                }
            }
            Authentication::FixedForTests { accounts, .. }
            | Authentication::SessionAccountForTests { accounts, .. }
            | Authentication::WindowsSessionsForTests { accounts, .. } => {
                // Not `set_credentials`, which logs the credentials it is given at debug level.
                rdp.set_credential_list(accounts.clone());
            }
        }

        let ender = SessionEnder { connections: connections.clone(), disconnect: rdp.error_info_disconnect_handle() };
        let cookies = CookieControl { handle: rdp.auto_reconnect_cookie_handle(), logon_id };
        let mut source = listen::Listeners::new(listeners, config.address_policy, throttle, stats.clone(), connections.clone());
        let mut quic_addrs = Vec::new();
        if let Some(own) = &config.own_transport {
            let endpoints = quic::start(&own.listen, quic_tls, own.limits, config.address_policy, connections, stats.clone())?;
            quic_addrs = endpoints.addrs().to_vec();
            source = source.with_quic(endpoints);
        }
        Ok(Self {
            ender,
            cookies,
            rdp,
            source,
            local_addrs,
            certificate_sha256: identity.sha256,
            certificate_created: identity.created,
            certificate_path: identity.cert_path,
            stats,
            screen_unavailable,
            shares_clipboard,
            shares_sound,
            udp_port,
            quic_addrs,
        })
    }

    /// The UDP addresses QUIC is taken on (the own transport); empty when it is off.
    pub fn quic_addrs(&self) -> &[SocketAddr] {
        &self.quic_addrs
    }

    /// The port on which the UDP side channel is offered, if it is.
    pub fn udp_port(&self) -> Option<u16> {
        self.udp_port
    }

    /// The addresses the server listens on (with the real port when 0 was asked for).
    pub fn local_addrs(&self) -> &[SocketAddr] {
        &self.local_addrs
    }

    /// SHA-256 over the certificate, as the client shows it (see [`format_sha256`]).
    pub fn certificate_sha256(&self) -> [u8; 32] {
        self.certificate_sha256
    }

    /// The certificate was made by this run rather than read from the data directory.
    pub fn certificate_created(&self) -> bool {
        self.certificate_created
    }

    pub fn certificate_path(&self) -> &std::path::Path {
        &self.certificate_path
    }

    pub fn stats(&self) -> Arc<ServerStats> {
        self.stats.clone()
    }

    /// Why the screen could not be captured when the server started, if it could not for a
    /// reason that can pass (the display asleep, the lock screen). The server runs anyway; each
    /// client's session tries again until the screen can be captured.
    pub fn screen_unavailable(&self) -> Option<&CaptureError> {
        self.screen_unavailable.as_ref()
    }

    /// Whether the clipboard is shared with clients.
    pub fn shares_clipboard(&self) -> bool {
        self.shares_clipboard
    }

    /// Whether what this machine plays (or the injected sound) goes to clients that ask for audio.
    pub fn shares_sound(&self) -> bool {
        self.shares_sound
    }

    /// Ends the session of the client currently connected, from outside the server (see
    /// [`SessionEnder`]).
    pub fn session_ender(&self) -> SessionEnder {
        self.ender.clone()
    }

    /// Clears or renews the server's reconnect cookie from outside the server (see
    /// [`CookieControl`]).
    pub fn cookie_control(&self) -> CookieControl {
        self.cookies.clone()
    }

    /// Serves clients until the future is dropped or a fatal error occurs.
    pub async fn run(mut self) -> anyhow::Result<()> {
        info!(addresses = ?self.local_addrs, quic = ?self.quic_addrs, "listening");
        self.rdp.serve(&mut self.source).await.context("the server stopped")
    }
}
