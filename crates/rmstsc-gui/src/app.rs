//! The winit application: one window showing the remote desktop, with the egui overlay on top
//! (connection dialog, reconnect card, scrollbars, full-screen pin bar). No OS-specific code here;
//! that lives behind `rmstsc-platform`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;

use rmstsc_input::{Events, InputTranslator, LockKeys};
use rmstsc_platform::{CredentialKey, CredentialStore};
use rmstsc_render::{Layout, ScaleMode, Viewport, layout};
use rmstsc_resilience::StopReason;
use rmstsc_session::{PointerEvent, Secret, ServerCertificate, SessionEvent, SessionInput, Target};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorIcon, CustomCursor, Fullscreen, Window, WindowId};

use crate::certificate::{CertificateMode, CertificatePrompt, CertificateTrust, Decision, command_line_mode};
use crate::compose::DisplaySlot;
use crate::dialog::{ConnectRequest, ConnectionForm, DisplayChoice};
use crate::display::{DisplayLadder, LossAction, Mode, REPEAT_LIMIT, StepDown};
use crate::frame_log::{FrameLog, Redraw};
use crate::gpu::{Gpu, UiFrame};
use crate::history::{History, Moment, Reading, format_retransmits};
use crate::media_rows::{self, Composer};
use crate::path::{CpuDecode, Path};
use crate::remember;
use crate::resize::{clamp_size, scale_percent};
use crate::session::{self, SessionHandle, UserEvent};
use crate::stats::{
    SessionStats, format_bit_rate, format_duration, format_rate, format_reconnects, format_resolution, format_round_trip, format_tcp_round_trip, format_traffic,
    format_udp_round_trip,
};
use crate::status::{CARD_TICK, INFO_TICK, Status, maximise_to_fullscreen, next_wake, pin_bar_visible, stop_message};
use crate::ui::{self, Glance, InfoGraphs, InfoPanel, InfoTab, Link, Overlay, PinBar, Scrollbars, UiAction};

/// How often the info panel's graphs take a sample, while a session exists.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
/// How dark the frozen picture is drawn behind the reconnect card.
const RECONNECT_DIM: f32 = 0.45;
/// How long after asking the session to resume the connection (a lost device with GPU
/// composition) the window asks again, while the connection still draws on the dead device.
const RESET_RETRY: Duration = Duration::from_secs(2);
/// The window is created hidden and shown with its first finished frame (see `crate::reveal`).
/// Windows only: there a visible window shows a white client area until its first present, and
/// winit's behaviour for hidden windows is known (no `RedrawRequested` while hidden, so the first
/// frames are drawn directly). Elsewhere the window is created visible as before: Wayland cannot
/// hide a window (it maps with its first buffer), and presenting to an unmapped X11 window may wait.
const START_HIDDEN: bool = cfg!(windows);
/// At most this many frames are drawn directly while the window is hidden, per try: the dialog
/// needs two (egui's first layout pass finds its size, the window takes it, the next is final).
const HIDDEN_PASSES: usize = 4;

/// What the command line set; the dialog starts from it.
pub struct Settings {
    pub host: Option<String>,
    pub port: u16,
    pub user: Option<String>,
    pub domain: Option<String>,
    pub size: (u16, u16),
    pub fullscreen: bool,
    pub scale: ScaleMode,
    pub pinned_cert_sha256: Option<[u8; 32]>,
    pub accept_invalid_certificate: bool,
    pub allow_tls_only: bool,
    /// Play the session's audio here.
    pub sound: bool,
    /// Share the clipboard with the session.
    pub clipboard: bool,
    /// Also use RDP's UDP side channel when the server offers it (on unless `--no-udp`).
    pub udp: bool,
    /// Try the session inside QUIC to our own server first (`--own-transport`; off by default).
    pub own_transport: bool,
    /// The server's QUIC port (`--quic-port`; default the RDP port plus 1000).
    pub quic_port: Option<u16>,
    /// The display path asked for: H.264, GPU composition and GPU decode, each on unless turned
    /// off (`crate::path`). What the window then gets is `App::path`.
    pub asked: crate::path::Asked,
    /// With GPU composition: smooth coarse H.264 areas until their final picture (`--smooth-coarse`).
    pub smoothing: Option<rmstsc_render::compositor::Smoothing>,
    pub env_password: Option<Secret>,
    /// `--dump-frames`: write the shown picture to files at these times, then close and exit.
    pub dump: Option<crate::dump::DumpPlan>,
    /// `--remote-keys`: key events to send to the session, timed from the first connection.
    pub remote_keys: Option<crate::remote_keys::RemoteKeys>,
    /// `--debug-lose-device-at`: destroy the window's graphics device at these times.
    pub lose_device_at: Option<crate::dump::Schedule>,
    /// `--log-info-panel`: log the connection-info panel's rows every few seconds while connected.
    pub log_info_panel: bool,
}

impl Settings {
    /// The display the command line asks for: H.264 pictures stay on the GPU only on Windows.
    pub fn display_mode(&self) -> Mode {
        Mode { gpu_pictures: cfg!(windows) && self.asked.gpu_pictures(), gpu_compose: self.asked.gpu_compose, software: false }
    }
}

/// A connection composing on the GPU being replaced by a resumed one: done once a connection whose
/// sink composes is up (the server then sends the whole picture again).
struct Recovering {
    /// When the problem was noticed.
    since: Instant,
    /// The stale sink the window last asked the session to replace, and when.
    asked: Option<(u64, Instant)>,
    /// Why: the reconnect card's second line.
    card: &'static str,
}

/// The reconnect card while a lost graphics device is replaced.
const DEVICE_RESET_CARD: &str = "The graphics device was reset · restoring the remote desktop";
/// The reconnect card while the connection is resumed with H.264 decoded on the CPU.
const DECODER_FAILED_CARD: &str = "The video decoder failed · restoring the remote desktop";

/// The egui context and its winit glue for `window`, with the style installed. Also whether the
/// system icon font was found.
fn new_egui(window: &Window, max_texture_side: usize) -> (Egui, bool) {
    let ctx = egui::Context::default();
    let dark = window.theme() != Some(winit::window::Theme::Light);
    let icons = rmstsc_platform::icon_font();
    let has_icons = icons.is_some();
    crate::style::install(&ctx, rmstsc_platform::ui_font(), icons, rmstsc_platform::accent_colours(), dark);
    let state = egui_winit::State::new(
        ctx.clone(),
        egui::ViewportId::ROOT,
        window,
        Some(window.scale_factor() as f32),
        None,
        Some(max_texture_side),
    );
    (Egui { ctx, state }, has_icons)
}

/// The egui context and its winit glue.
struct Egui {
    ctx: egui::Context,
    state: egui_winit::State,
}

/// The connection that is running or being attempted.
struct Current {
    key: CredentialKey,
    host: String,
    port: u16,
    /// The request again, for a second attempt the user asks for after accepting the server's
    /// certificate. The password is held as long as the session's own configuration holds it.
    request: ConnectRequest,
    /// Whether the user may be asked about the server's certificate (the command line did not decide).
    asks_about_certificate: bool,
    /// The password to save once the login succeeds, if "Remember password" was ticked.
    remember: Option<Secret>,
    /// Whether the password came from the credential store (forgotten if the server rejects it).
    from_store: bool,
    /// The scale factor sent to the server, in percent.
    scale_factor: Option<u32>,
}

/// The question about an untrusted certificate, with what to connect with if the user accepts.
struct Asking {
    prompt: CertificatePrompt,
    request: ConnectRequest,
    from_store: bool,
}

pub struct App {
    settings: Settings,
    store: Box<dyn CredentialStore>,
    /// The last computer, for a dialog the command line does not fill.
    recent: crate::recent::Recent,
    /// The certificates the user accepted, for this run and remembered.
    trust: CertificateTrust,
    /// Shown instead of the dialog while the user decides on a certificate.
    asking: Option<Asking>,
    /// The certificate the running session reported as rejected, until it stops.
    rejected: Option<ServerCertificate>,
    /// The OS clipboard, created once on this (the event loop's) thread; each session gets a
    /// backend factory from it.
    clipboard: Box<dyn rmstsc_platform::ClipboardAdapter>,
    /// Where the clipboard's messages go: the running session's input.
    clipboard_target: crate::session::ClipboardToSession,
    /// Captures system keys while the window is focused and full screen.
    system_keys: Box<dyn rmstsc_platform::SystemKeyCapture>,
    /// The window has keyboard focus.
    focused: bool,
    /// The capture state last given to `system_keys`, to log changes.
    capture_state: std::cell::Cell<Option<rmstsc_platform::CaptureState>>,
    proxy: EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    /// When the window is shown (created hidden on Windows until its first finished frame).
    reveal: crate::reveal::Reveal,
    gpu: Option<Gpu>,
    /// What to rebuild after a lost graphics device, and when to step down.
    ladder: DisplayLadder,
    /// The window's device as the session's GPU composition finds it; replaced on every rebuild.
    display: Option<DisplaySlot>,
    /// Counts the devices built, so news of an earlier device's loss is ignored.
    device_number: u64,
    /// A lost device was replaced, or GPU decode failed, and the session's GPU-composed picture is
    /// not back yet.
    recovering: Option<Recovering>,
    /// The display path in use, updated with every device the window builds.
    path: Path,
    /// Whether the compositor works, checked once on the first device (with GPU composition asked for).
    compositor: Option<Result<(), String>>,
    /// Why pictures no longer stay on the GPU for the rest of the run, once that was decided (a
    /// device without them, a failure during a session, repeated device loss).
    pictures_off: Option<CpuDecode>,
    /// The sink whose GPU-picture failure the window has acted on.
    handled_gpu_failure: Option<u64>,
    /// `--debug-lose-device-at`, taken from the settings.
    lose_device: Option<crate::dump::Schedule>,
    /// With `--log-info-panel`: when the panel's rows were last logged.
    info_logged: Option<Instant>,
    egui: Option<Egui>,
    /// The dialog's fields while it is open.
    form: Option<ConnectionForm>,
    session: Option<SessionHandle>,
    current: Option<Current>,
    status: Status,
    scale: ScaleMode,
    /// The session's resolution, fixed for the whole session like mstsc's.
    session_size: (u16, u16),
    /// The native-mode view's position (0 to 1 per axis), moved by the scrollbars.
    pan: (f32, f32),
    pointer: PhysicalPosition<f64>,
    pin_bar_pinned: bool,
    /// Whether the pointer currently keeps the pin bar shown (see `pin_bar_visible`).
    pin_bar_shown: bool,
    /// The toolbar's connection-info panel is open (it keeps the toolbar shown).
    info_open: bool,
    /// The info panel's tab, kept while the session lasts (the panel reopens on it).
    info_tab: InfoTab,
    /// Counters for the connection-info panel, reset for each new session.
    stats: SessionStats,
    /// The last two minutes of the session's numbers, for the info panel's graphs; reset for each
    /// new session.
    history: History,
    /// When the history takes its next sample; `None` without a session.
    next_sample: Option<Instant>,
    /// The once-a-second `rmstsc_frames` summary of redraws, uploads and presentation.
    frame_log: FrameLog,
    /// What the window took from the session's GPU-composed desktop, if it has one.
    composed_shown: crate::compose::Shown,
    /// The system icon font was installed (toolbar icons rather than text labels).
    has_icons: bool,
    translator: InputTranslator,
    modifiers: ModifiersState,
    /// The release of a key whose press was used locally (shortcuts) is not sent.
    swallow_release: Option<KeyCode>,
    /// When the window must redraw by itself next (egui timers, the reconnect card's countdown).
    wake_at: Option<Instant>,
    /// The window was asked to close; exit once the session has stopped.
    closing: bool,
    /// `--dump-frames`, taken from the settings.
    dump: Option<crate::dump::DumpPlan>,
    /// `--remote-keys`, taken from the settings.
    remote_keys: Option<crate::remote_keys::RemoteKeys>,
    /// Why the last session stopped; decides the exit code.
    pub stopped: Option<StopReason>,
    /// A failure before anything could be shown (window, graphics).
    pub failed: Option<anyhow::Error>,
}

impl App {
    pub fn new(mut settings: Settings, proxy: EventLoopProxy<UserEvent>) -> Self {
        let scale = settings.scale;
        let dump = settings.dump.take();
        let remote_keys = settings.remote_keys.take();
        let lose_device = settings.lose_device_at.take();
        let ladder = DisplayLadder::new(settings.display_mode());
        // Until the first device is built, which decides it.
        let path = Path::resolve(settings.asked, &Ok(()), &Err(CpuDecode::Unavailable("no graphics device yet".to_owned())));
        let key_proxy = proxy.clone();
        let sink: rmstsc_platform::KeySink = Box::new(move |key, pressed| {
            // Never blocks: the hook must answer Windows quickly.
            let _ = key_proxy.send_event(UserEvent::SystemKey(key, pressed));
        });
        let system_keys = rmstsc_platform::system_key_capture(sink).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "system keys stay local");
            rmstsc_platform::fallback_system_key_capture(Box::new(|_, _| {}))
        });
        let clipboard_target = crate::session::ClipboardToSession::default();
        let clipboard = if settings.clipboard {
            rmstsc_platform::clipboard(clipboard_target.clone())
        } else {
            rmstsc_platform::fallback_clipboard()
        };
        let session_size = settings.size;
        Self {
            settings,
            store: rmstsc_platform::credential_store(),
            recent: crate::recent::Recent::of_user(),
            trust: CertificateTrust::new(rmstsc_platform::certificate_store()),
            asking: None,
            rejected: None,
            clipboard,
            clipboard_target,
            system_keys,
            focused: true,
            capture_state: std::cell::Cell::new(None),
            proxy,
            window: None,
            reveal: crate::reveal::Reveal::visible(Instant::now()),
            gpu: None,
            ladder,
            display: None,
            device_number: 0,
            recovering: None,
            path,
            compositor: None,
            pictures_off: None,
            handled_gpu_failure: None,
            lose_device,
            info_logged: None,
            egui: None,
            form: None,
            session: None,
            current: None,
            status: Status::Connecting,
            scale,
            session_size,
            pan: (0.0, 0.0),
            pointer: PhysicalPosition::new(0.0, 0.0),
            pin_bar_pinned: false,
            pin_bar_shown: false,
            info_open: false,
            info_tab: InfoTab::Overview,
            stats: SessionStats::new(Instant::now()),
            history: History::default(),
            next_sample: None,
            frame_log: FrameLog::default(),
            composed_shown: crate::compose::Shown::default(),
            has_icons: false,
            translator: InputTranslator::new(),
            modifiers: ModifiersState::empty(),
            swallow_release: None,
            wake_at: None,
            closing: false,
            dump,
            remote_keys,
            stopped: None,
            failed: None,
        }
    }

    fn credential_key(host: &str, port: u16, user: &str) -> CredentialKey {
        CredentialKey { host: host.to_owned(), port, user: user.to_owned() }
    }

    /// How the server's certificate is checked for this computer: as the command line says, or
    /// with the exception the user made, if any.
    fn certificate_mode(&mut self, host: &str, port: u16) -> CertificateMode {
        command_line_mode(self.settings.pinned_cert_sha256, self.settings.accept_invalid_certificate)
            .unwrap_or_else(|| self.trust.mode(host, port))
    }

    /// The dialog, prefilled from the command line and any saved password.
    fn open_dialog(&mut self, error: Option<String>) {
        self.asking = None;
        let s = &self.settings;
        let mut form = ConnectionForm {
            computer: match (&s.host, s.port) {
                (Some(host), 3389) => host.clone(),
                (Some(host), port) => format!("{host}:{port}"),
                (None, _) => String::new(),
            },
            user: match (&s.domain, &s.user) {
                (Some(domain), Some(user)) => format!("{domain}\\{user}"),
                (None, Some(user)) => user.clone(),
                _ => String::new(),
            },
            display: if s.fullscreen { DisplayChoice::FullScreen } else { DisplayChoice::Fixed(s.size.0, s.size.1) },
            scale: self.scale,
            error,
            ..ConnectionForm::default()
        };
        if s.host.is_none() && s.user.is_none() {
            self.recent.fill(&mut form);
        }
        if let Ok(filled) = form.validate()
            && let Some(saved) = remember::prefill(self.store.as_ref(), &Self::credential_key(&filled.host, filled.port, &filled.user))
        {
            form.password = saved.to_string();
            form.remember = true;
        }
        self.form = Some(form);
        self.status = Status::Connecting;
        self.set_title("rmstsc");
        self.request_redraw();
    }

    /// Connects straight away when the command line and a password (environment or saved) are
    /// enough; otherwise opens the dialog.
    fn start_or_ask(&mut self) {
        let s = &self.settings;
        let (Some(host), Some(user)) = (s.host.clone(), s.user.clone()) else {
            self.open_dialog(None);
            return;
        };
        let key = Self::credential_key(&host, s.port, &user);
        let (password, from_store) = match (&s.env_password, remember::prefill(self.store.as_ref(), &key)) {
            (Some(env), _) => (Secret::new(env.expose().to_owned()), false),
            (None, Some(saved)) => (Secret::new(saved.to_string()), true),
            (None, None) => {
                self.open_dialog(None);
                return;
            }
        };
        let request = ConnectRequest {
            host,
            port: s.port,
            user,
            domain: s.domain.clone(),
            password,
            remember: false,
            display: if s.fullscreen { DisplayChoice::FullScreen } else { DisplayChoice::Fixed(s.size.0, s.size.1) },
            scale: self.scale,
        };
        self.connect(request, from_store);
    }

    fn connect(&mut self, request: ConnectRequest, from_store: bool) {
        let Some(window) = self.window.clone() else { return };
        let (width, height) = match request.display {
            DisplayChoice::FullScreen => {
                window.set_resizable(true);
                window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                let size = window.current_monitor().map_or(PhysicalSize::new(1920, 1080), |m| m.size());
                clamp_size(size.width, size.height)
            }
            DisplayChoice::Fixed(w, h) => {
                window.set_resizable(true);
                window.set_fullscreen(None);
                let size = clamp_size(u32::from(w), u32::from(h));
                // The size it returns (if applied at once) is not needed: Resized follows either way.
                let _ = window.request_inner_size(PhysicalSize::new(u32::from(size.0), u32::from(size.1)));
                size
            }
        };
        // Not for scripted runs, which pass the password in the environment.
        if self.settings.env_password.is_none() {
            self.recent.store(&request);
        }
        self.scale = request.scale;
        self.session_size = (width, height);
        self.pan = (0.0, 0.0);
        let scale_factor = Some(scale_percent(window.scale_factor()));
        tracing::info!(width, height, scale_factor, "session size");
        let s = &self.settings;
        // GPU composition needs the window's device; without one the framebuffer composes. With
        // pictures on the GPU, each connection's decoder follows the window's device, and decodes
        // on the CPU once the device no longer takes them.
        let gpu_pictures = self.path.gpu_pictures();
        let composed = self.path.gpu_compose().then(crate::compose::ComposedOutput::default);
        let graphics = composed.as_ref().zip(self.display.as_ref()).map(|(output, display)| {
            crate::compose::sink_factory(display.clone(), output.clone(), s.smoothing, gpu_pictures)
        });
        let composed = composed.filter(|_| graphics.is_some());
        let decode = if gpu_pictures && graphics.is_some() { rmstsc_session::H264Decode::Gpu } else { rmstsc_session::H264Decode::Cpu };
        self.handled_gpu_failure = None;
        self.composed_shown = crate::compose::Shown::default();
        self.recovering = None;
        let certificate = self.certificate_mode(&request.host, request.port);
        let s = &self.settings;
        let target = Target {
            host: request.host.clone(),
            port: request.port,
            username: request.user.clone(),
            domain: request.domain.clone(),
            password: Secret::new(request.password.expose().to_owned()),
            width,
            height,
            accept_invalid_certificate: s.accept_invalid_certificate,
            allow_tls_only: s.allow_tls_only,
            pinned_cert_sha256: certificate.pin(),
            ask_about_certificate: certificate.asks(),
            silence_timeout: None,
            scale_factor,
            sound: s.sound,
            clipboard: self.clipboard.backend_factory().map(rmstsc_session::ClipboardFactory::new),
            udp: s.udp.then_some(rmstsc_session::UdpOffer::Default),
            h264: self.path.h264,
            decode,
            graphics,
            own_transport: s.own_transport.then(|| rmstsc_session::QuicOffer::for_rdp_port(request.port, s.quic_port)).flatten(),
        };
        self.rejected = None;
        self.current = Some(Current {
            key: Self::credential_key(&request.host, request.port, &request.user),
            host: request.host.clone(),
            port: request.port,
            request: request.duplicate(),
            asks_about_certificate: certificate.asks(),
            remember: request.remember.then(|| Secret::new(request.password.expose().to_owned())),
            from_store,
            scale_factor,
        });
        self.stats = SessionStats::new(Instant::now());
        self.history = History::default();
        self.next_sample = Some(Instant::now() + SAMPLE_EVERY);
        self.info_open = false;
        self.info_tab = InfoTab::Overview;
        if !request.remember && !from_store {
            // Unticked: remove any password saved earlier for this computer and user.
            if let Some(current) = &self.current {
                remember::after_connect(self.store.as_ref(), &current.key, "", false);
            }
        }
        match session::start(target, composed, self.proxy.clone()) {
            Ok(handle) => {
                self.clipboard_target.set(Some(handle.input.clone()));
                self.session = Some(handle);
                self.form = None;
                self.status = Status::Connecting;
                self.set_title(&format!("{} - connecting - rmstsc", request.host));
                self.apply_size_cap();
            }
            Err(e) => self.open_dialog(Some(format!("Couldn't start the connection: {e}"))),
        }
        self.request_redraw();
    }

    /// Once per connection: the display path it got, so a log shows what the user saw.
    fn log_path(&self) {
        let (h264, composition, decode) = self.path.describe();
        let (backend, adapter) = self.gpu.as_ref().map_or((None, String::new()), |g| (Some(g.adapter().0), g.adapter().1.to_owned()));
        tracing::info!(h264 = %h264, composition = %composition, decode = %decode, ?backend, adapter, "display path");
    }

    fn set_title(&self, title: &str) {
        if let Some(window) = &self.window {
            window.set_title(title);
        }
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn send(&self, events: Events) {
        if events.is_empty() || !self.status.accepts_input() || self.recovering.is_some() {
            return;
        }
        if let Some(session) = &self.session {
            session.input.send(SessionInput::FastPath(events));
        }
    }

    /// In native mode a window may not grow past the session's resolution, as in mstsc. Smart
    /// sizing and full screen have no cap; neither has the dialog.
    fn apply_size_cap(&self) {
        let Some(window) = &self.window else { return };
        let cap = (self.session.is_some() && self.scale == ScaleMode::Native && window.fullscreen().is_none())
            .then(|| PhysicalSize::new(u32::from(self.session_size.0), u32::from(self.session_size.1)));
        window.set_max_inner_size(cap);
    }

    fn current_layout(&self) -> Option<Layout> {
        let gpu = self.gpu.as_ref()?;
        let desktop = gpu.desktop_size()?;
        Some(layout(gpu.surface_size(), desktop, self.scale, self.pan))
    }

    fn use_layout(&mut self, layout: Layout) {
        if let Some((w, h)) = self.gpu.as_ref().and_then(Gpu::desktop_size) {
            self.translator.set_desktop_size(w, h);
        }
        self.translator.set_view(layout.viewport, layout.source);
    }

    fn toggle_smart_sizing(&mut self) {
        self.scale = if self.scale == ScaleMode::Native { ScaleMode::Fit } else { ScaleMode::Native };
        tracing::info!(scale = ?self.scale, "scale mode");
        if self.session.is_some() && self.settings.env_password.is_none() {
            self.recent.store_scale(self.scale);
        }
        self.apply_size_cap();
        self.request_redraw();
    }

    fn set_fullscreen(&self, on: bool) {
        if let Some(window) = &self.window {
            window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
        }
        self.apply_size_cap();
    }

    /// A session window that was maximised (title-bar button, double click, Win+Up, snapping to the
    /// top edge; winit has no event for it, only `Resized`) goes to full screen instead, as in
    /// mstsc. It is restored first: winit's Windows backend saves the window's placement on
    /// entering full screen and puts it back on leaving, so a placement saved while maximised would
    /// come back maximised and bounce straight into full screen again. Restored, leaving full
    /// screen returns the normal window it had before.
    fn maximised_to_fullscreen(&self) {
        // Not on macOS: zooming a window is not full screen there, and winit answers `is_maximized` by
        // changing the window's style mask for a moment, which AppKit refuses with an exception (it
        // ends the program) while the window leaves full screen.
        if cfg!(target_os = "macos") {
            return;
        }
        let Some(window) = &self.window else { return };
        if maximise_to_fullscreen(self.session.is_some(), window.is_maximized(), window.fullscreen().is_some()) {
            tracing::info!("maximised: full screen instead");
            window.set_maximized(false);
            self.set_fullscreen(true);
        }
    }

    fn disconnect(&mut self) {
        if let Some(session) = &self.session {
            session.close();
        }
    }

    fn minimise(&self, event_loop: &ActiveEventLoop) {
        let Some(window) = &self.window else { return };
        // macOS ignores minimising a full-screen window. Hiding the program (as Cmd+H does) leaves
        // the full-screen space, and a click on its Dock icon brings the session back.
        #[cfg(target_os = "macos")]
        if window.fullscreen().is_some() {
            use winit::platform::macos::ActiveEventLoopExtMacOS as _;
            event_loop.hide_application();
            return;
        }
        #[cfg(not(target_os = "macos"))]
        let _ = event_loop;
        window.set_minimized(true);
    }

    fn keyboard(&mut self, event: &KeyEvent) {
        let PhysicalKey::Code(code) = event.physical_key else { return };
        let pressed = event.state == ElementState::Pressed;
        let chord = self.modifiers.control_key() && self.modifiers.alt_key();
        if pressed && !event.repeat && chord && matches!(code, KeyCode::Enter | KeyCode::Pause) {
            let fullscreen = self.window.as_ref().is_some_and(|w| w.fullscreen().is_some());
            self.set_fullscreen(!fullscreen);
            self.swallow_release = Some(code);
            return;
        }
        if pressed && !event.repeat && chord && code == KeyCode::KeyS {
            self.toggle_smart_sizing();
            self.swallow_release = Some(code);
            return;
        }
        if !pressed && self.swallow_release == Some(code) {
            self.swallow_release = None;
            return;
        }
        let events = self.translator.key(code, pressed);
        self.send(events);
    }

    /// Shows the server's pointer shapes instead of the local arrow, like mstsc.
    fn pointer_event(&self, event_loop: &ActiveEventLoop, pointer: PointerEvent) {
        let Some(window) = &self.window else { return };
        match pointer {
            PointerEvent::Default => {
                window.set_cursor(CursorIcon::Default);
                window.set_cursor_visible(true);
            }
            PointerEvent::Hidden => window.set_cursor_visible(false),
            PointerEvent::Position { .. } => {}
            PointerEvent::Shape(shape) => {
                match CustomCursor::from_rgba(shape.rgba.to_vec(), shape.width, shape.height, shape.hotspot_x, shape.hotspot_y) {
                    Ok(source) => {
                        window.set_cursor(event_loop.create_custom_cursor(source));
                        window.set_cursor_visible(true);
                    }
                    Err(e) => tracing::warn!(error = %e, width = shape.width, height = shape.height, "unusable pointer shape"),
                }
            }
        }
    }

    fn session_event(&mut self, event_loop: &ActiveEventLoop, event: SessionEvent) {
        match event {
            SessionEvent::FrameReady => {
                self.stats.updates.add(Instant::now());
                self.request_redraw();
            }
            SessionEvent::InputReset => {
                let locks = rmstsc_platform::lock_keys();
                let events = self.translator.reset(LockKeys { caps: locks.caps, num: locks.num, scroll: locks.scroll });
                // Sent even though the status is about to become Connected.
                if let Some(session) = &self.session {
                    session.input.send(SessionInput::FastPath(events));
                }
            }
            SessionEvent::Pointer(pointer) => self.pointer_event(event_loop, pointer),
            // The session stops right after; then the user is asked.
            SessionEvent::CertificateRejected(certificate) => self.rejected = Some(certificate),
            SessionEvent::Connecting { .. } => {}
            SessionEvent::Connected => {
                tracing::info!("connected");
                self.log_path();
                self.status = Status::Connected;
                self.stats.connected(Instant::now());
                if let Some(dump) = &mut self.dump {
                    dump.connected(Instant::now());
                }
                if let Some(keys) = &mut self.remote_keys {
                    keys.connected(Instant::now());
                }
                if let Some(lose) = &mut self.lose_device {
                    lose.connected(Instant::now());
                }
                if let Some(current) = &mut self.current {
                    // The login worked: now it is safe to save the password, if asked to.
                    if let Some(password) = current.remember.take() {
                        remember::after_connect(self.store.as_ref(), &current.key, password.expose(), true);
                    }
                    let title = format!("{} - rmstsc", current.host);
                    self.set_title(&title);
                }
                self.request_redraw();
            }
            SessionEvent::Paused => {
                tracing::info!("paused: no packet from the computer; the session is kept");
                if self.status == Status::Connected {
                    self.status = Status::Paused { since: Instant::now() };
                    self.stats.paused(Instant::now());
                    // Nothing goes to the session while paused; the held keys are forgotten here
                    // and let go on the remote side (the server releases them, and the reset
                    // before `Resumed` sends their release).
                    drop(self.translator.focus_lost());
                }
                self.request_redraw();
            }
            SessionEvent::Resumed => {
                tracing::info!("resumed");
                self.stats.resumed(Instant::now());
                if matches!(self.status, Status::Paused { .. }) {
                    self.status = Status::Connected;
                }
                self.request_redraw();
            }
            SessionEvent::Reconnecting { attempt, delay } => {
                tracing::info!(attempt, delay_ms = delay.as_millis(), "reconnecting");
                let now = Instant::now();
                // A pause the connection did not come back from ends here.
                self.stats.resumed(now);
                self.stats.link_lost(now);
                let down_since = match self.status {
                    Status::Reconnecting { down_since, .. } => down_since,
                    _ => now,
                };
                let first_connection = matches!(self.status, Status::Connecting);
                if !first_connection {
                    self.status = Status::Reconnecting { attempt, down_since, next_try: now + delay };
                    let events = self.translator.focus_lost();
                    drop(events); // nothing can be sent while the link is down; just forget held keys
                }
                self.request_redraw();
            }
            SessionEvent::Stopped(reason) => {
                tracing::info!(?reason, "stopped");
                self.stopped = Some(reason);
                self.clipboard_target.set(None);
                self.session = None;
                self.recovering = None;
                let current = self.current.take();
                let rejected = self.rejected.take();
                if let Some(current) = &current
                    && reason == StopReason::AuthFailed
                    && current.from_store
                {
                    remember::after_auth_failure(self.store.as_ref(), &current.key);
                }
                // Unattended dumps never fall back to the dialog.
                if let Some(dump) = &mut self.dump {
                    if !dump.finished() {
                        tracing::error!(?reason, "the session stopped before every frame was dumped");
                        dump.failed = true;
                    }
                    event_loop.exit();
                    return;
                }
                if self.closing || reason == StopReason::UserClosed && self.form.is_none() && self.settings.host.is_some() && self.settings.env_password.is_some() {
                    event_loop.exit();
                    return;
                }
                if let Some(window) = &self.window {
                    window.set_fullscreen(None);
                    window.set_cursor(CursorIcon::Default);
                    window.set_cursor_visible(true);
                }
                // A certificate the user has to decide on: ask, and connect again only if told to.
                // Nothing was sent to the server but its TLS handshake, so this is no password retry.
                if reason == StopReason::CertificateRejected
                    && let (Some(current), Some(certificate)) = (current, rejected)
                    && current.asks_about_certificate
                {
                    let mode = self.certificate_mode(&current.host, current.port);
                    let prompt = CertificatePrompt::new(&current.host, current.port, certificate, mode);
                    self.asking = Some(Asking { prompt, request: current.request, from_store: current.from_store });
                    self.form = None;
                    self.status = Status::Connecting;
                    self.set_title("rmstsc");
                    self.apply_size_cap();
                    self.request_redraw();
                    return;
                }
                let message = (reason != StopReason::UserClosed).then(|| stop_message(reason));
                self.open_dialog(message);
                self.apply_size_cap();
            }
        }
    }

    fn handle_ui_action(&mut self, event_loop: &ActiveEventLoop, action: UiAction) {
        match action {
            UiAction::Connect => {
                let Some(form) = &mut self.form else { return };
                match form.validate() {
                    Ok(request) => self.connect(request, false),
                    Err(e) => form.error = Some(e.to_string()),
                }
            }
            UiAction::Cancel => {
                self.closing = true;
                event_loop.exit();
            }
            UiAction::CertificateConnect | UiAction::CertificateCancel => {
                let Some(asking) = self.asking.take() else { return };
                match asking.prompt.decide(action == UiAction::CertificateConnect) {
                    Decision::Accept { sha256, remember } => {
                        self.trust.accept(&asking.prompt.host, asking.prompt.port, sha256, remember);
                        self.connect(asking.request, asking.from_store);
                    }
                    Decision::Cancel => {
                        tracing::info!(host = %asking.prompt.host, port = asking.prompt.port, "server certificate not accepted");
                        self.open_dialog(None);
                    }
                }
            }
            UiAction::TryNow => {
                if let Some(session) = &self.session {
                    session.retry_now.trigger();
                }
            }
            UiAction::Disconnect => self.disconnect(),
            UiAction::ToggleSmartSizing => self.toggle_smart_sizing(),
            UiAction::Minimise => self.minimise(event_loop),
            UiAction::LeaveFullscreen => self.set_fullscreen(false),
            UiAction::TogglePin => self.pin_bar_pinned = !self.pin_bar_pinned,
            UiAction::ToggleInfo => self.info_open = !self.info_open,
            UiAction::ShowInfoTab(tab) => self.info_tab = tab,
            UiAction::SetPan { horizontal, pan } => {
                if horizontal {
                    self.pan.0 = pan;
                } else {
                    self.pan.1 = pan;
                }
            }
        }
        self.request_redraw();
    }

    /// What composes the session's picture, for the picture rows and the decode-time graph.
    fn composer(&self) -> Composer {
        match &self.session {
            None => Composer::None,
            Some(session) if session.composed.is_some() => Composer::Sink { composing: self.composed_shown.composing },
            Some(_) => Composer::Framebuffer,
        }
    }

    /// Once a second while a session exists: one sample of every graph's series
    /// (`crate::history`), whether or not the panel is open. Costs a wake-up a second, one query of
    /// the OS's statistics of the session socket and a few short locks; it draws nothing (the open
    /// panel redraws on its own tick).
    fn sample_history(&mut self, now: Instant) {
        let Some(due) = self.next_sample else { return };
        let Some(session) = &self.session else {
            self.next_sample = None;
            return;
        };
        if now < due {
            return;
        }
        // Whole seconds the window missed (the machine slept, the loop was held up) are gaps.
        let missed = now.saturating_duration_since(due).as_secs().min(crate::graph::SAMPLES as u64);
        for _ in 0..missed {
            self.history.record(now, Moment::Waiting);
        }
        let moment = if matches!(self.status, Status::Reconnecting { .. } | Status::Paused { .. }) || self.recovering.is_some() {
            Moment::Down
        } else if self.status != Status::Connected {
            Moment::Waiting
        } else {
            let totals = session.media.totals();
            let quic = session.own.as_ref().and_then(|o| o.stats());
            // Averaged per H.264 frame with a graphics sink, per picture otherwise, as the Decode
            // time row is.
            let decode = match self.composer() {
                Composer::None => None,
                Composer::Sink { .. } => Some((totals.h264_frame_time, totals.h264_frames)),
                Composer::Framebuffer => Some((totals.picture_time, totals.pictures)),
            };
            Moment::Connected(Reading {
                tcp: quic.is_none().then(|| session.link.stats()).flatten().map(|s| (s.round_trip, s.bytes_in, s.bytes_out)),
                quic: quic.map(|q| (q.round_trip, q.bytes_in, q.bytes_out)),
                udp_round_trip: session.udp.round_trip().and_then(|r| r.smoothed),
                udp: session.udp.traffic(),
                frame_rate: self.stats.frames.per_second(now),
                decode,
            })
        };
        self.history.record(now, moment);
        self.next_sample = Some(if missed > 0 { now + SAMPLE_EVERY } else { due + SAMPLE_EVERY });
    }

    /// The connection-info panel's rows and graphs. The TCP round trip comes from the OS's
    /// statistics of the session socket; the traffic adds the UDP transport's own counters to the
    /// socket's, naming UDP's share once it carries part of the session. While reconnecting, or
    /// where the OS has no statistics, they read "—". The UDP round trip and retransmits are the
    /// UDP transport's own, shown while a tunnel is up. The picture rows come from the session's
    /// recent graphics frames and the display path (`crate::media_rows`); the graphs from the
    /// history (`crate::history`), each left out until its series had a value. The tiles and the
    /// overview take short forms of the same numbers.
    fn info_panel(&mut self, link: Link, certificate: &str) -> InfoPanel {
        let now = Instant::now();
        let udp_state = self.session.as_ref().map_or(rmstsc_session::UdpState::Unknown, |s| s.udp.get());
        let udp_round_trip = self.session.as_ref().and_then(|s| s.udp.round_trip());
        let udp_traffic = self.session.as_ref().and_then(|s| s.udp.traffic());
        let udp_carries = udp_state == rmstsc_session::UdpState::InUse && udp_traffic.is_some();
        let mut glance = Glance {
            round_trip_udp: udp_round_trip.and_then(|r| r.smoothed).map(format_round_trip),
            round_trip_tcp: None,
            round_trip_quic: None,
            receiving: "—".to_owned(),
            receiving_udp: None,
        };
        let own = self.session.as_ref().and_then(|s| s.own.as_ref());
        let quic = own.and_then(|o| o.stats());
        // Inside QUIC the traffic is the QUIC connection's (a TCP socket of an earlier connection of
        // the same run may still be held).
        let tcp = if quic.is_some() { None } else { self.session.as_ref().and_then(|s| s.link.stats()) };
        let (tcp_round_trip, receiving, sending) = match tcp {
            None if let Some(quic) = &quic => {
                let received = self.stats.received.sample(now, quic.bytes_in);
                glance.round_trip_quic = Some(format_round_trip(quic.round_trip));
                glance.receiving = format_bit_rate(received);
                (
                    "—".to_owned(),
                    format_traffic(received, quic.bytes_in, None),
                    format_traffic(self.stats.sent.sample(now, quic.bytes_out), quic.bytes_out, None),
                )
            }
            Some(stats) => {
                let udp = udp_traffic.unwrap_or_default();
                let (total_in, total_out) = (stats.bytes_in.saturating_add(udp.bytes_received), stats.bytes_out.saturating_add(udp.bytes_sent));
                let udp_in = udp_carries.then(|| self.stats.received_udp.sample(now, udp.bytes_received));
                let udp_out = udp_carries.then(|| self.stats.sent_udp.sample(now, udp.bytes_sent));
                let received = self.stats.received.sample(now, total_in);
                glance.round_trip_tcp = Some(format_round_trip(stats.min_round_trip.unwrap_or(stats.round_trip)));
                glance.receiving = format_bit_rate(received);
                glance.receiving_udp = udp_in.map(format_bit_rate);
                (
                    format_tcp_round_trip(stats.round_trip, stats.min_round_trip),
                    format_traffic(received, total_in, udp_in),
                    format_traffic(self.stats.sent.sample(now, total_out), total_out, udp_out),
                )
            }
            None => ("—".to_owned(), "—".to_owned(), "—".to_owned()),
        };
        let state = match (link, &self.status) {
            (Link::Reconnecting, Status::Reconnecting { attempt, .. }) => format!("Reconnecting (attempt {attempt})"),
            (Link::Reconnecting, _) => "Reconnecting".to_owned(),
            (Link::Connected, Status::Paused { .. }) => "Paused (network lost)".to_owned(),
            (Link::Connected, Status::Connected) => "Connected".to_owned(),
            (Link::Connected, _) => "Connecting".to_owned(),
        };
        // The desktop the window shows, which follows the server's size changes.
        let resolution = format_resolution(
            self.gpu.as_ref().and_then(Gpu::desktop_size),
            self.session_size,
            self.current.as_ref().and_then(|c| c.scale_factor),
        );
        let scaling = match self.scale {
            ScaleMode::Native => "Native, 1:1 with scrollbars",
            ScaleMode::Fit => "Smart sizing (fit)",
            ScaleMode::Stretch => "Stretched",
        };
        let up_for = self.stats.connected_for(now).map_or("—".to_owned(), format_duration);
        let composer = self.composer();
        let media = self.session.as_ref().map(|s| s.media.snapshot()).unwrap_or_default();
        let adapter = media_rows::adapter_row(self.gpu.as_ref().map(|g| {
            let (backend, name) = g.adapter();
            (backend, name, g.is_software())
        }));
        let transport = match own {
            Some(own) => {
                let paused_for = match self.status {
                    Status::Paused { since } => Some(now.saturating_duration_since(since)),
                    _ => None,
                };
                media_rows::own_transport_row(own.current(), paused_for, udp_state)
            }
            None => media_rows::transport_row(udp_state),
        };
        let mut network = vec![("State", state), ("Transport", transport)];
        if quic.is_some() {
            network.push(("Round trip, QUIC", media_rows::quic_round_trip_row(quic.as_ref())));
        }
        // Only while a UDP tunnel is up; the graphics' path once they moved onto it.
        if udp_round_trip.is_some() {
            network.push(("Round trip, UDP", format_udp_round_trip(udp_round_trip)));
        }
        if quic.is_none() {
            network.push(("Round trip, TCP", tcp_round_trip));
        }
        network.extend([("Receiving", receiving), ("Sending", sending)]);
        if quic.is_some() {
            network.push(("Packets lost", media_rows::lost_packets_row(quic.as_ref())));
            network.push(("Path packet size", media_rows::path_packet_size_row(quic.as_ref())));
        }
        if let Some(udp) = udp_traffic {
            network.push(("Retransmits, UDP", format_retransmits(self.history.retransmits.latest(), udp.retransmits)));
        }
        let mut session_rows = vec![("Connected for", up_for), ("Reconnects", format_reconnects(self.stats.reconnects(), self.stats.last_outage()))];
        // With the own transport: a pause keeps the connection, so it is counted beside them.
        if own.is_some() {
            session_rows.push(("Pauses", media_rows::pauses_row(self.stats.pauses(), self.stats.last_pause())));
        }
        session_rows.extend([
            ("Clipboard", if self.clipboard.is_available() { "Shared" } else { "Off" }.to_owned()),
            ("Audio", if self.settings.sound { "Played here" } else { "Off" }.to_owned()),
            ("Certificate", certificate.to_owned()),
        ]);
        let h = &self.history;
        let graphs = InfoGraphs {
            round_trip: h.round_trip_graph(),
            traffic: h.traffic_graph(),
            retransmits: h.retransmit_graph(),
            frame_rate: h.frame_rate_graph(),
            decode_time: h.decode_time_graph(),
        };
        InfoPanel {
            tab: self.info_tab,
            sections: vec![
                ("NETWORK", network),
                (
                    "DISPLAY",
                    vec![
                        ("Frame rate", format_rate(self.stats.frames.per_second(now))),
                        // Every changed rectangle the server sends; one frame usually carries many.
                        ("Regions updated", format_rate(self.stats.updates.per_second(now))),
                        ("Resolution", resolution),
                        ("Scaling", scaling.to_owned()),
                        ("Codec", media_rows::codec_row(&media, composer)),
                        ("Decode", media_rows::decode_row(&media, composer, self.path.cpu_decode.as_ref())),
                        ("Composition", media_rows::composition_row(composer, self.path.cpu_compose.as_deref())),
                        ("Graphics adapter", adapter),
                        ("Decode time", media_rows::decode_time_row(&media, composer)),
                        ("Frame size", media_rows::frame_size_row(&media, composer)),
                    ],
                ),
                (
                    "SESSION",
                    session_rows,
                ),
            ],
            glance,
            graphs,
        }
    }

    /// `--log-info-panel`: the panel's rows, as the panel would show them, at most every 5 s while
    /// a session is connected. They hold no secrets (sizes, rates, the certificate's mode).
    fn log_info_panel(&mut self, link: Link, certificate: &str) {
        const EVERY: Duration = Duration::from_secs(5);
        let now = Instant::now();
        let due = self.info_logged.is_none_or(|at| now.duration_since(at) >= EVERY);
        if !self.settings.log_info_panel || !due || !matches!(self.status, Status::Connected) {
            return;
        }
        self.info_logged = Some(now);
        for (section, rows) in self.info_panel(link, certificate).sections {
            for (name, value) in rows {
                tracing::info!(section, row = name, value = %value, "info panel");
            }
        }
    }

    /// Whether system keys go to the session now: focused, full screen and connected (decision 2).
    fn capturing(&self) -> bool {
        let fullscreen = self.window.as_ref().is_some_and(|w| w.fullscreen().is_some());
        let connected = self.session.is_some() && self.form.is_none();
        connected && rmstsc_platform::should_capture(rmstsc_platform::CaptureState { focused: self.focused, fullscreen })
    }

    fn update_capture(&self) {
        let fullscreen = self.window.as_ref().is_some_and(|w| w.fullscreen().is_some());
        let connected = self.session.is_some() && self.form.is_none();
        let state = rmstsc_platform::CaptureState { focused: self.focused && connected, fullscreen };
        if self.capture_state.replace(Some(state)) != Some(state) {
            tracing::info!(
                focused = self.focused,
                connected,
                fullscreen,
                capturing = rmstsc_platform::should_capture(state),
                "system-key capture"
            );
        }
        self.system_keys.set_state(state);
    }

    /// Brings the shown picture up to date: shows a new composed output, or uploads what changed
    /// in the framebuffer. Returns the pixels uploaded (`None` when nothing was) and the frames
    /// composed since the last call.
    fn refresh_desktop(&mut self) -> (Option<u64>, u64) {
        let mut composed_frames = 0;
        let uploaded_pixels = match (&mut self.gpu, &self.session) {
            (Some(gpu), Some(session)) => {
                // GPU composition: a new output texture is shown once; its frames need no upload.
                if let Some(composed) = &session.composed {
                    let news = composed.take_news(&mut self.composed_shown);
                    if let Some(texture) = &news.show {
                        gpu.show_texture(texture);
                    }
                    composed_frames = news.frames;
                }
                if self.composed_shown.composing {
                    // Bitmaps outside the graphics pipeline are not shown while it composes; they
                    // are dropped so a later switch back does not upload them late.
                    session.framebuffer.take_dirty(|_| ());
                    None
                } else {
                    gpu.upload(&session.framebuffer)
                }
            }
            _ => None,
        };
        if uploaded_pixels.is_some() || (composed_frames > 0 && self.composed_shown.composing) {
            self.stats.frames.add(Instant::now());
        }
        (uploaded_pixels, composed_frames)
    }

    /// `--dump-frames`: writes the picture for every time now due; after the last, closes the
    /// session (the client then exits). A failure is logged and remembered for the exit code.
    fn dump_due(&mut self) {
        let Some(due) = self.dump.as_mut().map(|d| d.take_due(Instant::now())).filter(|d| !d.is_empty()) else { return };
        // The picture the next redraw would show, so a dump does not lag one frame behind.
        let _ = self.refresh_desktop();
        for seconds in due {
            let Some(dump) = &self.dump else { return };
            let path = dump.path(seconds);
            let composing = self.composed_shown.composing;
            let format = self.gpu.as_ref().and_then(Gpu::shown_format);
            let written = self
                .gpu
                .as_ref()
                .context("no graphics device")
                .and_then(Gpu::read_shown)
                .and_then(|image| crate::dump::write_png(&path, &image).map(|()| (image.width, image.height)));
            match written {
                Ok((width, height)) => {
                    tracing::info!(path = %path.display(), width, height, ?format, composing, "frame dumped");
                }
                Err(error) => {
                    tracing::error!(path = %path.display(), error = %format!("{error:#}"), "cannot dump the frame");
                    if let Some(dump) = &mut self.dump {
                        dump.failed = true;
                    }
                }
            }
        }
        self.request_redraw();
        if self.dump.as_ref().is_some_and(crate::dump::DumpPlan::finished) {
            tracing::info!("every frame dumped; closing the session");
            self.closing = true;
            self.disconnect();
        }
    }

    /// `--remote-keys`: sends every scripted key and mouse event now due to the session, through
    /// the same translator and input queue as the keyboard and mouse. Events that fall due while
    /// the session is not connected (a reconnect) are dropped, with a warning.
    fn remote_keys_due(&mut self) {
        let Some(keys) = self.remote_keys.as_mut() else { return };
        let due = keys.take_due(Instant::now());
        if due.is_empty() {
            return;
        }
        for item in due {
            match item {
                crate::remote_keys::Due::Step(index) => {
                    let Some(keys) = &self.remote_keys else { return };
                    let Some(step) = keys.script.0.get(index) else { continue };
                    tracing::info!(step = index + 1, of = keys.script.0.len(), "remote keys: {}", step.describe());
                    if let crate::remote_keys::Step::Text(text) = step {
                        tracing::debug!(text = %text, "remote keys: typing");
                    }
                }
                crate::remote_keys::Due::Input(input) => {
                    let events = input.events(&mut self.translator);
                    if !self.status.accepts_input() || self.session.is_none() {
                        tracing::warn!("remote keys: the session is not connected; a key or mouse event was dropped");
                    }
                    self.send(events);
                }
            }
        }
        if self.remote_keys.as_ref().is_some_and(crate::remote_keys::RemoteKeys::finished) {
            tracing::info!("remote keys: script done");
        }
    }

    /// A device for the window in the ladder's mode, on the first adapter that works (`previous`:
    /// the backend of a device that was lost). The ladder follows what was built.
    fn build_gpu(&mut self, window: Arc<Window>, previous: Option<wgpu::Backend>) -> anyhow::Result<Gpu> {
        self.device_number += 1;
        let number = self.device_number;
        let proxy = self.proxy.clone();
        let gpu = Gpu::new(window, self.ladder.mode(), previous, move |reason| {
            // Never blocks: wgpu may call this from inside any of its calls.
            let _ = proxy.send_event(UserEvent::DeviceLost { device: number, reason: reason.to_owned() });
        })?;
        let wanted_pictures = self.ladder.mode().gpu_pictures;
        if wanted_pictures && gpu.display_device().gpu_pictures.is_none() {
            self.ladder.without_gpu_pictures();
        }
        if gpu.is_software() {
            self.ladder.on_software();
        }
        // The compositor is checked once, on the first device: without it the framebuffer composes
        // for the whole run.
        if self.compositor.is_none() && self.settings.asked.gpu_compose {
            let probed = gpu.probe_compositor();
            if let Err(why) = &probed {
                tracing::warn!(%why, "the GPU compositor cannot be created; the desktop is composed on the CPU");
                self.ladder.without_gpu_compose();
            }
            self.compositor = Some(probed);
        }
        let pictures = match &self.pictures_off {
            Some(why) => Err(why.clone()),
            None => crate::path::gpu_pictures(cfg!(windows), gpu.adapter().0, gpu.gpu_pictures_status()),
        };
        if wanted_pictures && let Err(why) = &pictures {
            // A later device is not asked for them again (the ladder), so the reason stays.
            self.pictures_off.get_or_insert_with(|| why.clone());
        }
        self.path = Path::resolve(self.settings.asked, self.compositor.as_ref().unwrap_or(&Ok(())), &pictures);
        match &self.display {
            Some(display) => display.set(gpu.display_device()),
            None => self.display = Some(DisplaySlot::new(gpu.display_device())),
        }
        Ok(gpu)
    }

    /// The window's device `number` was lost (or its surface): build a new one, one rung lower when
    /// it keeps being lost, or give up. The session stays connected: the framebuffer is uploaded
    /// again; with GPU composition the connection is resumed, since its picture state was on the
    /// lost device.
    fn device_lost(&mut self, event_loop: &ActiveEventLoop, number: u64, reason: &str) {
        let (Some(window), Some(old)) = (self.window.clone(), self.gpu.as_ref()) else { return };
        if number != self.device_number {
            tracing::debug!(number, %reason, "an earlier graphics device was lost; already replaced");
            return;
        }
        let since = Instant::now();
        // A sink on this device then stops, and the window asks for its connection to be resumed.
        old.mark_lost(reason);
        let (backend, adapter) = old.adapter();
        tracing::warn!(%reason, ?backend, adapter, "the graphics device was lost; rebuilding the display");
        let step = match self.ladder.on_loss(since) {
            LossAction::GiveUp => {
                let error = anyhow::anyhow!(
                    "the graphics device was lost {REPEAT_LIMIT} times within a minute even on the software adapter ({reason})"
                );
                return self.give_up(event_loop, error);
            }
            LossAction::Rebuild { step, .. } => step,
        };
        if let Some(step) = step {
            tracing::warn!("{}", step.describe());
            if step == StepDown::GpuPicturesOff {
                self.pictures_off.get_or_insert(CpuDecode::SteppedDown);
            }
        }
        // Everything on the dead device goes first: the overlay's renderer and textures with it.
        self.gpu = None;
        self.egui = None;
        let gpu = match self.build_gpu(window.clone(), Some(backend)) {
            Ok(gpu) => gpu,
            Err(error) => return self.give_up(event_loop, error.context("cannot rebuild the display after the graphics device was lost")),
        };
        let (egui, has_icons) = new_egui(&window, gpu.max_texture_side());
        self.egui = Some(egui);
        self.has_icons = has_icons;
        let (backend, adapter) = gpu.adapter();
        let mode = self.ladder.mode();
        tracing::info!(
            elapsed_ms = since.elapsed().as_millis(),
            ?backend,
            adapter,
            gpu_pictures = gpu.display_device().gpu_pictures.is_some(),
            software = mode.software,
            "display rebuilt after the graphics device was lost"
        );
        self.gpu = Some(gpu);
        if let Some(session) = &self.session {
            match &session.composed {
                Some(composed) => {
                    // Never show a texture of the dead device; the connection is resumed and its
                    // server sends everything again.
                    composed.display_lost();
                    self.recovering = Some(Recovering { since, asked: None, card: DEVICE_RESET_CARD });
                }
                // The framebuffer has every pixel: the new texture gets all of them.
                None => session.framebuffer.invalidate(),
            }
        }
        self.request_redraw();
    }

    /// Nothing can draw the window any more: close the session and exit with `error`.
    fn give_up(&mut self, event_loop: &ActiveEventLoop, error: anyhow::Error) {
        tracing::error!(error = %format!("{error:#}"), "no display left; closing");
        self.failed = Some(error);
        self.closing = true;
        self.gpu = None;
        self.egui = None;
        self.recovering = None;
        match &self.session {
            Some(session) => session.close(),
            None => event_loop.exit(),
        }
    }

    /// While a lost device is being replaced with GPU composition: asks the session to resume the
    /// connection as long as it still draws on the dead device, again after `RESET_RETRY` (a
    /// request while the session is busy is not remembered). Only while connected: a connection
    /// made from now on gets the new device anyway. Done once a connection on the new device is up.
    fn resume_stale_connection(&mut self, now: Instant) {
        let Some(recovering) = &mut self.recovering else { return };
        let Some(session) = &self.session else { return };
        if self.status != Status::Connected {
            return;
        }
        let Some(sink) = session.composed.as_ref().and_then(crate::compose::ComposedOutput::stale_sink) else {
            let (backend, adapter) = self.gpu.as_ref().map_or((None, String::new()), |g| (Some(g.adapter().0), g.adapter().1.to_owned()));
            tracing::info!(
                elapsed_ms = now.saturating_duration_since(recovering.since).as_millis(),
                ?backend,
                adapter,
                "display recovered: the resumed connection composes"
            );
            self.recovering = None;
            self.request_redraw();
            return;
        };
        if recovering.asked.is_some_and(|(asked, at)| asked == sink && now.saturating_duration_since(at) < RESET_RETRY) {
            return;
        }
        tracing::info!(sink, "asking the session to resume the connection");
        session.display_reset.request();
        recovering.asked = Some((sink, now));
    }

    /// The running connection could not use the decoder's pictures on the GPU (they could not be
    /// opened on the window's device, or came from another adapter): its H.264 updates are left
    /// out. From now on H.264 is decoded on the CPU for this run, and the connection is resumed the
    /// way a lost device resumes it (`resume_stale_connection`): with the reconnect cookie, not
    /// counted as a reconnect attempt, and never retried after a failed login.
    fn gpu_pictures_failed(&mut self, now: Instant) {
        let Some(session) = &self.session else { return };
        let Some((sink, why)) = session.composed.as_ref().and_then(crate::compose::ComposedOutput::gpu_pictures_failure) else { return };
        if self.handled_gpu_failure == Some(sink) {
            return;
        }
        self.handled_gpu_failure = Some(sink);
        tracing::warn!(%why, sink, "the GPU decoder's pictures cannot be used; resuming the connection with H.264 decoded on the CPU");
        self.pictures_off = Some(CpuDecode::FailedInSession(why.clone()));
        self.path.cpu_decode = Some(CpuDecode::FailedInSession(why));
        self.ladder.without_gpu_pictures();
        // The resumed connection's decoder asks the display which adapter takes pictures.
        if let Some(display) = &self.display {
            display.set(crate::compose::DisplayDevice { gpu_pictures: None, ..display.current() });
        }
        if self.recovering.is_none() {
            self.recovering = Some(Recovering { since: now, asked: None, card: DECODER_FAILED_CARD });
        }
        self.request_redraw();
    }

    /// `--debug-lose-device-at`: destroys the window's device at every time now due.
    fn lose_device_due(&mut self) {
        let Some(plan) = self.lose_device.as_mut() else { return };
        let due = plan.take_due(Instant::now());
        if due.is_empty() {
            return;
        }
        for seconds in due {
            if let Some(gpu) = &self.gpu {
                tracing::warn!(seconds, "--debug-lose-device-at: destroying the graphics device");
                gpu.destroy_device();
            }
        }
        // The next frame finds the device dead, should wgpu not have reported it yet.
        self.request_redraw();
    }

    /// The exit code must report a failure: a dump failed or did not happen.
    pub fn dump_failed(&self) -> bool {
        self.dump.as_ref().is_some_and(|d| d.failed || !d.finished())
    }

    /// Draws one frame; what it achieved decides when a hidden window is shown.
    fn redraw(&mut self, event_loop: &ActiveEventLoop) -> crate::reveal::Frame {
        // Full screen and the session come and go between frames; keep the capture in step.
        self.update_capture();
        let Some(window) = self.window.clone() else { return crate::reveal::Frame::default() };
        let window_size = window.inner_size();
        let at_window_size = self.gpu.as_ref().is_some_and(|g| g.surface_size() == (window_size.width, window_size.height));
        let uploading = Instant::now();
        let (uploaded_pixels, composed_frames) = self.refresh_desktop();
        let upload = uploading.elapsed();
        let empty = Viewport { x: 0.0, y: 0.0, width: 0.0, height: 0.0 };
        let layout = match self.session {
            Some(_) => self.current_layout().unwrap_or(Layout { viewport: empty, source: empty }),
            None => Layout { viewport: empty, source: empty },
        };
        self.use_layout(layout);

        let fullscreen = window.fullscreen().is_some();
        let host = self.current.as_ref().map_or(String::new(), |c| c.host.clone());
        let monitor = window.current_monitor().map_or((1920, 1080), |m| clamp_size(m.size().width, m.size().height));
        // The dialog's row follows the computer being typed; the info panel's is the session's.
        let endpoint = match &self.form {
            Some(form) => form.endpoint(),
            None => self.current.as_ref().map(|c| (c.host.clone(), c.port)),
        };
        let certificate = match endpoint {
            Some((host, port)) => self.certificate_mode(&host, port),
            None => command_line_mode(self.settings.pinned_cert_sha256, self.settings.accept_invalid_certificate)
                .unwrap_or(CertificateMode::System),
        }
        .row_text();
        let show_pin_bar =
            fullscreen && self.session.is_some() && (self.pin_bar_pinned || self.pin_bar_shown || self.info_open);
        let link = if matches!(self.status, Status::Reconnecting { .. }) { Link::Reconnecting } else { Link::Connected };
        let info = (show_pin_bar && self.info_open).then(|| self.info_panel(link, &certificate));
        self.log_info_panel(link, &certificate);
        let scrollbars = (self.session.is_some() && self.scale == ScaleMode::Native && layout.source.width > 0.0)
            .then(|| self.gpu.as_ref().and_then(|g| g.desktop_size().map(|d| (g.surface_size(), d))))
            .flatten()
            .map(|((w, h), (dw, dh))| Scrollbars {
                window: (w as f32, h as f32),
                desktop: (f32::from(dw), f32::from(dh)),
                pan: self.pan,
            });
        let card = self.status.text(Instant::now()).or_else(|| {
            self.recovering.as_ref().map(|r| ("Reconnecting…".to_owned(), r.card.to_owned()))
        });
        let dim = if card.is_some() { RECONNECT_DIM } else { 0.0 };
        let card_try_now = self.status.offers_try_now();
        let can_remember = self.store.is_available();
        let pinned = self.pin_bar_pinned;
        let smart = self.scale != ScaleMode::Native;

        let Some(egui) = self.egui.as_mut() else { return crate::reveal::Frame::default() };
        let raw_input = egui.state.take_egui_input(&window);
        let mut actions = Vec::new();
        let mut dialog_size = None;
        // The root Ui paints nothing itself, so the desktop shows through everywhere egui draws nothing.
        let output = egui.ctx.run_ui(raw_input, |root| {
            let drawn = ui::draw(
                root.ctx(),
                Overlay {
                    form: self.form.as_mut(),
                    certificate_prompt: self.asking.as_mut().map(|a| &mut a.prompt),
                    can_remember,
                    monitor,
                    certificate: &certificate,
                    card: card.clone(),
                    card_try_now,
                    pin_bar: show_pin_bar.then_some(PinBar {
                        host: &host,
                        pinned,
                        smart_sizing: smart,
                        icons: self.has_icons,
                        link,
                        info: info.clone(),
                    }),
                    scrollbars: scrollbars.clone(),
                },
            );
            actions = drawn.actions;
            dialog_size = drawn.dialog_size;
        });
        egui.state.handle_platform_output(&window, output.platform_output);
        let paint_jobs = egui.ctx.tessellate(output.shapes, output.pixels_per_point);
        let frame = UiFrame { paint_jobs, textures: output.textures_delta, pixels_per_point: output.pixels_per_point };
        let present = self.gpu.as_mut().and_then(|gpu| gpu.draw(layout, dim, frame));
        if let Some(failure) = self.gpu.as_mut().and_then(Gpu::take_failure) {
            let number = self.device_number;
            self.device_lost(event_loop, number, failure);
        }
        if self.session.is_some() {
            self.frame_log.redraw(Instant::now(), Redraw { uploaded_pixels, composed_frames, upload, present });
        }
        // While the dialog is shown the window is exactly the dialog, like mstsc's connection dialog.
        let mut resized = false;
        if let Some(size) = dialog_size.filter(|_| self.form.is_some() || self.asking.is_some()) {
            let ppp = f64::from(output.pixels_per_point);
            let wanted = PhysicalSize::new((f64::from(size.x) * ppp).ceil() as u32, (f64::from(size.y) * ppp).ceil() as u32);
            let current = window.inner_size();
            if current.width.abs_diff(wanted.width) > 1 || current.height.abs_diff(wanted.height) > 1 {
                window.set_max_inner_size(None::<PhysicalSize<u32>>);
                let _ = window.request_inner_size(wanted);
                resized = true;
            }
            window.set_resizable(false);
        }
        let drawn = crate::reveal::Frame { presented: present.is_some(), settled: at_window_size && !resized };
        let repaint_delay = output.viewport_output.values().map(|v| v.repaint_delay).min().unwrap_or(Duration::MAX);
        let tick = if self.status.ticks() || self.recovering.is_some() {
            Some(CARD_TICK)
        } else if show_pin_bar && self.info_open {
            Some(INFO_TICK)
        } else {
            None
        };
        self.wake_at = next_wake(Instant::now(), repaint_delay, tick);
        for action in actions {
            self.handle_ui_action(event_loop, action);
        }
        drawn
    }

    /// While the window is hidden: draws frames directly (Windows sends a hidden window no
    /// `RedrawRequested`) until one is presented at the window's final size, then shows the window;
    /// after `REVEAL_TIMEOUT` it shows the window anyway. Does nothing once the window is shown.
    fn draw_while_hidden(&mut self, event_loop: &ActiveEventLoop) {
        for _ in 0..HIDDEN_PASSES {
            if self.reveal.is_shown() || self.closing {
                break;
            }
            // The window takes a new size at once, but its `Resized` event comes only after this
            // handler returns: follow it here, so the frame is drawn at the size it is shown with.
            if let (Some(window), Some(gpu)) = (&self.window, &mut self.gpu) {
                let size = window.inner_size();
                if gpu.surface_size() != (size.width, size.height) {
                    gpu.resize(size.width, size.height);
                }
            }
            let frame = self.redraw(event_loop);
            if let Some(why) = self.reveal.on_frame(Instant::now(), frame) {
                self.show_window(why);
            }
        }
        if let Some(why) = self.reveal.on_tick(Instant::now()) {
            self.show_window(why);
        }
    }

    fn show_window(&self, why: crate::reveal::Why) {
        let Some(window) = &self.window else { return };
        window.set_visible(true);
        let (first_present_ms, shown_ms) = self.reveal.timings();
        let size = window.inner_size();
        let fullscreen = window.fullscreen().is_some();
        match why {
            crate::reveal::Why::FirstFrame => {
                tracing::info!(first_present_ms, shown_ms, width = size.width, height = size.height, fullscreen, "window shown");
            }
            crate::reveal::Why::Timeout => {
                tracing::warn!(first_present_ms, shown_ms, "no finished frame in time; window shown anyway");
            }
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() || self.failed.is_some() {
            return;
        }
        // Starts small and fixed like mstsc's connection dialog; it becomes the session window on
        // Connect. The first frames size it to the dialog exactly, while it is still hidden.
        let attributes = Window::default_attributes()
            .with_title("rmstsc")
            .with_window_icon(crate::icon::window_icon())
            .with_inner_size(winit::dpi::LogicalSize::new(480.0, 420.0))
            .with_resizable(false)
            .with_visible(!START_HIDDEN);
        let created = Instant::now();
        self.reveal =
            if START_HIDDEN { crate::reveal::Reveal::hidden(created) } else { crate::reveal::Reveal::visible(created) };
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(e) => {
                self.failed = Some(e.into());
                event_loop.exit();
                return;
            }
        };
        match self.build_gpu(window.clone(), None) {
            Ok(gpu) => {
                let (egui, has_icons) = new_egui(&window, gpu.max_texture_side());
                self.has_icons = has_icons;
                self.egui = Some(egui);
                self.window = Some(window);
                self.gpu = Some(gpu);
                // The dialog, or a full-screen or sized session window, is set up while hidden.
                self.start_or_ask();
                self.draw_while_hidden(event_loop);
            }
            Err(e) => {
                self.failed = Some(e);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Session(event) => self.session_event(event_loop, event),
            UserEvent::DeviceLost { device, reason } => self.device_lost(event_loop, device, &reason),
            UserEvent::SystemKey(key, pressed) => {
                tracing::debug!(?key, pressed, "captured system key");
                // A release always goes through, so nothing stays held on the remote side.
                if self.session.is_some() && self.form.is_none() && (self.capturing() || !pressed) {
                    let events = self.translator.key(key, pressed);
                    self.send(events);
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // egui sees every event first; what it uses (dialog typing, clicks on the card, scrollbars,
        // the pin bar) does not reach the remote session. Keys are the exception while the session
        // is shown: egui claims every Tab and would move its focus to the pin bar's buttons, which
        // then take all other keys too. It only sees releases then, so none stays down for it.
        let session_shown = self.form.is_none() && self.asking.is_none();
        let session_keys = session_shown && self.status.accepts_input() && self.recovering.is_none();
        let key_pressed = matches!(&event, WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed);
        let key_event = matches!(event, WindowEvent::KeyboardInput { .. });
        let used_by_ui = match (&mut self.egui, &self.window) {
            // Never feed the redraw itself back to egui: it answers "repaint" for almost every event,
            // so passing RedrawRequested made each frame request the next one (the idle dialog drew
            // about 460 frames per second).
            (Some(egui), Some(window)) if !matches!(event, WindowEvent::RedrawRequested) && !(session_keys && key_pressed) => {
                let response = egui.state.on_window_event(window, &event);
                if response.repaint {
                    window.request_redraw();
                }
                response.consumed && !(session_keys && key_event)
            }
            _ => false,
        };
        let to_session = !used_by_ui && session_shown;
        match event {
            WindowEvent::CloseRequested => {
                self.closing = true;
                match &self.session {
                    Some(session) => session.close(),
                    None => event_loop.exit(),
                }
            }
            // Scale only: the session's resolution never follows the window (see plan 2, Task 6).
            WindowEvent::Resized(size) => {
                if let Some(gpu) = &mut self.gpu {
                    gpu.resize(size.width, size.height);
                }
                self.maximised_to_fullscreen();
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                self.redraw(event_loop);
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::KeyboardInput { event, .. } if to_session => self.keyboard(&event),
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = position;
                let scale = self.window.as_ref().map_or(1.0, |w| w.scale_factor());
                let shown = pin_bar_visible(self.pin_bar_shown, position.y, scale);
                if shown != self.pin_bar_shown {
                    self.pin_bar_shown = shown;
                    self.request_redraw();
                }
                if to_session {
                    let events = self.translator.mouse_move(position);
                    self.send(events);
                }
            }
            WindowEvent::MouseInput { state, button, .. } if to_session => {
                let events = self.translator.mouse_button(button, state == ElementState::Pressed);
                self.send(events);
            }
            WindowEvent::MouseWheel { delta, .. } if to_session => {
                let events = self.translator.wheel(delta);
                self.send(events);
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                self.update_capture();
                if !focused {
                    let events = self.translator.focus_lost();
                    self.send(events);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.sample_history(Instant::now());
        self.lose_device_due();
        self.gpu_pictures_failed(Instant::now());
        self.resume_stale_connection(Instant::now());
        self.remote_keys_due();
        self.dump_due();
        // Still hidden: the first frames could not be finished yet; try again (or time out).
        self.draw_while_hidden(event_loop);
        let next_reveal = self.reveal.wake(Instant::now());
        // macOS: the clipboard has no notifications of its own.
        let next_clipboard = self.session.as_ref().and_then(|_| self.clipboard.poll()).map(|after| Instant::now() + after);
        // Sleep until the next timed redraw (egui timers, the reconnect countdown), the history's
        // next sample (no redraw), the next `--dump-frames` time, the next `--remote-keys` event,
        // or the next event.
        if self.wake_at.is_some_and(|at| at <= Instant::now()) {
            self.wake_at = None;
            self.request_redraw();
        }
        let next_dump = self.dump.as_ref().and_then(crate::dump::DumpPlan::next_due);
        let next_key = self.remote_keys.as_ref().and_then(crate::remote_keys::RemoteKeys::next_due);
        let next_loss = self.lose_device.as_ref().and_then(crate::dump::Schedule::next_due);
        match self.wake_at.into_iter().chain(self.next_sample).chain(next_dump).chain(next_key).chain(next_loss).chain(next_reveal).chain(next_clipboard).min() {
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}
