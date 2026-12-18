use std::path::PathBuf;

use rmstsc_session::{H264Decode, QuicOffer, Secret, Target, UdpOffer};

/// The password is deliberately not an option: it is read from `RMSTSC_PASSWORD`.
#[derive(clap::Parser, Debug)]
pub struct Args {
    pub host: String,
    #[arg(long, default_value_t = 3389)]
    pub port: u16,
    #[arg(long)]
    pub user: String,
    #[arg(long)]
    pub domain: Option<String>,
    #[arg(long, default_value_t = 1280)]
    pub width: u16,
    #[arg(long, default_value_t = 720)]
    pub height: u16,
    /// Stop after this many seconds (0 = run until Ctrl+C).
    #[arg(long, default_value_t = 0)]
    pub duration: u64,
    /// Do NOT validate the server certificate. Exposes the password to a man-in-the-middle.
    #[arg(long)]
    pub insecure_accept_any_certificate: bool,
    /// Trust the server certificate with this SHA-256 fingerprint (64 hex digits, optional colons or
    /// spaces, any case) even if it is self-signed. Safer than --insecure-accept-any-certificate.
    /// A rejected certificate's fingerprint is logged at warn level.
    #[arg(long, value_name = "HEX", value_parser = rmstsc_session::parse_sha256_hex, conflicts_with = "insecure_accept_any_certificate")]
    pub cert_sha256: Option<[u8; 32]>,
    /// Also offer plain TLS security (no NLA). Weaker authentication; only for servers without NLA.
    #[arg(long)]
    pub allow_tls_only: bool,
    /// Treat the session as lost when the server sends nothing for this many seconds (0 = never).
    /// Off by default: an idle remote desktop sends nothing and would be reconnected needlessly.
    #[arg(long, value_name = "SECONDS", default_value_t = 0)]
    pub silence_timeout: u64,
    /// Write metrics JSON here on exit.
    #[arg(long)]
    pub metrics: Option<PathBuf>,
    /// Log the graphics pipeline at debug level, including the codecs (AVC420, AVC444) the
    /// client advertises and the server confirms. Other crates stay at info.
    #[arg(long)]
    pub log_graphics: bool,
    /// Do not use RDP's UDP side channel; keep the session on TCP alone. By default the side
    /// channel is used when the server offers it: it is set up alongside the connection, and when
    /// the setup fails the session stays on TCP without delay.
    #[arg(long)]
    pub no_udp: bool,
    /// Accepted for compatibility: the UDP side channel is on by default.
    #[arg(long, hide = true, conflicts_with = "no_udp")]
    pub udp: bool,
    /// The highest RDP-UDP protocol version to offer (1, 2 or 3; default 2).
    #[arg(long, value_name = "1|2|3", conflicts_with = "no_udp", value_parser = clap::value_parser!(u8).range(1..=3))]
    pub udp_version: Option<u8>,
    /// Ask the server for H.264 (as mstsc does). Experimental: the picture has not been checked yet.
    #[arg(long)]
    pub h264: bool,
    /// Decode H.264 on the GPU. Experimental: the picture is copied back to memory, which is slower
    /// than CPU decode for desktop content (measured 2026-12-10).
    #[arg(long)]
    pub gpu_decode: bool,
    /// Run the session inside QUIC to our own server (rmstsc-server) when it answers; otherwise
    /// connect by TCP as without it, after a wait of 400 ms (1.5 s for a server that answered QUIC
    /// before in this run). Off by default while the own transport is measured.
    #[arg(long)]
    pub own_transport: bool,
    /// Connect by TCP only (the default for now).
    #[arg(long, conflicts_with = "own_transport")]
    pub no_own_transport: bool,
    /// The server's QUIC port (default: the RDP port plus 1000).
    #[arg(long, value_name = "PORT")]
    pub quic_port: Option<u16>,
}

pub fn target_from(args: &Args, password: String) -> Target {
    Target {
        host: args.host.clone(),
        port: args.port,
        username: args.user.clone(),
        domain: args.domain.clone(),
        password: Secret::new(password),
        width: args.width,
        height: args.height,
        accept_invalid_certificate: args.insecure_accept_any_certificate,
        allow_tls_only: args.allow_tls_only,
        pinned_cert_sha256: args.cert_sha256,
        // Nobody to ask: a rejected certificate is a TLS failure (exit code 3).
        ask_about_certificate: false,
        silence_timeout: (args.silence_timeout > 0).then(|| std::time::Duration::from_secs(args.silence_timeout)),
        // Headless: there is no display whose scale the server could match, no speakers to play
        // to and no user whose clipboard to share.
        scale_factor: None,
        sound: false,
        clipboard: None,
        udp: (!args.no_udp).then_some(match args.udp_version {
            None => UdpOffer::Default,
            Some(1) => UdpOffer::V1,
            Some(2) => UdpOffer::V2,
            Some(_) => UdpOffer::V3,
        }),
        h264: args.h264,
        decode: if args.gpu_decode { H264Decode::Gpu } else { H264Decode::Cpu },
        // Headless: no GPU to compose on; the framebuffer composes as always, except with the own
        // transport, whose frames on streams of their own need a sink (one that only counts).
        graphics: own_transport(args).map(|_| crate::sink::counting_sinks()),
        own_transport: own_transport(args),
    }
}

/// The own transport asked for on the command line, to its QUIC port.
fn own_transport(args: &Args) -> Option<QuicOffer> {
    (args.own_transport && !args.no_own_transport).then(|| QuicOffer::for_rdp_port(args.port, args.quic_port)).flatten()
}
