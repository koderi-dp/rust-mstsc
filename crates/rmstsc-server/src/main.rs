//! `rmstsc-server`: shares this session's desktop over RDP: the primary screen, with the client's
//! keys and mouse put into this machine's input. `--test-pattern` shows a moving pattern instead.
//!
//! There is deliberately no option that takes a password, and no general log-level option (the
//! debug output of the authentication crates is not audited for secrets).
//!
//! Plan 6 adds subcommands for the service (see `rmstsc_server::service`): `service` (what the
//! service manager runs), `install`, `uninstall` and `recover`, `fingerprint`, and the hidden `agent` (the
//! screen agent the service starts in a session). Without a subcommand the program is plan 5's
//! server, with the same options and output.

mod commands;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use anyhow::Context as _;
use clap::Parser as _;
use rmstsc_server::{AddressPolicy, CaptureError, DEFAULT_PORT, DisplaySource, OwnTransport, Server, ServerConfig};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::prelude::*;

/// Share this session over RDP. Only the Windows account this program runs as can log on, with
/// its Windows password; clients must use NLA (CredSSP).
#[derive(clap::Parser, Debug)]
#[command(version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<commands::Command>,
    /// Plan 5's server, when no subcommand is given.
    #[command(flatten)]
    standalone: Args,
}

/// Plan 5's options.
#[derive(clap::Args, Debug)]
struct Args {
    /// Address to listen on; repeat for several. Default: all IPv4 and all IPv6 addresses.
    #[arg(long = "address", value_name = "IP")]
    addresses: Vec<IpAddr>,
    /// Port to listen on (3389 belongs to Windows' own Remote Desktop service).
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Accept clients from any address. By default only loopback, private (10/8, 172.16/12,
    /// 192.168/16), link-local and IPv6 unique-local and link-local addresses may connect.
    #[arg(long)]
    allow_any_address: bool,
    /// Where the server's certificate is kept. Default: %LOCALAPPDATA%\rmstsc-server.
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// Show a moving test pattern instead of the screen; input is then counted, not injected.
    #[arg(long)]
    test_pattern: bool,
    /// Width of the test pattern.
    #[arg(long, default_value_t = 1280, requires = "test_pattern", value_parser = clap::value_parser!(u16).range(200..=8192))]
    width: u16,
    /// Height of the test pattern.
    #[arg(long, default_value_t = 720, requires = "test_pattern", value_parser = clap::value_parser!(u16).range(200..=8192))]
    height: u16,
    /// Send every client bitmap updates instead of H.264 (for diagnosis): the graphics pipeline
    /// is not offered.
    #[arg(long)]
    no_h264: bool,
    /// Encode H.264 with OpenH264 on the CPU instead of the GPU's encoder (for diagnosis).
    #[arg(long)]
    no_gpu_encode: bool,
    /// Do not share the clipboard with the client (by default text, images and files go both ways
    /// while a client is connected).
    #[arg(long)]
    no_clipboard: bool,
    /// Do not send what this machine plays to the client (by default it is captured while a
    /// client that asked for audio is connected).
    #[arg(long)]
    no_sound: bool,
    /// Do not offer the UDP side channel: everything goes over TCP. By default the graphics go
    /// over UDP on the listening port to clients that ask for it, and stay on TCP where UDP does
    /// not get through.
    #[arg(long)]
    no_udp: bool,
    /// Also take RDP inside QUIC on UDP --quic-port (the own transport, for our client). Off by
    /// default until it has been measured under loss.
    #[arg(long, conflicts_with = "no_own_transport")]
    own_transport: bool,
    /// Do not take QUIC: no UDP port is opened for it (the default for now).
    #[arg(long)]
    no_own_transport: bool,
    /// The UDP port for QUIC. Default: the RDP port plus 1000.
    #[arg(long, value_name = "PORT")]
    quic_port: Option<u16>,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if let Some(command) = cli.command {
        return commands::run(command);
    }
    standalone(cli.standalone)
}

/// Plan 5's server, unchanged.
fn standalone(args: Args) -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer())
        .with(Targets::new().with_default(LevelFilter::INFO))
        .init();

    let data_dir = match args.data_dir {
        Some(dir) => dir,
        None => rmstsc_server::default_data_dir().context("no data directory: pass --data-dir")?,
    };
    let mut config = ServerConfig::new(args.port, data_dir);
    if !args.addresses.is_empty() {
        config.listen = args.addresses.iter().map(|ip| SocketAddr::new(*ip, args.port)).collect();
    }
    if args.allow_any_address {
        config.address_policy = AddressPolicy::Any;
    }
    if args.test_pattern {
        config.display = DisplaySource::TestPattern { width: args.width, height: args.height };
    }
    config.h264 = !args.no_h264;
    if args.no_gpu_encode {
        config.encoder = rmstsc_server::h264::EncoderPreference::Cpu;
    }
    config.clipboard = !args.no_clipboard;
    config.sound = !args.no_sound;
    config.udp = !args.no_udp;
    if args.own_transport && !args.no_own_transport {
        let port = rmstsc_server::quic::port(args.port, args.quic_port)?;
        config.own_transport = Some(OwnTransport::beside(&config.listen, port));
    }

    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async move {
        let server = match Server::bind(config).await {
            Ok(server) => server,
            Err(error) => {
                if let Some(capture) = error.downcast_ref::<CaptureError>() {
                    eprintln!("The screen cannot be shared: {capture}.");
                    eprintln!("(--test-pattern starts the server with a test pattern instead.)");
                }
                return Err(error);
            }
        };
        let fingerprint = rmstsc_server::format_sha256(&server.certificate_sha256());
        let made = if server.certificate_created() { "made now" } else { "kept from an earlier run" };
        println!("Certificate ({made}): {}", server.certificate_path().display());
        println!("Certificate SHA-256: {fingerprint}");
        println!("  Compare it with the fingerprint the client shows before you accept the certificate.");
        for addr in server.local_addrs() {
            println!("Listening on {addr}");
        }
        match server.udp_port() {
            Some(port) => println!(
                "UDP is offered on port {port} for the graphics (inbound UDP {port} must be allowed; clients stay on TCP where it is not; --no-udp turns it off)."
            ),
            None => println!("UDP is not offered: everything goes over TCP."),
        }
        match server.quic_addrs().first() {
            Some(addr) => println!(
                "QUIC (the own transport) is taken on UDP port {} (inbound UDP {} must be allowed; --no-own-transport turns it off).",
                addr.port(),
                addr.port()
            ),
            None => println!("QUIC is not taken (--own-transport turns it on)."),
        }
        println!("A client that stops answering is noticed within about 15 s and its session ends; a client whose link dropped resumes it with the reconnect cookie.");
        if args.allow_any_address {
            println!("Clients from any address may connect.");
        } else {
            println!("Only clients on this machine and private networks may connect (see --allow-any-address).");
        }
        println!("Only this Windows account can log on: {}", current_account());
        if args.test_pattern {
            println!("Showing a test pattern; input from the client is not used, and the clipboard and sound are not shared.");
        } else {
            println!("Sharing the primary screen; the client's keys and mouse act on this machine.");
        }
        if args.no_h264 {
            println!("H.264 is off: clients get bitmap updates.");
        } else if args.no_gpu_encode {
            println!("H.264 is encoded on the CPU (OpenH264).");
        }
        if server.shares_clipboard() {
            println!("The clipboard is shared with the client: text, images and files, both ways (--no-clipboard turns it off).");
        } else if args.no_clipboard {
            println!("The clipboard is not shared.");
        } else if !args.test_pattern {
            println!("The clipboard cannot be shared on this operating system.");
        }
        if server.shares_sound() {
            println!("What this machine plays goes to a client that asks for audio (--no-sound turns it off).");
        } else if args.no_sound {
            println!("Sound is not sent.");
        } else if !args.test_pattern {
            println!("Sound cannot be captured on this operating system.");
        }
        if let Some(reason) = server.screen_unavailable() {
            println!("The screen cannot be captured at the moment ({reason}); a client that connects wakes the display and gets the picture once it can be captured.");
        }
        tokio::select! {
            result = server.run() => result,
            result = tokio::signal::ctrl_c() => {
                result.context("Ctrl+C")?;
                println!("Stopped.");
                Ok(())
            }
        }
    })
}

/// The account this program runs as, for the start message only (the logon check compares
/// security identifiers, not names).
fn current_account() -> String {
    rmstsc_platform::logon::current_account_name().unwrap_or_else(|| "(unknown)".to_owned())
}
