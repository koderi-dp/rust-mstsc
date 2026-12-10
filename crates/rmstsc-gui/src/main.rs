//! Windowed RDP client (plan 2). Until the connection dialog (Task 7), the connection comes from
//! the command line and the password only from `RMSTSC_PASSWORD`, as in the headless client.

mod app;
mod gpu;
mod resize;
mod session;

use std::process::ExitCode;

use clap::Parser;
use rmstsc_render::ScaleMode;
use rmstsc_resilience::StopReason;
use rmstsc_session::{Secret, Target};
use winit::event_loop::EventLoop;

const EXIT_NO_PASSWORD: u8 = 64;

/// The password is deliberately not an option: it is read from `RMSTSC_PASSWORD`.
#[derive(clap::Parser, Debug)]
#[command(name = "rmstsc-gui", about = "Windowed RDP client")]
struct Args {
    host: String,
    #[arg(long, default_value_t = 3389)]
    port: u16,
    #[arg(long)]
    user: String,
    #[arg(long)]
    domain: Option<String>,
    /// Initial window width in physical pixels; the remote desktop follows the window.
    #[arg(long, default_value_t = 1280)]
    width: u16,
    /// Initial window height in physical pixels.
    #[arg(long, default_value_t = 800)]
    height: u16,
    /// How the desktop is shown: native (1:1, like mstsc without smart sizing; default), fit (smart
    /// sizing) or stretch. Ctrl+Alt+S switches between native and fit while connected.
    #[arg(long, value_enum, default_value_t = Scale::Native)]
    scale: Scale,
    /// Start fullscreen; the session gets the monitor's resolution instead of --width/--height.
    #[arg(long)]
    fullscreen: bool,
    /// Trust the server certificate with this SHA-256 fingerprint (see the README).
    #[arg(long, value_name = "HEX", value_parser = rmstsc_session::parse_sha256_hex, conflicts_with = "insecure_accept_any_certificate")]
    cert_sha256: Option<[u8; 32]>,
    /// Do NOT validate the server certificate. Exposes the password to a man-in-the-middle.
    #[arg(long)]
    insecure_accept_any_certificate: bool,
    /// Also offer plain TLS security (no NLA).
    #[arg(long)]
    allow_tls_only: bool,
    /// Log the graphics pipeline at debug level (see the README).
    #[arg(long)]
    log_graphics: bool,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Scale {
    Fit,
    Stretch,
    Native,
}

impl From<Scale> for ScaleMode {
    fn from(s: Scale) -> Self {
        match s {
            Scale::Fit => ScaleMode::Fit,
            Scale::Stretch => ScaleMode::Stretch,
            Scale::Native => ScaleMode::Native,
        }
    }
}

/// Same exit codes as the headless client (README).
fn exit_code(reason: StopReason) -> u8 {
    match reason {
        StopReason::UserClosed => 0,
        StopReason::AuthFailed => 2,
        StopReason::NegotiationFailed | StopReason::ConnectRejected => 3,
        StopReason::ServerClosed => 4,
        StopReason::AttemptsExhausted | StopReason::OutageTooLong => 5,
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    let Ok(password) = std::env::var("RMSTSC_PASSWORD") else {
        eprintln!("RMSTSC_PASSWORD is not set");
        return ExitCode::from(EXIT_NO_PASSWORD);
    };
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .with(rmstsc::logging::log_filter(args.log_graphics))
            .init();
    }
    let target = Target {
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
        silence_timeout: None,
        // Set from the window's monitor when the window exists (app.rs).
        scale_factor: None,
    };
    let event_loop = match EventLoop::<session::UserEvent>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(e) => {
            eprintln!("error: cannot start the window system: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut app = app::App::new(target, args.scale.into(), args.fullscreen, event_loop.create_proxy());
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }
    if let Some(e) = app.failed {
        eprintln!("error: {e:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::from(app.stopped.map_or(0, exit_code))
}
