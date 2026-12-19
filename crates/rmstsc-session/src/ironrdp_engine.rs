use std::fmt;
use std::time::Duration;

use ironrdp_client::config::{
    CapabilitiesV8Flags, CapabilitiesV10Flags, CapabilitiesV81Flags, CapabilitiesV103Flags, CapabilitiesV104Flags,
    CapabilitySet, ClipboardType, Config, ConfigBuilder, Destination, StreamConnector, UdpVersion,
};
use ironrdp_client::output_channel::output_channel;
use ironrdp_client::rdp::{AutoReconnectDecision, DesktopUpdate, RdpClient, RdpInputEvent, RdpOutputEvent};
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_connector::{ConnectorError, ConnectorErrorKind};
use ironrdp_tls::CertificateValidation;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp_pdu::rdp::session_info::LogonErrorNotificationType;
use ironrdp_session::GracefulDisconnectReason;
use rmstsc_platform::{Liveness, apply_liveness};
use rmstsc_resilience::{ConnectFailure, SessionEnd};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::certificate::RejectedSlot;
use crate::clipboard::ClipboardFactory;
use crate::engine::{Engine, EngineEvent, offer_frame};
use crate::frame_stats::{EverySecond, FRAMES_TARGET, SessionFrames};
use crate::framebuffer::SharedFramebuffer;
use crate::graphics::GraphicsSinkFactory;
use crate::graphics_adapter::{GraphicsFrame, SinkAdapter};
use crate::input::SessionInput;
use crate::link::SharedLink;
use crate::media::SharedMedia;
use crate::udp::{SharedUdp, UdpState};
use crate::pointer::{PointerEvent, PointerShape};
use crate::quic::{OwnTransport, OwnTransportState};

/// IronRDP's own cookie-reconnect budget; our supervisor applies the real policy
/// on every prompt, so this only bounds IronRDP's internal counter.
const IRONRDP_RECONNECT_ATTEMPTS: u32 = 20;

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// When the OS gives up on a silent link. An idle connection is probed after 5 s and dropped after
/// 5 unanswered probes one second apart (10 s). Data in flight, which the input keepalive above
/// guarantees every 10 s, drops the connection when it stays unacknowledged for 15 s. Without
/// these settings a dead link was noticed after 28 s at best and after minutes at worst.
const LIVENESS: Liveness = Liveness {
    idle: Duration::from_secs(5),
    probe_interval: Duration::from_secs(1),
    probes: 5,
    unacked_limit: Duration::from_secs(15),
};
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A connection attempt (TCP, TLS, NLA, capability exchange) that produces no event for this long is abandoned.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// What mstsc.exe reports about itself in the client info and core data. Servers and brokers log
/// and sometimes filter on these, so a plausible value beats a placeholder. The build is the
/// Windows 11 24H2 build number and the directory is the DLL that hosts mstsc's RDP client.
const CLIENT_BUILD: u32 = 26100;
const CLIENT_DIR: &str = r"C:\Windows\System32\mstscax.dll";
/// Used when the local computer name is unavailable.
const FALLBACK_CLIENT_NAME: &str = "rmstsc";
/// The client name field of the protocol holds 15 characters plus a terminator.
const CLIENT_NAME_MAX_CHARS: usize = 15;

/// The device scale factor for a desktop scale factor: the protocol allows only 100, 140 and 180
/// ([MS-RDPBCGR] 2.2.1.3.2). Windows picks the nearest step the same way.
pub(crate) fn device_scale_factor(desktop_scale: u32) -> u32 {
    match desktop_scale {
        0..=124 => 100,
        125..=159 => 140,
        _ => 180,
    }
}

/// The platform reported to the server, from `std::env::consts::OS`.
fn platform_type(os: &str) -> MajorPlatformType {
    match os {
        "windows" => MajorPlatformType::WINDOWS,
        "macos" => MajorPlatformType::OSX,
        "ios" => MajorPlatformType::IOS,
        "android" => MajorPlatformType::ANDROID,
        "linux" | "freebsd" | "netbsd" | "openbsd" | "dragonfly" | "solaris" | "illumos" => MajorPlatformType::UNIX,
        _ => MajorPlatformType::UNSPECIFIED,
    }
}

/// This computer's name: `COMPUTERNAME` where it is set (Windows, the name mstsc sends), otherwise
/// the host name (Linux, macOS).
fn computer_name(computer_name_env: Option<String>, host_name: Option<String>) -> Option<String> {
    computer_name_env.filter(|name| !name.trim().is_empty()).or(host_name)
}

/// The client name sent to the server: the computer name (as mstsc does), shortened to fit the field.
fn client_name_from(computer_name: Option<String>) -> String {
    let name = computer_name.unwrap_or_default();
    let name = name.trim();
    if name.is_empty() {
        FALLBACK_CLIENT_NAME.to_owned()
    } else {
        name.chars().take(CLIENT_NAME_MAX_CHARS).collect()
    }
}

/// Holds a password; its memory is zeroed on drop. `Debug` and `Display` print `"***"`.
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(s: String) -> Self {
        Self(Zeroizing::new(s))
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

#[derive(Debug)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub domain: Option<String>,
    pub password: Secret,
    pub width: u16,
    pub height: u16,
    /// Skip TLS server-certificate validation. Opens the connection to a man-in-the-middle
    /// that can steal the password; default `false`.
    pub accept_invalid_certificate: bool,
    /// Also offer plain TLS security (no NLA/CredSSP). The server then sees the password
    /// in a graphical login after the TLS handshake; default `false` (NLA only).
    pub allow_tls_only: bool,
    /// Trust the server certificate whose DER bytes hash to this SHA-256 even if strict validation
    /// fails (self-signed or private CA). The pin only adds an exception: a certificate that strict
    /// validation accepts is still accepted. Cannot be combined with `accept_invalid_certificate`.
    pub pinned_cert_sha256: Option<[u8; 32]>,
    /// Let the user decide on a certificate that strict validation rejects and no pin accepts: the
    /// connection attempt then ends right after the TLS handshake, before any credential is sent,
    /// with `EngineEvent::CertificateRejected` and `ConnectFailure::Certificate`, which is never
    /// retried (also not on a reconnect, so a changed certificate stops the session). The window
    /// sets it; off (the headless client), a rejection is an ordinary TLS failure. No effect with
    /// `accept_invalid_certificate`.
    pub ask_about_certificate: bool,
    /// Treat an established session as lost when the server sends nothing at all for this long
    /// (`None` = never, the default). A silently dropped link raises no socket error, so this is the
    /// only way to notice it quickly, but a real server whose desktop is idle also sends nothing and
    /// would be reconnected needlessly. IronRDP at the pinned commit exposes no client request that
    /// makes a healthy server answer (no Refresh Rect or Suppress Output input, no client-initiated
    /// echo), so no probe can tell the two cases apart. Set it only for links that really drop silently.
    /// The connecting phase always has its own fixed timeout. Not applied to a connection inside
    /// QUIC (the own transport), which is paused when silent and ended by its own idle time.
    pub silence_timeout: Option<Duration>,
    /// The local display's scale in percent (175 for 175%), sent at connect so the server draws text
    /// and controls at the same size, as mstsc does. `None` sends nothing (the server uses 100%).
    pub scale_factor: Option<u32>,
    /// Play the session's audio on this computer (RDPSND).
    pub sound: bool,
    /// Share the clipboard with the server through this backend; `None` turns clipboard
    /// redirection off.
    pub clipboard: Option<ClipboardFactory>,
    /// Also use RDP's UDP side channel (MS-RDPEUDP) when the server offers it, offering this
    /// protocol version; `None` keeps the session on TCP alone. The UDP setup runs alongside the
    /// connection and the session (IronRDP's concurrent UDP bootstrap), so a server or network
    /// where UDP fails connects as fast as without it and the session simply stays on TCP; when
    /// the setup succeeds, the dynamic channels the server moves (graphics) go over UDP from then on.
    pub udp: Option<UdpOffer>,
    /// Ask the server for H.264 by advertising the graphics capability sets mstsc advertises.
    /// Off: IronRDP's default sets with AVC disabled in each, to which a Windows host answers with
    /// ClearCodec and RemoteFX Progressive and no server sends H.264.
    pub h264: bool,
    /// Where H.264 pictures are decoded; the CPU by default (at 2880 x 1800 GPU decode with
    /// read-back took 12.0 ms per frame, CPU decode 6.3 ms; measured 2026-12-10). Has an effect on
    /// Windows only; elsewhere IronRDP's default decoder stays.
    pub decode: H264Decode,
    /// Compose the graphics pipeline with a sink from this factory, one per connection, instead of
    /// into the framebuffer (`None`, the default). The pipeline's pixels then reach only the sink;
    /// updates outside it still reach the framebuffer. See [`crate::graphics`].
    pub graphics: Option<GraphicsSinkFactory>,
    /// Try the session inside QUIC to our server's QUIC port first, at every connection attempt,
    /// and connect by TCP as without it when the handshake does not complete within its wait
    /// (plan 7; see [`crate::quic`]). `None`, the default, connects by TCP only.
    pub own_transport: Option<crate::quic::QuicOffer>,
}

/// Where the session's H.264 pictures are decoded. The CPU is the default: GPU decode with
/// read-back took 12.0 ms per frame, CPU decode 6.3 ms (2880 x 1800, measured 2026-12-10).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum H264Decode {
    /// On the GPU when it can decode H.264, otherwise on the CPU. Experimental. The picture is
    /// copied back to memory, unless the graphics sink takes pictures on the GPU
    /// ([`GraphicsSinkFactory::with_gpu_pictures`]); then it stays there, on the sink's adapter.
    Gpu,
    /// On the CPU.
    #[default]
    Cpu,
}

/// The settings of the Windows decoder (Media Foundation) for the target, as its first connection
/// would get them (see [`decoder_options`]).
#[cfg(windows)]
fn media_foundation_options(target: &Target) -> ironrdp_client::h264::MediaFoundationOptions {
    decoder_options(target.decode, target.graphics.as_ref())
}

/// The settings of the Windows decoder (Media Foundation) for a connection starting now: on the
/// GPU with `Gpu`, and then with pictures that stay on the GPU when a graphics sink takes them, on
/// the sink's adapter. Otherwise pictures are copied to memory, except for a sink factory that
/// follows the window's display and can no longer take GPU pictures: then the CPU decodes.
#[cfg(windows)]
fn decoder_options(decode: H264Decode, graphics: Option<&GraphicsSinkFactory>) -> ironrdp_client::h264::MediaFoundationOptions {
    use ironrdp_client::h264::{AdapterLuid, HardwareDecode, MediaFoundationOptions, PictureOutput};
    match decode {
        H264Decode::Cpu => MediaFoundationOptions::default(),
        H264Decode::Gpu => match graphics.map(|g| (g.gpu_pictures(), g.follows_display())) {
            None | Some((None, false)) => MediaFoundationOptions { hardware: HardwareDecode::Auto, ..Default::default() },
            Some((None, true)) => MediaFoundationOptions::default(),
            Some((Some(luid), _)) => MediaFoundationOptions {
                hardware: HardwareDecode::Auto,
                output: PictureOutput::SharedTexture,
                adapter: Some(AdapterLuid { low_part: luid.low_part, high_part: luid.high_part }),
            },
        },
    }
}

/// The highest RDP-UDP protocol version offered when the UDP side channel is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpOffer {
    /// Version 2, not IronRDP's default of 3: version 2 is what the Windows host we measured
    /// answers; versions 1 and 3 timed out there (2026-12-10).
    Default,
    /// Version 1: MS-RDPEUDP.
    V1,
    /// Version 2: MS-RDPEUDP with shorter retransmit and acknowledgement delays.
    V2,
    /// Version 3: MS-RDPEUDP2.
    V3,
}

/// The graphics capability sets mstsc advertises with H.264 on, most capable first as in IronRDP's
/// default list. `AVC_THIN_CLIENT` (0x40) in the 10.3 and later sets is what makes a Windows host
/// send H.264 (AVC444v2); without it the host sends ClearCodec and RemoteFX Progressive. No 10.1
/// and no 10.7, and no `AVC420_ENABLED` in 8.1, as in mstsc.
///
/// Source: static analysis of mstscax.dll 10.0.26100 (2026-12-10), recorded in task 2 of
/// docs/plans/03-hardware-decode.md. IronRDP still drops the AVC sets when no
/// H.264 decoder is available.
fn mstsc_graphics_capabilities() -> Vec<CapabilitySet> {
    let thin_client = CapabilitiesV104Flags::SMALL_CACHE | CapabilitiesV104Flags::AVC_THIN_CLIENT;
    vec![
        CapabilitySet::V10_6 { flags: thin_client },
        CapabilitySet::V10_5 { flags: thin_client },
        CapabilitySet::V10_4 { flags: thin_client },
        CapabilitySet::V10_3 { flags: CapabilitiesV103Flags::AVC_THIN_CLIENT },
        CapabilitySet::V10_2 { flags: CapabilitiesV10Flags::SMALL_CACHE },
        CapabilitySet::V10 { flags: CapabilitiesV10Flags::SMALL_CACHE },
        CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::SMALL_CACHE },
        CapabilitySet::V8 { flags: CapabilitiesV8Flags::SMALL_CACHE },
    ]
}

/// The graphics capability sets advertised with H.264 off: IronRDP's default sets with AVC turned
/// off in each (`AVC_DISABLED` in 10.x, no `AVC420_ENABLED` in 8.1), and without 10.1, which has
/// no flags to turn it off.
///
/// IronRDP's defaults alone are not enough: it keeps their AVC sets whenever an H.264 decoder is
/// configured, which it always is on Windows, and MS-RDPEGFX lets a server send AVC420 for any
/// 10.x set that does not say `AVC_DISABLED`. A Windows host sends H.264 only to a set with
/// `AVC_THIN_CLIENT`, so it never did; `rmstsc-server` follows the specification and did.
fn graphics_capabilities_without_avc() -> Vec<CapabilitySet> {
    use ironrdp_client::config::CapabilitiesV107Flags;
    ironrdp_client::config::default_capabilities()
        .into_iter()
        .filter_map(|set| {
            Some(match set {
                CapabilitySet::V8 { flags } => CapabilitySet::V8 { flags },
                CapabilitySet::V8_1 { flags } => CapabilitySet::V8_1 { flags: flags - CapabilitiesV81Flags::AVC420_ENABLED },
                CapabilitySet::V10 { flags } => CapabilitySet::V10 { flags: flags | CapabilitiesV10Flags::AVC_DISABLED },
                CapabilitySet::V10_1 => return None,
                CapabilitySet::V10_2 { flags } => CapabilitySet::V10_2 { flags: flags | CapabilitiesV10Flags::AVC_DISABLED },
                CapabilitySet::V10_3 { flags } => CapabilitySet::V10_3 {
                    flags: (flags - CapabilitiesV103Flags::AVC_THIN_CLIENT) | CapabilitiesV103Flags::AVC_DISABLED,
                },
                CapabilitySet::V10_4 { flags } => CapabilitySet::V10_4 { flags: no_avc_104(flags) },
                CapabilitySet::V10_5 { flags } => CapabilitySet::V10_5 { flags: no_avc_104(flags) },
                CapabilitySet::V10_6 { flags } => CapabilitySet::V10_6 { flags: no_avc_104(flags) },
                CapabilitySet::V10_6Err { flags } => CapabilitySet::V10_6Err { flags: no_avc_104(flags) },
                CapabilitySet::V10_7 { flags } => CapabilitySet::V10_7 {
                    flags: (flags - CapabilitiesV107Flags::AVC_THIN_CLIENT) | CapabilitiesV107Flags::AVC_DISABLED,
                },
            })
        })
        .collect()
}

fn no_avc_104(flags: CapabilitiesV104Flags) -> CapabilitiesV104Flags {
    (flags - CapabilitiesV104Flags::AVC_THIN_CLIENT) | CapabilitiesV104Flags::AVC_DISABLED
}

pub struct IronRdpEngine {
    config: Config,
    clipboard: Option<ClipboardFactory>,
    silence_timeout: Option<Duration>,
    /// Shared with the window and kept across engine runs, so the picture survives reconnects.
    framebuffer: SharedFramebuffer,
    /// The current connection's socket, for its statistics.
    link: SharedLink,
    /// The recent graphics frames and H.264 pictures, kept across reconnects.
    media: SharedMedia,
    /// The UDP side channel of the current connection.
    udp: SharedUdp,
    /// With a graphics sink: where the current run hears of the sink's completed frames.
    graphics_frames: Option<GraphicsFrameSlot>,
    /// With `Target::ask_about_certificate`: where the validation callback leaves a certificate it
    /// rejected, for the run to report.
    rejected: Option<RejectedSlot>,
    /// With `Target::own_transport`: the QUIC connector, shared with every run.
    own: Option<std::sync::Arc<OwnTransport>>,
}

/// Where an engine run's picture goes: the framebuffer, and with a graphics sink, the notice of
/// the sink's completed frames.
struct Picture {
    framebuffer: SharedFramebuffer,
    graphics_frames: Option<GraphicsFrameSlot>,
}

/// The sender of the current engine run's graphics frames, read by each new connection's sink
/// adapter (IronRDP creates one per connection, reconnects included, inside the run).
#[derive(Clone, Default)]
struct GraphicsFrameSlot(std::sync::Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<GraphicsFrame>>>>);

impl GraphicsFrameSlot {
    fn set(&self, sender: mpsc::UnboundedSender<GraphicsFrame>) {
        *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sender);
    }

    fn sender(&self) -> Option<mpsc::UnboundedSender<GraphicsFrame>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

/// Makes a handler for the audio of each connection (see [`IronRdpEngine::new_with_sound_handler`]).
pub type SoundHandlerFactory = std::sync::Arc<dyn Fn() -> Box<dyn ironrdp_rdpsnd::client::RdpsndClientHandler> + Send + Sync>;

impl IronRdpEngine {
    pub fn new(target: &Target) -> anyhow::Result<Self> {
        Self::build(target, None, None)
    }

    /// Asks for the session's audio whatever `target.sound` says, and hands it to handlers made by
    /// `handler` (one per connection) instead of this computer's speakers: for tests, and for an
    /// embedder that plays it itself. The audio comes on the `RDPSND` static channel; a server that
    /// offers the dynamic audio channel instead still reaches this computer's speakers.
    pub fn new_with_sound_handler(target: &Target, handler: SoundHandlerFactory) -> anyhow::Result<Self> {
        Self::build(target, Some(handler), None)
    }

    /// Connects over the streams `connector` opens instead of TCP, for every connection of every
    /// run (IronRDP asks it again at each reconnect); where it returns none, by TCP as usual. A
    /// supplied stream gets no TCP socket options, no link statistics and no UDP side channel.
    /// For tests that bring their own transport (plan 7); the client's own QUIC connector is to be
    /// built on it.
    pub fn new_with_stream_connector(target: &Target, connector: StreamConnector) -> anyhow::Result<Self> {
        Self::build(target, None, Some(connector))
    }

    fn build(target: &Target, sound_handler: Option<SoundHandlerFactory>, connector: Option<StreamConnector>) -> anyhow::Result<Self> {
        if target.accept_invalid_certificate {
            tracing::warn!("server certificate validation is DISABLED; the connection is open to man-in-the-middle attacks");
        }
        if target.allow_tls_only {
            tracing::warn!("plain TLS security (without NLA) is allowed; this weakens authentication");
        }
        if target.accept_invalid_certificate && target.pinned_cert_sha256.is_some() {
            anyhow::bail!("a pinned certificate fingerprint cannot be combined with accepting any certificate");
        }
        let validation = if target.accept_invalid_certificate {
            CertificateValidation::DangerouslyAcceptInvalidCertificate
        } else {
            CertificateValidation::Strict
        };
        let link = SharedLink::default();
        let mut builder = ConfigBuilder::new()
            .with_certificate_validation(validation)
            // NLA (CredSSP) is always offered; plain TLS only on explicit opt-in.
            .with_credssp(true)
            .with_tls(target.allow_tls_only)
            .with_destination(Destination::from_parts(target.host.clone(), target.port))
            .with_username(target.username.clone())
            .with_password(target.password.expose())
            .with_desktop_width(target.width)
            .with_desktop_height(target.height)
            .with_client_build(CLIENT_BUILD)
            .with_client_dir(CLIENT_DIR)
            .with_platform(platform_type(std::env::consts::OS))
            .with_client_name(client_name_from(computer_name(
                std::env::var("COMPUTERNAME").ok(),
                gethostname::gethostname().into_string().ok(),
            )))
            .with_graphics_pipeline(true)
            // Periodic synthetic input makes a dead TCP link fail on write instead of idling forever.
            .with_input_keepalive_interval(KEEPALIVE_INTERVAL)
            .with_tcp_connect_attempt_timeout(TCP_CONNECT_TIMEOUT)
            .with_tcp_stream_hook({
                let link = link.clone();
                std::sync::Arc::new(move |stream: &tokio::net::TcpStream| {
                    prepare_socket(stream)?;
                    // Statistics are a nicety: without them the session goes on.
                    if let Err(error) = link.attach(stream) {
                        tracing::warn!(kind = ?error.kind(), "cannot keep a handle on the session socket; no link statistics");
                    }
                    Ok(())
                })
            })
            .with_sound(target.sound)
            .with_udp_transport(target.udp.is_some())
            // The connection does not wait for the UDP setup; see `Target::udp`.
            .with_concurrent_udp_bootstrap(true)
            .with_clipboard(if target.clipboard.is_some() { ClipboardType::Enable } else { ClipboardType::Disable });
        let embedder_connects = connector.is_some();
        if let Some(connector) = connector {
            builder = builder.with_stream_connector(connector);
        }
        if let Some(make) = sound_handler {
            // Attached after IronRDP's own `RDPSND` channel, which it replaces (same type).
            builder = builder.with_sound(true).with_static_channel(move |_| Some(ironrdp_rdpsnd::client::Rdpsnd::new(make())));
        }
        let udp_version = match target.udp {
            None => None,
            Some(UdpOffer::V1) => Some(UdpVersion::V1),
            Some(UdpOffer::Default | UdpOffer::V2) => Some(UdpVersion::V2),
            Some(UdpOffer::V3) => Some(UdpVersion::V3),
        };
        if let Some(version) = udp_version {
            builder = builder.with_udp_offer_version(version);
        }
        builder = builder.with_graphics_capabilities(Some(if target.h264 {
            mstsc_graphics_capabilities()
        } else {
            graphics_capabilities_without_avc()
        }));
        // On the GPU, Media Foundation falls back to the CPU by itself when the GPU cannot decode.
        // A decoder is made for each connection; with a sink factory that follows the window's
        // display, its settings are those of the display when the connection starts.
        #[cfg(windows)]
        let decoder = {
            use ironrdp_client::h264::H264DecoderFactory;
            Some(match target.graphics.clone().filter(GraphicsSinkFactory::follows_display) {
                None => H264DecoderFactory::media_foundation_with(media_foundation_options(target)),
                Some(graphics) => {
                    let decode = target.decode;
                    H264DecoderFactory::new(move || {
                        H264DecoderFactory::media_foundation_with(decoder_options(decode, Some(&graphics))).create()
                    })
                }
            })
        };
        // Elsewhere IronRDP's default decoder, as the builder has it.
        #[cfg(not(windows))]
        let decoder = ironrdp_client::h264::H264DecoderFactory::platform_default();
        // Every decoder is timed for the connection-info panel; it decodes as it would unwrapped.
        let media = SharedMedia::default();
        let decoder = decoder.map(|d| crate::media::timed_factory(d, media.clone()));
        builder = builder.with_h264_decoder(decoder.clone());
        if let Some(domain) = &target.domain {
            builder = builder.with_domain(domain.clone());
        }
        // Frames on streams of their own (the own transport) need the sink, H.264 and a decoder; the
        // sink adapter of each connection is then shared with their reader.
        let own_frames = (target.own_transport.is_some() && !embedder_connects && target.h264 && target.graphics.is_some())
            .then_some(decoder.clone())
            .flatten()
            .map(|decoders| crate::quic::frames::FrameSetup { decoders, sinks: crate::quic::frames::SinkSlot::default() });
        let mut graphics_frames = None;
        if let Some(sinks) = target.graphics.clone() {
            let slot = GraphicsFrameSlot::default();
            let frames = slot.clone();
            let media = media.clone();
            let shared = own_frames.as_ref().map(|f| f.sinks.clone());
            let handlers = ironrdp_client::config::GraphicsHandlerFactory::new(move || {
                let adapter = SinkAdapter::new(sinks.create(), frames.sender()).with_media(media.clone());
                match &shared {
                    Some(slot) => {
                        let adapter = crate::graphics_adapter::SharedAdapter::new(adapter);
                        slot.publish(adapter.clone());
                        Box::new(crate::graphics_adapter::RdpSide(adapter))
                    }
                    None => Box::new(adapter),
                }
            });
            builder = builder.with_graphics_handler(Some(handlers));
            graphics_frames = Some(slot);
        }
        if let Some(scale) = target.scale_factor {
            let scale = scale.clamp(100, 500);
            builder = builder.with_desktop_scale_factor(scale).with_device_scale_factor(device_scale_factor(scale));
        }
        // IronRDP runs strict validation first and consults the callback only when that fails, and a
        // callback forces strict validation, so it is installed only when validation is not disabled.
        // It adds the pin exception and logs the fingerprint of every rejected leaf; asked to, it
        // also keeps a description of the leaf for the user.
        let rejected = (target.ask_about_certificate && validation == CertificateValidation::Strict).then(RejectedSlot::default);
        // The own transport checks QUIC's certificate by the same rule, reporting a rejection to
        // the same slot. A connector the embedder brings comes first.
        let own = match target.own_transport.filter(|_| !embedder_connects) {
            Some(offer) => {
                let rejection = crate::quic::verify::Rejection::default();
                let callback = (validation == CertificateValidation::Strict).then(|| {
                    crate::quic::verify::noting(crate::pinning::validation_callback(target.pinned_cert_sha256, rejected.clone()), rejection.clone())
                });
                let tls = crate::quic::verify::tls_config(validation, &format!("{}:{}", target.host, offer.port), callback)?;
                Some(std::sync::Arc::new(OwnTransport::new(offer, tls, rejection)?))
            }
            None => None,
        };
        if let Some(own) = &own {
            builder = builder.with_stream_connector(own.connector());
            if let Some(setup) = own_frames {
                own.media().set_frames(setup);
            }
        }
        if validation == CertificateValidation::Strict {
            builder = builder.with_certificate_validation_callback(crate::pinning::validation_callback(
                target.pinned_cert_sha256,
                rejected.clone(),
            ));
        }
        Ok(Self {
            config: builder.build()?,
            clipboard: target.clipboard.clone(),
            silence_timeout: target.silence_timeout,
            framebuffer: SharedFramebuffer::new(),
            link,
            media,
            udp: SharedUdp::default(),
            graphics_frames,
            rejected,
            own,
        })
    }

    /// Takes the signal of route changes (the one given to the supervisor): with the own
    /// transport, a route change ends the fallback to TCP that an unanswered handshake started.
    #[must_use]
    pub fn with_network_changes(self, network: crate::network::NetworkChanges) -> Self {
        if let Some(own) = &self.own {
            own.set_network_changes(network);
        }
        self
    }

    /// The times of the own transport's pause rule (the plan's by default; tests shorten them).
    #[must_use]
    pub fn with_pause_timing(self, timing: crate::quic::PauseTiming) -> Self {
        if let Some(own) = &self.own {
            own.set_pause_timing(timing);
        }
        self
    }

    /// Whether the client offers its keyboard and mouse on the input stream (on by default).
    #[must_use]
    pub fn with_own_input(self, on: bool) -> Self {
        if let Some(own) = &self.own {
            own.media().set_offer_input(on);
        }
        self
    }

    /// Whether the client offers frames on streams of their own when it has a graphics sink (on by
    /// default). Off, the picture stays in RDP's graphics channel inside the session stream: the
    /// plan's first stage, kept for comparing the two.
    #[must_use]
    pub fn with_own_frames(self, on: bool) -> Self {
        if let Some(own) = &self.own {
            own.media().set_offer_frames(on);
        }
        self
    }

    /// Tests only: answers the server's hello this much later.
    #[doc(hidden)]
    #[must_use]
    pub fn with_hello_reply_delay(self, delay: Duration) -> Self {
        if let Some(own) = &self.own {
            own.media().set_reply_delay(delay);
        }
        self
    }

    /// The own transport's choices, with `Target::own_transport`. Clone it before handing the
    /// engine to the supervisor.
    pub fn own_transport(&self) -> Option<OwnTransportState> {
        self.own.as_ref().map(|own| own.state())
    }

    /// The framebuffer every engine run draws into. Clone it before handing the engine to the
    /// supervisor; `SessionEvent::FrameReady` says when to read it.
    pub fn framebuffer(&self) -> SharedFramebuffer {
        self.framebuffer.clone()
    }

    /// The connection every engine run uses, for round-trip time and traffic. Clone it before
    /// handing the engine to the supervisor.
    pub fn link(&self) -> SharedLink {
        self.link.clone()
    }

    /// The recent graphics frames and H.264 pictures of every engine run, for the window's
    /// connection-info panel.
    pub fn media(&self) -> SharedMedia {
        self.media.clone()
    }

    /// The UDP side channel of the current connection, for the window's connection-info panel.
    /// [`UdpState::Unknown`] between runs.
    pub fn udp(&self) -> SharedUdp {
        self.udp.clone()
    }
}

/// Called by IronRDP for every freshly connected session socket. A failure is logged and the
/// connection goes on: slower detection of a dead link is better than no session.
fn prepare_socket(stream: &tokio::net::TcpStream) -> std::io::Result<()> {
    if let Err(error) = apply_liveness(&socket2::SockRef::from(stream), &LIVENESS) {
        tracing::warn!(kind = ?error.kind(), "cannot set keepalive on the session socket; a dead link will be noticed late");
    }
    Ok(())
}

/// `ironrdp_error::Error` has no context accessor; its `Display` starts with `[context]`.
fn context_of(error: &ConnectorError) -> String {
    let text = error.to_string();
    text.strip_prefix('[')
        .and_then(|rest| rest.split(']').next())
        .unwrap_or_default()
        .to_owned()
}

/// Finds an `io::Error` anywhere in the error's source chain.
fn io_error_in_chain(error: &ConnectorError) -> Option<&std::io::Error> {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(error);
    while let Some(e) = source {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            return Some(io);
        }
        source = e.source();
    }
    None
}

/// A log-safe description of a connection failure: the static context, the error kind and, for
/// I/O causes, only the `io::ErrorKind`. Source messages are left out because they could carry
/// user-supplied data.
pub(crate) fn describe_connect_error(error: &ConnectorError) -> String {
    match io_error_in_chain(error) {
        Some(io) => format!("{error} (io: {:?})", io.kind()),
        None => error.to_string(),
    }
}

/// Maps a connection-phase failure. Only clear network failures are `Network` (retryable);
/// anything the server answered with or that is unknown is `Rejected`, which the controller
/// stops on until a connection has succeeded once. Error text is never inspected beyond the
/// static context, because it could carry user data.
pub(crate) fn classify_connect_error(error: &ConnectorError) -> ConnectFailure {
    use ConnectorErrorKind as K;
    use std::io::ErrorKind as Io;
    match error.kind() {
        K::Credssp(_) | K::AccessDenied | K::EntraAuth(_) | K::Rdstls(_) => return ConnectFailure::Auth,
        K::Negotiation(_) => return ConnectFailure::Negotiation,
        _ => {}
    }
    let context = context_of(error);
    // A certificate the client did not accept in QUIC's handshake fails the attempt as in RDP's TLS.
    if io_error_in_chain(error).and_then(std::io::Error::get_ref).is_some_and(|e| e.is::<crate::quic::CertificateRejected>()) {
        return ConnectFailure::Tls;
    }
    if context == "TLS upgrade" {
        return ConnectFailure::Tls;
    }
    match io_error_in_chain(error) {
        // Could not even reach the server.
        Some(_) if context == "TCP connect" => ConnectFailure::Network,
        // The server accepted the connection and then closed it during the handshake: a rejection.
        Some(io) if matches!(
            io.kind(),
            Io::UnexpectedEof | Io::ConnectionReset | Io::ConnectionAborted | Io::BrokenPipe
        ) => ConnectFailure::Rejected,
        Some(_) => ConnectFailure::Network,
        // `ConnectorErrorKind` is #[non_exhaustive]: Encode/Decode/Reason/General/Custom without
        // an I/O cause, and anything new, are protocol-level rejections.
        None => ConnectFailure::Rejected,
    }
}

/// Whether a Save Session Info logon error means the login was refused (as opposed to a
/// session-busy or reconnect notification). NTSTATUS error values have both severity bits set
/// (`0xC000_0000`), e.g. `STATUS_LOGON_FAILURE` 0xC000006D or `STATUS_ACCOUNT_LOCKED_OUT` 0xC0000234.
pub(crate) fn is_logon_failure(kind: LogonErrorNotificationType) -> bool {
    use LogonErrorNotificationType as T;
    match kind {
        T::AccessDenied | T::NoPermission => true,
        T::NtStatus(status) => status & 0xC000_0000 == 0xC000_0000,
        _ => false,
    }
}

/// Classifies a server's Set Error Info code ([MS-RDPBCGR] 2.2.5.1.1).
///
/// Deliberate server-side endings (logoff, administrative disconnect, replaced by another
/// connection, session timeouts, access/licensing/policy denials, broker decisions) are final.
/// Out-of-memory, crashed session components, shutdown/reboot and RDP protocol or stack errors
/// are transient or recoverable by reconnecting, so they count as a lost transport. A final
/// ending keeps its reason; codes without a group of their own keep their number.
pub(crate) fn classify_error_info(info: ErrorInfo) -> SessionEnd {
    use ProtocolIndependentCode as P;
    use rmstsc_resilience::ServerEndReason as Why;
    match info {
        ErrorInfo::ProtocolIndependentCode(P::LogoffByUser | P::RpcInitiatedLogoff) => SessionEnd::ServerClosed(Why::LoggedOff),
        ErrorInfo::ProtocolIndependentCode(P::RpcInitiatedDisconnect | P::RpcInitiatedDisconnectByuser) => {
            SessionEnd::ServerClosed(Why::Disconnected)
        }
        ErrorInfo::ProtocolIndependentCode(P::DisconnectedByOtherconnection) => SessionEnd::ServerClosed(Why::Replaced),
        ErrorInfo::ProtocolIndependentCode(P::ServerDeniedConnection | P::ServerInsufficientPrivileges | P::ServerFreshCredentialsRequired) => {
            SessionEnd::ServerClosed(Why::LogonRefused)
        }
        ErrorInfo::ProtocolIndependentCode(P::IdleTimeout | P::LogonTimeout) => SessionEnd::ServerClosed(Why::TimedOut),
        ErrorInfo::ProtocolIndependentCode(
            P::OutOfMemory
            | P::CloseStackOnDriverNotReady
            | P::ServerDwmCrash
            | P::CloseStackOnDriverFailure
            | P::CloseStackOnDriverIfaceFailure
            | P::ServerWinlogonCrash
            | P::ServerCsrssCrash
            | P::ServerShutdown
            | P::ServerReboot,
        )
        | ErrorInfo::RdpSpecificCode(_) => SessionEnd::TransportLost,
        ErrorInfo::ProtocolIndependentCode(code) => SessionEnd::ServerClosed(Why::Other(Some(code.as_u32()))),
        // Fieldless enums whose discriminants are the protocol's codes.
        ErrorInfo::ProtocolIndependentLicensingCode(code) => SessionEnd::ServerClosed(Why::Other(Some(code as u32))),
        ErrorInfo::ProtocolIndependentConnectionBrokerCode(code) => SessionEnd::ServerClosed(Why::Other(Some(code as u32))),
    }
}

/// How a session the server ended gracefully is classified. A Set Error Info code
/// ([MS-RDPBCGR] 2.2.5.1.1) decides by [`classify_error_info`]; an MCS disconnect without one
/// is a deliberate server decision and is final.
pub(crate) fn classify_termination(result: &Result<GracefulDisconnectReason, impl Sized>) -> SessionEnd {
    match result {
        Ok(GracefulDisconnectReason::UserInitiated) => SessionEnd::UserClosed,
        Ok(GracefulDisconnectReason::ServerInitiated | GracefulDisconnectReason::Other(_)) => {
            SessionEnd::ServerClosed(rmstsc_resilience::ServerEndReason::Other(None))
        }
        Ok(GracefulDisconnectReason::ErrorInfo(info)) => classify_error_info(*info),
        Err(_) => SessionEnd::TransportLost,
    }
}

impl Engine for IronRdpEngine {
    /// Shuts the session socket down: IronRDP sees a transport failure and, holding a reconnect
    /// cookie, asks to resume (`ReconnectPrompt`), exactly as after a dropped link.
    fn break_connection(&self) {
        if self.own.as_ref().is_some_and(|own| own.break_current()) {
            return;
        }
        if !self.link.shutdown() {
            tracing::debug!("no session socket to shut down");
        }
    }

    fn start(
        &self,
        events: mpsc::Sender<EngineEvent>,
        input: mpsc::Receiver<SessionInput>,
        close: CancellationToken,
    ) -> JoinHandle<()> {
        let config = self.config.clone();
        let silence_timeout = self.silence_timeout;
        let framebuffer = self.framebuffer.clone();
        let clipboard = self.clipboard.clone();
        let link = self.link.clone();
        let udp = self.udp.clone();
        let graphics_frames = self.graphics_frames.clone();
        let rejected = self.rejected.clone();
        let own = self.own.clone();
        // With the own transport, keyboard and mouse are routed here, on the caller's runtime, so a
        // key for the input stream never waits for IronRDP's thread (busy with a large paste, say).
        let input = match &own {
            Some(own) => crate::quic::media::route_input(own.media_shared(), input),
            None => input,
        };
        let (done_tx, done_rx) = oneshot::channel::<()>();
        // `RdpClient::run` is not `Send`, so each run lives on its own thread with a
        // current-thread runtime and a `LocalSet`.
        let thread_events = events.clone();
        let spawned = std::thread::Builder::new().name("rmstsc-ironrdp".into()).spawn(move || {
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => {
                    let local = tokio::task::LocalSet::new();
                    let picture = Picture { framebuffer, graphics_frames };
                    let run = drive(config, clipboard, silence_timeout, picture, rejected, own.clone(), udp.clone(), thread_events.clone(), input, close);
                    let end = local.block_on(&rt, run);
                    if let Some(own) = &own {
                        own.end_run();
                    }
                    // However the run ended, the duplicate must not keep its connection open. Before
                    // `Ended`: the supervisor may then start the next run, which attaches its own socket.
                    link.detach();
                    udp.set(UdpState::Unknown);
                    if let Some(end) = end {
                        drop(thread_events.blocking_send(EngineEvent::Ended(end)));
                    }
                }
                Err(e) => {
                    tracing::error!("cannot build runtime for IronRDP engine: {e}");
                    drop(thread_events.blocking_send(EngineEvent::Ended(SessionEnd::ConnectFailed(
                        ConnectFailure::Network,
                    ))));
                }
            }
            let _ = done_tx.send(());
        });
        if let Err(e) = spawned {
            tracing::error!("cannot spawn IronRDP engine thread: {e}");
            drop(events.try_send(EngineEvent::Ended(SessionEnd::ConnectFailed(ConnectFailure::Network))));
            return tokio::spawn(async {});
        }
        tokio::spawn(async move {
            drop(done_rx.await);
        })
    }
}

/// What the adapter does with one IronRDP output event.
pub(crate) enum Action {
    Ignore,
    Connected,
    Reconnected,
    /// A changed part of the remote desktop, to apply to the framebuffer.
    Update(DesktopUpdate),
    Pointer(PointerEvent),
    /// The UDP side channel's state changed.
    Udp(UdpState),
    /// A UDP tunnel came up: its statistics, for the window.
    UdpStats(ironrdp_client::rdp::UdpTransportStats),
    /// IronRDP asks whether to resume with the reconnect cookie; `response` carries our answer back.
    Prompt { attempt: u32, response: oneshot::Sender<AutoReconnectDecision> },
    /// The engine run is over.
    End(SessionEnd),
}

/// Translates one output event. Pure apart from logging, so every mapping can be unit-tested.
pub(crate) fn map_output_event(event: RdpOutputEvent) -> Action {
    match event {
        RdpOutputEvent::Connected => Action::Connected,
        RdpOutputEvent::AutoReconnected => Action::Reconnected,
        // The client is built with desktop updates, so full images should not come; if one does, it
        // is an update covering the whole desktop.
        RdpOutputEvent::Image { buffer, width, height } => {
            let whole = InclusiveRectangle { left: 0, top: 0, right: width.get() - 1, bottom: height.get() - 1 };
            match DesktopUpdate::new(buffer, width, height, whole) {
                Some(update) => Action::Update(update),
                None => Action::Ignore,
            }
        }
        RdpOutputEvent::DesktopUpdate(update) => Action::Update(update),
        RdpOutputEvent::PointerDefault => Action::Pointer(PointerEvent::Default),
        RdpOutputEvent::PointerHidden => Action::Pointer(PointerEvent::Hidden),
        RdpOutputEvent::PointerPosition { x, y } => Action::Pointer(PointerEvent::Position { x, y }),
        RdpOutputEvent::PointerBitmap(pointer) => Action::Pointer(PointerEvent::Shape(PointerShape {
            width: pointer.width,
            height: pointer.height,
            hotspot_x: pointer.hotspot_x,
            hotspot_y: pointer.hotspot_y,
            rgba: pointer.bitmap_data.as_slice().into(),
        })),
        RdpOutputEvent::AutoReconnecting { response, attempt, .. } => Action::Prompt { attempt, response },
        RdpOutputEvent::UdpTransport(state) => {
            tracing::info!(?state, "UDP side channel");
            Action::Udp(state.into())
        }
        RdpOutputEvent::UdpTransportStats(stats) => Action::UdpStats(stats),
        RdpOutputEvent::LogonError(info) => {
            // Only the type is logged; the notification data can contain user details.
            tracing::warn!(error_type = ?info.error_type, "server reported a logon error");
            if is_logon_failure(info.error_type) {
                Action::End(SessionEnd::ConnectFailed(ConnectFailure::Auth))
            } else {
                Action::Ignore
            }
        }
        RdpOutputEvent::ConnectionFailure(e) => {
            let failure = classify_connect_error(&e);
            tracing::warn!(error = %describe_connect_error(&e), ?failure, "connection attempt failed");
            Action::End(SessionEnd::ConnectFailed(failure))
        }
        RdpOutputEvent::Terminated(result) => {
            let end = classify_termination(&result);
            match &result {
                Err(e) => tracing::warn!(error = %e, ?end, "session ended with an error"),
                Ok(reason) => tracing::info!(?reason, ?end, "session ended"),
            }
            Action::End(end)
        }
        _ => Action::Ignore,
    }
}

/// Translates one input item for IronRDP.
pub(crate) fn map_input(input: SessionInput) -> RdpInputEvent {
    match input {
        SessionInput::FastPath(events) => RdpInputEvent::FastPath(events),
        SessionInput::Clipboard(message) => RdpInputEvent::Clipboard(message),
        SessionInput::Resize { width, height, scale_factor } => {
            RdpInputEvent::Resize { width, height, scale_factor, physical_size: None }
        }
    }
}

/// The number of pixels a desktop update changes.
fn region_pixels(update: &DesktopUpdate) -> u64 {
    let region = update.region();
    let width = u64::from(region.right.saturating_sub(region.left)) + 1;
    let height = u64::from(region.bottom.saturating_sub(region.top)) + 1;
    width * height
}

/// Adds a sample to the second's summary, and logs the previous second's summary under
/// `rmstsc_frames` when it is due.
fn record_frames(frames: &mut EverySecond<SessionFrames>, now: std::time::Instant, add: impl FnOnce(&mut SessionFrames)) {
    if let Some((summary, window)) = frames.take_due(now) {
        tracing::debug!(
            target: FRAMES_TARGET,
            window_ms = window.as_millis(),
            updates = summary.updates,
            pixels = summary.pixels,
            apply_us_total = summary.apply.total_us(),
            apply_us_max = summary.apply.max_us(),
            graphics_frames = summary.graphics_frames,
            gpu_picture_frames = summary.gpu_picture_frames,
            plane_picture_frames = summary.plane_picture_frames,
            compose_us_total = summary.compose.total_us(),
            compose_us_max = summary.compose.max_us(),
            frame_ready_dropped = summary.frame_ready_dropped,
            "Session frames"
        );
    }
    frames.record(now, add);
}

/// Adds one applied desktop update to the second's summary.
fn record_update(frames: &mut EverySecond<SessionFrames>, now: std::time::Instant, pixels: u64, apply: Duration, delivered: bool) {
    record_frames(frames, now, |s| {
        s.updates += 1;
        s.pixels += pixels;
        s.apply.add(apply);
        s.frame_ready_dropped += u64::from(!delivered);
    });
}

/// Adds one graphics frame a sink completed to the second's summary.
fn record_graphics_frame(frames: &mut EverySecond<SessionFrames>, now: std::time::Instant, frame: GraphicsFrame, delivered: bool) {
    record_frames(frames, now, |s| {
        s.graphics_frames += 1;
        s.gpu_picture_frames += u64::from(frame.gpu_pictures > 0);
        s.plane_picture_frames += u64::from(frame.plane_pictures > 0);
        s.compose.add(frame.compose);
        s.frame_ready_dropped += u64::from(!delivered);
    });
}

/// Runs one IronRDP client to completion, translating its output events and forwarding input.
/// Returns how the run ended, or `None` when nobody listens any more. Must be called inside a `LocalSet`.
/// With `rejected`, a certificate the validation callback rejected ends the run as
/// `ConnectFailure::Certificate`, reported first, also when IronRDP met it on a cookie reconnect.
#[expect(clippy::too_many_arguments, reason = "one run's whole context; a struct would only rename it")]
async fn drive(
    config: Config,
    clipboard: Option<ClipboardFactory>,
    silence_timeout: Option<Duration>,
    Picture { framebuffer, graphics_frames }: Picture,
    rejected: Option<RejectedSlot>,
    own: Option<std::sync::Arc<OwnTransport>>,
    udp: SharedUdp,
    events: mpsc::Sender<EngineEvent>,
    mut input_rx: mpsc::Receiver<SessionInput>,
    close: CancellationToken,
) -> Option<SessionEnd> {
    // Frames a graphics sink completed. Without a sink the sender is dropped at once, so the
    // receiving branch below is never taken.
    let (graphics_tx, mut graphics_rx) = mpsc::unbounded_channel::<GraphicsFrame>();
    if let Some(slot) = &graphics_frames {
        slot.set(graphics_tx);
    } else {
        drop(graphics_tx);
    }
    let (out_tx, mut out_rx) = output_channel(64);
    // Desktop updates carry only the changed region, which the framebuffer accumulates; full-image
    // events would copy the whole desktop for every change.
    let mut client = RdpClient::new(config, out_tx)
        .with_auto_reconnect(IRONRDP_RECONNECT_ATTEMPTS)
        .with_desktop_updates();
    // Whether the current clipboard channel takes the local clipboard's messages (see `clipboard`).
    let clipboard_gate = clipboard.clone();
    if let Some(gate) = &clipboard_gate {
        gate.run_started();
    }
    if let Some(clipboard) = clipboard {
        client = client.with_cliprdr_backend_factory(Box::new(clipboard));
    }
    let input = client.input_sender();
    let run = tokio::task::spawn_local(client.run());
    let mut close_sent = false;
    // Liveness watchdog. A link that silently drops packets makes no socket call fail, so IronRDP
    // never reports it; if nothing at all comes from the engine before the deadline, treat the
    // link as lost. While connecting the deadline is always armed; once connected only when
    // `silence_timeout` is set. Every output event of the engine counts as a sign of life, not just
    // the ones forwarded as `EngineEvent`s. No deadline while a reconnect prompt waits for our answer.
    let mut connected = false;
    let mut prompt_pending = false;
    let mut deadline = Some(Instant::now() + CONNECT_TIMEOUT);
    // `--silence-timeout` is not applied inside QUIC: there a silent connection is paused, and its
    // own idle time ends it (plan 7, recommendation 8).
    let silence = |own: &Option<std::sync::Arc<OwnTransport>>| if own.as_ref().is_some_and(|o| o.on_quic()) { None } else { silence_timeout };
    // The own transport's pauses, and whether the last one was passed on (a resume is passed on
    // only after it, and not once a reconnect prompt came in between).
    let mut pauses = own.as_ref().map(|o| o.pauses());
    let mut pause_forwarded = false;
    let (answered_tx, mut answered_rx) = mpsc::unbounded_channel::<()>();
    let mut frames = EverySecond::<SessionFrames>::new();

    let end = loop {
        let event = tokio::select! {
            () = close.cancelled(), if !close_sent => {
                input.request_close();
                close_sent = true;
                continue;
            }
            Some(item) = input_rx.recv(), if !close_sent => {
                // Input is not a sign of life from the server, so the deadline is left alone.
                // The supervisor passes clipboard messages on whatever it knows of the connection;
                // the channel's own state decides here.
                if matches!(item, SessionInput::Clipboard(_)) && !clipboard_gate.as_ref().is_some_and(ClipboardFactory::accepts_messages) {
                    tracing::debug!("clipboard message dropped: the clipboard channel has not asked for one yet");
                    continue;
                }
                if input.try_send(map_input(item)).is_err() {
                    tracing::debug!("IronRDP input queue full or closed; input dropped");
                }
                continue;
            }
            Some(frame) = graphics_rx.recv() => {
                // Composed elsewhere: only the notification and the accounting happen here. Like
                // any output of the server's, it is a sign of life.
                let delivered = offer_frame(&events, EngineEvent::FrameReady);
                record_graphics_frame(&mut frames, std::time::Instant::now(), frame, delivered);
                if events.is_closed() {
                    run.abort();
                    return None;
                }
                if !prompt_pending {
                    deadline = if connected { silence(&own).map(|d| Instant::now() + d) } else { Some(Instant::now() + CONNECT_TIMEOUT) };
                }
                continue;
            }
            Some(paused) = async {
                match pauses.as_mut() {
                    Some(rx) => match rx.changed().await {
                        Ok(()) => Some(*rx.borrow_and_update()),
                        Err(_) => std::future::pending().await,
                    },
                    None => std::future::pending().await,
                }
            } => {
                let event = match (paused, pause_forwarded) {
                    (true, false) if connected && !prompt_pending => Some(EngineEvent::Paused),
                    (false, true) => Some(EngineEvent::Resumed),
                    _ => None,
                };
                if let Some(event) = event {
                    pause_forwarded = matches!(event, EngineEvent::Paused);
                    if events.send(event).await.is_err() {
                        run.abort();
                        return None;
                    }
                }
                continue;
            }
            Some(()) = answered_rx.recv() => {
                // The prompt was answered; IronRDP now reconnects, which gets the connect budget.
                prompt_pending = false;
                deadline = Some(Instant::now() + CONNECT_TIMEOUT);
                continue;
            }
            () = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            }, if !close_sent => {
                tracing::warn!(connected, "no sign of life from the server, treating the link as lost");
                run.abort();
                break if connected {
                    SessionEnd::TransportLost
                } else {
                    SessionEnd::ConnectFailed(ConnectFailure::Network)
                };
            }
            ev = out_rx.recv() => ev,
        };
        if event.is_some() && !prompt_pending {
            deadline = if connected {
                silence(&own).map(|d| Instant::now() + d)
            } else {
                Some(Instant::now() + CONNECT_TIMEOUT)
            };
        }
        let Some(event) = event else {
            break if close_sent { SessionEnd::UserClosed } else { SessionEnd::TransportLost };
        };
        let forwarded = match map_output_event(event) {
            Action::Connected => {
                // A certificate met by an earlier UDP or redirection handshake is not this one.
                drop(rejected.as_ref().and_then(RejectedSlot::take));
                connected = true;
                deadline = silence(&own).map(|d| Instant::now() + d);
                if let Some(own) = &own {
                    own.media().logged_on();
                }
                Some(EngineEvent::Connected)
            }
            Action::Reconnected => {
                drop(rejected.as_ref().and_then(RejectedSlot::take));
                if let Some(own) = &own {
                    own.media().logged_on();
                }
                Some(EngineEvent::Reconnected)
            }
            Action::Update(update) => {
                // Never dropped: the framebuffer keeps every region. Only the notification is
                // droppable, so control events never queue behind frames.
                let applying = std::time::Instant::now();
                framebuffer.apply(&update);
                let applied = std::time::Instant::now();
                let delivered = offer_frame(&events, EngineEvent::FrameReady);
                record_update(&mut frames, applied, region_pixels(&update), applied - applying, delivered);
                if events.is_closed() {
                    run.abort();
                    return None;
                }
                None
            }
            Action::Pointer(pointer) => {
                if pointer.is_droppable() {
                    offer_frame(&events, EngineEvent::Pointer(pointer));
                    None
                } else {
                    Some(EngineEvent::Pointer(pointer))
                }
            }
            // The cookie reconnect just tried met a certificate that was rejected: IronRDP asks
            // to try again. Not the server again but the user: decline, and IronRDP reports the
            // TLS failure, which ends the run below. Nothing reached the supervisor's limits.
            Action::Prompt { response, .. } if rejected.as_ref().is_some_and(RejectedSlot::is_set) => {
                let _ = response.send(AutoReconnectDecision::Stop);
                None
            }
            Action::Prompt { response, .. } if let Some(end) = server_closed(own.as_deref()).await => {
                // The server's QUIC close said how the session ended (RDP's own last messages did
                // not arrive): a final ending is not resumed.
                let _ = response.send(AutoReconnectDecision::Stop);
                break end;
            }
            Action::Prompt { attempt, response } => {
                pause_forwarded = false;
                let (tx, rx) = oneshot::channel();
                prompt_pending = true;
                deadline = None;
                let answered_tx = answered_tx.clone();
                tokio::task::spawn_local(async move {
                    let decision = if rx.await.unwrap_or(false) {
                        AutoReconnectDecision::Continue
                    } else {
                        AutoReconnectDecision::Stop
                    };
                    let _ = response.send(decision);
                    let _ = answered_tx.send(());
                });
                Some(EngineEvent::ReconnectPrompt { attempt, respond: tx })
            }
            Action::End(SessionEnd::ConnectFailed(ConnectFailure::Tls))
                if let Some(certificate) = rejected.as_ref().and_then(RejectedSlot::take) =>
            {
                if events.send(EngineEvent::CertificateRejected(certificate)).await.is_err() {
                    run.abort();
                    return None;
                }
                break SessionEnd::ConnectFailed(ConnectFailure::Certificate);
            }
            Action::Udp(state) => {
                udp.set(state);
                None
            }
            Action::UdpStats(stats) => {
                udp.set_stats(stats);
                None
            }
            Action::End(SessionEnd::TransportLost) => break server_closed(own.as_deref()).await.unwrap_or(SessionEnd::TransportLost),
            Action::End(end) => break end,
            Action::Ignore => None,
        };
        if let Some(ev) = forwarded
            && events.send(ev).await.is_err()
        {
            run.abort();
            return None;
        }
    };
    Some(end)
}

/// The ending the own transport's close code decides, where RDP's own last messages did not
/// arrive; `None` without the own transport or a deciding code.
async fn server_closed(own: Option<&OwnTransport>) -> Option<SessionEnd> {
    match own {
        Some(own) => own.ending().await,
        None => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ironrdp_cliprdr::backend::ClipboardMessage;

    fn target() -> Target {
        Target { host: "h".into(), port: 3389, username: "u".into(), domain: None,
                 password: Secret::new("p".into()), width: 800, height: 600,
                 accept_invalid_certificate: false, allow_tls_only: false, pinned_cert_sha256: None, ask_about_certificate: false,
                 silence_timeout: None, scale_factor: None, sound: false, clipboard: None, udp: None, h264: false, decode: H264Decode::Cpu, graphics: None, own_transport: None }
    }
    #[tokio::test] async fn the_session_socket_gets_keepalive_and_a_bound_on_unacknowledged_data() {
        let engine = IronRdpEngine::new(&target()).unwrap();
        let hook = engine.config.tcp_stream_hook().expect("the engine must configure the socket");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let socket = socket2::SockRef::from(&stream);
        assert!(!socket.keepalive().unwrap());
        hook(&stream).unwrap();
        assert!(socket.keepalive().unwrap());
        assert_eq!(rmstsc_platform::keepalive_idle(&socket).unwrap(), Duration::from_secs(5));
        #[cfg(any(windows, target_os = "linux"))]
        assert_eq!(rmstsc_platform::unacked_limit(&socket).unwrap(), Some(Duration::from_secs(15)));
    }
    #[cfg(any(windows, target_os = "linux"))]
    #[tokio::test] async fn the_engine_reads_statistics_from_the_latest_session_socket() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let engine = IronRdpEngine::new(&target()).unwrap();
        let hook = engine.config.tcp_stream_hook().unwrap();
        let link = engine.link();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (_first_server, _) = listener.accept().await.unwrap();
        assert_eq!(link.stats(), None, "nothing is attached before IronRDP connects");
        hook(&first).unwrap();
        assert_eq!(link.stats().map(|s| s.bytes_out), Some(0));
        // A reconnect: IronRDP hands over a new stream, which replaces the first.
        let mut second = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut second_server, _) = listener.accept().await.unwrap();
        hook(&second).unwrap();
        second.write_all(&[1u8; 1234]).await.unwrap();
        let mut buffer = [0u8; 1234];
        second_server.read_exact(&mut buffer).await.unwrap();
        assert_eq!(link.stats().map(|s| s.bytes_out), Some(1234));
        engine.link.detach();
        assert_eq!(link.stats(), None);
    }
    #[test] fn a_dead_link_is_noticed_within_fifteen_seconds() {
        assert!(LIVENESS.dead_idle_link_noticed_after() <= Duration::from_secs(15));
        assert!(LIVENESS.unacked_limit <= Duration::from_secs(15));
        // The probe must come before the input keepalive would hide an idle link.
        assert!(LIVENESS.idle < KEEPALIVE_INTERVAL);
    }
    #[test] fn secret_is_redacted() {
        let s = Secret::new("hunter2".into());
        assert_eq!(format!("{s:?}"), "***");
        assert_eq!(s.expose(), "hunter2");
        let t = Target { host: "h".into(), port: 3389, username: "u".into(), domain: None,
                         password: s, width: 800, height: 600,
                         accept_invalid_certificate: false, allow_tls_only: false, pinned_cert_sha256: None, ask_about_certificate: false, silence_timeout: None, scale_factor: None,
                         sound: false, clipboard: None, udp: None, h264: false, decode: H264Decode::Cpu, graphics: None, own_transport: None };
        assert!(!format!("{t:?}").contains("hunter2"));
    }
    #[test] fn input_is_mapped_to_ironrdp_events() {
        let resize = map_input(SessionInput::Resize { width: 1920, height: 1080, scale_factor: 150 });
        assert!(matches!(
            resize,
            RdpInputEvent::Resize { width: 1920, height: 1080, scale_factor: 150, physical_size: None }
        ));
        let mut db = ironrdp_input::Database::new();
        let events = db.apply([ironrdp_input::Operation::KeyPressed(ironrdp_input::Scancode::from_u8(false, 0x1E))]);
        let expected = events.clone();
        let RdpInputEvent::FastPath(sent) = map_input(SessionInput::FastPath(events)) else {
            panic!("fast-path input must stay fast-path input");
        };
        assert_eq!(sent, expected);
    }
    #[test] fn connect_errors_are_classified() {
        use ironrdp_connector::ConnectorErrorKind as K;
        let err = |kind| ConnectorError::new("test", kind);
        assert_eq!(classify_connect_error(&err(K::AccessDenied)), ConnectFailure::Auth);
        assert_eq!(classify_connect_error(&err(K::General)), ConnectFailure::Rejected);
        assert_eq!(classify_connect_error(&err(K::Reason("x".into()))), ConnectFailure::Rejected);
        assert_eq!(classify_connect_error(&err(K::Custom)), ConnectFailure::Rejected);
        use ironrdp_connector::ConnectorErrorExt as _;
        let decode = ironrdp_pdu::ironrdp_core::other_err("test", "bad data");
        assert_eq!(classify_connect_error(&ConnectorError::decode(decode)), ConnectFailure::Rejected);
    }
    #[test] fn only_clear_network_failures_are_retryable() {
        use ironrdp_connector::ConnectorErrorExt as _;
        use std::io::{Error, ErrorKind as Io};
        let tcp = |k| ConnectorError::custom("TCP connect", Error::from(k));
        assert_eq!(classify_connect_error(&tcp(Io::ConnectionRefused)), ConnectFailure::Network);
        assert_eq!(classify_connect_error(&tcp(Io::TimedOut)), ConnectFailure::Network);
        let read = |k| ConnectorError::custom("read frame", Error::from(k));
        assert_eq!(classify_connect_error(&read(Io::TimedOut)), ConnectFailure::Network);
        // The server closed the connection during the login handshake.
        assert_eq!(classify_connect_error(&read(Io::UnexpectedEof)), ConnectFailure::Rejected);
        assert_eq!(classify_connect_error(&read(Io::ConnectionReset)), ConnectFailure::Rejected);
    }
    #[test] fn failed_tls_handshake_is_classified_as_tls() {
        use ironrdp_connector::ConnectorErrorExt as _;
        let e = ConnectorError::custom("TLS upgrade", std::io::Error::other("certificate is not trusted"));
        assert_eq!(classify_connect_error(&e), ConnectFailure::Tls);
    }
    #[test] fn a_certificate_rejected_in_quic_is_classified_as_tls_and_other_connector_errors_are_not() {
        use ironrdp_connector::ConnectorErrorExt as _;
        let rejected = std::io::Error::new(std::io::ErrorKind::InvalidData, crate::quic::CertificateRejected);
        assert_eq!(classify_connect_error(&ConnectorError::custom("stream connector", rejected)), ConnectFailure::Tls);
        let other = std::io::Error::new(std::io::ErrorKind::InvalidData, "something else");
        assert_ne!(classify_connect_error(&ConnectorError::custom("stream connector", other)), ConnectFailure::Tls);
    }
    #[test] fn the_own_transport_supplies_the_stream_only_when_asked_for() {
        let engine = IronRdpEngine::new(&target()).unwrap();
        assert!(engine.config.stream_connector().is_none() && engine.own_transport().is_none());
        let engine = IronRdpEngine::new(&Target { own_transport: Some(crate::QuicOffer { port: 4390 }), ..target() }).unwrap();
        assert!(engine.config.stream_connector().is_some() && engine.own_transport().is_some());
        // TCP keeps its socket options for the fallback.
        assert!(engine.config.tcp_stream_hook().is_some());
    }
    #[test] fn engine_builds_from_a_target() {
        let t = Target { host: "127.0.0.1".into(), port: 3389, username: "u".into(), domain: None,
                         password: Secret::new("p".into()), width: 800, height: 600,
                         accept_invalid_certificate: false, allow_tls_only: false, pinned_cert_sha256: None, ask_about_certificate: false, silence_timeout: None, scale_factor: None,
                         sound: false, clipboard: None, udp: None, h264: false, decode: H264Decode::Cpu, graphics: None, own_transport: None };
        assert!(IronRdpEngine::new(&t).is_ok());
    }
    fn secure_target() -> Target {
        Target { host: "h".into(), port: 3389, username: "u".into(), domain: None,
                 password: Secret::new("p".into()), width: 800, height: 600,
                 accept_invalid_certificate: false, allow_tls_only: false, pinned_cert_sha256: None, ask_about_certificate: false, silence_timeout: None, scale_factor: None,
                         sound: false, clipboard: None, udp: None, h264: false, decode: H264Decode::Cpu, graphics: None, own_transport: None }
    }
    #[test] fn no_scale_factor_is_sent_by_default() {
        let e = IronRdpEngine::new(&secure_target()).unwrap();
        assert_eq!(e.config.connector().desktop_scale_factor, 0);
        assert_eq!(e.config.connector().device_scale_factor, None);
    }
    #[test] fn scale_factor_is_sent_when_given() {
        // A 175% display, as on the Snapdragon laptop: Windows on the server then draws at 175%.
        let mut t = secure_target();
        t.scale_factor = Some(175);
        let e = IronRdpEngine::new(&t).unwrap();
        assert_eq!(e.config.connector().desktop_scale_factor, 175);
        assert_eq!(e.config.connector().device_scale_factor, Some(180));
    }
    #[test] fn device_scale_factor_follows_the_windows_steps() {
        // The protocol allows only 100, 140 and 180 ([MS-RDPBCGR] 2.2.1.3.2).
        for (desktop, device) in [(100, 100), (124, 100), (125, 140), (150, 140), (159, 140), (160, 180), (300, 180)] {
            assert_eq!(device_scale_factor(desktop), device, "{desktop}%");
        }
    }
    /// A factory that is never asked for a backend (configuration tests do not connect).
    #[derive(Debug)]
    struct UnusedClipboard;
    impl ironrdp_cliprdr::backend::CliprdrBackendFactory for UnusedClipboard {
        fn build_cliprdr_backend(&self) -> Box<dyn ironrdp_cliprdr::backend::CliprdrBackend> {
            unreachable!("configuration tests never connect")
        }
    }
    #[test] fn engine_enables_sound_only_when_asked() {
        let off = IronRdpEngine::new(&secure_target()).unwrap();
        assert!(!off.config.channels().sound);
        assert_ne!(off.config.connector().audio_playback_mode, Some(ironrdp_connector::AudioPlaybackMode::Client));
        let mut t = secure_target();
        t.sound = true;
        let on = IronRdpEngine::new(&t).unwrap();
        assert!(on.config.channels().sound);
        assert_eq!(on.config.connector().audio_playback_mode, Some(ironrdp_connector::AudioPlaybackMode::Client));
    }
    #[test] fn engine_with_a_sound_handler_asks_for_audio() {
        let handler: SoundHandlerFactory = std::sync::Arc::new(|| Box::new(ironrdp_rdpsnd::client::NoopRdpsndBackend));
        let on = IronRdpEngine::new_with_sound_handler(&secure_target(), handler).unwrap();
        assert!(on.config.channels().sound);
        assert_eq!(on.config.connector().audio_playback_mode, Some(ironrdp_connector::AudioPlaybackMode::Client));
    }
    #[test] fn engine_uses_udp_only_when_asked() {
        let mut t = secure_target();
        t.udp = None;
        assert!(!IronRdpEngine::new(&t).unwrap().config.udp_transport_enabled());
        t.udp = Some(UdpOffer::Default);
        assert!(IronRdpEngine::new(&t).unwrap().config.udp_transport_enabled());
    }
    #[test] fn engine_sets_up_udp_alongside_the_connection() {
        // A server whose UDP goes unanswered must not hold up the connection: the bootstrap runs
        // alongside it, and the session stays on TCP when it fails.
        let mut t = secure_target();
        t.udp = Some(UdpOffer::Default);
        assert!(IronRdpEngine::new(&t).unwrap().config.concurrent_udp_bootstrap());
    }
    #[test] fn engine_advertises_the_mstsc_graphics_sets_only_when_h264_is_asked_for() {
        use ironrdp_client::config::{
            CapabilitiesV8Flags as V8, CapabilitiesV10Flags as V10, CapabilitiesV81Flags as V81,
            CapabilitiesV103Flags as V103, CapabilitiesV104Flags as V104, CapabilitySet as Set,
        };
        let off = IronRdpEngine::new(&secure_target()).unwrap();
        // Off: IronRDP's default sets with AVC turned off in each, so that no server sends H.264
        // (a server may send AVC420 for any 10.x set without AVC_DISABLED, whatever else it says).
        // 10.1 has no flags to turn it off and is left out. Raw bits: 0x02 small cache, 0x20 AVC
        // disabled (0x10 in 8.1 is AVC420 enabled, so it is not set).
        assert_eq!(off.config.channels().egfx_capabilities, Some(vec![
            Set::V10_7 { flags: ironrdp_client::config::CapabilitiesV107Flags::from_bits_retain(0x22) },
            Set::V10_6 { flags: V104::from_bits_retain(0x22) },
            Set::V10_5 { flags: V104::from_bits_retain(0x22) },
            Set::V10_4 { flags: V104::from_bits_retain(0x22) },
            Set::V10_3 { flags: V103::from_bits_retain(0x20) },
            Set::V10_2 { flags: V10::from_bits_retain(0x22) },
            Set::V10 { flags: V10::from_bits_retain(0x22) },
            Set::V8_1 { flags: V81::from_bits_retain(0x02) },
            Set::V8 { flags: V8::from_bits_retain(0x02) },
        ]));
        let mut t = secure_target();
        t.h264 = true;
        let on = IronRdpEngine::new(&t).unwrap();
        // Versions and raw flag bits as read from mstscax.dll: 0x02 small cache, 0x40 AVC thin client.
        assert_eq!(on.config.channels().egfx_capabilities, Some(vec![
            Set::V10_6 { flags: V104::from_bits_retain(0x42) },
            Set::V10_5 { flags: V104::from_bits_retain(0x42) },
            Set::V10_4 { flags: V104::from_bits_retain(0x42) },
            Set::V10_3 { flags: V103::from_bits_retain(0x40) },
            Set::V10_2 { flags: V10::from_bits_retain(0x02) },
            Set::V10 { flags: V10::from_bits_retain(0x02) },
            Set::V8_1 { flags: V81::from_bits_retain(0x02) },
            Set::V8 { flags: V8::from_bits_retain(0x02) },
        ]));
    }
    #[test] fn a_graphics_sink_makes_ironrdp_compose_externally_and_none_keeps_the_framebuffer() {
        let off = IronRdpEngine::new(&secure_target()).unwrap();
        assert!(off.config.channels().graphics_handler.is_none(), "None: IronRDP's compositor, as before");
        assert!(off.graphics_frames.is_none());
        let created = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = created.clone();
        let mut t = secure_target();
        t.graphics = Some(crate::GraphicsSinkFactory::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::new(NoSink)
        }));
        let on = IronRdpEngine::new(&t).unwrap();
        let handlers = on.config.channels().graphics_handler.clone().expect("a handler factory for IronRDP");
        assert_eq!(created.load(std::sync::atomic::Ordering::SeqCst), 0, "sinks are made per connection, not up front");
        // Each connection (IronRDP calls the factory) gets a fresh sink.
        drop(handlers.create());
        drop(handlers.create());
        assert_eq!(created.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
    /// A sink that ignores everything.
    struct NoSink;
    impl crate::GraphicsSink for NoSink {
        fn reset(&mut self, _: u16, _: u16) {}
        fn restart(&mut self) {}
        fn create_surface(&mut self, _: u16, _: u16, _: u16) {}
        fn delete_surface(&mut self, _: u16) {}
        fn map_surface(&mut self, _: u16, _: u32, _: u32) {}
        fn map_surface_scaled(&mut self, _: u16, _: u32, _: u32, _: u32, _: u32) {}
        fn upload_rgba(&mut self, _: u16, _: crate::graphics::Rect, _: &[u8]) {}
        fn invalidate(&mut self, _: u16, _: crate::graphics::Rect) {}
        fn write_alpha(&mut self, _: u16, _: crate::graphics::Rect, _: &[u8]) {}
        fn solid_fill(&mut self, _: u16, _: crate::graphics::Color, _: &[crate::graphics::Rect]) {}
        fn surface_to_surface(&mut self, _: u16, _: crate::graphics::Rect, _: u16, _: &[crate::graphics::Point]) {}
        fn surface_to_cache(&mut self, _: u16, _: crate::graphics::Rect, _: u16) {}
        fn cache_to_surface(&mut self, _: u16, _: u16, _: &[crate::graphics::Point]) {}
        fn evict(&mut self, _: u16) {}
        fn avc420(&mut self, _: u16, _: crate::graphics::Picture<'_>, _: &[crate::graphics::Region]) {}
        fn avc420_at(&mut self, _: u16, _: crate::graphics::Picture<'_>, _: crate::graphics::Rect) {}
        fn avc444(&mut self, _: u16, _: crate::graphics::Avc444Variant, _: Option<crate::graphics::Avc444View<'_>>, _: Option<crate::graphics::Avc444View<'_>>) {}
        fn start_frame(&mut self) {}
        fn end_frame(&mut self) {}
    }
    #[test] fn h264_decodes_on_the_cpu_by_default() {
        assert_eq!(H264Decode::default(), H264Decode::Cpu);
    }
    #[test] fn engine_builds_with_either_h264_decode_choice() {
        for decode in [H264Decode::Gpu, H264Decode::Cpu] {
            let mut t = secure_target();
            t.decode = decode;
            let e = IronRdpEngine::new(&t).unwrap();
            // Only Windows has a decoder to choose; elsewhere IronRDP's default stays.
            #[cfg(windows)]
            assert!(e.config.channels().h264_decoder.is_some(), "{decode:?}");
            #[cfg(not(windows))]
            let _ = e;
        }
    }
    /// The factory itself is opaque (its `Debug` names no options, and whether a decoder decodes on
    /// the GPU is not visible through IronRDP's decoder trait), so the choice is checked here.
    #[cfg(windows)]
    #[test] fn gpu_decode_asks_media_foundation_for_hardware_and_cpu_decode_does_not() {
        use ironrdp_client::h264::{HardwareDecode, MediaFoundationOptions};
        let with = |decode| {
            let mut t = secure_target();
            t.decode = decode;
            media_foundation_options(&t)
        };
        assert_eq!(with(H264Decode::Gpu), MediaFoundationOptions { hardware: HardwareDecode::Auto, ..Default::default() });
        assert_eq!(with(H264Decode::Cpu), MediaFoundationOptions { hardware: HardwareDecode::Off, ..Default::default() });
    }
    /// Pictures stay on the GPU only with GPU decode, a graphics sink, and a sink that takes GPU
    /// pictures; then on the sink's adapter.
    #[cfg(windows)]
    #[test] fn the_decoder_keeps_pictures_on_the_gpu_only_for_a_sink_that_takes_them() {
        use ironrdp_client::h264::{AdapterLuid as DecoderLuid, HardwareDecode, MediaFoundationOptions, PictureOutput};
        let luid = crate::graphics::AdapterLuid { low_part: 0x1234, high_part: -2 };
        let plain = || crate::GraphicsSinkFactory::new(|| Box::new(NoSink));
        let options = |decode, graphics: Option<crate::GraphicsSinkFactory>| {
            let mut t = secure_target();
            t.decode = decode;
            t.graphics = graphics;
            media_foundation_options(&t)
        };
        let shared = MediaFoundationOptions {
            hardware: HardwareDecode::Auto,
            output: PictureOutput::SharedTexture,
            adapter: Some(DecoderLuid { low_part: 0x1234, high_part: -2 }),
        };
        assert_eq!(options(H264Decode::Gpu, Some(plain().with_gpu_pictures(luid))), shared);
        // Missing any one of the three: pictures in memory.
        assert_eq!(options(H264Decode::Cpu, Some(plain().with_gpu_pictures(luid))).hardware, HardwareDecode::Off);
        assert_eq!(options(H264Decode::Cpu, Some(plain().with_gpu_pictures(luid))).output, PictureOutput::Memory);
        assert_eq!(options(H264Decode::Gpu, None), MediaFoundationOptions { hardware: HardwareDecode::Auto, ..Default::default() });
        assert_eq!(options(H264Decode::Gpu, Some(plain())), MediaFoundationOptions { hardware: HardwareDecode::Auto, ..Default::default() });
    }
    /// A factory that follows the window's display: each connection's decoder is set up for the
    /// adapter named when the connection starts, and after the window lost the ability to take
    /// pictures on the GPU (a new device that cannot import them) the decoder decodes on the CPU.
    #[cfg(windows)]
    #[test] fn the_decoder_follows_the_display_of_a_sink_factory_that_names_it_per_connection() {
        use ironrdp_client::h264::{AdapterLuid as DecoderLuid, HardwareDecode, MediaFoundationOptions, PictureOutput};
        let current = std::sync::Arc::new(std::sync::Mutex::new(Some(crate::graphics::AdapterLuid { low_part: 1, high_part: 0 })));
        let source = current.clone();
        let factory = crate::GraphicsSinkFactory::new(|| Box::new(NoSink)).with_current_gpu_pictures(move || *source.lock().unwrap());
        let options = || decoder_options(H264Decode::Gpu, Some(&factory));
        let shared = |low_part| MediaFoundationOptions {
            hardware: HardwareDecode::Auto,
            output: PictureOutput::SharedTexture,
            adapter: Some(DecoderLuid { low_part, high_part: 0 }),
        };
        assert_eq!(options(), shared(1));
        // A new device on another adapter (after a driver reset, say).
        *current.lock().unwrap() = Some(crate::graphics::AdapterLuid { low_part: 2, high_part: 0 });
        assert_eq!(options(), shared(2));
        assert_eq!(factory.gpu_pictures(), Some(crate::graphics::AdapterLuid { low_part: 2, high_part: 0 }));
        *current.lock().unwrap() = None;
        assert_eq!(options(), MediaFoundationOptions::default(), "CPU decode, not GPU decode read back");
        assert_eq!(factory.gpu_pictures(), None);
        // CPU decode stays CPU decode.
        assert_eq!(decoder_options(H264Decode::Cpu, Some(&factory)).hardware, HardwareDecode::Off);
    }
    #[test] fn the_frame_summary_counts_frames_with_gpu_pictures_and_with_planes() {
        let mut frames = EverySecond::<SessionFrames>::new();
        let now = std::time::Instant::now();
        for (gpu_pictures, plane_pictures) in [(2, 0), (0, 1), (1, 1), (0, 0)] {
            record_graphics_frame(&mut frames, now, GraphicsFrame { gpu_pictures, plane_pictures, ..Default::default() }, true);
        }
        let (summary, _) = frames.take_due(now + Duration::from_secs(1)).unwrap();
        assert_eq!((summary.graphics_frames, summary.gpu_picture_frames, summary.plane_picture_frames), (4, 2, 2));
    }
    #[test] fn a_sink_factory_takes_gpu_pictures_only_when_it_says_so() {
        let luid = crate::graphics::AdapterLuid { low_part: 7, high_part: 0 };
        let factory = crate::GraphicsSinkFactory::new(|| Box::new(NoSink));
        assert_eq!(factory.gpu_pictures(), None);
        assert_eq!(factory.clone().with_gpu_pictures(luid).gpu_pictures(), Some(luid));
    }
    #[test] fn engine_offers_the_chosen_udp_version() {
        use ironrdp_client::config::UdpVersion;
        let offered = |offer: UdpOffer| {
            let mut t = secure_target();
            t.udp = Some(offer);
            IronRdpEngine::new(&t).unwrap().config.udp_offer_version()
        };
        // `Default` offers V2, the version the measured Windows host answers (not IronRDP's V3).
        assert_eq!(offered(UdpOffer::Default), UdpVersion::V2);
        assert_eq!(offered(UdpOffer::V1), UdpVersion::V1);
        assert_eq!(offered(UdpOffer::V2), UdpVersion::V2);
        assert_eq!(offered(UdpOffer::V3), UdpVersion::V3);
    }
    #[test] fn engine_redirects_the_clipboard_only_with_a_factory() {
        // Without a factory IronRDP would build its own Windows clipboard on the session thread,
        // which pumps no window messages, so local copies would never reach the server.
        let off = IronRdpEngine::new(&secure_target()).unwrap();
        assert!(matches!(off.config.channels().clipboard, ClipboardType::Disable));
        assert!(off.clipboard.is_none());
        let mut t = secure_target();
        t.clipboard = Some(ClipboardFactory::new(Box::new(UnusedClipboard)));
        let on = IronRdpEngine::new(&t).unwrap();
        assert!(matches!(on.config.channels().clipboard, ClipboardType::Enable));
        assert!(on.clipboard.is_some());
    }
    #[test] fn clipboard_input_is_forwarded_to_ironrdp() {
        let sent = map_input(SessionInput::Clipboard(ClipboardMessage::SendInitiateCopy(Vec::new())));
        assert!(matches!(sent, RdpInputEvent::Clipboard(ClipboardMessage::SendInitiateCopy(formats)) if formats.is_empty()));
    }
    #[test] fn engine_defaults_to_strict_certificates_and_nla_only() {
        let e = IronRdpEngine::new(&secure_target()).unwrap();
        assert_eq!(e.config.certificate_validation(), CertificateValidation::Strict);
        assert!(!e.config.connector().enable_tls, "plain TLS must not be offered by default");
        assert!(e.config.connector().enable_credssp);
    }
    #[test] fn strict_default_installs_the_logging_callback_and_insecure_mode_does_not() {
        assert!(IronRdpEngine::new(&secure_target()).unwrap().config.certificate_validation_callback().is_some());
        let mut t = secure_target();
        t.accept_invalid_certificate = true;
        assert!(IronRdpEngine::new(&t).unwrap().config.certificate_validation_callback().is_none());
    }
    #[test] fn pin_cannot_be_combined_with_accept_any_certificate() {
        let mut t = secure_target();
        t.accept_invalid_certificate = true;
        t.pinned_cert_sha256 = Some([1; 32]);
        assert!(IronRdpEngine::new(&t).is_err());
    }
    #[test] fn opt_outs_relax_the_defaults() {
        let mut t = secure_target();
        t.accept_invalid_certificate = true;
        t.allow_tls_only = true;
        let e = IronRdpEngine::new(&t).unwrap();
        assert_eq!(e.config.certificate_validation(), CertificateValidation::DangerouslyAcceptInvalidCertificate);
        assert!(e.config.connector().enable_tls);
        assert!(e.config.connector().enable_credssp);
    }
    #[test] fn error_descriptions_carry_kind_and_context_but_not_source_text() {
        use ironrdp_connector::ConnectorErrorExt as _;
        let e = ConnectorError::custom("TCP connect", std::io::Error::other("secret-sentinel"));
        let text = describe_connect_error(&e);
        assert!(text.contains("TCP connect"), "{text}");
        assert!(text.contains("Other"), "{text}");
        assert!(!text.contains("secret-sentinel"), "{text}");
        let e = ConnectorError::new("CredSSP step", ConnectorErrorKind::AccessDenied);
        assert!(describe_connect_error(&e).contains("access denied"));
    }
    #[test] fn logon_errors_are_classified() {
        use LogonErrorNotificationType as T;
        assert!(is_logon_failure(T::AccessDenied));
        assert!(is_logon_failure(T::NoPermission));
        assert!(is_logon_failure(T::NtStatus(0xC000_006D))); // STATUS_LOGON_FAILURE
        assert!(is_logon_failure(T::NtStatus(0xC000_0234))); // STATUS_ACCOUNT_LOCKED_OUT
        assert!(!is_logon_failure(T::NtStatus(0x8000_0001)));
        assert!(!is_logon_failure(T::SessionBusyOptions));
        assert!(!is_logon_failure(T::BumpOptions));
        assert!(!is_logon_failure(T::SessionContinue));
    }
    #[test] fn terminations_are_classified() {
        use ironrdp_session::GracefulDisconnectReason as R;
        assert_eq!(classify_termination(&Ok::<_, ()>(R::UserInitiated)), SessionEnd::UserClosed);
        let unexplained = SessionEnd::ServerClosed(rmstsc_resilience::ServerEndReason::Other(None));
        assert_eq!(classify_termination(&Ok::<_, ()>(R::ServerInitiated)), unexplained);
        assert_eq!(classify_termination(&Ok::<_, ()>(R::Other("x".into()))), unexplained);
        assert_eq!(classify_termination(&Err::<R, _>(())), SessionEnd::TransportLost);
    }
    #[test] fn logon_error_events_end_the_run_only_for_failures() {
        use ironrdp_pdu::rdp::session_info::{LogonErrorNotificationData as D, LogonErrorNotificationDataErrorCode as C, LogonErrorsInfo};
        let ev = |ty, data| RdpOutputEvent::LogonError(LogonErrorsInfo { error_type: ty, error_data: data });
        let auth = SessionEnd::ConnectFailed(ConnectFailure::Auth);
        let failed = ev(LogonErrorNotificationType::NtStatus(0xC000_006D), D::ErrorCode(C::FailedBadPassword));
        assert!(matches!(map_output_event(failed), Action::End(e) if e == auth));
        let denied = ev(LogonErrorNotificationType::AccessDenied, D::ErrorCode(C::FailedOther));
        assert!(matches!(map_output_event(denied), Action::End(e) if e == auth));
        // Warnings and session notices must not end the session.
        let warning = ev(LogonErrorNotificationType::SessionBusyOptions, D::ErrorCode(C::Warning));
        assert!(matches!(map_output_event(warning), Action::Ignore));
        let benign = ev(LogonErrorNotificationType::NtStatus(0x8000_0001), D::SessionId(3));
        assert!(matches!(map_output_event(benign), Action::Ignore));
    }
    #[test] fn pointer_events_are_mapped() {
        use crate::pointer::PointerEvent as P;
        assert!(matches!(map_output_event(RdpOutputEvent::PointerDefault), Action::Pointer(P::Default)));
        assert!(matches!(map_output_event(RdpOutputEvent::PointerHidden), Action::Pointer(P::Hidden)));
        assert!(matches!(
            map_output_event(RdpOutputEvent::PointerPosition { x: 5, y: 7 }),
            Action::Pointer(P::Position { x: 5, y: 7 })
        ));
        let decoded = ironrdp_graphics::pointer::DecodedPointer {
            width: 2,
            height: 1,
            hotspot_x: 1,
            hotspot_y: 0,
            bitmap_data: vec![1, 2, 3, 4, 5, 6, 7, 8],
        };
        let Action::Pointer(P::Shape(shape)) = map_output_event(RdpOutputEvent::PointerBitmap(std::sync::Arc::new(decoded))) else {
            panic!("a pointer bitmap must become a pointer shape");
        };
        assert_eq!((shape.width, shape.height, shape.hotspot_x, shape.hotspot_y), (2, 1, 1, 0));
        assert_eq!(&*shape.rgba, [1, 2, 3, 4, 5, 6, 7, 8]);
    }
    #[test] fn lifecycle_events_are_mapped() {
        use ironrdp_session::GracefulDisconnectReason as R;
        assert!(matches!(map_output_event(RdpOutputEvent::Connected), Action::Connected));
        assert!(matches!(map_output_event(RdpOutputEvent::AutoReconnected), Action::Reconnected));
        // Pointer events reach the window (pointer_events_are_mapped); other unhandled events are ignored.
        assert!(matches!(map_output_event(RdpOutputEvent::LoginComplete), Action::Ignore));
        let udp = RdpOutputEvent::UdpTransport(ironrdp_client::rdp::UdpTransportState::InUse);
        assert!(matches!(map_output_event(udp), Action::Udp(UdpState::InUse)));
        let user = RdpOutputEvent::Terminated(Ok(R::UserInitiated));
        assert!(matches!(map_output_event(user), Action::End(SessionEnd::UserClosed)));
        let server = RdpOutputEvent::Terminated(Ok(R::ServerInitiated));
        assert!(matches!(map_output_event(server), Action::End(SessionEnd::ServerClosed(rmstsc_resilience::ServerEndReason::Other(None)))));
        let image = RdpOutputEvent::Image {
            buffer: vec![0; 6],
            width: core::num::NonZeroU16::new(3).unwrap(),
            height: core::num::NonZeroU16::new(2).unwrap(),
        };
        assert!(matches!(
            map_output_event(image),
            Action::Update(u) if (u.width().get(), u.height().get(), u.buffer().len()) == (3, 2, 6)
                && u.region() == InclusiveRectangle { left: 0, top: 0, right: 2, bottom: 1 }
        ));
        let region = InclusiveRectangle { left: 1, top: 0, right: 1, bottom: 1 };
        let update = DesktopUpdate::new(vec![7, 8], core::num::NonZeroU16::new(3).unwrap(),
                                        core::num::NonZeroU16::new(2).unwrap(), region.clone()).unwrap();
        assert!(matches!(
            map_output_event(RdpOutputEvent::DesktopUpdate(update)),
            Action::Update(u) if u.region() == region && u.buffer() == [7, 8]
        ));
        let (tx, _rx) = oneshot::channel();
        let prompt = RdpOutputEvent::AutoReconnecting { disconnect_reason: 0, attempt: 2, maximum_attempts: 20, response: tx };
        assert!(matches!(map_output_event(prompt), Action::Prompt { attempt: 2, .. }));
    }
    #[test] fn error_info_codes_are_classified() {
        use ironrdp_pdu::rdp::server_error_info::{
            ErrorInfo as E, ProtocolIndependentCode as P, ProtocolIndependentLicensingCode as L, RdpSpecificCode as S,
        };
        use ironrdp_session::GracefulDisconnectReason as R;
        use rmstsc_resilience::ServerEndReason as Why;
        let ended = |info: E| classify_termination(&Ok::<_, ()>(R::ErrorInfo(info)));
        // Deliberate, final: logoff, admin action, replaced, timeouts, denials, licensing; each
        // keeps its reason.
        for (info, why) in [
            (E::ProtocolIndependentCode(P::LogoffByUser), Why::LoggedOff),
            (E::ProtocolIndependentCode(P::RpcInitiatedLogoff), Why::LoggedOff),
            (E::ProtocolIndependentCode(P::RpcInitiatedDisconnect), Why::Disconnected),
            (E::ProtocolIndependentCode(P::RpcInitiatedDisconnectByuser), Why::Disconnected),
            (E::ProtocolIndependentCode(P::DisconnectedByOtherconnection), Why::Replaced),
            (E::ProtocolIndependentCode(P::IdleTimeout), Why::TimedOut),
            (E::ProtocolIndependentCode(P::LogonTimeout), Why::TimedOut),
            (E::ProtocolIndependentCode(P::ServerDeniedConnection), Why::LogonRefused),
            (E::ProtocolIndependentCode(P::ServerInsufficientPrivileges), Why::LogonRefused),
            (E::ProtocolIndependentCode(P::ServerFreshCredentialsRequired), Why::LogonRefused),
            (E::ProtocolIndependentLicensingCode(L::NoLicense), Why::Other(Some(0x102))),
            (E::ProtocolIndependentLicensingCode(L::NoLicenseServer), Why::Other(Some(0x101))),
        ] {
            assert_eq!(ended(info), SessionEnd::ServerClosed(why), "{info:?}");
        }
        // Transient server-side trouble: retry.
        for info in [
            E::ProtocolIndependentCode(P::OutOfMemory),
            E::ProtocolIndependentCode(P::ServerDwmCrash),
            E::ProtocolIndependentCode(P::ServerWinlogonCrash),
            E::ProtocolIndependentCode(P::CloseStackOnDriverFailure),
            E::ProtocolIndependentCode(P::ServerReboot),
            E::ProtocolIndependentCode(P::ServerShutdown),
            E::RdpSpecificCode(S::UnknownPduType),
            E::RdpSpecificCode(S::GraphicsSubsystemResetFailed),
        ] {
            assert_eq!(ended(info), SessionEnd::TransportLost, "{info:?}");
        }
        // Other MCS disconnect reasons and a bare MCS provider disconnect stay final, without a code.
        assert_eq!(classify_termination(&Ok::<_, ()>(R::Other("who knows".into()))), SessionEnd::ServerClosed(Why::Other(None)));
        assert_eq!(classify_termination(&Ok::<_, ()>(R::ServerInitiated)), SessionEnd::ServerClosed(Why::Other(None)));
    }
    #[test] fn every_final_error_info_code_is_kept_as_its_own_code_or_a_named_reason() {
        use ironrdp_pdu::rdp::server_error_info::ErrorInfo as E;
        use num_traits::FromPrimitive as _;
        use rmstsc_resilience::ServerEndReason as Why;
        for code in 0..0x2000u32 {
            let Some(info) = E::from_u32(code) else { continue };
            match classify_error_info(info) {
                SessionEnd::TransportLost => {}
                SessionEnd::ServerClosed(Why::Other(kept)) => assert_eq!(kept, Some(code), "{info:?}"),
                SessionEnd::ServerClosed(_) => {}
                other => panic!("code {code:#x} ({info:?}) became {other:?}"),
            }
        }
    }
    #[test] fn every_decodable_error_info_code_is_classified_consistently() {
        use ironrdp_pdu::rdp::server_error_info::ErrorInfo as E;
        use ironrdp_session::GracefulDisconnectReason as R;
        use num_traits::FromPrimitive as _;
        let mut seen = 0;
        for code in 0..0x2000u32 {
            let Some(info) = E::from_u32(code) else { continue };
            seen += 1;
            assert_eq!(classify_error_info(info), classify_termination(&Ok::<_, ()>(R::ErrorInfo(info))), "code {code:#x}: {info:?}");
        }
        assert!(seen > 100, "expected the full set of Set Error Info codes, found {seen}");
    }
    #[test] fn a_set_error_info_ending_is_mapped_and_its_code_shows_in_the_log() {
        use ironrdp_pdu::rdp::server_error_info::{ErrorInfo as E, ProtocolIndependentCode as P};
        use ironrdp_session::GracefulDisconnectReason as R;
        let reboot = RdpOutputEvent::Terminated(Ok(R::ErrorInfo(E::ProtocolIndependentCode(P::ServerReboot))));
        assert!(matches!(map_output_event(reboot), Action::End(SessionEnd::TransportLost)));
        let logoff = RdpOutputEvent::Terminated(Ok(R::ErrorInfo(E::ProtocolIndependentCode(P::LogoffByUser))));
        assert!(matches!(map_output_event(logoff), Action::End(SessionEnd::ServerClosed(rmstsc_resilience::ServerEndReason::LoggedOff))));
        // `map_output_event` logs the reason with `Debug`, which must name the code.
        let reason = format!("{:?}", R::ErrorInfo(E::ProtocolIndependentCode(P::LogoffByUser)));
        assert!(reason.contains("LogoffByUser"), "{reason}");
    }
    #[test] fn secret_is_zeroized_on_drop() {
        fn assert_zeroize_on_drop<T: zeroize::ZeroizeOnDrop>(_: &T) {}
        let s = Secret::new("hunter2".into());
        assert_zeroize_on_drop(&s.0);
    }
    #[test] fn client_identity_looks_like_mstsc() {
        assert_eq!(client_name_from(Some("WORKSTATION-01".into())), "WORKSTATION-01");
        // The protocol field holds 15 characters.
        assert_eq!(client_name_from(Some("A-VERY-LONG-COMPUTER-NAME".into())), "A-VERY-LONG-COM");
        assert_eq!(client_name_from(Some("  ".into())), "rmstsc");
        assert_eq!(client_name_from(None), "rmstsc");
    }
    #[test] fn the_reported_platform_follows_the_os() {
        assert_eq!(platform_type("windows"), MajorPlatformType::WINDOWS);
        assert_eq!(platform_type("linux"), MajorPlatformType::UNIX);
        assert_eq!(platform_type("freebsd"), MajorPlatformType::UNIX);
        assert_eq!(platform_type("macos"), MajorPlatformType::OSX);
        assert_eq!(platform_type("android"), MajorPlatformType::ANDROID);
        assert_eq!(platform_type("ios"), MajorPlatformType::IOS);
        assert_eq!(platform_type("something-else"), MajorPlatformType::UNSPECIFIED);
    }
    #[test] fn the_computer_name_falls_back_to_the_host_name() {
        // Windows sets COMPUTERNAME (the name mstsc sends); Linux and macOS do not.
        assert_eq!(computer_name(Some("WORKSTATION-01".into()), Some("ws01.lan".into())), Some("WORKSTATION-01".into()));
        assert_eq!(computer_name(None, Some("laptop".into())), Some("laptop".into()));
        assert_eq!(computer_name(Some(" ".into()), Some("laptop".into())), Some("laptop".into()));
        assert_eq!(computer_name(None, None), None);
        let e = IronRdpEngine::new(&secure_target()).unwrap();
        assert_eq!(e.config.connector().client_build, CLIENT_BUILD);
        assert_eq!(e.config.connector().client_dir, CLIENT_DIR);
        assert!(!e.config.connector().client_name.is_empty());
    }
}
