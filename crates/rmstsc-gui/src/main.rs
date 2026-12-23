//! Windowed RDP client (plan 2). Without a host, user and password the connection dialog opens;
//! the password comes from the dialog, a password saved with "Remember password", or (for scripted
//! runs) the `RMSTSC_PASSWORD` environment variable. It is never a command-line option.
//!
//! On Windows it is a GUI-subsystem program, so a double click opens no console window; started
//! from a terminal, it writes to that terminal's console (`rmstsc_platform::console`).
#![windows_subsystem = "windows"]

mod app;
mod certificate;
mod dialog;
mod dump;
mod frame_log;
mod compose;
mod display;
mod gpu;
mod graph;
mod history;
mod icon;
mod icons;
mod media_rows;
mod path;
mod remember;
mod remote_keys;
mod resize;
mod recent;
mod reveal;
mod scrollbar;
mod session;
mod stats;
mod status;
mod style;
mod ui;

use std::process::ExitCode;

use clap::Parser;
use rmstsc_render::ScaleMode;
use rmstsc_resilience::StopReason;
use rmstsc_session::Secret;
use winit::event_loop::EventLoop;

/// The password is deliberately not an option.
#[derive(clap::Parser, Debug)]
#[command(
    name = "rmstsc-gui",
    about = "Windowed RDP client",
    after_help = "On Windows this is a window program: PowerShell and cmd do not wait for it to end, so \
                  its output can appear after the prompt has returned. To wait for it and get its exit \
                  code, use 'Start-Process -Wait -PassThru' (PowerShell) or 'start /wait' (cmd)."
)]
pub struct Args {
    /// The computer to connect to; without it the connection dialog opens.
    host: Option<String>,
    #[arg(long, default_value_t = 3389)]
    port: u16,
    #[arg(long)]
    user: Option<String>,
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
    /// Trust the server certificate with this SHA-256 fingerprint (see docs/reference.md).
    #[arg(long, value_name = "HEX", value_parser = rmstsc_session::parse_sha256_hex, conflicts_with = "insecure_accept_any_certificate")]
    cert_sha256: Option<[u8; 32]>,
    /// Do NOT validate the server certificate. Exposes the password to a man-in-the-middle.
    #[arg(long)]
    insecure_accept_any_certificate: bool,
    /// Also offer plain TLS security (no NLA).
    #[arg(long)]
    allow_tls_only: bool,
    /// Log the graphics pipeline at debug level (see docs/reference.md).
    #[arg(long)]
    log_graphics: bool,
    /// Do not play the session's audio here (it is played here by default, as in mstsc).
    #[arg(long)]
    no_sound: bool,
    /// Do not share the clipboard with the session (shared by default, as in mstsc).
    #[arg(long)]
    no_clipboard: bool,
    /// Do not use RDP's UDP side channel; keep the session on TCP alone. By default the side
    /// channel is used when the server offers it: it is set up alongside the connection, and when
    /// the setup fails the session stays on TCP without delay.
    #[arg(long)]
    no_udp: bool,
    /// Accepted for compatibility: the UDP side channel is on by default.
    #[arg(long, hide = true, conflicts_with = "no_udp")]
    udp: bool,
    /// Run the session inside QUIC to our own server (rmstsc-server) when it answers; otherwise
    /// connect by TCP as without it, after a wait of 400 ms (1.5 s for a server that answered QUIC
    /// before in this run). Off by default while the own transport is measured.
    #[arg(long)]
    own_transport: bool,
    /// Connect by TCP only (the default for now).
    #[arg(long, conflicts_with = "own_transport")]
    no_own_transport: bool,
    /// The server's QUIC port (default: the RDP port plus 1000).
    #[arg(long, value_name = "PORT")]
    quic_port: Option<u16>,
    /// Do not ask the server for H.264; it then sends ClearCodec and RemoteFX Progressive. By
    /// default H.264 is asked for, as mstsc does.
    #[arg(long)]
    no_h264: bool,
    /// Accepted for compatibility: H.264 is asked for by default.
    #[arg(long, hide = true, conflicts_with = "no_h264")]
    h264: bool,
    /// Decode H.264 on the CPU. By default it is decoded on the GPU where the pictures can stay
    /// there (Windows, the window on DirectX 12), and on the CPU elsewhere.
    #[arg(long)]
    no_gpu_decode: bool,
    /// Accepted for compatibility: GPU decode is on by default where it can work.
    #[arg(long, hide = true, conflicts_with = "no_gpu_decode")]
    gpu_decode: bool,
    /// Compose the remote desktop on the CPU and upload it, as before GPU composition; implies
    /// --no-gpu-decode. By default it is composed on the GPU (colour conversion and the H.264
    /// merge in shaders), with the CPU as the fallback when that cannot be set up.
    #[arg(long)]
    no_gpu_compose: bool,
    /// Accepted for compatibility: GPU composition is on by default.
    #[arg(long, hide = true, conflicts_with = "no_gpu_compose")]
    gpu_compose: bool,
    /// Experimental: smooth areas the host has sent only in coarse quality, until the final
    /// picture arrives
    #[arg(long, conflicts_with = "no_gpu_compose")]
    smooth_coarse: bool,
    /// Diagnostic: tint the areas --smooth-coarse smooths
    #[arg(long, requires = "smooth_coarse")]
    smooth_debug: bool,
    /// Experimental: with --smooth-coarse, average only where a colour channel varies by less
    /// than N of 255 (default 36; lower keeps more texture)
    #[arg(long, value_name = "N", requires = "smooth_coarse", value_parser = clap::value_parser!(u8).range(1..=255))]
    smooth_threshold: Option<u8>,
    /// Diagnostic: write the picture being shown to PNG files in DIR at the times given by
    /// --dump-at, then exit
    #[arg(long, value_name = "DIR")]
    dump_frames: Option<std::path::PathBuf>,
    /// Seconds after the connection is up at which --dump-frames writes the picture (files
    /// frame-<SECONDS>.png), comma-separated, for example 5,10.5
    #[arg(long, value_name = "SECONDS,...", value_delimiter = ',', default_value = "5", requires = "dump_frames", value_parser = dump::parse_seconds)]
    dump_at: Vec<f64>,
    /// Diagnostic: after connecting, send this scripted sequence of keys and mouse actions to the
    /// remote session
    ///
    /// Steps separated by ';', run once from the first connection: wait:<seconds>,
    /// text:<string> (typed as Unicode, '\;' and '\\' escape ';' and '\'), key:<combo> (for
    /// example win+r, ctrl+l, alt+f4, enter, f11), move:<x>,<y> (pointer to that session pixel),
    /// click or click:right (at the last move), wheel:<notches> (at the last move; positive
    /// scrolls up, negative down). Examples: "key:win+r;wait:1;text:notepad;key:enter",
    /// "move:400,300;click;wheel:-3". Nothing is pressed or moved on this machine.
    #[arg(long, value_name = "SCRIPT", value_parser = remote_keys::parse_script)]
    remote_keys: Option<remote_keys::Script>,
    /// Diagnostic: destroy the GPU device at these times after connecting, to exercise recovery
    #[arg(long, value_name = "SECONDS,...", value_delimiter = ',', value_parser = dump::parse_seconds)]
    debug_lose_device_at: Vec<f64>,
    /// Diagnostic: log the connection-info panel's rows every 5 seconds while connected
    #[arg(long)]
    log_info_panel: bool,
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

/// The compositor's smoothing for `--smooth-coarse`, `--smooth-threshold` and `--smooth-debug`.
fn smoothing(args: &Args) -> Option<rmstsc_render::compositor::Smoothing> {
    use rmstsc_render::compositor::Smoothing;
    args.smooth_coarse.then(|| {
        let default = Smoothing::default();
        Smoothing { threshold: args.smooth_threshold.unwrap_or(default.threshold), debug: args.smooth_debug }
    })
}

/// The display path the command line asks for (`crate::path`): everything on unless turned off.
fn asked(args: &Args) -> path::Asked {
    path::Asked::from_flags(args.no_h264, args.no_gpu_compose, args.no_gpu_decode)
}

/// Same exit codes as the headless client (docs/reference.md).
fn exit_code(reason: StopReason) -> u8 {
    match reason {
        StopReason::UserClosed => 0,
        StopReason::AuthFailed => 2,
        StopReason::NegotiationFailed | StopReason::ConnectRejected | StopReason::CertificateRejected => 3,
        StopReason::ServerClosed(_) => 4,
        StopReason::AttemptsExhausted | StopReason::OutageTooLong => 5,
    }
}

/// `~/Library/Logs/rmstsc.log`, begun anew, when macOS started the program from the Finder or the
/// Dock: standard error then leads nowhere.
#[cfg(target_os = "macos")]
fn log_file() -> Option<std::fs::File> {
    use std::os::fd::AsFd as _;
    use std::os::unix::fs::MetadataExt as _;
    let stderr = std::fs::File::from(std::io::stderr().as_fd().try_clone_to_owned().ok()?).metadata().ok()?;
    let nowhere = std::fs::metadata("/dev/null").ok()?;
    if stderr.rdev() != nowhere.rdev() {
        return None;
    }
    let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
    std::fs::File::create(home.join("Library/Logs/rmstsc.log")).ok()
}

#[cfg(not(target_os = "macos"))]
fn log_file() -> Option<std::fs::File> {
    None
}

fn main() -> ExitCode {
    // Before anything writes: give output that has nowhere to go the terminal's console, if any.
    let console = rmstsc_platform::console::attach_to_parent();
    let args = Args::parse();
    // Optional: lets scripted runs connect without the dialog.
    let env_password = std::env::var("RMSTSC_PASSWORD").ok().map(Secret::new);
    {
        use tracing_subscriber::Layer as _;
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        tracing_subscriber::registry()
            .with(match log_file() {
                Some(file) => tracing_subscriber::fmt::layer().with_ansi(false).with_writer(std::sync::Mutex::new(file)).boxed(),
                None => tracing_subscriber::fmt::layer().with_writer(std::io::stderr).boxed(),
            })
            .with(rmstsc::logging::log_filter(args.log_graphics))
            .init();
    }
    tracing::debug!(?console, "console for standard output and error");
    let event_loop = match EventLoop::<session::UserEvent>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(e) => {
            eprintln!("error: cannot start the window system: {e}");
            return ExitCode::FAILURE;
        }
    };
    // winit registers the process for raw keyboard and mouse input (device events) by default. We
    // use none of them, and while a raw-keyboard process is in front Windows does not call
    // low-level keyboard hooks reliably, so the system-key capture would miss the Windows key and
    // Alt+Tab. mstsc registers raw input for the mouse only.
    event_loop.listen_device_events(winit::event_loop::DeviceEvents::Never);
    let smoothing = smoothing(&args);
    let asked = asked(&args);
    let settings = app::Settings {
        host: args.host,
        port: args.port,
        user: args.user,
        domain: args.domain,
        size: (args.width, args.height),
        fullscreen: args.fullscreen,
        scale: args.scale.into(),
        pinned_cert_sha256: args.cert_sha256,
        accept_invalid_certificate: args.insecure_accept_any_certificate,
        allow_tls_only: args.allow_tls_only,
        sound: !args.no_sound,
        clipboard: !args.no_clipboard,
        udp: !args.no_udp,
        own_transport: args.own_transport && !args.no_own_transport,
        quic_port: args.quic_port,
        asked,
        smoothing,
        env_password,
        dump: args.dump_frames.map(|dir| dump::DumpPlan::new(dir, &args.dump_at)),
        remote_keys: args.remote_keys.map(remote_keys::RemoteKeys::new),
        lose_device_at: (!args.debug_lose_device_at.is_empty()).then(|| dump::Schedule::new(&args.debug_lose_device_at)),
        log_info_panel: args.log_info_panel,
    };
    let mut app = app::App::new(settings, event_loop.create_proxy());
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }
    if let Some(e) = app.failed {
        eprintln!("error: {e:#}");
        return ExitCode::FAILURE;
    }
    let code = app.stopped.map_or(0, exit_code);
    // `--dump-frames`: a missing or failed dump is a failure even after a normal close.
    if code == 0 && app.dump_failed() {
        return ExitCode::FAILURE;
    }
    ExitCode::from(code)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use clap::Parser as _;

    use super::Args;

    #[test]
    fn the_own_transport_is_off_by_default_in_the_gui_args() {
        let args = Args::try_parse_from(["rmstsc-gui"]).unwrap();
        assert!(!args.own_transport && args.quic_port.is_none());
        let args = Args::try_parse_from(["rmstsc-gui", "--own-transport", "--quic-port", "4391"]).unwrap();
        assert!(args.own_transport && args.quic_port == Some(4391));
        assert!(Args::try_parse_from(["rmstsc-gui", "--own-transport", "--no-own-transport"]).is_err());
    }

    #[test]
    fn sound_and_clipboard_are_on_by_default_in_the_gui_args() {
        let args = Args::try_parse_from(["rmstsc-gui"]).unwrap();
        assert!(!args.no_sound && !args.no_clipboard);
        let args = Args::try_parse_from(["rmstsc-gui", "--no-sound", "--no-clipboard"]).unwrap();
        assert!(args.no_sound && args.no_clipboard);
    }

    #[test]
    fn the_certificate_options_are_unchanged_in_the_gui_args() {
        let args = Args::try_parse_from(["rmstsc-gui"]).unwrap();
        assert!(args.cert_sha256.is_none() && !args.insecure_accept_any_certificate);
        let hex = "ab".repeat(32);
        let args = Args::try_parse_from(["rmstsc-gui", "--cert-sha256", &hex]).unwrap();
        assert_eq!(args.cert_sha256, Some([0xAB; 32]));
        assert!(Args::try_parse_from(["rmstsc-gui", "--insecure-accept-any-certificate"]).unwrap().insecure_accept_any_certificate);
        assert!(Args::try_parse_from(["rmstsc-gui", "--cert-sha256", &hex, "--insecure-accept-any-certificate"]).is_err());
        assert!(Args::try_parse_from(["rmstsc-gui", "--cert-sha256", "abcd"]).is_err());
    }

    #[test]
    fn udp_is_on_by_default_in_the_gui_args() {
        let args = Args::try_parse_from(["rmstsc-gui"]).unwrap();
        assert!(!args.no_udp);
        let args = Args::try_parse_from(["rmstsc-gui", "--no-udp"]).unwrap();
        assert!(args.no_udp);
        // `--udp` is still accepted and changes nothing.
        let args = Args::try_parse_from(["rmstsc-gui", "--udp"]).unwrap();
        assert!(!args.no_udp);
        assert!(Args::try_parse_from(["rmstsc-gui", "--udp", "--no-udp"]).is_err());
        // The protocol version is a headless-client option only.
        assert!(Args::try_parse_from(["rmstsc-gui", "--udp-version", "2"]).is_err());
    }

    #[test]
    fn h264_is_on_by_default_in_the_gui_args() {
        let args = Args::try_parse_from(["rmstsc-gui"]).unwrap();
        assert!(!args.no_h264);
        assert!(Args::try_parse_from(["rmstsc-gui", "--no-h264"]).unwrap().no_h264);
        // `--h264` is still accepted and changes nothing.
        assert!(!Args::try_parse_from(["rmstsc-gui", "--h264"]).unwrap().no_h264);
        assert!(Args::try_parse_from(["rmstsc-gui", "--h264", "--no-h264"]).is_err());
    }

    #[test]
    fn gpu_decode_is_on_by_default_in_the_gui_args() {
        assert!(!Args::try_parse_from(["rmstsc-gui"]).unwrap().no_gpu_decode);
        assert!(Args::try_parse_from(["rmstsc-gui", "--no-gpu-decode"]).unwrap().no_gpu_decode);
        // `--gpu-decode` is still accepted and changes nothing.
        assert!(!Args::try_parse_from(["rmstsc-gui", "--gpu-decode"]).unwrap().no_gpu_decode);
        assert!(Args::try_parse_from(["rmstsc-gui", "--gpu-decode", "--no-gpu-decode"]).is_err());
        assert!(Args::try_parse_from(["rmstsc-gui", "--cpu-decode"]).is_err());
    }

    #[test]
    fn gpu_compose_is_on_by_default_in_the_gui_args() {
        assert!(!Args::try_parse_from(["rmstsc-gui"]).unwrap().no_gpu_compose);
        assert!(Args::try_parse_from(["rmstsc-gui", "--no-gpu-compose"]).unwrap().no_gpu_compose);
        // `--gpu-compose` is still accepted and changes nothing.
        assert!(!Args::try_parse_from(["rmstsc-gui", "--gpu-compose"]).unwrap().no_gpu_compose);
        assert!(Args::try_parse_from(["rmstsc-gui", "--gpu-compose", "--no-gpu-compose"]).is_err());
        // The old way of asking for the fast path still parses.
        assert!(Args::try_parse_from(["rmstsc-gui", "--gpu-compose", "--h264", "--gpu-decode"]).is_ok());
    }

    #[test]
    fn the_gui_args_ask_for_the_fast_path_unless_turned_off() {
        use crate::path::Asked;

        let asked = |flags: &[&str]| super::asked(&Args::try_parse_from(["rmstsc-gui"].iter().chain(flags)).unwrap());
        assert_eq!(asked(&[]), Asked::DEFAULT);
        assert_eq!(asked(&["--h264", "--gpu-compose", "--gpu-decode"]), Asked::DEFAULT);
        assert_eq!(asked(&["--no-h264"]), Asked { h264: false, gpu_compose: true, gpu_decode: false });
        assert_eq!(asked(&["--no-gpu-decode"]), Asked { h264: true, gpu_compose: true, gpu_decode: false });
        // Rejected as a flag error before; now no composition means no GPU decode.
        assert_eq!(asked(&["--no-gpu-compose"]), Asked { h264: true, gpu_compose: false, gpu_decode: false });
        assert_eq!(asked(&["--no-gpu-compose", "--gpu-decode"]), Asked { h264: true, gpu_compose: false, gpu_decode: false });
    }

    #[test]
    fn smooth_coarse_is_off_by_default_and_cannot_go_with_no_gpu_compose() {
        use rmstsc_render::compositor::Smoothing;

        let args = Args::try_parse_from(["rmstsc-gui"]).unwrap();
        assert!(!args.smooth_coarse && !args.smooth_debug);
        assert_eq!(super::smoothing(&args), None);
        let error = Args::try_parse_from(["rmstsc-gui", "--smooth-coarse", "--no-gpu-compose"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(error.to_string().contains("--no-gpu-compose"), "{error}");
        for flags in [&["--smooth-coarse"][..], &["--gpu-compose", "--smooth-coarse"]] {
            let args = Args::try_parse_from(["rmstsc-gui"].iter().chain(flags)).unwrap();
            assert!(args.smooth_coarse && !args.smooth_debug);
            assert_eq!(super::smoothing(&args), Some(Smoothing { threshold: 36, debug: false }));
        }
    }

    #[test]
    fn smooth_debug_needs_smooth_coarse() {
        use rmstsc_render::compositor::Smoothing;

        let error = Args::try_parse_from(["rmstsc-gui", "--gpu-compose", "--smooth-debug"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        assert!(error.to_string().contains("--smooth-coarse"), "{error}");
        let args = Args::try_parse_from(["rmstsc-gui", "--gpu-compose", "--smooth-coarse", "--smooth-debug"]).unwrap();
        assert_eq!(super::smoothing(&args), Some(Smoothing { threshold: 36, debug: true }));
    }

    #[test]
    fn smooth_threshold_defaults_to_36_and_takes_1_to_255() {
        use rmstsc_render::compositor::Smoothing;

        let base = ["rmstsc-gui", "--gpu-compose", "--smooth-coarse"];
        let args = Args::try_parse_from(base).unwrap();
        assert_eq!(super::smoothing(&args), Some(Smoothing { threshold: 36, debug: false }));
        for (value, threshold) in [("14", 14u8), ("1", 1), ("255", 255)] {
            let args = Args::try_parse_from(base.iter().copied().chain(["--smooth-threshold", value])).unwrap();
            assert_eq!(super::smoothing(&args), Some(Smoothing { threshold, debug: false }), "{value}");
        }
        let args = Args::try_parse_from(base.iter().copied().chain(["--smooth-debug", "--smooth-threshold", "20"])).unwrap();
        assert_eq!(super::smoothing(&args), Some(Smoothing { threshold: 20, debug: true }));
        for value in ["0", "256", "-1", "abc"] {
            let flag = format!("--smooth-threshold={value}");
            let error = Args::try_parse_from(base.iter().copied().chain([flag.as_str()])).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation, "{value}: {error}");
        }
    }

    #[test]
    fn smooth_threshold_needs_smooth_coarse() {
        let error = Args::try_parse_from(["rmstsc-gui", "--gpu-compose", "--smooth-threshold", "14"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        assert!(error.to_string().contains("--smooth-coarse"), "{error}");
    }

    #[test]
    fn dump_frames_is_off_by_default_and_dumps_at_five_seconds() {
        let args = Args::try_parse_from(["rmstsc-gui"]).unwrap();
        assert!(args.dump_frames.is_none());
        assert_eq!(args.dump_at, [5.0]);
        let args = Args::try_parse_from(["rmstsc-gui", "--dump-frames", "out"]).unwrap();
        assert_eq!(args.dump_frames.as_deref(), Some(std::path::Path::new("out")));
        assert_eq!(args.dump_at, [5.0]);
    }

    #[test]
    fn dump_at_takes_a_comma_separated_list_of_seconds() {
        let args = Args::try_parse_from(["rmstsc-gui", "--dump-frames", "out", "--dump-at", "2,7.5,30"]).unwrap();
        assert_eq!(args.dump_at, [2.0, 7.5, 30.0]);
        let args = Args::try_parse_from(["rmstsc-gui", "--dump-at", "0", "--dump-frames", "out"]).unwrap();
        assert_eq!(args.dump_at, [0.0]);
        for bad in ["abc", "", "2,,3", "-1", "inf", "NaN", "1e12"] {
            let at = format!("--dump-at={bad}");
            assert!(Args::try_parse_from(["rmstsc-gui", "--dump-frames", "out", &at]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn dump_at_without_dump_frames_is_rejected() {
        let error = Args::try_parse_from(["rmstsc-gui", "--dump-at", "3"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn remote_keys_is_off_by_default_and_takes_a_script() {
        use winit::keyboard::KeyCode;

        use crate::remote_keys::Step;

        assert!(Args::try_parse_from(["rmstsc-gui"]).unwrap().remote_keys.is_none());
        let args = Args::try_parse_from(["rmstsc-gui", "--remote-keys", "key:win+r;wait:1;text:a\\;b;key:enter"]).unwrap();
        assert_eq!(
            args.remote_keys.unwrap().0,
            [
                Step::Key { name: "win+r".to_owned(), keys: vec![KeyCode::SuperLeft, KeyCode::KeyR] },
                Step::Wait(1.0),
                Step::Text("a;b".to_owned()),
                Step::Key { name: "enter".to_owned(), keys: vec![KeyCode::Enter] },
            ]
        );
        let args = Args::try_parse_from(["rmstsc-gui", "--remote-keys", "move:400,300;click;wheel:-3"]).unwrap();
        assert_eq!(
            args.remote_keys.unwrap().0,
            [
                Step::Move { x: 400, y: 300 },
                Step::Click { button: winit::event::MouseButton::Left, x: 400, y: 300 },
                Step::Wheel { notches: -3, x: 400, y: 300 },
            ]
        );
    }

    #[test]
    fn a_bad_remote_keys_script_is_rejected_at_startup_with_the_reason() {
        let error = Args::try_parse_from(["rmstsc-gui", "--remote-keys", "key:enter;key:nosuchkey"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
        let message = error.to_string();
        assert!(message.contains("--remote-keys") && message.contains("step 2") && message.contains("nosuchkey"), "{message}");
    }

    #[test]
    fn remote_keys_combines_with_the_other_diagnostics() {
        let args = Args::try_parse_from([
            "rmstsc-gui",
            "host",
            "--remote-keys",
            "key:f11",
            "--dump-frames",
            "out",
            "--dump-at",
            "5,10",
            "--gpu-compose",
            "--log-graphics",
            "--fullscreen",
        ])
        .unwrap();
        assert!(args.remote_keys.is_some() && args.gpu_compose && args.log_graphics && args.fullscreen);
        assert_eq!(args.dump_at, [5.0, 10.0]);
    }

    #[test]
    fn debug_lose_device_at_is_off_by_default_and_takes_a_list_of_seconds() {
        assert!(Args::try_parse_from(["rmstsc-gui"]).unwrap().debug_lose_device_at.is_empty());
        let args = Args::try_parse_from(["rmstsc-gui", "--debug-lose-device-at", "3,10.5"]).unwrap();
        assert_eq!(args.debug_lose_device_at, [3.0, 10.5]);
        for bad in ["abc", "-1", "inf", "2,,3"] {
            let at = format!("--debug-lose-device-at={bad}");
            assert!(Args::try_parse_from(["rmstsc-gui", &at]).is_err(), "{bad:?}");
        }
        // Together with the frame dumps, so recovery can be checked unattended.
        let args = Args::try_parse_from([
            "rmstsc-gui", "host", "--gpu-compose", "--gpu-decode", "--debug-lose-device-at", "5", "--dump-frames", "out", "--dump-at", "15",
        ])
        .unwrap();
        assert_eq!((args.debug_lose_device_at.as_slice(), args.dump_at.as_slice()), ([5.0].as_slice(), [15.0].as_slice()));
    }

    #[test]
    fn logging_the_info_panel_is_off_by_default() {
        assert!(!Args::try_parse_from(["rmstsc-gui"]).unwrap().log_info_panel);
        assert!(Args::try_parse_from(["rmstsc-gui", "host", "--log-info-panel"]).unwrap().log_info_panel);
    }

    #[test]
    fn debug_lose_device_at_has_the_help_text() {
        use clap::CommandFactory as _;
        let command = Args::command();
        let arg = command.get_arguments().find(|a| a.get_id() == "debug_lose_device_at").unwrap();
        assert_eq!(
            arg.get_help().map(ToString::to_string).as_deref(),
            Some("Diagnostic: destroy the GPU device at these times after connecting, to exercise recovery")
        );
    }

    #[test]
    fn log_graphics_raises_the_graphics_targets_in_the_gui_too() {
        use tracing::Level;

        let args = Args::try_parse_from(["rmstsc-gui"]).unwrap();
        assert!(!args.log_graphics);
        let quiet = rmstsc::logging::log_filter(args.log_graphics);
        assert!(!quiet.would_enable("rmstsc_frames", &Level::DEBUG));

        let args = Args::try_parse_from(["rmstsc-gui", "--log-graphics"]).unwrap();
        let graphics = rmstsc::logging::log_filter(args.log_graphics);
        for target in ["ironrdp_egfx::client", "ironrdp_egfx_native::media_foundation", "rmstsc_frames"] {
            assert!(graphics.would_enable(target, &Level::DEBUG), "{target}");
        }
        assert!(!graphics.would_enable("ironrdp_connector", &Level::DEBUG));
    }
}
