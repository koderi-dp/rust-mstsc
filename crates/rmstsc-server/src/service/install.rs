//! `rmstsc-server install`, `uninstall` and `recover`: what they put on the machine and take off it
//! again, through [`InstallTarget`] (the machine itself, [`ThisMachine`], through `rmstsc-platform`;
//! a fake in tests).
//!
//! `install` puts exactly these there:
//! - the data directory (default `%ProgramData%\rmstsc-server`), its access list replaced by one
//!   for the system and administrators only (an existing directory keeps its files);
//! - the service [`super::SERVICE_NAME`] in the service manager (which keeps it under
//!   `HKLM\SYSTEM\CurrentControlSet\Services\rmstsc-server`): automatic start, `LocalSystem`,
//!   restart on failure, its command line this program with `service` and the options given;
//! - with `--firewall` only: the inbound rules [`FIREWALL_TCP_RULE`] and, unless UDP is off,
//!   [`FIREWALL_UDP_RULE`], for this program on the service's port; and with the own transport
//!   on (`--own-transport`), [`FIREWALL_QUIC_RULE`] on the QUIC port ([`quic_port`]);
//! - with `--allow-ctrl-alt-del` only: the machine's policy "software secure attention sequence"
//!   (`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System`, value
//!   `SoftwareSASGeneration`) set so that services may simulate Ctrl+Alt+Del (1, or 3 where ease
//!   of access programs were allowed before), after its previous value (or that it was absent) is
//!   written to [`SAS_POLICY_RECORD`] in the data directory. The policy is the machine owner's
//!   decision, so nothing touches it without the flag.
//! - unless the service serves only the console session (the hidden `--dev-console-session`), the
//!   parts Windows' Remote Desktop service (TermService) needs to hand logons to IronRDP's protocol
//!   provider. First [`SESSIONS_RECORD`] is written to the data directory, naming what follows;
//!   if it cannot be written, nothing is changed. Then, in this order:
//!   - the provider's COM class: `HKLM\SOFTWARE\Classes\CLSID\`[`PROVIDER_CLSID`], its
//!     `InprocServer32` the provider DLL [`PROVIDER_DLL`] beside this program, where it stays;
//!   - `%ProgramData%\IronRDPDisplay` for the display driver, if it is not there yet: full
//!     control for the system and administrators, read and execute for `LOCAL SERVICE` and
//!     `NETWORK SERVICE` (an existing directory is left as it is);
//!   - with `--trust-driver-certificate` only: the driver's signing certificate
//!     ([`DRIVER_CERTIFICATE`] in [`DRIVER_DIR`] beside this program) in the local machine's
//!     `Root` and `TrustedPublisher` stores, where it is not there yet. Only a certificate limited
//!     to code signing is accepted ([`check_code_signing_only`]). Without the flag no certificate
//!     is touched;
//!   - the driver package [`DRIVER_INF`] from [`DRIVER_DIR`] beside this program, in the driver
//!     store (`pnputil /add-driver /install`); its published name (`oemNN.inf`) is added to the
//!     record;
//!   - the listener `HKLM\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\`
//!     [`LISTENER_NAME`]: a copy of Windows' `RDP-Tcp` (values and subkeys) with the provider's
//!     CLSID, the service's port and the `Pd*` values cleared, enabled last ([`listener_writes`]).
//!
//!   Install refuses, changing nothing, if a file is missing, if the listener or the class exists
//!   already, if the driver package is in the store already, if the port is 3389 or another
//!   listener's, or if a record of an earlier install is still there. It does not restart
//!   TermService (that ends every Remote Desktop session on the machine) unless
//!   `--restart-termservice` is given; TermService loads the provider at its next start.
//!
//! A step that fails undoes the steps before it in that run (the data directory stays: it may hold
//! a kept certificate), and the error names what was removed again.
//!
//! `uninstall` removes the service (stopping it first); then, if [`SESSIONS_RECORD`] is there,
//! what it names, in reverse order: the listener (only while it still loads our provider), a
//! TermService restart with `--restart-termservice`, the driver's devices and package, the
//! certificate from the stores install added it to, the display directory if install made it, the
//! class, then the record (kept with what is left if a step failed). Then, if
//! [`SAS_POLICY_RECORD`] is in the data directory, it puts the policy back exactly as recorded (the
//! value, or no value) and removes that record; with `--firewall`, the three rules by name; with
//! `--remove-data`, the files the service makes in the data directory ([`DATA_FILES`]) and then
//! the directory if that left it empty. The data directory is kept by default, since it holds the
//! certificate whose fingerprint clients remember.
//!
//! `recover` removes only the listener, and only while it loads our provider, without the service
//! or the record: the first thing to run over SSH if remote logons stop working.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use rmstsc_platform::install::{FirewallRule, Protocol, RegistryKey, RegistryValue, RegistryWrite, ServiceSpec};

use super::{SERVICE_DESCRIPTION, SERVICE_DISPLAY_NAME, SERVICE_NAME};

/// The inbound TCP rule `install --firewall` adds.
pub const FIREWALL_TCP_RULE: &str = "rmstsc-server-TCP-In";
/// The inbound UDP rule `install --firewall` adds (the graphics' side channel).
pub const FIREWALL_UDP_RULE: &str = "rmstsc-server-UDP-In";
/// The inbound UDP rule `install --firewall` adds for QUIC when the own transport is on (plan 7).
pub const FIREWALL_QUIC_RULE: &str = "rmstsc-server-QUIC-In";
/// The files the service and its agents make in the data directory. The two records
/// ([`SAS_POLICY_RECORD`], [`SESSIONS_RECORD`]) are not among them: uninstall removes each once
/// what it names is undone, and keeps it while something is left.
pub const DATA_FILES: [&str; 6] = ["server-cert.pem", "server-key.pem", "service.log", "service.log.1", "agent.log", "agent.log.1"];
/// Where `install --allow-ctrl-alt-del` records the policy's previous value, in the data directory.
pub const SAS_POLICY_RECORD: &str = "sas-policy-before.txt";
/// Where install records the parts for Windows sessions it is about to add, in the data directory.
pub const SESSIONS_RECORD: &str = "windows-sessions-install.txt";

/// The listener install registers with TermService.
pub const LISTENER_NAME: &str = "RMSTSC-Tcp";
/// IronRDP's protocol provider's COM class.
pub const PROVIDER_CLSID: &str = "{89C7ED1E-25E5-4B15-8F52-AE6DF4A5CEAF}";
/// The provider, beside this program.
pub const PROVIDER_DLL: &str = "ironrdp_wtsprotocol_provider.dll";
/// The driver package's directory, beside this program.
pub const DRIVER_DIR: &str = "driver";
/// The driver package's INF, in [`DRIVER_DIR`].
pub const DRIVER_INF: &str = "IronRdpIdd.inf";
/// The files of the driver package, in [`DRIVER_DIR`].
pub const DRIVER_FILES: [&str; 3] = [DRIVER_INF, "IronRdpIdd.dll", "IronRdpIdd.cat"];
/// The driver's signing certificate, in [`DRIVER_DIR`] (`--trust-driver-certificate`).
pub const DRIVER_CERTIFICATE: &str = "rmstsc-driver.cer";
/// The local machine's certificate stores `--trust-driver-certificate` adds it to.
pub const CERTIFICATE_STORES: [&str; 2] = ["Root", "TrustedPublisher"];
/// The start of the instance ids of the driver's devices (one per session).
pub const DRIVER_DEVICE_PREFIX: &str = r"SWD\REMOTEDISPLAYENUM\IRONRDPIDD";
/// The display driver's directory, under `%ProgramData%`.
pub const DISPLAY_DIR_NAME: &str = "IronRDPDisplay";

/// Windows' own Remote Desktop port.
const WINDOWS_RDP_PORT: u16 = 3389;
/// Windows' listeners, which install never touches.
const WINDOWS_LISTENERS: [&str; 2] = ["RDP-Tcp", "Console"];
/// The listener the new one is copied from.
const WINDOWS_LISTENER: &str = "RDP-Tcp";
const WINSTATIONS: &str = r"SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations";
const CLSID_ROOT: &str = r"SOFTWARE\Classes\CLSID";
const PROVIDER_NAME: &str = "IronRDP WTS Protocol Manager";
const ENABLE_VALUE: &str = "fEnableWinStation";
const PROTOCOL_VALUE: &str = "LoadableProtocol_Object";
/// Windows' Remote Desktop service.
const TERMSERVICE: &str = "TermService";
/// The extended key usages [`check_code_signing_only`] looks at.
pub const CODE_SIGNING: &str = "1.3.6.1.5.5.7.3.3";
pub const SERVER_AUTHENTICATION: &str = "1.3.6.1.5.5.7.3.1";
const ANY_EXTENDED_KEY_USAGE: &str = "2.5.29.37.0";
const RECORD_HEADER: &str = "rmstsc-server Windows sessions install record 1";

/// How long `uninstall` waits for the service to stop.
const STOP_WITHIN: Duration = Duration::from_secs(30);

/// What install and uninstall change.
pub trait InstallTarget {
    fn service_exists(&self, name: &str) -> io::Result<bool>;
    fn create_service(&mut self, spec: &ServiceSpec) -> io::Result<()>;
    /// `Ok(false)` when there is no such service.
    fn delete_service(&mut self, name: &str) -> io::Result<bool>;
    fn create_private_dir(&mut self, path: &Path) -> io::Result<()>;
    /// `Ok(false)` when there is no such file.
    fn remove_file(&mut self, path: &Path) -> io::Result<bool>;
    /// Removes `path` if it is an empty directory; `Ok(false)` when it is missing or not empty.
    fn remove_empty_dir(&mut self, path: &Path) -> io::Result<bool>;
    fn add_firewall_rule(&mut self, rule: &FirewallRule) -> io::Result<()>;
    /// `Ok(false)` when there is no such rule.
    fn remove_firewall_rule(&mut self, name: &str) -> io::Result<bool>;
    /// The secure attention sequence policy's value; `None` when it is absent.
    fn sas_policy(&self) -> io::Result<Option<u32>>;
    /// Sets the policy's value, or removes the value (`None`).
    fn set_sas_policy(&mut self, value: Option<u32>) -> io::Result<()>;
    /// A small text file; `None` when there is no such file.
    fn read_file(&self, path: &Path) -> io::Result<Option<String>>;
    fn write_file(&mut self, path: &Path, contents: &str) -> io::Result<()>;
    /// A small file's bytes; `None` when there is no such file.
    fn read_bytes(&self, path: &Path) -> io::Result<Option<Vec<u8>>>;
    fn file_exists(&self, path: &Path) -> io::Result<bool>;
    fn dir_exists(&self, path: &Path) -> io::Result<bool>;
    /// Creates the display driver's directory with its access list.
    fn create_display_dir(&mut self, path: &Path) -> io::Result<()>;
    /// Removes the directory `path` with everything in it; `Ok(false)` when it is missing.
    fn remove_dir_tree(&mut self, path: &Path) -> io::Result<bool>;
    /// The key `path` under `HKEY_LOCAL_MACHINE`; `None` when it is missing.
    fn registry_key(&self, path: &str) -> io::Result<Option<RegistryKey>>;
    /// Creates the key `path` with `writes`, in order; `AlreadyExists` (nothing written) when it
    /// exists; removed again when a write fails.
    fn create_registry_key(&mut self, path: &str, writes: &[RegistryWrite]) -> io::Result<()>;
    /// Removes the key `path` with its subkeys; `Ok(false)` when it is missing.
    fn delete_registry_key(&mut self, path: &str) -> io::Result<bool>;
    /// The published names of the driver packages whose original name is `original_name`.
    fn driver_packages(&self, original_name: &str) -> io::Result<Vec<String>>;
    /// Adds the driver package of `inf`; its published name.
    fn add_driver_package(&mut self, inf: &Path) -> io::Result<String>;
    /// Removes the devices whose instance id starts with `prefix`; their ids.
    fn remove_devices(&mut self, prefix: &str) -> io::Result<Vec<String>>;
    fn delete_driver_package(&mut self, published_name: &str) -> io::Result<()>;
    /// Whether the local machine's certificate store `store` holds the certificate `sha1`.
    fn certificate_in_store(&self, store: &str, sha1: &[u8; 20]) -> io::Result<bool>;
    fn add_certificate(&mut self, store: &str, der: &[u8]) -> io::Result<()>;
    /// `Ok(false)` when it is not there.
    fn remove_certificate(&mut self, store: &str, sha1: &[u8; 20]) -> io::Result<bool>;
    /// Restarts Windows' Remote Desktop service (and the services that depend on it).
    fn restart_termservice(&mut self) -> io::Result<()>;
}

/// This machine, through `rmstsc-platform` and the file system.
pub struct ThisMachine;

impl InstallTarget for ThisMachine {
    fn service_exists(&self, name: &str) -> io::Result<bool> {
        rmstsc_platform::install::service_exists(name)
    }

    fn create_service(&mut self, spec: &ServiceSpec) -> io::Result<()> {
        rmstsc_platform::install::create_service(spec)
    }

    fn delete_service(&mut self, name: &str) -> io::Result<bool> {
        rmstsc_platform::install::delete_service(name, STOP_WITHIN)
    }

    fn create_private_dir(&mut self, path: &Path) -> io::Result<()> {
        rmstsc_platform::install::create_private_dir(path)
    }

    fn remove_file(&mut self, path: &Path) -> io::Result<bool> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn remove_empty_dir(&mut self, path: &Path) -> io::Result<bool> {
        match std::fs::read_dir(path) {
            Ok(mut entries) => {
                if entries.next().is_none() {
                    std::fs::remove_dir(path).map(|()| true)
                } else {
                    Ok(false)
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn add_firewall_rule(&mut self, rule: &FirewallRule) -> io::Result<()> {
        rmstsc_platform::install::add_firewall_rule(rule)
    }

    fn remove_firewall_rule(&mut self, name: &str) -> io::Result<bool> {
        rmstsc_platform::install::remove_firewall_rule(name)
    }

    fn sas_policy(&self) -> io::Result<Option<u32>> {
        rmstsc_platform::session::sas::read_policy()
    }

    fn set_sas_policy(&mut self, value: Option<u32>) -> io::Result<()> {
        rmstsc_platform::session::sas::write_policy(value)
    }

    fn read_file(&self, path: &Path) -> io::Result<Option<String>> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn write_file(&mut self, path: &Path, contents: &str) -> io::Result<()> {
        std::fs::write(path, contents)
    }

    fn read_bytes(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn file_exists(&self, path: &Path) -> io::Result<bool> {
        Ok(std::fs::metadata(path).is_ok_and(|m| m.is_file()))
    }

    fn dir_exists(&self, path: &Path) -> io::Result<bool> {
        Ok(std::fs::metadata(path).is_ok_and(|m| m.is_dir()))
    }

    fn create_display_dir(&mut self, path: &Path) -> io::Result<()> {
        rmstsc_platform::install::create_service_readable_dir(path)
    }

    fn remove_dir_tree(&mut self, path: &Path) -> io::Result<bool> {
        match std::fs::remove_dir_all(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn registry_key(&self, path: &str) -> io::Result<Option<RegistryKey>> {
        rmstsc_platform::install::read_machine_key(path)
    }

    fn create_registry_key(&mut self, path: &str, writes: &[RegistryWrite]) -> io::Result<()> {
        rmstsc_platform::install::create_machine_key(path, writes)
    }

    fn delete_registry_key(&mut self, path: &str) -> io::Result<bool> {
        rmstsc_platform::install::delete_machine_key(path)
    }

    fn driver_packages(&self, original_name: &str) -> io::Result<Vec<String>> {
        rmstsc_platform::install::driver_packages(original_name)
    }

    fn add_driver_package(&mut self, inf: &Path) -> io::Result<String> {
        rmstsc_platform::install::add_driver_package(inf)
    }

    fn remove_devices(&mut self, prefix: &str) -> io::Result<Vec<String>> {
        rmstsc_platform::install::remove_devices(prefix)
    }

    fn delete_driver_package(&mut self, published_name: &str) -> io::Result<()> {
        rmstsc_platform::install::delete_driver_package(published_name)
    }

    fn certificate_in_store(&self, store: &str, sha1: &[u8; 20]) -> io::Result<bool> {
        rmstsc_platform::install::machine_store_contains(store, sha1)
    }

    fn add_certificate(&mut self, store: &str, der: &[u8]) -> io::Result<()> {
        rmstsc_platform::install::add_to_machine_store(store, der)
    }

    fn remove_certificate(&mut self, store: &str, sha1: &[u8; 20]) -> io::Result<bool> {
        rmstsc_platform::install::remove_from_machine_store(store, sha1)
    }

    fn restart_termservice(&mut self) -> io::Result<()> {
        rmstsc_platform::install::restart_service_forced(TERMSERVICE)
    }
}

/// The record of the policy's previous value: `absent`, or `value <n>`.
pub fn sas_record(previous: Option<u32>) -> String {
    match previous {
        None => "absent\n".to_owned(),
        Some(value) => format!("value {value}\n"),
    }
}

/// The previous value a record holds; an error for anything else (the policy is then not
/// touched).
pub fn parse_sas_record(text: &str) -> anyhow::Result<Option<u32>> {
    let text = text.trim();
    if text == "absent" {
        return Ok(None);
    }
    match text.strip_prefix("value ").map(str::parse::<u32>) {
        Some(Ok(value)) => Ok(Some(value)),
        _ => anyhow::bail!("{SAS_POLICY_RECORD} does not hold a recorded policy value"),
    }
}

/// What `install` is asked for.
#[derive(Clone, Debug)]
pub struct InstallOptions {
    /// This program, as the service manager will start it (a full path).
    pub program: PathBuf,
    pub data_dir: PathBuf,
    /// The `service` subcommand's options, as the service will be started with them.
    pub service_args: Vec<OsString>,
    pub port: u16,
    pub udp: bool,
    /// Add the firewall rules.
    pub firewall: bool,
    /// The rules for networks of every kind, not only private and domain ones.
    pub any_network: bool,
    /// Let services simulate Ctrl+Alt+Del (the policy), recording its previous value.
    pub allow_ctrl_alt_del: bool,
    /// The display driver's directory (`%ProgramData%\IronRDPDisplay`).
    pub display_dir: PathBuf,
    /// Restart TermService once installed.
    pub restart_termservice: bool,
    /// Trust the driver's signing certificate (Root and TrustedPublisher).
    pub trust_driver_certificate: bool,
}

/// What `uninstall` is asked for.
#[derive(Clone, Debug)]
pub struct UninstallOptions {
    pub data_dir: PathBuf,
    /// Remove the firewall rules.
    pub firewall: bool,
    /// Remove the service's files and, if then empty, the data directory.
    pub remove_data: bool,
    /// Restart TermService once the listener is removed.
    pub restart_termservice: bool,
}

/// The service's registration for `options`.
pub fn service_spec(options: &InstallOptions) -> ServiceSpec {
    let mut args = vec![OsString::from("service")];
    args.extend(options.service_args.iter().cloned());
    ServiceSpec {
        name: SERVICE_NAME.to_owned(),
        display_name: SERVICE_DISPLAY_NAME.to_owned(),
        description: SERVICE_DESCRIPTION.to_owned(),
        program: options.program.clone(),
        args,
    }
}

/// The firewall rules for `options` (TCP, UDP unless it is off, and QUIC when the own transport
/// is on), like each other: this program, inbound, Domain and Private networks unless the service
/// takes clients from any address.
pub fn firewall_rules(options: &InstallOptions) -> Vec<FirewallRule> {
    let rule = |name: &str, protocol, port| FirewallRule {
        name: name.to_owned(),
        program: options.program.clone(),
        protocol,
        port,
        any_network: options.any_network,
    };
    let mut rules = vec![rule(FIREWALL_TCP_RULE, Protocol::Tcp, options.port)];
    if options.udp {
        rules.push(rule(FIREWALL_UDP_RULE, Protocol::Udp, options.port));
    }
    if let Some(port) = quic_port(options) {
        rules.push(rule(FIREWALL_QUIC_RULE, Protocol::Udp, port));
    }
    rules
}

/// The UDP port the service takes QUIC on, as its command line says: with `--own-transport` (and
/// not `--no-own-transport`), `--quic-port`'s value or the port plus 1000; otherwise none.
pub fn quic_port(options: &InstallOptions) -> Option<u16> {
    let args = &options.service_args;
    let on = args.iter().any(|a| a == "--own-transport") && !args.iter().any(|a| a == "--no-own-transport");
    if !on {
        return None;
    }
    let given = args.windows(2).find(|w| w[0] == "--quic-port").and_then(|w| w[1].to_str()?.parse().ok());
    crate::quic::port(options.port, given).ok()
}

/// Whether the service will serve Windows sessions (the default), as its command line says: not
/// with the hidden `--dev-console-session`.
pub fn serves_windows_sessions(options: &InstallOptions) -> bool {
    !options.service_args.iter().any(|arg| arg == "--dev-console-session")
}

/// The display driver's directory under `program_data` (`%ProgramData%`).
pub fn display_dir(program_data: &Path) -> PathBuf {
    program_data.join(DISPLAY_DIR_NAME)
}

/// Refuses a listener name that is one of Windows' own (`RDP-Tcp`, `Console`, in any case), or
/// that is not a single key name.
pub fn check_listener_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.contains('\\') {
        anyhow::bail!("the listener name {name:?} is not a single registry key name");
    }
    if let Some(windows) = WINDOWS_LISTENERS.iter().find(|w| w.eq_ignore_ascii_case(name)) {
        anyhow::bail!("the listener {name} is Windows' own ({windows}); install never touches it");
    }
    Ok(())
}

fn listener_path(name: &str) -> String {
    format!(r"{WINSTATIONS}\{name}")
}

fn clsid_path() -> String {
    format!(r"{CLSID_ROOT}\{PROVIDER_CLSID}")
}

fn write(subkey: &str, name: &str, value: RegistryValue) -> RegistryWrite {
    RegistryWrite::Value { subkey: subkey.to_owned(), name: name.to_owned(), value }
}

/// The values the listener gets on top of `RDP-Tcp`'s: our provider, our port, no protocol driver
/// of Windows' (the `Pd*` values cleared).
fn our_listener_values(port: u16) -> [(&'static str, RegistryValue); 6] {
    [
        (PROTOCOL_VALUE, RegistryValue::String(PROVIDER_CLSID.to_owned())),
        ("PortNumber", RegistryValue::Dword(u32::from(port))),
        ("PdClass", RegistryValue::Dword(0)),
        ("PdDLL", RegistryValue::String(String::new())),
        ("PdName", RegistryValue::String(String::new())),
        ("PdFlag", RegistryValue::Dword(0)),
    ]
}

/// The writes that create the listener from a copy of `rdp_tcp` (Windows' `RDP-Tcp`, values and
/// subkeys) with our values, in this order: `fEnableWinStation = 0`, our values, the rest of the
/// copy, its subkeys, and `fEnableWinStation = 1` last.
///
/// Why: the service's first start failed twice on the test machine with "cannot listen on
/// 0.0.0.0:3391: only one usage of each socket address". The cause is a hypothesis, not
/// confirmed: TermService may notice a key copied first and edited after while it is still an
/// enabled TCP listener (with 3389's settings, or with our port and Windows' protocol driver) and
/// bind the port itself until it is restarted. So the key never exists enabled without our values.
pub fn listener_writes(rdp_tcp: &RegistryKey, port: u16) -> Vec<RegistryWrite> {
    let ours = our_listener_values(port);
    let mut writes = vec![write("", ENABLE_VALUE, RegistryValue::Dword(0))];
    writes.extend(ours.iter().map(|(name, value)| write("", name, value.clone())));
    let replaced = |name: &str| name.eq_ignore_ascii_case(ENABLE_VALUE) || ours.iter().any(|(ours, _)| ours.eq_ignore_ascii_case(name));
    writes.extend(rdp_tcp.values.iter().filter(|(name, _)| !replaced(name)).map(|(name, value)| write("", name, value.clone())));
    fn subkeys(prefix: &str, key: &RegistryKey, writes: &mut Vec<RegistryWrite>) {
        for (name, subkey) in &key.subkeys {
            let path = if prefix.is_empty() { name.clone() } else { format!(r"{prefix}\{name}") };
            writes.push(RegistryWrite::Key { subkey: path.clone() });
            writes.extend(subkey.values.iter().map(|(name, value)| write(&path, name, value.clone())));
            subkeys(&path, subkey, writes);
        }
    }
    subkeys("", rdp_tcp, &mut writes);
    writes.push(write("", ENABLE_VALUE, RegistryValue::Dword(1)));
    writes
}

/// The provider's COM class: its name, and its DLL (`dll`) loaded in any apartment.
fn clsid_writes(dll: &str) -> Vec<RegistryWrite> {
    vec![
        write("", "", RegistryValue::String(PROVIDER_NAME.to_owned())),
        write("InprocServer32", "", RegistryValue::String(dll.to_owned())),
        write("InprocServer32", "ThreadingModel", RegistryValue::String("Both".to_owned())),
    ]
}

/// Whether `key` (a listener) loads our provider.
fn loads_our_provider(key: &RegistryKey) -> bool {
    matches!(key.value(PROTOCOL_VALUE), Some(RegistryValue::String(clsid)) if clsid.eq_ignore_ascii_case(PROVIDER_CLSID))
}

/// The driver's signing certificate, as `--trust-driver-certificate` trusts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriverCertificate {
    pub der: Vec<u8>,
    /// The SHA-1 thumbprint, by which Windows' stores find it.
    pub sha1: [u8; 20],
}

/// Refuses a certificate to be trusted as a root unless its extended key usages (`None` when it
/// has none) include code signing and neither server authentication nor any usage at all.
pub fn check_code_signing_only(usages: Option<&[String]>) -> anyhow::Result<()> {
    const WHY: &str = "a trusted root that is not limited to code signing could pose as any website";
    let Some(usages) = usages else {
        anyhow::bail!("the driver's certificate has no extended key usage, so it is not limited to code signing: {WHY}");
    };
    let has = |oid: &str| usages.iter().any(|u| u == oid);
    if has(ANY_EXTENDED_KEY_USAGE) {
        anyhow::bail!("the driver's certificate allows any key usage: {WHY}");
    }
    if has(SERVER_AUTHENTICATION) {
        anyhow::bail!("the driver's certificate is also for server authentication: {WHY}");
    }
    if !has(CODE_SIGNING) {
        anyhow::bail!("the driver's certificate is not for code signing ({CODE_SIGNING}), so it cannot sign the driver; and {WHY}");
    }
    Ok(())
}

/// The certificate in `bytes` (DER, or PEM), if it is limited to code signing.
pub fn read_driver_certificate(bytes: &[u8]) -> anyhow::Result<DriverCertificate> {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject as _;
    use sha1::Digest as _;
    use x509_cert::der::Decode as _;
    use x509_cert::der::oid::AssociatedOid as _;
    use x509_cert::ext::pkix::ExtendedKeyUsage;

    let der = if bytes.trim_ascii_start().starts_with(b"-----BEGIN") {
        CertificateDer::from_pem_slice(bytes).map_err(|e| anyhow::anyhow!("not a PEM certificate: {e}"))?.to_vec()
    } else {
        bytes.to_vec()
    };
    let certificate = x509_cert::Certificate::from_der(&der).map_err(|e| anyhow::anyhow!("not an X.509 certificate: {e}"))?;
    let extension = certificate.tbs_certificate().extensions().and_then(|all| all.iter().find(|e| e.extn_id == ExtendedKeyUsage::OID));
    let usages: Option<Vec<String>> = match extension {
        None => None,
        Some(extension) => {
            let usage = ExtendedKeyUsage::from_der(extension.extn_value.as_bytes()).map_err(|e| anyhow::anyhow!("its extended key usage cannot be read: {e}"))?;
            Some(usage.0.iter().map(ToString::to_string).collect())
        }
    };
    check_code_signing_only(usages.as_deref())?;
    let sha1: [u8; 20] = sha1::Sha1::digest(&der).into();
    Ok(DriverCertificate { der, sha1 })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, b| {
        let _ = write!(text, "{b:02x}");
        text
    })
}

fn parse_sha1(text: &str) -> Option<[u8; 20]> {
    if text.len() != 40 || !text.is_ascii() {
        return None;
    }
    let mut sha1 = [0u8; 20];
    for (i, byte) in sha1.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(sha1)
}

/// Per certificate store, whether install added the certificate there (otherwise it was there
/// already).
pub type StoresAdded = Vec<(String, bool)>;

/// What install adds for Windows sessions, as [`SESSIONS_RECORD`] holds it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionsRecord {
    /// The listener key's name.
    pub listener: Option<String>,
    pub clsid: Option<String>,
    /// The display driver's directory, and whether install made it (otherwise it was there).
    pub display_dir: Option<(PathBuf, bool)>,
    /// The driver's certificate's SHA-1 thumbprint, and per store whether install added it there
    /// (otherwise it was there already).
    pub certificate: Option<([u8; 20], StoresAdded)>,
    /// The driver package's original INF name, and its published name once added.
    pub driver: Option<(String, Option<String>)>,
}

impl SessionsRecord {
    /// One line each, after a header:
    /// ```text
    /// rmstsc-server Windows sessions install record 1
    /// listener RMSTSC-Tcp
    /// clsid {89C7ED1E-25E5-4B15-8F52-AE6DF4A5CEAF}
    /// display-dir created C:\ProgramData\IronRDPDisplay      (or: existed)
    /// certificate <SHA-1 in hex>
    /// certificate-store Root added                            (or: present)
    /// driver-package IronRdpIdd.inf
    /// driver oem12.inf                                        (once added)
    /// ```
    pub fn to_text(&self) -> String {
        let mut text = format!("{RECORD_HEADER}\n");
        if let Some(listener) = &self.listener {
            let _ = writeln!(text, "listener {listener}");
        }
        if let Some(clsid) = &self.clsid {
            let _ = writeln!(text, "clsid {clsid}");
        }
        if let Some((dir, created)) = &self.display_dir {
            let _ = writeln!(text, "display-dir {} {}", if *created { "created" } else { "existed" }, dir.display());
        }
        if let Some((sha1, stores)) = &self.certificate {
            let _ = writeln!(text, "certificate {}", hex(sha1));
            for (store, added) in stores {
                let _ = writeln!(text, "certificate-store {store} {}", if *added { "added" } else { "present" });
            }
        }
        if let Some((original, published)) = &self.driver {
            let _ = writeln!(text, "driver-package {original}");
            if let Some(published) = published {
                let _ = writeln!(text, "driver {published}");
            }
        }
        text
    }

    /// The record in `text`; an error for anything it does not know (nothing is then removed).
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
        if lines.next() != Some(RECORD_HEADER) {
            anyhow::bail!("{SESSIONS_RECORD} is not a record this program wrote");
        }
        let mut record = Self::default();
        for line in lines {
            let bad = || anyhow::anyhow!("{SESSIONS_RECORD} holds a line this program does not know: {line}");
            let (word, rest) = line.split_once(' ').ok_or_else(bad)?;
            match word {
                "listener" => record.listener = Some(rest.to_owned()),
                "clsid" => record.clsid = Some(rest.to_owned()),
                "display-dir" => {
                    let (state, dir) = rest.split_once(' ').ok_or_else(bad)?;
                    let created = match state {
                        "created" => true,
                        "existed" => false,
                        _ => return Err(bad()),
                    };
                    record.display_dir = Some((PathBuf::from(dir), created));
                }
                "certificate" => record.certificate = Some((parse_sha1(rest).ok_or_else(bad)?, Vec::new())),
                "certificate-store" => {
                    let (store, state) = rest.split_once(' ').ok_or_else(bad)?;
                    let added = match state {
                        "added" => true,
                        "present" => false,
                        _ => return Err(bad()),
                    };
                    let (_, stores) = record.certificate.as_mut().ok_or_else(bad)?;
                    stores.push((store.to_owned(), added));
                }
                "driver-package" => record.driver = Some((rest.to_owned(), None)),
                "driver" => record.driver.as_mut().ok_or_else(bad)?.1 = Some(rest.to_owned()),
                _ => return Err(bad()),
            }
        }
        Ok(record)
    }

    /// Whether it still names something for uninstall to remove.
    fn names_anything(&self) -> bool {
        self.listener.is_some()
            || self.clsid.is_some()
            || self.display_dir.as_ref().is_some_and(|(_, created)| *created)
            || self.certificate.as_ref().is_some_and(|(_, stores)| stores.iter().any(|(_, added)| *added))
            || self.driver.is_some()
    }
}

/// What the checks before install found for Windows sessions.
struct SessionsPlan {
    provider_dll: String,
    inf: PathBuf,
    listener_writes: Vec<RegistryWrite>,
    certificate: Option<DriverCertificate>,
    record: SessionsRecord,
}

/// The checks before anything is changed; what install will add.
fn plan_windows_sessions(target: &dyn InstallTarget, options: &InstallOptions) -> anyhow::Result<SessionsPlan> {
    check_listener_name(LISTENER_NAME)?;
    let Some(dir) = options.program.parent() else { anyhow::bail!("{} has no directory", options.program.display()) };
    let provider = dir.join(PROVIDER_DLL);
    let driver_dir = dir.join(DRIVER_DIR);
    let missing = |path: &Path| anyhow::anyhow!("{} is missing: serving Windows sessions needs IronRDP's provider ({PROVIDER_DLL}) beside this program and its display driver package in {}", path.display(), driver_dir.display());
    for file in std::iter::once(provider.clone()).chain(DRIVER_FILES.iter().map(|f| driver_dir.join(f))) {
        if !target.file_exists(&file)? {
            return Err(missing(&file));
        }
    }
    let provider_dll = provider.to_str().with_context(|| format!("the path {} is not Unicode", provider.display()))?.to_owned();
    let certificate = if options.trust_driver_certificate {
        let path = driver_dir.join(DRIVER_CERTIFICATE);
        let bytes = target.read_bytes(&path)?.ok_or_else(|| missing(&path))?;
        Some(read_driver_certificate(&bytes).with_context(|| format!("not trusting {}", path.display()))?)
    } else {
        None
    };

    if options.port == WINDOWS_RDP_PORT {
        anyhow::bail!("port {WINDOWS_RDP_PORT} belongs to Windows' own listener RDP-Tcp; choose another with --port");
    }
    let winstations = target
        .registry_key(WINSTATIONS)?
        .with_context(|| format!("HKLM\\{WINSTATIONS} is missing: this Windows has no Remote Desktop service"))?;
    for (name, listener) in &winstations.subkeys {
        if name.eq_ignore_ascii_case(LISTENER_NAME) {
            anyhow::bail!("the listener {name} exists already; `rmstsc-server uninstall` (or `recover`) removes it");
        }
        if listener.value("PortNumber") == Some(&RegistryValue::Dword(u32::from(options.port))) {
            anyhow::bail!("port {} is the listener {name}'s; choose another with --port", options.port);
        }
    }
    let rdp_tcp = winstations
        .subkey(WINDOWS_LISTENER)
        .with_context(|| format!("Windows' listener {WINDOWS_LISTENER} is missing, so there is nothing to copy the new listener from"))?;
    if target.registry_key(&clsid_path())?.is_some() {
        anyhow::bail!("the class HKLM\\{} exists already: installed by something else, or left over (remove it first)", clsid_path());
    }
    let original = DRIVER_INF.to_ascii_lowercase();
    if let Some(published) = target.driver_packages(&original)?.first() {
        anyhow::bail!("the driver package {DRIVER_INF} is in the driver store already ({published}); remove it first (`pnputil /delete-driver {published} /uninstall`)");
    }
    let record_path = options.data_dir.join(SESSIONS_RECORD);
    if target.read_file(&record_path)?.is_some() {
        anyhow::bail!("{} is left from an earlier install; run `rmstsc-server uninstall` first", record_path.display());
    }

    let display_existed = target.dir_exists(&options.display_dir)?;
    let stores = match &certificate {
        Some(certificate) => {
            let mut stores = Vec::new();
            for store in CERTIFICATE_STORES {
                stores.push((store.to_owned(), !target.certificate_in_store(store, &certificate.sha1)?));
            }
            Some((certificate.sha1, stores))
        }
        None => None,
    };
    let record = SessionsRecord {
        listener: Some(LISTENER_NAME.to_owned()),
        clsid: Some(PROVIDER_CLSID.to_owned()),
        display_dir: Some((options.display_dir.clone(), !display_existed)),
        certificate: stores,
        driver: Some((original, None)),
    };
    Ok(SessionsPlan { provider_dll, inf: driver_dir.join(DRIVER_INF), listener_writes: listener_writes(rdp_tcp, options.port), certificate, record })
}

/// A change made in this run, undone if a later step fails.
enum Undo {
    File(PathBuf),
    Service,
    FirewallRule(String),
    Sas { record: PathBuf, previous: Option<u32>, recorded_now: bool, changed: bool },
    RegistryKey(String),
    Dir(PathBuf),
    Certificate { store: String, sha1: [u8; 20] },
    Driver(String),
}

impl Undo {
    fn describe(&self) -> String {
        match self {
            Self::File(path) => format!("the record {}", path.display()),
            Self::Service => format!("the service {SERVICE_NAME}"),
            Self::FirewallRule(name) => format!("the firewall rule {name}"),
            Self::Sas { .. } => "the Ctrl+Alt+Del policy (restored)".to_owned(),
            Self::RegistryKey(path) => format!("the registry key HKLM\\{path}"),
            Self::Dir(path) => format!("the directory {}", path.display()),
            Self::Certificate { store, .. } => format!("the driver's certificate from {store}"),
            Self::Driver(name) => format!("the driver package {name}"),
        }
    }

    fn run(&self, target: &mut dyn InstallTarget) -> io::Result<()> {
        match self {
            Self::File(path) => target.remove_file(path).map(drop),
            Self::Service => target.delete_service(SERVICE_NAME).map(drop),
            Self::FirewallRule(name) => target.remove_firewall_rule(name).map(drop),
            Self::Sas { record, previous, recorded_now, changed } => {
                if *changed {
                    target.set_sas_policy(*previous)?;
                }
                if *recorded_now {
                    target.remove_file(record)?;
                }
                Ok(())
            }
            Self::RegistryKey(path) => target.delete_registry_key(path).map(drop),
            Self::Dir(path) => target.remove_dir_tree(path).map(drop),
            Self::Certificate { store, sha1 } => target.remove_certificate(store, sha1).map(drop),
            Self::Driver(name) => {
                target.remove_devices(DRIVER_DEVICE_PREFIX)?;
                target.delete_driver_package(name)
            }
        }
    }
}

/// Undoes `done` in reverse; what was removed again (and what could not be), for the error.
fn undo(target: &mut dyn InstallTarget, done: Vec<Undo>) -> String {
    let mut removed = Vec::new();
    let mut left = Vec::new();
    for step in done.into_iter().rev() {
        match step.run(target) {
            Ok(()) => removed.push(step.describe()),
            Err(error) => left.push(format!("{} ({error})", step.describe())),
        }
    }
    let mut text = if removed.is_empty() { "nothing to remove again".to_owned() } else { format!("removed again: {}", removed.join(", ")) };
    if !left.is_empty() {
        let _ = write!(text, "; could NOT be removed again: {}", left.join(", "));
    }
    text
}

/// Installs the service; what was done, one line each. Refuses, changing nothing, when the
/// service is registered already or a check for Windows sessions fails. A step that fails undoes
/// the steps before it (the data directory stays: it may hold a kept certificate).
pub fn install(target: &mut dyn InstallTarget, options: &InstallOptions) -> anyhow::Result<Vec<String>> {
    if target.service_exists(SERVICE_NAME)? {
        anyhow::bail!("the service {SERVICE_NAME} is installed already; run `rmstsc-server uninstall` first");
    }
    let sessions = serves_windows_sessions(options);
    if !sessions && options.trust_driver_certificate {
        anyhow::bail!("--trust-driver-certificate has nothing to trust the certificate for: with --dev-console-session no driver is installed");
    }
    let plan = if sessions { Some(plan_windows_sessions(target, options)?) } else { None };

    let mut done = Vec::new();
    let data_dir_existed = target.dir_exists(&options.data_dir)?;
    target.create_private_dir(&options.data_dir)?;
    done.push(format!("data directory {} (SYSTEM and Administrators only)", options.data_dir.display()));

    let mut steps: Vec<Undo> = Vec::new();
    let record_path = options.data_dir.join(SESSIONS_RECORD);
    if let Some(plan) = &plan {
        if let Err(error) = target.write_file(&record_path, &plan.record.to_text()) {
            if !data_dir_existed {
                let _ = target.remove_empty_dir(&options.data_dir);
            }
            return Err(anyhow::Error::new(error).context(format!("cannot write the record {}; nothing was changed", record_path.display())));
        }
        steps.push(Undo::File(record_path.clone()));
        done.push(format!("record of the parts for Windows sessions: {}", record_path.display()));
    }

    let result = install_steps(target, options, plan.as_ref(), &record_path, &mut steps, &mut done);
    if let Err(error) = result {
        let summary = undo(target, steps);
        return Err(error.context(summary));
    }
    if plan.is_some() && options.restart_termservice {
        target
            .restart_termservice()
            .context("installed, but TermService could not be restarted (nothing was undone): restart it by hand with `Restart-Service TermService -Force`")?;
        done.push("restarted TermService: it now hands logons on the listener to the provider".to_owned());
    }
    Ok(done)
}

/// The steps after the record; each one done is pushed to `steps`.
fn install_steps(
    target: &mut dyn InstallTarget,
    options: &InstallOptions,
    plan: Option<&SessionsPlan>,
    record_path: &Path,
    steps: &mut Vec<Undo>,
    done: &mut Vec<String>,
) -> anyhow::Result<()> {
    let spec = service_spec(options);
    target.create_service(&spec).context("cannot register the service")?;
    steps.push(Undo::Service);
    done.push(format!("service {SERVICE_NAME} (automatic start, LocalSystem, restarted on failure)"));
    if options.firewall {
        for rule in firewall_rules(options) {
            target.add_firewall_rule(&rule).with_context(|| format!("cannot add the firewall rule {}", rule.name))?;
            done.push(format!("firewall rule {} (inbound, port {})", rule.name, rule.port));
            steps.push(Undo::FirewallRule(rule.name));
        }
    }
    if options.allow_ctrl_alt_del {
        let (line, step) = allow_ctrl_alt_del(target, &options.data_dir).context("cannot let services simulate Ctrl+Alt+Del")?;
        done.push(line);
        steps.push(step);
    }
    let Some(plan) = plan else { return Ok(()) };

    let clsid = clsid_path();
    target.create_registry_key(&clsid, &clsid_writes(&plan.provider_dll)).context("cannot register the provider's class")?;
    steps.push(Undo::RegistryKey(clsid.clone()));
    done.push(format!("the provider's class HKLM\\{clsid}, its DLL {}", plan.provider_dll));

    if let Some((dir, true)) = &plan.record.display_dir {
        target.create_display_dir(dir).with_context(|| format!("cannot make {}", dir.display()))?;
        steps.push(Undo::Dir(dir.clone()));
        done.push(format!("the display driver's directory {} (SYSTEM and Administrators; LOCAL SERVICE and NETWORK SERVICE may read)", dir.display()));
    } else {
        done.push(format!("the display driver's directory {} was there already; left as it is", options.display_dir.display()));
    }

    if let (Some(certificate), Some((_, stores))) = (&plan.certificate, &plan.record.certificate) {
        for (store, add) in stores {
            if *add {
                target.add_certificate(store, &certificate.der).with_context(|| format!("cannot add the driver's certificate to {store}"))?;
                steps.push(Undo::Certificate { store: store.clone(), sha1: certificate.sha1 });
                done.push(format!("the driver's certificate (SHA-1 {}) in the machine's {store} store", hex(&certificate.sha1)));
            } else {
                done.push(format!("the driver's certificate was in the machine's {store} store already; left there"));
            }
        }
        done.push("trusting it means this machine accepts any driver or program signed with that certificate's key".to_owned());
    }

    let published = target.add_driver_package(&plan.inf).context("cannot add the display driver package")?;
    steps.push(Undo::Driver(published.clone()));
    let mut record = plan.record.clone();
    if let Some((_, name)) = &mut record.driver {
        *name = Some(published.clone());
    }
    target.write_file(record_path, &record.to_text()).with_context(|| format!("cannot add the driver's name to {}", record_path.display()))?;
    done.push(format!("the display driver package {DRIVER_INF} in the driver store as {published}"));

    let listener = listener_path(LISTENER_NAME);
    target.create_registry_key(&listener, &plan.listener_writes).context("cannot register the listener")?;
    steps.push(Undo::RegistryKey(listener.clone()));
    done.push(format!("the listener HKLM\\{listener} (a copy of RDP-Tcp; port {}, IronRDP's provider)", options.port));
    Ok(())
}

/// Records the policy's value, then sets it to allow services. A record left by an earlier
/// install that was never uninstalled is kept: it holds the value from before rmstsc touched it.
fn allow_ctrl_alt_del(target: &mut dyn InstallTarget, data_dir: &Path) -> anyhow::Result<(String, Undo)> {
    use rmstsc_platform::session::sas::{allowing_services, allows_services};
    let record = data_dir.join(SAS_POLICY_RECORD);
    let current = target.sas_policy()?;
    let recorded_now = target.read_file(&record)?.is_none();
    if recorded_now {
        target.write_file(&record, &sas_record(current))?;
    }
    let mut step = Undo::Sas { record: record.clone(), previous: current, recorded_now, changed: false };
    if allows_services(current) {
        return Ok((format!("the Ctrl+Alt+Del policy already allows services (SoftwareSASGeneration {}); recorded in {}", current.unwrap_or(0), record.display()), step));
    }
    let value = allowing_services(current);
    if let Err(error) = target.set_sas_policy(Some(value)) {
        // Only a record written just now goes: an older one still holds the value to restore.
        if recorded_now {
            let _ = target.remove_file(&record);
        }
        return Err(error.into());
    }
    if let Undo::Sas { changed, .. } = &mut step {
        *changed = true;
    }
    let before = current.map_or_else(|| "absent".to_owned(), |v| v.to_string());
    Ok((format!("the Ctrl+Alt+Del policy SoftwareSASGeneration set to {value} (was {before}; recorded in {}, restored by uninstall)", record.display()), step))
}

/// Uninstalls the service; what was done, one line each.
pub fn uninstall(target: &mut dyn InstallTarget, options: &UninstallOptions) -> anyhow::Result<Vec<String>> {
    let mut done = Vec::new();
    if target.delete_service(SERVICE_NAME)? {
        done.push(format!("removed the service {SERVICE_NAME}"));
    } else {
        done.push(format!("the service {SERVICE_NAME} was not installed"));
    }
    let sessions_record = options.data_dir.join(SESSIONS_RECORD);
    if let Some(text) = target.read_file(&sessions_record)? {
        let record = SessionsRecord::parse(&text)?;
        uninstall_windows_sessions(target, &sessions_record, record, options.restart_termservice, &mut done)?;
    }
    let record = options.data_dir.join(SAS_POLICY_RECORD);
    if let Some(text) = target.read_file(&record)? {
        let previous = parse_sas_record(&text)?;
        target.set_sas_policy(previous)?;
        target.remove_file(&record)?;
        let restored = previous.map_or_else(|| "absent again".to_owned(), |v| format!("{v} again"));
        done.push(format!("restored the Ctrl+Alt+Del policy SoftwareSASGeneration: {restored}"));
    }
    if options.firewall {
        for name in [FIREWALL_TCP_RULE, FIREWALL_UDP_RULE, FIREWALL_QUIC_RULE] {
            if target.remove_firewall_rule(name)? {
                done.push(format!("removed the firewall rule {name}"));
            }
        }
    }
    if options.remove_data {
        for file in DATA_FILES {
            if target.remove_file(&options.data_dir.join(file))? {
                done.push(format!("removed {}", options.data_dir.join(file).display()));
            }
        }
        if target.remove_empty_dir(&options.data_dir)? {
            done.push(format!("removed the data directory {}", options.data_dir.display()));
        } else {
            done.push(format!("did not remove the data directory {}: missing, or it holds files the service did not make", options.data_dir.display()));
        }
    }
    Ok(done)
}

/// Removes what `record` names, in reverse order of install. A step that fails is reported as a
/// line and stays in the record (rewritten with what is left), so a later uninstall tries again.
fn uninstall_windows_sessions(
    target: &mut dyn InstallTarget,
    record_path: &Path,
    record: SessionsRecord,
    restart: bool,
    done: &mut Vec<String>,
) -> anyhow::Result<()> {
    let mut left = record.clone();

    if let Some(name) = &record.listener {
        check_listener_name(name)?;
        match remove_listener(target, name) {
            Ok(line) => {
                done.push(line);
                left.listener = None;
            }
            Err(error) => done.push(format!("could NOT remove the listener {name}: {error:#}")),
        }
    }
    if restart {
        match target.restart_termservice() {
            Ok(()) => done.push("restarted TermService: the provider is no longer loaded".to_owned()),
            Err(error) => done.push(format!("could NOT restart TermService: {error}")),
        }
    } else {
        done.push("TermService keeps the provider loaded until it next restarts (--restart-termservice restarts it, ending every Remote Desktop session on this machine); a driver package a session still uses cannot be removed until then".to_owned());
    }

    let mut driver_removed = true;
    if let Some((original, published)) = &record.driver {
        match remove_driver(target, original, published.as_deref()) {
            Ok(lines) => {
                done.extend(lines);
                left.driver = None;
            }
            Err(error) => {
                driver_removed = false;
                done.push(format!("could NOT remove the display driver package: {error:#}; run uninstall again after TermService restarted"));
            }
        }
    }

    if let Some((sha1, stores)) = &record.certificate {
        if driver_removed {
            let mut stores_left = Vec::new();
            for (store, added) in stores {
                if !*added {
                    continue;
                }
                match target.remove_certificate(store, sha1) {
                    Ok(true) => done.push(format!("removed the driver's certificate (SHA-1 {}) from the machine's {store} store", hex(sha1))),
                    Ok(false) => done.push(format!("the driver's certificate was no longer in the machine's {store} store")),
                    Err(error) => {
                        done.push(format!("could NOT remove the driver's certificate from the machine's {store} store: {error}"));
                        stores_left.push((store.clone(), true));
                    }
                }
            }
            left.certificate = if stores_left.is_empty() { None } else { Some((*sha1, stores_left)) };
        } else {
            done.push("kept the driver's certificate in the stores while its driver package is still there".to_owned());
        }
    }

    if let Some((dir, created)) = &record.display_dir {
        // A directory that was there before install is not ours to remove.
        let removed = !*created
            || match target.remove_dir_tree(dir) {
                Ok(true) => {
                    done.push(format!("removed the display driver's directory {}", dir.display()));
                    true
                }
                Ok(false) => {
                    done.push(format!("the display driver's directory {} was already gone", dir.display()));
                    true
                }
                Err(error) => {
                    done.push(format!("could NOT remove the display driver's directory {}: {error}", dir.display()));
                    false
                }
            };
        if removed {
            left.display_dir = None;
        }
    }

    if let Some(clsid) = &record.clsid {
        if !clsid.eq_ignore_ascii_case(PROVIDER_CLSID) {
            anyhow::bail!("{SESSIONS_RECORD} names the class {clsid}, not IronRDP's provider's; nothing of it is removed");
        }
        match target.delete_registry_key(&clsid_path()) {
            Ok(true) => {
                done.push(format!("removed the provider's class HKLM\\{}", clsid_path()));
                left.clsid = None;
            }
            Ok(false) => {
                done.push(format!("the provider's class HKLM\\{} was already gone", clsid_path()));
                left.clsid = None;
            }
            Err(error) => done.push(format!("could NOT remove the provider's class HKLM\\{}: {error}", clsid_path())),
        }
    }

    if left.names_anything() {
        target.write_file(record_path, &left.to_text())?;
        done.push(format!("kept {} with what is left to remove", record_path.display()));
    } else {
        target.remove_file(record_path)?;
    }
    Ok(())
}

/// Removes the listener `name` if it loads our provider; what was done.
fn remove_listener(target: &mut dyn InstallTarget, name: &str) -> anyhow::Result<String> {
    let path = listener_path(name);
    Ok(match target.registry_key(&path)? {
        None => format!("the listener {name} was already gone"),
        Some(key) if loads_our_provider(&key) => {
            target.delete_registry_key(&path)?;
            format!("removed the listener HKLM\\{path}")
        }
        Some(_) => format!("left the listener {name} alone: it does not load IronRDP's provider, so it is not ours"),
    })
}

/// Removes the driver's devices and package (by its published name, or every package of its
/// original name when the name was never recorded); what was done.
fn remove_driver(target: &mut dyn InstallTarget, original: &str, published: Option<&str>) -> anyhow::Result<Vec<String>> {
    let mut lines = Vec::new();
    let in_store = target.driver_packages(original)?;
    let ours: Vec<String> = match published {
        Some(name) => in_store.into_iter().filter(|n| n.eq_ignore_ascii_case(name)).collect(),
        None => in_store,
    };
    if ours.is_empty() {
        lines.push(format!("the display driver package {original} was no longer in the driver store"));
        return Ok(lines);
    }
    for id in target.remove_devices(DRIVER_DEVICE_PREFIX)? {
        lines.push(format!("removed the display device {id}"));
    }
    for name in ours {
        target.delete_driver_package(&name)?;
        lines.push(format!("removed the display driver package {name} from the driver store"));
    }
    Ok(lines)
}

/// `rmstsc-server recover`: removes only the listener, and only while it loads our provider, so
/// that TermService stops handing logons to the provider once restarted. Needs neither the
/// service nor the record.
pub fn recover(target: &mut dyn InstallTarget, restart_termservice: bool) -> anyhow::Result<Vec<String>> {
    check_listener_name(LISTENER_NAME)?;
    let mut done = vec![remove_listener(target, LISTENER_NAME)?];
    if restart_termservice {
        target.restart_termservice().context("cannot restart TermService; restart it by hand with `Restart-Service TermService -Force`")?;
        done.push("restarted TermService".to_owned());
    } else {
        done.push("TermService must be restarted before it stops using the listener: `Restart-Service TermService -Force`, or run this again with --restart-termservice (either ends every Remote Desktop session on this machine)".to_owned());
    }
    Ok(done)
}
