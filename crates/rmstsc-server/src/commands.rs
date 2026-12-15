//! The subcommands of plan 6: the service, its install and uninstall, the certificate's
//! fingerprint, and the hidden agents (the screen agent, and with `--user` the user agent).

use std::ffi::OsString;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use rmstsc_platform::service::{ServiceContext, ServiceControl};
use rmstsc_server::service::install::{InstallOptions, ThisMachine, UninstallOptions};
use rmstsc_server::service::{
    self, ConsoleSession, Control, PipeLauncher, SERVICE_NAME, SERVICE_PORT, Serve, ServiceHost, ServiceOptions, ServiceParts, WindowsSessionsParts,
};
use rmstsc_server::sessions::{PlatformControlPipe, WindowsSessionsConfig};
use tracing::error;

#[derive(clap::Subcommand, Debug)]
pub enum Command {
    /// Run as the Windows service. The service manager starts this (see `install`); it is not
    /// started by hand. Each logon is handed to Windows' Remote Desktop service, through IronRDP's
    /// protocol provider registered as a listener, and gets a Windows session of its own.
    Service(ServiceArgs),
    /// Register the service with the service manager, from an elevated prompt: automatic start,
    /// restarted on failure, its data directory readable by SYSTEM and Administrators only. The
    /// options are those the service is started with. For Windows sessions it also registers
    /// IronRDP's protocol provider (beside this program) and the listener RMSTSC-Tcp with Windows'
    /// Remote Desktop service, and adds the display driver package (in `driver` beside this
    /// program); TermService must then be restarted.
    Install(InstallArgs),
    /// Remove the service from the service manager, and what install added for Windows sessions,
    /// from an elevated prompt.
    Uninstall(UninstallArgs),
    /// Remove only the listener RMSTSC-Tcp, so that Windows' Remote Desktop service no longer
    /// loads IronRDP's provider once restarted. Needs neither the service nor its data: the first
    /// thing to run (over SSH, elevated) if remote logons stop working.
    Recover(RecoverArgs),
    /// Print the SHA-256 fingerprint of the service's certificate, for comparing with what a
    /// client shows.
    Fingerprint(FingerprintArgs),
    /// The screen agent the service starts in a session (with `--user`, the user agent); not for
    /// use by hand.
    #[command(hide = true)]
    Agent(AgentArgs),
}

/// The service's options.
#[derive(clap::Args, Debug, Clone)]
pub struct ServiceArgs {
    /// Address to listen on; repeat for several. Default: all IPv4 and all IPv6 addresses.
    #[arg(long = "address", value_name = "IP")]
    addresses: Vec<IpAddr>,
    /// Port to listen on (3389 belongs to Windows' own Remote Desktop service).
    #[arg(long, default_value_t = SERVICE_PORT)]
    port: u16,
    /// Accept clients from any address. By default only loopback, private, link-local and IPv6
    /// unique-local addresses may connect.
    #[arg(long)]
    allow_any_address: bool,
    /// Where the service keeps its certificate and logs. Default: %ProgramData%\rmstsc-server.
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// Send every client bitmap updates instead of H.264 (for diagnosis).
    #[arg(long)]
    no_h264: bool,
    /// Encode H.264 with OpenH264 on the CPU instead of the GPU's encoder (for diagnosis).
    #[arg(long)]
    no_gpu_encode: bool,
    /// Do not offer the UDP side channel: everything goes over TCP.
    #[arg(long)]
    no_udp: bool,
    /// Also take RDP inside QUIC on UDP --quic-port (the own transport). Off by default until it
    /// has been measured under loss.
    #[arg(long, conflicts_with = "no_own_transport")]
    own_transport: bool,
    /// Do not take QUIC: no UDP port is opened for it (the default for now).
    #[arg(long)]
    no_own_transport: bool,
    /// The UDP port for QUIC. Default: the service's port plus 1000.
    #[arg(long, value_name = "PORT")]
    quic_port: Option<u16>,
    /// Development only (plan 6, stage 1): serve the session attached to the console, and let in
    /// only the account logged on there, instead of handing each logon to Windows' Remote Desktop
    /// service as a Windows session of its own (the default). Not a product.
    #[arg(long, hide = true)]
    dev_console_session: bool,
}

impl ServiceArgs {
    fn data_dir(&self) -> anyhow::Result<PathBuf> {
        match &self.data_dir {
            Some(dir) => Ok(dir.clone()),
            None => service::service_data_dir().context("no data directory (%ProgramData% is not set): pass --data-dir"),
        }
    }

    fn options(&self, data_dir: PathBuf) -> ServiceOptions {
        let mut options = ServiceOptions::new(data_dir);
        options.port = self.port;
        options.addresses = self.addresses.clone();
        options.allow_any_address = self.allow_any_address;
        options.h264 = !self.no_h264;
        if self.no_gpu_encode {
            options.encoder = rmstsc_server::h264::EncoderPreference::Cpu;
        }
        options.udp = !self.no_udp;
        options.own_transport = self.own_transport && !self.no_own_transport;
        options.quic_port = self.quic_port;
        options.console_session = self.dev_console_session;
        options
    }

    /// These options as the service's command line takes them.
    fn to_args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = Vec::new();
        for address in &self.addresses {
            args.push("--address".into());
            args.push(address.to_string().into());
        }
        args.push("--port".into());
        args.push(self.port.to_string().into());
        if let Some(dir) = &self.data_dir {
            args.push("--data-dir".into());
            args.push(dir.as_os_str().to_owned());
        }
        for (on, flag) in [
            (self.allow_any_address, "--allow-any-address"),
            (self.no_h264, "--no-h264"),
            (self.no_gpu_encode, "--no-gpu-encode"),
            (self.no_udp, "--no-udp"),
            (self.own_transport, "--own-transport"),
            (self.no_own_transport, "--no-own-transport"),
            (self.dev_console_session, "--dev-console-session"),
        ] {
            if on {
                args.push(flag.into());
            }
        }
        if let Some(port) = self.quic_port {
            args.push("--quic-port".into());
            args.push(port.to_string().into());
        }
        args
    }
}

#[derive(clap::Args, Debug)]
pub struct InstallArgs {
    #[command(flatten)]
    service: ServiceArgs,
    /// Also add inbound firewall rules for the service's port (TCP, and UDP unless --no-udp).
    #[arg(long)]
    firewall: bool,
    /// Let services simulate Ctrl+Alt+Del, so that Ctrl+Alt+End from a client shows Windows'
    /// security screen: sets the machine's policy "software secure attention sequence"
    /// (SoftwareSASGeneration) and records its previous value; uninstall restores it.
    #[arg(long)]
    allow_ctrl_alt_del: bool,
    /// Restart Windows' Remote Desktop service (TermService) once installed, so it loads the
    /// provider. This ends every Remote Desktop session on this machine.
    #[arg(long)]
    restart_termservice: bool,
    /// Trust the driver's signing certificate (`driver\rmstsc-driver.cer` beside this program) in
    /// the machine's Root and TrustedPublisher stores, so the driver package is accepted. Only a
    /// certificate limited to code signing is accepted; the machine then accepts any driver or
    /// program signed with its key. Uninstall removes it from the stores it was added to.
    #[arg(long)]
    trust_driver_certificate: bool,
}

#[derive(clap::Args, Debug)]
pub struct UninstallArgs {
    /// Also remove the firewall rules `install --firewall` added.
    #[arg(long)]
    firewall: bool,
    /// Also remove the certificate and logs, and the data directory if that leaves it empty.
    /// Without it they are kept, so a new install keeps the certificate clients know.
    #[arg(long)]
    remove_data: bool,
    /// The data directory, if the service was installed with one. Default:
    /// %ProgramData%\rmstsc-server.
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// Restart Windows' Remote Desktop service (TermService) once the listener is removed, so it
    /// unloads the provider and the driver package can go. This ends every Remote Desktop session
    /// on this machine.
    #[arg(long)]
    restart_termservice: bool,
}

#[derive(clap::Args, Debug)]
pub struct RecoverArgs {
    /// Restart Windows' Remote Desktop service (TermService) afterwards. This ends every Remote
    /// Desktop session on this machine.
    #[arg(long)]
    restart_termservice: bool,
}

#[derive(clap::Args, Debug)]
pub struct FingerprintArgs {
    /// The service's data directory. Default: %ProgramData%\rmstsc-server.
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,
}

#[derive(clap::Args, Debug)]
pub struct AgentArgs {
    /// The service's pipe.
    #[arg(long)]
    pipe: String,
    /// The process id of the service that started this agent; the pipe's server must be it.
    #[arg(long)]
    service_pid: u32,
    /// Where to write the agent's log. The user agent logs into the user's own data directory
    /// (%LOCALAPPDATA%\rmstsc-server) when none is given.
    #[arg(long, value_name = "DIR")]
    log_dir: Option<PathBuf>,
    /// Be the user agent (the clipboard and the sound, run as the user logged on), not the screen
    /// agent.
    #[arg(long)]
    user: bool,
}

fn default_dir(dir: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    match dir {
        Some(dir) => Ok(dir),
        None => service::service_data_dir().context("no data directory (%ProgramData% is not set): pass --data-dir"),
    }
}

pub fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Service(args) => run_service(args),
        Command::Install(args) => install(args),
        Command::Uninstall(args) => uninstall(args),
        Command::Recover(args) => {
            for line in service::install::recover(&mut ThisMachine, args.restart_termservice)? {
                println!("{line}");
            }
            Ok(())
        }
        Command::Fingerprint(args) => {
            let dir = default_dir(args.data_dir)?;
            match service::fingerprint(&dir)? {
                Some(sha256) => {
                    println!("{}", rmstsc_server::format_sha256(&sha256));
                    Ok(())
                }
                None => anyhow::bail!("there is no certificate in {} yet: the service makes it when it first starts", dir.display()),
            }
        }
        Command::Agent(args) if args.user => {
            // Without a log the agent still works.
            if let Some(dir) = args.log_dir.clone().or_else(rmstsc_server::default_data_dir) {
                let _ = service::log::init(&dir, "user-agent.log");
            }
            let result = service::run_user_agent(&args.pipe, args.service_pid);
            if let Err(error) = &result {
                error!(error = format_args!("{error:#}"), "the user agent stopped");
            }
            result
        }
        Command::Agent(args) => {
            if let Some(dir) = &args.log_dir {
                // Without a log the agent still works.
                let _ = service::log::init(dir, "agent.log");
            }
            let result = service::run_agent(&args.pipe, args.service_pid);
            if let Err(error) = &result {
                error!(error = format_args!("{error:#}"), "the screen agent stopped");
            }
            result
        }
    }
}

/// The platform's service dispatcher, as the service's loop sees it.
struct PlatformHost(ServiceContext);

impl ServiceHost for PlatformHost {
    fn next_control(&self, timeout: Duration) -> Option<Control> {
        match self.0.recv_timeout(timeout) {
            Ok(Some(ServiceControl::Stop | ServiceControl::Shutdown)) | Err(_) => Some(Control::Stop),
            Ok(Some(ServiceControl::SessionChange(_))) => Some(Control::SessionChanged),
            Ok(None) => None,
        }
    }

    fn report_running(&self) {
        self.0.report_running();
    }

    fn report_stopping(&self, wait_hint: Duration) {
        self.0.report_stopping(wait_hint);
    }
}

fn run_service(args: ServiceArgs) -> anyhow::Result<()> {
    let data_dir = args.data_dir()?;
    let options = args.options(data_dir.clone());
    let program = std::env::current_exe().context("cannot tell this program's path")?;
    let main = Box::new(move |context: ServiceContext| -> anyhow::Result<()> {
        service::log::init(&data_dir, "service.log").with_context(|| format!("cannot write the log in {}", data_dir.display()))?;
        let serve = if options.console_session {
            Serve::SessionOf(Arc::new(ConsoleSession))
        } else {
            // Made before anything else, so that a pipe someone else holds fails the start.
            let pipe = PlatformControlPipe::create().context("cannot make the control pipe for Windows' Remote Desktop service")?;
            Serve::WindowsSessions(WindowsSessionsParts { config: WindowsSessionsConfig::platform(Some(options.port)), pipe: Arc::new(pipe) })
        };
        let parts = ServiceParts {
            serve,
            launcher: Arc::new(PipeLauncher::new(program, Some(data_dir.clone()))),
            attention: Some(Arc::new(rmstsc_server::attention::PlatformAttention)),
        };
        let result = service::run(&options, parts, &PlatformHost(context));
        if let Err(error) = &result {
            error!(error = format_args!("{error:#}"), "the service stopped with an error");
        }
        result
    });
    match rmstsc_platform::service::run_service(SERVICE_NAME, main) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotConnected => {
            eprintln!("`rmstsc-server service` is what the service manager runs. Install the service with `rmstsc-server install` from an elevated prompt, then start it with `sc start {SERVICE_NAME}`.");
            Err(error.into())
        }
        Err(error) => Err(anyhow::Error::new(error).context("cannot run as a service")),
    }
}

fn install(args: InstallArgs) -> anyhow::Result<()> {
    let program = std::env::current_exe().context("cannot tell this program's path")?;
    let options = InstallOptions {
        program: program.clone(),
        data_dir: args.service.data_dir()?,
        service_args: args.service.to_args(),
        port: args.service.port,
        udp: !args.service.no_udp,
        firewall: args.firewall,
        any_network: args.service.allow_any_address,
        allow_ctrl_alt_del: args.allow_ctrl_alt_del,
        display_dir: service::install::display_dir(&rmstsc_platform::install::program_data_dir().unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))),
        restart_termservice: args.restart_termservice,
        trust_driver_certificate: args.trust_driver_certificate,
    };
    for line in service::install::install(&mut ThisMachine, &options)? {
        println!("Installed: {line}");
    }
    if service::install::serves_windows_sessions(&options) {
        if let Some(dir) = program.parent() {
            println!("The provider stays where it is: {}. Do not move or delete it while installed.", dir.join(service::install::PROVIDER_DLL).display());
        }
        if !args.restart_termservice {
            println!(
                "Windows' Remote Desktop service (TermService) must be restarted before logons on port {} reach the service; the restart ends every Remote Desktop session on this machine. `Restart-Service TermService -Force` does it, or install with --restart-termservice.",
                options.port
            );
        }
    }
    println!("The service runs this file: {}", program.display());
    println!("  Keep it where only administrators can change it (for example under C:\\Program Files).");
    println!("Start it with `sc start {SERVICE_NAME}`. Its certificate is made on its first start; `rmstsc-server fingerprint` prints the fingerprint.");
    if !args.firewall {
        println!("No firewall rule was added (--firewall adds them).");
    }
    if !args.allow_ctrl_alt_del {
        println!("Ctrl+Alt+Del through a client stays off unless the machine's policy allows services (--allow-ctrl-alt-del sets it).");
    }
    Ok(())
}

fn uninstall(args: UninstallArgs) -> anyhow::Result<()> {
    let options = UninstallOptions {
        data_dir: default_dir(args.data_dir)?,
        firewall: args.firewall,
        remove_data: args.remove_data,
        restart_termservice: args.restart_termservice,
    };
    for line in service::install::uninstall(&mut ThisMachine, &options)? {
        println!("{line}");
    }
    if !args.remove_data {
        println!("Kept the data directory {} (--remove-data removes the certificate and logs).", options.data_dir.display());
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use clap::{CommandFactory as _, Parser as _};

    use super::*;
    use crate::Cli;

    #[test]
    fn without_a_subcommand_the_options_are_plan_5s() {
        let cli = Cli::try_parse_from(["rmstsc-server", "--port", "4000", "--test-pattern", "--no-udp"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.standalone.port, 4000);
        assert!(cli.standalone.test_pattern && cli.standalone.no_udp);
        let cli = Cli::try_parse_from(["rmstsc-server"]).unwrap();
        assert_eq!(cli.standalone.port, rmstsc_server::DEFAULT_PORT);
        // Plan 5's options do not mix with a subcommand.
        assert!(Cli::try_parse_from(["rmstsc-server", "--port", "4000", "service"]).is_err());
    }

    #[test]
    fn the_service_defaults_to_its_own_port_and_its_options_reach_its_command_line() {
        let cli = Cli::try_parse_from(["rmstsc-server", "service"]).unwrap();
        let Some(Command::Service(args)) = cli.command else { panic!("the service subcommand") };
        assert_eq!(args.port, SERVICE_PORT);
        assert!(!args.dev_console_session, "the development switch is off unless given");
        assert_eq!(args.to_args(), vec![OsString::from("--port"), OsString::from("3391")]);

        let cli = Cli::try_parse_from([
            "rmstsc-server", "install", "--firewall", "--port", "4001", "--address", "10.0.0.5", "--no-udp", "--dev-console-session",
        ])
        .unwrap();
        let Some(Command::Install(args)) = cli.command else { panic!("the install subcommand") };
        assert!(args.firewall);
        assert!(!args.allow_ctrl_alt_del, "the policy is left alone unless asked");
        let cli = Cli::try_parse_from(["rmstsc-server", "install", "--allow-ctrl-alt-del"]).unwrap();
        let Some(Command::Install(with_sas)) = cli.command else { panic!("the install subcommand") };
        assert!(with_sas.allow_ctrl_alt_del);
        assert!(!with_sas.service.to_args().iter().any(|a| a == "--allow-ctrl-alt-del"), "not a service option");
        let line: Vec<String> = args.service.to_args().iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(line, ["--address", "10.0.0.5", "--port", "4001", "--no-udp", "--dev-console-session"]);
    }

    #[test]
    fn termservice_is_restarted_and_the_certificate_trusted_only_when_asked() {
        let cli = Cli::try_parse_from(["rmstsc-server", "install"]).unwrap();
        let Some(Command::Install(args)) = cli.command else { panic!("the install subcommand") };
        assert!(!args.restart_termservice && !args.trust_driver_certificate);
        let cli = Cli::try_parse_from(["rmstsc-server", "install", "--restart-termservice", "--trust-driver-certificate"]).unwrap();
        let Some(Command::Install(args)) = cli.command else { panic!("the install subcommand") };
        assert!(args.restart_termservice && args.trust_driver_certificate);
        assert!(args.service.to_args().iter().all(|a| a != "--restart-termservice" && a != "--trust-driver-certificate"), "not service options");
        let cli = Cli::try_parse_from(["rmstsc-server", "uninstall", "--restart-termservice"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Uninstall(UninstallArgs { restart_termservice: true, .. }))));
        let cli = Cli::try_parse_from(["rmstsc-server", "recover"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Recover(RecoverArgs { restart_termservice: false }))));
        let cli = Cli::try_parse_from(["rmstsc-server", "recover", "--restart-termservice"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Recover(RecoverArgs { restart_termservice: true }))));
        assert!(Cli::command().render_long_help().to_string().contains("recover"));
    }

    /// Plan 7: the own transport is off unless asked for (decision 5), on the RDP port plus 1000
    /// unless --quic-port says otherwise, for plan 5's server and the service alike.
    #[test]
    fn the_own_transport_is_off_unless_asked_and_its_options_reach_the_services_command_line() {
        let cli = Cli::try_parse_from(["rmstsc-server"]).unwrap();
        assert!(!cli.standalone.own_transport && cli.standalone.quic_port.is_none());
        let cli = Cli::try_parse_from(["rmstsc-server", "--own-transport", "--quic-port", "5000"]).unwrap();
        assert!(cli.standalone.own_transport);
        assert_eq!(cli.standalone.quic_port, Some(5000));
        assert!(Cli::try_parse_from(["rmstsc-server", "--own-transport", "--no-own-transport"]).is_err(), "one or the other");

        let cli = Cli::try_parse_from(["rmstsc-server", "service"]).unwrap();
        let Some(Command::Service(args)) = cli.command else { panic!("the service subcommand") };
        let options = args.options(PathBuf::from("data"));
        assert!(!options.own_transport, "off by default");
        let cli = Cli::try_parse_from(["rmstsc-server", "install", "--firewall", "--own-transport", "--quic-port", "4500"]).unwrap();
        let Some(Command::Install(args)) = cli.command else { panic!("the install subcommand") };
        let line: Vec<String> = args.service.to_args().iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(line, ["--port", "3391", "--own-transport", "--quic-port", "4500"]);
        let options = args.service.options(PathBuf::from("data"));
        assert!(options.own_transport);
        assert_eq!(options.quic_port, Some(4500));
    }

    #[test]
    fn the_agent_and_the_development_switch_are_hidden() {
        let mut command = Cli::command();
        let help = command.render_long_help().to_string();
        assert!(help.contains("service") && help.contains("install") && help.contains("uninstall") && help.contains("fingerprint"), "{help}");
        assert!(!help.contains("agent"), "{help}");
        let service = command.find_subcommand_mut("service").unwrap().render_long_help().to_string();
        assert!(!service.contains("dev-console-session"), "{service}");
        // Hidden, not gone.
        let cli = Cli::try_parse_from(["rmstsc-server", "agent", "--pipe", "p", "--service-pid", "7"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Agent(AgentArgs { service_pid: 7, user: false, .. }))));
        let cli = Cli::try_parse_from(["rmstsc-server", "agent", "--user", "--pipe", "p", "--service-pid", "7"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Agent(AgentArgs { service_pid: 7, user: true, log_dir: None, .. }))), "the user agent");
    }
}
